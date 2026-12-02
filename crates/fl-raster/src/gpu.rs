//! The device as Flutter GPU sees it (`fl_ui::gpu`).

use emblema::vulkan::gpu::PixelFormat;
use emblema::Context;
use fl_ui::gpu::{FormatUses, GpuDevice, COMPRESSION_FAMILIES, PIXEL_FORMATS};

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
    })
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
