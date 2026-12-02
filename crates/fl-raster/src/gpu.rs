//! The device as Flutter GPU sees it (`fl_ui::gpu`), and what it makes
//! there: each command the UI thread sends is carried out here, in the
//! order it was sent.

use std::collections::HashMap;

use emblema::vulkan::gpu::{
    Buffer, PixelFormat, StorageMode, Texture, TextureDescriptor, TextureType,
};
use emblema::vulkan::VulkanContext;
use emblema::Context;
use fl_ui::gpu::{
    Command, FormatUses, GpuDevice, TextureKind, TextureSpec, TextureStorage, COMPRESSION_FAMILIES,
    PIXEL_FORMATS,
};

/// The most bytes an application's buffers may hold at once, which the UI
/// thread refuses a buffer past. A quarter of what emblema takes for images
/// in one block by default: a scene's meshes and a frame's uniforms are
/// megabytes, and a buffer made in a loop by mistake stops here and not at
/// whatever the driver does when its memory is gone.
const BUFFER_BUDGET: u64 = 64 << 20;

/// The same for its textures. A 1920x1080 target of eight-bit color is
/// 8 MiB, and with four samples and a depth and stencil attachment beside
/// it 100 MiB, so this is a few passes' worth of full-screen targets with a
/// scene's textures: what a board with a gigabyte for everything can give.
const TEXTURE_BUDGET: u64 = 512 << 20;

/// `flutter_gpu`'s compression families as ranges of its format indices, in
/// `TextureCompressionFamily`'s order: BC, ETC2, ASTC, HDR ASTC.
const FAMILIES: [std::ops::RangeInclusive<usize>; COMPRESSION_FAMILIES] =
    [14..=20, 21..=24, 25..=28, 29..=30];

/// What `ctx`'s device can do for Flutter GPU, asked of it once: the UI
/// thread answers an application's questions from this without the device.
/// `None` for a context that is not Vulkan's, which Flutter GPU is not
/// drawn with.
pub(crate) fn describe(ctx: &Context) -> Option<GpuDevice> {
    #[allow(unreachable_patterns, clippy::infallible_destructuring_match)]
    let vulkan = match ctx {
        Context::Vulkan(vulkan) => vulkan,
        _ => return None,
    };
    let caps = ctx.capabilities();
    let mut formats = [FormatUses::default(); PIXEL_FORMATS];
    for (index, uses) in formats.iter_mut().enumerate() {
        let Some(format) = u32::try_from(index).ok().and_then(PixelFormat::from_index) else {
            continue;
        };
        let support = vulkan.gpu_format_support(format);
        *uses = FormatUses {
            sampled: support.sampled,
            render_target: if format.is_depth_stencil() {
                support.depth_stencil_target
            } else {
                support.color_target
            },
        };
    }
    let compression = FAMILIES.map(|family| family.into_iter().all(|f| formats[f].sampled));
    Some(GpuDevice {
        formats,
        compression,
        minimum_uniform_byte_alignment: caps.gpu.min_uniform_buffer_offset_alignment,
        offscreen_msaa: caps.sample_counts.supports(4),
        // A texture has layers and a pass draws into one, but nothing binds
        // one to a shader as an array yet.
        texture_arrays: false,
        // No sampler here asks for any.
        max_sampler_anisotropy: 1,
        buffer_budget: BUFFER_BUDGET,
        texture_budget: TEXTURE_BUDGET,
        max_texture_size: caps.max_texture_size,
    })
}

/// What Flutter GPU has made on the device, by the ids the UI thread gave.
#[derive(Default)]
pub(crate) struct Resources {
    buffers: HashMap<u64, Buffer>,
    textures: HashMap<u64, Texture>,
    /// The first thing the device refused, said once.
    said: bool,
}

impl Resources {
    /// Carries out one command. What the device refuses is said of the
    /// resource to the UI thread, which then refuses to use it, and is no
    /// reason to stop: the frame goes on without it.
    pub(crate) fn apply(&mut self, ctx: &mut Context, command: Command) {
        #[allow(unreachable_patterns, clippy::infallible_destructuring_match)]
        let vulkan = match ctx {
            Context::Vulkan(vulkan) => vulkan,
            _ => return,
        };
        let (id, done) = match command {
            Command::CreateBuffer {
                id,
                size,
                host_visible,
                bytes,
            } => (
                id,
                self.create_buffer(vulkan, id, size, host_visible, bytes),
            ),
            Command::WriteBuffer { id, offset, bytes } => {
                let done = match self.buffers.get_mut(&id) {
                    Some(buffer) => vulkan
                        .gpu_write_buffer(buffer, offset, &bytes)
                        .map_err(|e| e.to_string()),
                    // Not made: said when it was not.
                    None => Ok(()),
                };
                (id, done)
            }
            Command::DestroyBuffer { id } => {
                if let Some(buffer) = self.buffers.remove(&id) {
                    vulkan.gpu_destroy_buffer(buffer);
                }
                return;
            }
            Command::CreateTexture { id, spec } => (id, self.create_texture(vulkan, id, &spec)),
            Command::WriteTexture {
                id,
                level,
                slice,
                bytes,
            } => {
                let done = match self.textures.get(&id) {
                    Some(texture) => vulkan
                        .gpu_write_texture(texture, level, slice, &bytes)
                        .map_err(|e| format!("level {level} of a texture: {e}")),
                    None => Ok(()),
                };
                (id, done)
            }
            Command::DestroyTexture { id } => {
                if let Some(texture) = self.textures.remove(&id) {
                    vulkan.gpu_destroy_texture(texture);
                }
                return;
            }
        };
        if let Err(why) = done {
            if !self.said {
                self.said = true;
                eprintln!("fl-raster: Flutter GPU: {why}");
            }
            fl_ui::gpu::failed(id);
        }
    }

