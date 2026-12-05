//! A command buffer's copies: bytes between a buffer and a texture, and
//! texels between two textures.
//!
//! The engine records each in a blit pass of the device's command buffer.
//! Here a copy is checked against what this thread knows of what it names
//! and kept, in its place among the command buffer's passes, to be sent
//! with them when the command buffer is submitted.

use super::buffer::Buffer;
use super::texture::{Storage, Texture};

/// A rectangle of one level of one slice of a texture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Region {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub level: u32,
    /// A cube face.
    pub slice: u32,
}

/// One copy, every part of it checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuCopy {
    /// The bytes of `buffer` from `offset`, as many as `region` holds, into
    /// `region` of `texture`, rows from the top.
    BufferToTexture {
        buffer: u64,
        offset: u64,
        texture: u64,
        region: Region,
    },
    /// `region` of `texture` into `buffer` from `offset`.
    TextureToBuffer {
        texture: u64,
        region: Region,
        buffer: u64,
        offset: u64,
    },
    /// `from` of `source` into `destination` at `to`, which is the same
    /// size.
    TextureToTexture {
        source: u64,
        from: Region,
        destination: u64,
        to: Region,
    },
}

impl GpuCopy {
    /// The texture it writes, and the level and slice, if it writes one:
    /// from then that holds something.
    pub fn writes(&self) -> Option<(u64, u32, u32)> {
        match self {
            Self::BufferToTexture {
                texture, region, ..
            } => Some((*texture, region.level, region.slice)),
            Self::TextureToTexture {
                destination, to, ..
            } => Some((*destination, to.level, to.slice)),
            Self::TextureToBuffer { .. } => None,
        }
    }

    /// The texture it reads, and the level and slice, if it reads one:
    /// that must hold something by the time it is carried out.
    pub fn reads(&self) -> Option<(u64, u32, u32)> {
        match self {
            Self::TextureToBuffer {
                texture, region, ..
            } => Some((*texture, region.level, region.slice)),
            Self::TextureToTexture { source, from, .. } => Some((*source, from.level, from.slice)),
            Self::BufferToTexture { .. } => None,
        }
    }

    /// Whether it fills a buffer: the device's to write until it has.
    pub fn fills_a_buffer(&self) -> bool {
        matches!(self, Self::TextureToBuffer { .. })
    }
}

/// A side of a region as the Dart side gives it: not below zero.
fn side(value: i64) -> Option<u32> {
    u32::try_from(value).ok()
}

/// The region six numbers make of `texture`, and the bytes it holds, or
/// why it is none: the level and slice are the texture's, it is one sample
/// and not transient, the rectangle is inside the level and not empty, and
/// of a compressed texture it begins on a block and ends on one or at the
/// level's edge.
fn region(
    texture: &Texture,
    (x, y, width, height): (i64, i64, i64, i64),
    level: i64,
    slice: i64,
) -> Result<(Region, u64), &'static str> {
    let spec = &texture.spec;
    let (Some(level), Some(slice)) = (
        side(level).filter(|l| *l < spec.mip_levels),
        side(slice).filter(|s| *s < spec.slices()),
    ) else {
        return Err("a mip level or slice the texture has not got");
    };
    if spec.samples != 1 || spec.storage == Storage::DeviceTransient {
        return Err("a multisampled or deviceTransient texture, which is not copied");
    }
    let (Some(x), Some(y), Some(width), Some(height)) =
        (side(x), side(y), side(width), side(height))
    else {
        return Err("a region with a side below zero");
    };
    let (level_width, level_height) = (
        spec.width.checked_shr(level).unwrap_or(0).max(1),
        spec.height.checked_shr(level).unwrap_or(0).max(1),
    );
    let (right, bottom) = (x.checked_add(width), y.checked_add(height));
    let inside = width > 0
        && height > 0
        && right.is_some_and(|right| right <= level_width)
        && bottom.is_some_and(|bottom| bottom <= level_height);
    if !inside {
        return Err("a region that is empty or not inside its mip level");
    }
    let block = texture.layout.block;
    let on_blocks = x % block == 0
        && y % block == 0
        && (width % block == 0 || right == Some(level_width))
        && (height % block == 0 || bottom == Some(level_height));
    if !on_blocks {
        return Err("part of a compressed texture that does not start and end on its blocks");
    }
    let Some(bytes) = texture.layout.level_bytes(width, height) else {
        return Err("a packed depth and stencil texture, which is not copied as bytes");
    };
    Ok((
        Region {
            x,
            y,
            width,
            height,
            level,
            slice,
        },
        bytes,
    ))
}

