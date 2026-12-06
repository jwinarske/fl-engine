//! `flutter_gpu`'s pixel formats, as much of each as the UI thread needs to
//! check what it is asked: a format is its index in `PixelFormat`, and 0 is
//! `unknown`.

use super::PIXEL_FORMATS;

/// What a format's texels are laid out as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Layout {
    /// The side of a block in texels: 1 unless the format is compressed.
    pub block: u32,
    /// The bytes of one block as an application writes them, or `None` for
    /// a packed depth and stencil format, which is drawn into and never
    /// written.
    pub bytes: Option<u32>,
    /// The bytes one block takes on the device, near enough to count
    /// against a budget.
    pub held: u32,
    /// Depth, stencil, or both: a depth/stencil attachment, never a color
    /// one.
    pub depth_stencil: bool,
    /// The channels a texel has, of red, green, blue and alpha in that
    /// order: what a fragment shader's output writes of it. None for depth
    /// and stencil.
    pub channels: u32,
}

const fn texels(bytes: u32, channels: u32) -> Layout {
    Layout {
        block: 1,
        bytes: Some(bytes),
        held: bytes,
        depth_stencil: false,
        channels,
    }
}

const fn blocks(block: u32, bytes: u32, channels: u32) -> Layout {
    Layout {
        block,
        bytes: Some(bytes),
        held: bytes,
        depth_stencil: false,
        channels,
    }
}

const fn depth_stencil(bytes: Option<u32>, held: u32) -> Layout {
    Layout {
        block: 1,
        bytes,
        held,
        depth_stencil: true,
        channels: 0,
    }
}

/// Each format's layout, at its index. Index 0, `unknown`, is no format.
const LAYOUTS: [Option<Layout>; PIXEL_FORMATS] = [
    None,
    Some(texels(1, 1)),              // a8UNormInt
    Some(texels(1, 1)),              // r8UNormInt
    Some(texels(2, 2)),              // r8g8UNormInt
    Some(texels(4, 4)),              // r8g8b8a8UNormInt
    Some(texels(4, 4)),              // r8g8b8a8UNormIntSRGB
    Some(texels(4, 4)),              // b8g8r8a8UNormInt
    Some(texels(4, 4)),              // b8g8r8a8UNormIntSRGB
    Some(texels(16, 4)),             // r32g32b32a32Float
    Some(texels(8, 4)),              // r16g16b16a16Float
    Some(texels(4, 1)),              // r32Float
    Some(depth_stencil(Some(1), 1)), // s8UInt
    Some(depth_stencil(None, 4)),    // d24UnormS8Uint
    Some(depth_stencil(None, 8)),    // d32FloatS8UInt
    Some(blocks(4, 8, 4)),           // bc1RGBAUNormInt
    Some(blocks(4, 8, 4)),           // bc1RGBAUNormIntSRGB
    Some(blocks(4, 16, 4)),          // bc3RGBAUNormInt
    Some(blocks(4, 16, 4)),          // bc3RGBAUNormIntSRGB
    Some(blocks(4, 16, 2)),          // bc5RGUNormInt
    Some(blocks(4, 16, 4)),          // bc7RGBAUNormInt
    Some(blocks(4, 16, 4)),          // bc7RGBAUNormIntSRGB
    Some(blocks(4, 8, 3)),           // etc2RGB8UNormInt
    Some(blocks(4, 8, 3)),           // etc2RGB8UNormIntSRGB
    Some(blocks(4, 16, 4)),          // etc2RGBA8UNormInt
    Some(blocks(4, 16, 4)),          // etc2RGBA8UNormIntSRGB
    Some(blocks(4, 16, 4)),          // astc4x4LDR
    Some(blocks(4, 16, 4)),          // astc4x4LDRSRGB
    Some(blocks(8, 16, 4)),          // astc8x8LDR
    Some(blocks(8, 16, 4)),          // astc8x8LDRSRGB
    Some(blocks(4, 16, 4)),          // astc4x4HDR
    Some(blocks(8, 16, 4)),          // astc8x8HDR
];

/// The layout of the format at `index`, if it is one.
pub(super) fn layout(index: usize) -> Option<Layout> {
    LAYOUTS.get(index).copied().flatten()
}

impl Layout {
    pub(super) const fn compressed(self) -> bool {
        self.block > 1
    }

    fn blocks(self, width: u32, height: u32) -> u64 {
        let block = u64::from(self.block);
        u64::from(width).div_ceil(block) * u64::from(height).div_ceil(block)
    }

    /// The bytes an application writes a level of `width` by `height` with,
    /// or `None` for a format that is not written.
    pub(super) fn level_bytes(self, width: u32, height: u32) -> Option<u64> {
        Some(self.blocks(width, height) * u64::from(self.bytes?))
    }

    /// The bytes such a level takes on the device.
    pub(super) fn level_held(self, width: u32, height: u32) -> u64 {
        self.blocks(width, height) * u64::from(self.held)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every index but `unknown` is a format; the compressed ones are the
    /// last seventeen and the depth and stencil ones the three before
    /// them, as `flutter_gpu`'s enum has them.
    #[test]
    fn every_format_has_a_layout() {
        assert!(layout(0).is_none());
        assert!(layout(PIXEL_FORMATS).is_none());
        for index in 1..PIXEL_FORMATS {
            let l = layout(index).unwrap_or_else(|| panic!("format {index}"));
            assert_eq!(l.compressed(), index >= 14, "format {index}");
            assert_eq!(
                l.depth_stencil,
                (11..=13).contains(&index),
                "format {index}"
            );
            assert_eq!(
                l.bytes.is_none(),
                index == 12 || index == 13,
                "format {index}"
            );
            // Red alone of the alpha, red and float formats of one channel,
            // two of the red and green ones, three of ETC2's without alpha,
            // none of depth and stencil, and four of the rest.
            let channels = match index {
                1 | 2 | 10 => 1,
                3 | 18 => 2,
                21 | 22 => 3,
                11..=13 => 0,
                _ => 4,
            };
            assert_eq!(l.channels, channels, "format {index}");
        }
    }

    /// A level's bytes are whole blocks: a compressed level that ends part
    /// way through a block is written with all of it.
    #[test]
    fn a_level_is_whole_blocks() {
        let rgba = layout(4).unwrap();
        assert_eq!(rgba.level_bytes(8, 4), Some(128));
        let bc1 = layout(14).unwrap();
        assert_eq!(bc1.level_bytes(8, 8), Some(32));
        assert_eq!(bc1.level_bytes(5, 5), Some(32));
        assert_eq!(bc1.level_bytes(1, 1), Some(8));
        let astc8 = layout(27).unwrap();
        assert_eq!(astc8.level_bytes(16, 16), Some(64));
        assert_eq!(astc8.level_bytes(9, 1), Some(32));
        // Not written, and counted all the same.
        let d24 = layout(12).unwrap();
        assert_eq!(d24.level_bytes(4, 4), None);
        assert_eq!(d24.level_held(4, 4), 64);
    }
}