    fn create_buffer(
        &mut self,
        vulkan: &mut VulkanContext,
        id: u64,
        size: u64,
        host_visible: bool,
        bytes: Option<Vec<u8>>,
    ) -> Result<(), String> {
        let storage = if host_visible {
            StorageMode::HostVisible
        } else {
            StorageMode::DevicePrivate
        };
        let mut buffer = vulkan
            .gpu_create_buffer(storage, size)
            .map_err(|e| format!("a {size}-byte buffer: {e}"))?;
        if let Some(bytes) = bytes {
            if let Err(e) = vulkan.gpu_write_buffer(&mut buffer, 0, &bytes) {
                vulkan.gpu_destroy_buffer(buffer);
                return Err(format!("a buffer's first {} bytes: {e}", bytes.len()));
            }
        }
        if let Some(old) = self.buffers.insert(id, buffer) {
            vulkan.gpu_destroy_buffer(old);
        }
        Ok(())
    }

    fn create_texture(
        &mut self,
        vulkan: &mut VulkanContext,
        id: u64,
        spec: &TextureSpec,
    ) -> Result<(), String> {
        let what = || format!("a {}x{} texture", spec.width, spec.height);
        let format = PixelFormat::from_index(spec.format)
            .ok_or_else(|| format!("{}: format {} is none", what(), spec.format))?;
        let desc = TextureDescriptor {
            storage: match spec.storage {
                TextureStorage::HostVisible => StorageMode::HostVisible,
                TextureStorage::DevicePrivate => StorageMode::DevicePrivate,
                TextureStorage::DeviceTransient => StorageMode::DeviceTransient,
            },
            format,
            width: spec.width,
            height: spec.height,
            sample_count: spec.samples,
            ty: match spec.kind {
                TextureKind::Texture2D => TextureType::Texture2D,
                TextureKind::Texture2DMultisample => TextureType::Texture2DMultisample,
                TextureKind::Cube => TextureType::Cube,
            },
            render_target: spec.render_target,
            shader_read: spec.shader_read,
            shader_write: false,
            mip_levels: spec.mip_levels,
            layers: 1,
        };
        let texture = vulkan
            .gpu_create_texture(&desc)
            .map_err(|e| format!("{}: {e}", what()))?;
        if let Some(old) = self.textures.insert(id, texture) {
            vulkan.gpu_destroy_texture(old);
        }
        Ok(())
    }

    /// How many textures there are.
    pub(crate) fn textures(&self) -> usize {
        self.textures.len()
    }

    /// A level of a texture, for a test to read what a command wrote.
    #[cfg(test)]
    pub(crate) fn read_texture(
        &self,
        ctx: &mut Context,
        id: u64,
        level: u32,
        slice: u32,
    ) -> Option<Vec<u8>> {
        #[allow(unreachable_patterns, clippy::infallible_destructuring_match)]
        let vulkan = match ctx {
            Context::Vulkan(vulkan) => vulkan,
            _ => return None,
        };
        let texture = self.textures.get(&id)?;
        vulkan.gpu_read_texture(texture, level, slice).ok()
    }

    /// How many buffers there are: none, once the application's objects
    /// are collected.
    pub(crate) fn buffers(&self) -> usize {
        self.buffers.len()
    }

    /// The bytes of a buffer, for a test to read what a command wrote.
    #[cfg(test)]
    pub(crate) fn read_buffer(&self, ctx: &Context, id: u64) -> Option<Vec<u8>> {
        #[allow(unreachable_patterns, clippy::infallible_destructuring_match)]
        let vulkan = match ctx {
            Context::Vulkan(vulkan) => vulkan,
            _ => return None,
        };
        let buffer = self.buffers.get(&id)?;
        vulkan.gpu_read_buffer(buffer, 0, buffer.size()).ok()
    }

    /// Destroys everything, before the context goes.
    pub(crate) fn clear(&mut self, ctx: &mut Context) {
        #[allow(unreachable_patterns, clippy::infallible_destructuring_match)]
        let vulkan = match ctx {
            Context::Vulkan(vulkan) => vulkan,
            _ => return,
        };
        for (_, buffer) in self.buffers.drain() {
            vulkan.gpu_destroy_buffer(buffer);
        }
        for (_, texture) in self.textures.drain() {
            vulkan.gpu_destroy_texture(texture);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The families are `flutter_gpu`'s formats and nothing else: each range
    /// is compressed formats, together they are all of them, and the two
    /// HDR ASTC ones are a family of their own.
    #[test]
    fn the_families_are_the_compressed_formats() {
        let mut seen = 0;
        for family in FAMILIES {
            for index in family {
                let format = PixelFormat::from_index(index as u32).unwrap();
                assert!(format.is_compressed(), "{format:?}");
                seen += 1;
            }
        }
        let compressed = PixelFormat::ALL
            .iter()
            .filter(|f| f.is_compressed())
            .count();
        assert_eq!(seen, compressed);
        assert_eq!(PixelFormat::ALL.len() + 1, PIXEL_FORMATS);
        assert_eq!(
            [29, 30].map(PixelFormat::from_index),
            [Some(PixelFormat::Astc4x4Hdr), Some(PixelFormat::Astc8x8Hdr)]
        );
    }
}