/// Where in `buffer` a copy of `bytes` to or from `texture` begins, if
/// they lie inside it from `offset` and that is a multiple of the format's
/// texel.
fn range(buffer: &Buffer, offset: i64, bytes: u64, texture: &Texture) -> Result<u64, &'static str> {
    let Some(offset) = u64::try_from(offset).ok() else {
        return Err("a buffer offset below zero");
    };
    if offset
        .checked_add(bytes)
        .is_none_or(|end| end > buffer.size)
    {
        return Err("bytes that are not inside the buffer");
    }
    // A depth or stencil format's as a whole word, as Vulkan asks.
    let unit = if texture.layout.depth_stencil {
        4
    } else {
        u64::from(texture.layout.bytes.unwrap_or(1))
    };
    if offset % unit != 0 {
        return Err("a buffer offset that is not a multiple of the format's texel size");
    }
    Ok(offset)
}

fn made(buffer: Option<&Buffer>, textures: &[&Texture]) -> Result<(), &'static str> {
    let failed = buffer.is_some_and(|b| super::has_failed(b.id))
        || textures.iter().any(|t| super::has_failed(t.id));
    if failed {
        return Err("a buffer or texture the device could not make");
    }
    Ok(())
}

/// The copy of `length` bytes of `buffer` from `offset` into a rectangle
/// of `texture`.
pub(super) fn buffer_to_texture(
    buffer: &Buffer,
    offset: i64,
    length: i64,
    texture: &Texture,
    rectangle: (i64, i64, i64, i64),
    level: i64,
    slice: i64,
) -> Result<GpuCopy, &'static str> {
    made(Some(buffer), &[texture])?;
    let (region, bytes) = region(texture, rectangle, level, slice)?;
    // Into a compressed texture, whole blocks or the whole level: a block
    // cut short by the level's edge is written with its level, and on its
    // own is not written the same by every device.
    let block = texture.layout.block;
    let whole = (region.x, region.y) == (0, 0)
        && region.width
            == texture
                .spec
                .width
                .checked_shr(region.level)
                .unwrap_or(0)
                .max(1)
        && region.height
            == texture
                .spec
                .height
                .checked_shr(region.level)
                .unwrap_or(0)
                .max(1);
    if !whole && (region.width % block != 0 || region.height % block != 0) {
        return Err("part of a compressed texture that is not whole blocks");
    }
    if u64::try_from(length).ok() != Some(bytes) {
        return Err("a length that is not what the region holds");
    }
    let offset = range(buffer, offset, bytes, texture)?;
    Ok(GpuCopy::BufferToTexture {
        buffer: buffer.id,
        offset,
        texture: texture.id,
        region,
    })
}

/// The copy of a rectangle of the first level of `texture` into `buffer`
/// from `offset`.
pub(super) fn texture_to_buffer(
    texture: &Texture,
    rectangle: (i64, i64, i64, i64),
    buffer: &Buffer,
    offset: i64,
) -> Result<GpuCopy, &'static str> {
    made(Some(buffer), &[texture])?;
    let (region, bytes) = region(texture, rectangle, 0, 0)?;
    let offset = range(buffer, offset, bytes, texture)?;
    Ok(GpuCopy::TextureToBuffer {
        texture: texture.id,
        region,
        buffer: buffer.id,
        offset,
    })
}

/// The copy of a rectangle of the first level of `source` to `at` in the
/// first level of `destination`.
pub(super) fn texture_to_texture(
    source: &Texture,
    destination: &Texture,
    rectangle: (i64, i64, i64, i64),
    at: (i64, i64),
) -> Result<GpuCopy, &'static str> {
    made(None, &[source, destination])?;
    if source.id == destination.id {
        return Err("a texture copied to itself");
    }
    if source.spec.format != destination.spec.format {
        return Err("two textures of different formats");
    }
    let (from, _) = region(source, rectangle, 0, 0)?;
    let (to, _) = region(
        destination,
        (at.0, at.1, i64::from(from.width), i64::from(from.height)),
        0,
        0,
    )?;
    Ok(GpuCopy::TextureToTexture {
        source: source.id,
        from,
        destination: destination.id,
        to,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::texture::{Kind, TextureSpec};
    use crate::gpu::TEST_IDS as T;
    use std::sync::Arc;

    const RGBA: u32 = 4;
    const S8: u32 = 11;
    const D24S8: u32 = 12;
    const BC1: u32 = 14;

    fn texture(id: u64, format: u32, width: u32, height: u32, mip_levels: u32) -> Arc<Texture> {
        Texture::of_spec(
            id,
            TextureSpec {
                storage: Storage::DevicePrivate,
                format,
                width,
                height,
                samples: 1,
                kind: Kind::Texture2D,
                render_target: false,
                shader_read: true,
                mip_levels,
                zeroed: false,
            },
        )
    }

    /// Bytes go into a rectangle of a level, as many as it holds, from an
    /// offset that is the format's; and each way that is none is refused.
    #[test]
    fn a_buffer_is_copied_into_a_region_it_fills() {
        let rgba = texture(1, RGBA, 16, 8, 2);
        let buffer = Buffer::of_size(2, 1024);
        assert_eq!(
            buffer_to_texture(&buffer, 8, 4 * 4 * 2, &rgba, (2, 1, 4, 2), 0, 0),
            Ok(GpuCopy::BufferToTexture {
                buffer: T + 2,
                offset: 8,
                texture: T + 1,
                region: Region {
                    x: 2,
                    y: 1,
                    width: 4,
                    height: 2,
                    level: 0,
                    slice: 0
                },
            })
        );
        // The second level is 8 by 4.
        assert!(buffer_to_texture(&buffer, 0, 8 * 4 * 4, &rgba, (0, 0, 8, 4), 1, 0).is_ok());
        let refused = |offset, length, rectangle, level, slice| {
            assert!(
                buffer_to_texture(&buffer, offset, length, &rgba, rectangle, level, slice).is_err(),
                "{offset} {length} {rectangle:?} {level} {slice}"
            );
        };
        refused(0, 32, (0, 0, 4, 2), 2, 0); // a level it has not
        refused(0, 32, (0, 0, 4, 2), 0, 1); // a slice it has not
        refused(0, 32, (0, 0, 4, 2), -1, 0);
        refused(0, 0, (0, 0, 0, 2), 0, 0); // empty
        refused(0, 32, (-1, 0, 4, 2), 0, 0);
        refused(0, 32, (14, 0, 4, 2), 0, 0); // past the right edge
        refused(0, 32, (0, 7, 4, 2), 0, 0); // past the bottom
        refused(0, 4 * 9 * 4, (0, 0, 9, 4), 1, 0); // past the second level
        refused(0, 31, (0, 0, 4, 2), 0, 0); // a byte short
        refused(0, 33, (0, 0, 4, 2), 0, 0);
        refused(2, 32, (0, 0, 4, 2), 0, 0); // not on a texel
        refused(-4, 32, (0, 0, 4, 2), 0, 0);
        refused(1000, 32, (0, 0, 4, 2), 0, 0); // past the buffer's end
        refused(i64::MAX, 32, (0, 0, 4, 2), 0, 0);
        refused(0, 32, (i64::MAX, 0, 4, 2), 0, 0);
        refused(0, 32, (0, 0, i64::from(u32::MAX), 2), 0, 0);
    }

    /// A compressed texture is copied by its blocks: from one, and to one
    /// or the level's edge; and into it, whole blocks or the whole level.
    #[test]
    fn a_compressed_texture_is_copied_by_its_blocks() {
        // Twelve by eight: three blocks across and two down.
        let bc1 = texture(1, BC1, 12, 8, 1);
        let odd = texture(3, BC1, 12, 8, 2);
        let buffer = Buffer::of_size(2, 1024);
        let block = 8;
        assert!(buffer_to_texture(&buffer, 0, 3 * 2 * block, &bc1, (0, 0, 12, 8), 0, 0).is_ok());
        assert!(buffer_to_texture(&buffer, 8, block, &bc1, (4, 4, 4, 4), 0, 0).is_ok());
        assert!(
            buffer_to_texture(&buffer, 0, block, &bc1, (2, 0, 4, 4), 0, 0).is_err(),
            "not from a block"
        );
        assert!(
            buffer_to_texture(&buffer, 0, block, &bc1, (0, 0, 3, 4), 0, 0).is_err(),
            "not to a block"
        );
        assert!(
            buffer_to_texture(&buffer, 4, block, &bc1, (0, 0, 4, 4), 0, 0).is_err(),
            "an offset that is no block's"
        );
        // The second level is six by four: a block and a half across. Its
        // last, short block is written only with its level; out of a
        // texture six wide, one is read on its own.
        let six = texture(4, BC1, 6, 4, 1);
        assert!(texture_to_buffer(&six, (4, 0, 2, 4), &buffer, 0).is_ok());
        assert!(
            texture_to_buffer(&six, (4, 0, 1, 4), &buffer, 0).is_err(),
            "not to the level's edge"
        );
        assert!(
            texture_to_buffer(&six, (0, 0, 6, 4), &buffer, 4).is_err(),
            "an offset that is no block's"
        );
        assert!(buffer_to_texture(&buffer, 0, 2 * block, &odd, (0, 0, 6, 4), 1, 0).is_ok());
        assert!(
            buffer_to_texture(&buffer, 0, block, &odd, (4, 0, 2, 4), 1, 0).is_err(),
            "a short block on its own"
        );
    }

    /// A rectangle of a texture's first level goes into a buffer, and into
    /// another texture of its format; not from or into what is not copied.
    #[test]
    fn a_texture_is_copied_to_a_buffer_and_to_a_texture() {
        let rgba = texture(1, RGBA, 16, 8, 1);
        let other = texture(3, RGBA, 8, 8, 1);
        let buffer = Buffer::of_size(2, 256);
        assert_eq!(
            texture_to_buffer(&rgba, (4, 4, 8, 4), &buffer, 128),
            Ok(GpuCopy::TextureToBuffer {
                texture: T + 1,
                region: Region {
                    x: 4,
                    y: 4,
                    width: 8,
                    height: 4,
                    level: 0,
                    slice: 0
                },
                buffer: T + 2,
                offset: 128,
            })
        );
        assert!(
            texture_to_buffer(&rgba, (4, 4, 8, 4), &buffer, 132).is_err(),
            "past the buffer"
        );
        let copy = texture_to_texture(&rgba, &other, (8, 0, 8, 8), (0, 0)).unwrap();
        assert_eq!(copy.writes(), Some((T + 3, 0, 0)));
        assert_eq!(copy.reads(), Some((rgba.id, 0, 0)));
        assert!(!copy.fills_a_buffer());
        assert!(
            texture_to_texture(&rgba, &other, (0, 0, 16, 8), (0, 0)).is_err(),
            "wider than where it goes"
        );
        assert!(
            texture_to_texture(&rgba, &other, (0, 0, 8, 8), (1, 0)).is_err(),
            "past its right edge"
        );
        assert!(texture_to_texture(&rgba, &rgba, (0, 0, 4, 4), (8, 0)).is_err());
        let bc1 = texture(4, BC1, 8, 8, 1);
        assert!(
            texture_to_texture(&rgba, &bc1, (0, 0, 8, 8), (0, 0)).is_err(),
            "two formats"
        );

        // Stencil alone is bytes, one a texel, from an offset that is a
        // whole word's as Vulkan has it for any depth or stencil format.
        let stencil = texture(8, S8, 8, 8, 1);
        assert!(texture_to_buffer(&stencil, (0, 0, 8, 8), &buffer, 4).is_ok());
        assert!(texture_to_buffer(&stencil, (0, 0, 8, 8), &buffer, 2).is_err());
        // A cube's faces are slices, written one at a time.
        let cube = Texture::of_spec(
            9,
            TextureSpec {
                kind: Kind::Cube,
                width: 8,
                height: 8,
                ..rgba.spec
            },
        );
        assert!(buffer_to_texture(&buffer, 0, 256, &cube, (0, 0, 8, 8), 0, 5).is_ok());
        assert!(buffer_to_texture(&buffer, 0, 256, &cube, (0, 0, 8, 8), 0, 6).is_err());
        // What the device could not make is not copied. An id no other
        // test uses: what it says of the id, every test running hears.
        let lost = texture(990, RGBA, 8, 8, 1);
        crate::gpu::new_failed_for_test(lost.id);
        assert!(texture_to_buffer(&lost, (0, 0, 8, 8), &buffer, 0).is_err());

        // Depth with stencil is not bytes; four samples and a transient
        // texture are not copied.
        let depth = texture(5, D24S8, 8, 8, 1);
        assert!(texture_to_buffer(&depth, (0, 0, 8, 8), &buffer, 0).is_err());
        let spec = |storage, samples, kind| TextureSpec {
            storage,
            samples,
            kind,
            render_target: true,
            shader_read: false,
            ..rgba.spec
        };
        let msaa = Texture::of_spec(
            6,
            spec(Storage::DevicePrivate, 4, Kind::Texture2DMultisample),
        );
        let transient = Texture::of_spec(7, spec(Storage::DeviceTransient, 1, Kind::Texture2D));
        assert!(texture_to_buffer(&msaa, (0, 0, 8, 8), &buffer, 0).is_err());
        assert!(texture_to_buffer(&transient, (0, 0, 8, 8), &buffer, 0).is_err());
        assert!(texture_to_texture(&rgba, &transient, (0, 0, 8, 8), (0, 0)).is_err());
    }
}
