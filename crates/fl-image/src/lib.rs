//! Image decoding (brief M3 §4): an encoded image's header, its first frame
//! as premultiplied RGBA8, and the decode thread. No dart:ui, no emblema.
//!
//! Every decode goes through the rules of the M3 review (§15): the header's
//! size is checked against a pixel limit before any pixel buffer exists, and
//! every buffer this crate allocates is reserved with `try_reserve`, so a
//! decompression bomb is an error rather than the process aborting. The
//! decoders are safe Rust; a panic in one is caught by the [`Worker`] and is
//! that job's error.
//!
//! Formats: PNG, JPEG, GIF and WebP, one crate each (decision D3); the last
//! three are features, and a format left out is refused by name.
//! [`decode`] gives an image's first frame; [`Frames`], an animation's
//! frames one at a time.

use std::io::Cursor;

mod animation;
mod worker;

pub use animation::{Frames, DEFAULT_MAX_FRAMES};
pub use worker::{Done, Job, Source, Worker, ALONE_PIXELS, MAX_THREADS as MAX_DECODE_THREADS};

/// The default pixel limit: 64 Mpx, 256 MiB of RGBA8.
pub const DEFAULT_MAX_PIXELS: u64 = 64 << 20;

/// What a header read may allocate: a PNG's ancillary chunks before its
/// pixels (an ICC profile, text), read on the UI thread.
const HEADER_BYTES: usize = 16 << 20;

/// An encoded image's format, from its first bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Png,
    Jpeg,
    Gif,
    Webp,
}

impl Format {
    /// The format's name, as an error names it.
    pub fn name(self) -> &'static str {
        match self {
            Format::Png => "PNG",
            Format::Jpeg => "JPEG",
            Format::Gif => "GIF",
            Format::Webp => "WebP",
        }
    }

    /// Whether this build decodes the format: PNG always, the others by
    /// their features.
    pub fn built(self) -> bool {
        match self {
            Format::Png => true,
            Format::Jpeg => cfg!(feature = "jpeg"),
            Format::Gif => cfg!(feature = "gif"),
            Format::Webp => cfg!(feature = "webp"),
        }
    }
}

/// Why an image was not decoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageError {
    /// Not a format this crate reads.
    Unknown,
    /// The header claims more pixels than the limit allows.
    TooLarge { width: u64, height: u64, limit: u64 },
    /// An animation has more frames than the limit allows: counted up to
    /// one past it.
    TooManyFrames { frames: u32, limit: u32 },
    /// An allocation the decode needed failed.
    OutOfMemory,
    /// The decoder refused the data, or panicked on it.
    Decode(String),
    /// A format this build was made without (the `jpeg`, `gif` and `webp`
    /// features).
    NotBuilt(Format),
}

impl std::fmt::Display for ImageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ImageError::Unknown => write!(f, "not an image format fl-engine decodes"),
            ImageError::TooLarge {
                width,
                height,
                limit,
            } => write!(
                f,
                "a {width}x{height} image is over the {limit}-pixel limit"
            ),
            ImageError::TooManyFrames { limit, .. } => {
                write!(f, "an animation over the {limit}-frame limit")
            }
            ImageError::OutOfMemory => write!(f, "out of memory decoding the image"),
            ImageError::Decode(e) => write!(f, "{e}"),
            ImageError::NotBuilt(format) => {
                write!(
                    f,
                    "this build of fl-engine does not decode {}",
                    format.name()
                )
            }
        }
    }
}

impl std::error::Error for ImageError {}

fn decode_err(what: &str, e: impl std::fmt::Display) -> ImageError {
    ImageError::Decode(format!("{what}: {e}"))
}

/// What may be decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// The most pixels an image, a frame of one, or a size it is decoded
    /// to, may have.
    pub max_pixels: u64,
    /// The most frames an animation may have.
    pub max_frames: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_pixels: DEFAULT_MAX_PIXELS,
            max_frames: DEFAULT_MAX_FRAMES,
        }
    }
}

impl Limits {
    /// `width * height` within the limit, overflow included.
    pub fn check(&self, width: u32, height: u32) -> Result<(), ImageError> {
        let too_large = ImageError::TooLarge {
            width: width.into(),
            height: height.into(),
            limit: self.max_pixels,
        };
        match u64::from(width).checked_mul(u64::from(height)) {
            Some(n) if n <= self.max_pixels => Ok(()),
            _ => Err(too_large),
        }
    }

    /// The bytes an RGBA8 image at the limit takes: what a decoder's own
    /// memory limit is set to.
    fn bytes(&self) -> usize {
        usize::try_from(self.max_pixels.saturating_mul(4)).unwrap_or(usize::MAX)
    }
}

/// What an encoded image's header says, read without decoding pixels:
/// what `ImageDescriptor.encoded` needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub format: Format,
    pub width: u32,
    pub height: u32,
}

/// A decoded frame: `width * height` texels laid out as `layout` says,
/// premultiplied, top row first, as emblema samples them. RGBA8 for every
/// decoder; the float layouts come from `decodeImageFromPixels`'s float
/// pixels or a float `TargetPixelFormat` ([`converted`]).
#[derive(Debug, Clone, PartialEq)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
    /// How long the frame shows, for an animation; 0 for a still.
    pub duration_ms: u32,
    pub layout: Layout,
}

/// How a frame's texels are laid out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    /// Four bytes: RGBA.
    Rgba8,
    /// Four 32-bit floats, little-endian: RGBA.
    Rgba32Float,
    /// One 32-bit float, little-endian.
    R32Float,
}

impl Layout {
    /// Bytes a texel takes.
    pub fn bytes(self) -> usize {
        match self {
            Layout::Rgba8 | Layout::R32Float => 4,
            Layout::Rgba32Float => 16,
        }
    }
}

/// The format `bytes` start with, if one of the four.
pub fn format_of(bytes: &[u8]) -> Option<Format> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some(Format::Png)
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some(Format::Jpeg)
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some(Format::Gif)
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some(Format::Webp)
    } else {
        None
    }
}

/// The header of `bytes`. A JPEG's size is as displayed: its EXIF
/// orientation applied, as Skia's codec reports it.
pub fn header(bytes: &[u8]) -> Result<Header, ImageError> {
    let format = format_of(bytes).ok_or(ImageError::Unknown)?;
    if !format.built() {
        return Err(ImageError::NotBuilt(format));
    }
    let (width, height) = match format {
        Format::Png => {
            let d = png::Decoder::new_with_limits(
                Cursor::new(bytes),
                png::Limits {
                    bytes: HEADER_BYTES,
                },
            );
            let r = d.read_info().map_err(|e| decode_err("png", e))?;
            r.info().size()
        }
        #[cfg(feature = "jpeg")]
        Format::Jpeg => {
            let mut d = jpeg_decoder(bytes, &Limits::default());
            d.decode_headers().map_err(|e| decode_err("jpeg", e))?;
            let (w, h) = d
                .dimensions()
                .ok_or_else(|| decode_err("jpeg", "no size"))?;
            let (w, h) = (to_u32(w)?, to_u32(h)?);
            if orientation(d.exif().map(Vec::as_slice)).swaps_axes() {
                (h, w)
            } else {
                (w, h)
            }
        }
        #[cfg(feature = "gif")]
        Format::Gif => {
            let d = gif_options(&Limits::default())
                .read_info(Cursor::new(bytes))
                .map_err(|e| decode_err("gif", e))?;
            (d.width().into(), d.height().into())
        }
        #[cfg(feature = "webp")]
        Format::Webp => {
            let d = image_webp::WebPDecoder::new(Cursor::new(bytes))
                .map_err(|e| decode_err("webp", e))?;
            d.dimensions()
        }
        // Refused above; an arm for the match's sake.
        #[cfg(not(all(feature = "jpeg", feature = "gif", feature = "webp")))]
        other => return Err(ImageError::NotBuilt(other)),
    };
    if width == 0 || height == 0 {
        return Err(decode_err("image", "no pixels"));
    }
    Ok(Header {
        format,
        width,
        height,
    })
}

#[cfg(feature = "jpeg")]
fn to_u32(n: usize) -> Result<u32, ImageError> {
    u32::try_from(n).map_err(|_| decode_err("image", "a size past u32"))
}

/// Decodes the first frame of `bytes`, resized to `target` if given and
/// different, premultiplied. The source size and the target are both held
/// to `limits` before anything is allocated.
pub fn decode(
    bytes: &[u8],
    target: Option<(u32, u32)>,
    limits: &Limits,
) -> Result<Frame, ImageError> {
    let h = header(bytes)?;
    limits.check(h.width, h.height)?;
    if let Some((w, h)) = target {
        limits.check(w, h)?;
    }
    let mut frame = match h.format {
        Format::Png => decode_png(bytes, limits)?,
        #[cfg(feature = "jpeg")]
        Format::Jpeg => decode_jpeg(bytes, target, limits)?,
        #[cfg(feature = "gif")]
        Format::Gif => decode_gif(bytes, limits)?,
        #[cfg(feature = "webp")]
        Format::Webp => decode_webp(bytes, limits)?,
        // `header` has refused it already.
        #[cfg(not(all(feature = "jpeg", feature = "gif", feature = "webp")))]
        other => return Err(ImageError::NotBuilt(other)),
    };
    premultiply(&mut frame.pixels);
    resized(frame, target)
}

/// Pixels as `decodeImageFromPixels` gives them: already premultiplied
/// (`PixelFormat`'s documentation), `row_bytes` apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Raw {
    pub width: u32,
    pub height: u32,
    /// Bytes from one row's start to the next; at least a row's texels.
    pub row_bytes: usize,
    pub pixels: RawPixels,
}

/// dart:ui's `PixelFormat`: how raw pixels are laid out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RawPixels {
    Rgba8888,
    Bgra8888,
    RgbaFloat32,
    RFloat32,
}

impl RawPixels {
    /// By `PixelFormat`'s index; `None` for one dart:ui does not have.
    pub fn of(index: i32) -> Option<RawPixels> {
        Some(match index {
            0 => RawPixels::Rgba8888,
            1 => RawPixels::Bgra8888,
            2 => RawPixels::RgbaFloat32,
            3 => RawPixels::RFloat32,
            _ => return None,
        })
    }

    /// Bytes a texel takes.
    pub fn bytes(self) -> usize {
        match self {
            RawPixels::RgbaFloat32 => 16,
            _ => 4,
        }
    }

    fn layout(self) -> Layout {
        match self {
            RawPixels::Rgba8888 | RawPixels::Bgra8888 => Layout::Rgba8,
            RawPixels::RgbaFloat32 => Layout::Rgba32Float,
            RawPixels::RFloat32 => Layout::R32Float,
        }
    }
}

/// `bytes` laid out as `raw` says, as a frame, resized to `target` if given.
/// Both sizes held to `limits`, and the rows to the bytes there are.
pub fn from_raw(
    bytes: &[u8],
    raw: &Raw,
    target: Option<(u32, u32)>,
    limits: &Limits,
) -> Result<Frame, ImageError> {
    limits.check(raw.width, raw.height)?;
    if let Some((w, h)) = target {
        limits.check(w, h)?;
    }
    let row = raw.width as usize * raw.pixels.bytes();
    if raw.width == 0 || raw.height == 0 || raw.row_bytes < row {
        return Err(decode_err("pixels", "a row shorter than its width"));
    }
    let needed = (raw.height as usize - 1)
        .checked_mul(raw.row_bytes)
        .and_then(|n| n.checked_add(row));
    if needed.is_none_or(|n| n > bytes.len()) {
        return Err(decode_err("pixels", "fewer bytes than the size given"));
    }
    let len = rgba_len(raw.width, raw.height)? / 4 * raw.pixels.bytes();
    let mut pixels = buffer(len)?;
    for (y, out) in pixels.chunks_exact_mut(row).enumerate() {
        let at = y * raw.row_bytes;
        out.copy_from_slice(&bytes[at..at + row]);
        if raw.pixels == RawPixels::Bgra8888 {
            out.chunks_exact_mut(4).for_each(|px| px.swap(0, 2));
        }
    }
    let frame = Frame {
        width: raw.width,
        height: raw.height,
        pixels,
        duration_ms: 0,
        layout: raw.pixels.layout(),
    };
    resized(frame, target)
}

/// `frame` laid out as `want`: a float `TargetPixelFormat`'s layout, or
/// `None` for `dontCare`, which is RGBA8. Eight-bit components become
/// floats from 0 to 1 and floats become bytes clamped to that range; a
/// single channel is red, with green and blue zero and alpha one.
pub fn converted(frame: Frame, want: Option<Layout>) -> Result<Frame, ImageError> {
    let want = want.unwrap_or(Layout::Rgba8);
    if frame.layout == want {
        return Ok(frame);
    }
    let float = |b: &[u8]| f32::from_le_bytes([b[0], b[1], b[2], b[3]]);
    let rgba: Vec<[f32; 4]> = match frame.layout {
        Layout::Rgba8 => frame
            .pixels
            .chunks_exact(4)
            .map(|t| [t[0], t[1], t[2], t[3]].map(|c| f32::from(c) / 255.0))
            .collect(),
        Layout::Rgba32Float => frame
            .pixels
            .chunks_exact(16)
            .map(|t| {
                [
                    float(&t[0..4]),
                    float(&t[4..8]),
                    float(&t[8..12]),
                    float(&t[12..16]),
                ]
            })
            .collect(),
        Layout::R32Float => frame
            .pixels
            .chunks_exact(4)
            .map(|t| [float(t), 0.0, 0.0, 1.0])
            .collect(),
    };
    let mut pixels = buffer(rgba.len() * want.bytes())?;
    for (texel, out) in rgba.iter().zip(pixels.chunks_exact_mut(want.bytes())) {
        match want {
            Layout::Rgba8 => {
                for (o, c) in out.iter_mut().zip(texel) {
                    *o = (c.clamp(0.0, 1.0) * 255.0).round() as u8;
                }
            }
            Layout::Rgba32Float => {
                for (o, c) in out.chunks_exact_mut(4).zip(texel) {
                    o.copy_from_slice(&c.to_le_bytes());
                }
            }
            Layout::R32Float => out.copy_from_slice(&texel[0].to_le_bytes()),
        }
    }
    Ok(Frame {
        pixels,
        layout: want,
        ..frame
    })
}

/// `frame` at `target`, when that is given and differs.
fn resized(frame: Frame, target: Option<(u32, u32)>) -> Result<Frame, ImageError> {
    match target {
        Some((w, h)) if (w, h) != (frame.width, frame.height) && w > 0 && h > 0 => {
            if frame.layout != Layout::Rgba8 {
                return Err(decode_err(
                    "pixels",
                    "float pixels at a size other than their own",
                ));
            }
            let pixels = resize(&frame.pixels, frame.width, frame.height, w, h)?;
            Ok(Frame {
                width: w,
                height: h,
                pixels,
                ..frame
            })
        }
        _ => Ok(frame),
    }
}

/// A zeroed buffer of `len` bytes, or `OutOfMemory`.
fn buffer(len: usize) -> Result<Vec<u8>, ImageError> {
    let mut v = Vec::new();
    v.try_reserve_exact(len)
        .map_err(|_| ImageError::OutOfMemory)?;
    v.resize(len, 0);
    Ok(v)
}

/// `width * height * 4`, which [`Limits::check`] has already bounded.
fn rgba_len(width: u32, height: u32) -> Result<usize, ImageError> {
    usize::try_from(u64::from(width) * u64::from(height) * 4).map_err(|_| ImageError::OutOfMemory)
}

/// `src`, `channels` bytes a pixel, as RGBA8.
fn expand(
    src: &[u8],
    channels: usize,
    width: u32,
    height: u32,
    stride: usize,
) -> Result<Vec<u8>, ImageError> {
    let mut out = buffer(rgba_len(width, height)?)?;
    let w = width as usize;
    for (y, row) in out.chunks_exact_mut(w * 4).enumerate() {
        let line = src
            .get(y * stride..y * stride + w * channels)
            .ok_or_else(|| decode_err("image", "short pixel data"))?;
        for (o, i) in row.chunks_exact_mut(4).zip(line.chunks_exact(channels)) {
            let px = match *i {
                [g] => [g, g, g, 255],
                [g, a] => [g, g, g, a],
                [r, g, b] => [r, g, b, 255],
                [r, g, b, a] => [r, g, b, a],
                _ => return Err(decode_err("image", "a pixel layout not read")),
            };
            o.copy_from_slice(&px);
        }
    }
    Ok(out)
}

fn decode_png(bytes: &[u8], limits: &Limits) -> Result<Frame, ImageError> {
    let mut d = png::Decoder::new_with_limits(
        Cursor::new(bytes),
        png::Limits {
            bytes: limits.bytes(),
        },
    );
    d.set_transformations(png::Transformations::normalize_to_color8());
    let mut r = d.read_info().map_err(|e| decode_err("png", e))?;
    let len = r
        .output_buffer_size()
        .ok_or_else(|| decode_err("png", "too large"))?;
    let mut raw = buffer(len)?;
    let info = r.next_frame(&mut raw).map_err(|e| decode_err("png", e))?;
    let channels = info.color_type.samples();
    let rgba = rgba_len(info.width, info.height)?;
    // Tightly packed RGBA8 already: the decoder's buffer is the frame.
    let pixels = if channels == 4 && info.line_size == info.width as usize * 4 && raw.len() >= rgba
    {
        raw.truncate(rgba);
        raw
    } else {
        expand(&raw, channels, info.width, info.height, info.line_size)?
    };
    Ok(Frame {
        width: info.width,
        height: info.height,
        pixels,
        duration_ms: 0,
        layout: Layout::Rgba8,
    })
}

#[cfg(feature = "jpeg")]
fn jpeg_decoder<'a>(
    bytes: &'a [u8],
    limits: &Limits,
) -> zune_jpeg::JpegDecoder<zune_jpeg::zune_core::bytestream::ZCursor<&'a [u8]>> {
    use zune_jpeg::zune_core::colorspace::ColorSpace;
    use zune_jpeg::zune_core::options::DecoderOptions;
    // A side over the limit is refused by the decoder too; the pixel count
    // is ours to check.
    let side = usize::try_from(limits.max_pixels.min(u64::from(u16::MAX))).unwrap_or(usize::MAX);
    let options = DecoderOptions::default()
        .jpeg_set_out_colorspace(ColorSpace::RGBA)
        .set_max_width(side)
        .set_max_height(side);
    zune_jpeg::JpegDecoder::new_with_options(
        zune_jpeg::zune_core::bytestream::ZCursor::new(bytes),
        options,
    )
}

/// The size a JPEG of `stored`'s is decoded at for `target`, which is of it
/// turned as `turn` says: a half, a quarter or an eighth, the smallest that is
/// `target` itself or twice it at the least; `None` for its own. Closer than
/// that, the decoder's averaging and the one after it add up to a softer
/// picture than one alone makes. The decoder has the other eighths too,
/// which take it as long as the whole does.
#[cfg(feature = "jpeg")]
fn jpeg_scale(
    stored: (u32, u32),
    target: (u32, u32),
    turn: Orientation,
) -> Option<zune_jpeg::zune_core::options::JpegScale> {
    use zune_jpeg::zune_core::options::JpegScale;
    let target = if turn.swaps_axes() {
        (target.1, target.0)
    } else {
        target
    };
    [
        (JpegScale::Eighth, 8),
        (JpegScale::Quarter, 4),
        (JpegScale::Half, 2),
    ]
    .into_iter()
    .find_map(|(scale, by)| {
        let (w, h) = (stored.0.div_ceil(by), stored.1.div_ceil(by));
        let twice = w / 2 >= target.0 && h / 2 >= target.1;
        ((w, h) == target || twice).then_some(scale)
    })
}

/// Decodes a JPEG, turned as its EXIF says: at its own size, or for a
/// `target` much smaller at a part of it ([`jpeg_scale`]), which takes less
/// time and memory and is what the stock engine does.
#[cfg(feature = "jpeg")]
fn decode_jpeg(
    bytes: &[u8],
    target: Option<(u32, u32)>,
    limits: &Limits,
) -> Result<Frame, ImageError> {
    let mut d = jpeg_decoder(bytes, limits);
    d.decode_headers().map_err(|e| decode_err("jpeg", e))?;
    let (w, h) = d
        .dimensions()
        .ok_or_else(|| decode_err("jpeg", "no size"))?;
    let (w, h) = (to_u32(w)?, to_u32(h)?);
    limits.check(w, h)?;
    let turn = orientation(d.exif().map(Vec::as_slice));
    let scale = target
        .filter(|&(w, h)| w > 0 && h > 0)
        .and_then(|target| jpeg_scale((w, h), target, turn));
    if let Some(scale) = scale {
        if let Some((w, h)) = d.scaled_dimensions(scale) {
            let (w, h) = (to_u32(w)?, to_u32(h)?);
            let mut pixels = buffer(rgba_len(w, h)?)?;
            if d.decode_scaled_into(scale, &mut pixels).is_ok() {
                return turned(pixels, w, h, turn);
            }
        }
        // What cannot be decoded so may be, whole, and what cannot at all
        // is refused by that, for what is wrong with it.
        d = jpeg_decoder(bytes, limits);
    }
    let mut pixels = buffer(rgba_len(w, h)?)?;
    d.decode_into(&mut pixels)
        .map_err(|e| decode_err("jpeg", e))?;
    turned(pixels, w, h, turn)
}

/// A JPEG's pixels as they are shown.
#[cfg(feature = "jpeg")]
fn turned(pixels: Vec<u8>, w: u32, h: u32, turn: Orientation) -> Result<Frame, ImageError> {
    let (pixels, w, h) = orient(pixels, w, h, turn)?;
    Ok(Frame {
        width: w,
        height: h,
        pixels,
        duration_ms: 0,
        layout: Layout::Rgba8,
    })
}

#[cfg(feature = "gif")]
fn gif_options(limits: &Limits) -> gif::DecodeOptions {
    let mut o = gif::DecodeOptions::new();
    o.set_color_output(gif::ColorOutput::RGBA);
    if let Some(n) = std::num::NonZeroU64::new(limits.bytes() as u64) {
        o.set_memory_limit(gif::MemoryLimit::Bytes(n));
    }
    o
}

/// The first frame on the logical screen: transparent where the frame does
/// not cover it, as browsers and Skia draw it, the background color unused.
/// The frame's own size is held to the limit too.
#[cfg(feature = "gif")]
fn decode_gif(bytes: &[u8], limits: &Limits) -> Result<Frame, ImageError> {
    let mut d = gif_options(limits)
        .read_info(Cursor::new(bytes))
        .map_err(|e| decode_err("gif", e))?;
    let (w, h) = (u32::from(d.width()), u32::from(d.height()));
    let mut pixels = buffer(rgba_len(w, h)?)?;
    let f = d
        .next_frame_info()
        .map_err(|e| decode_err("gif", e))?
        .ok_or_else(|| decode_err("gif", "no frames"))?;
    let rect = [
        usize::from(f.left),
        usize::from(f.top),
        usize::from(f.width),
        usize::from(f.height),
    ];
    let delay = f.delay;
    let (fw, fh) = (u32::from(f.width), u32::from(f.height));
    limits.check(fw, fh)?;
    let mut px = buffer(rgba_len(fw, fh)?)?;
    d.read_into_buffer(&mut px)
        .map_err(|e| decode_err("gif", e))?;
    animation::draw(&mut pixels, w as usize, h as usize, &px, rect);
    Ok(Frame {
        width: w,
        height: h,
        pixels,
        duration_ms: u32::from(delay) * 10,
        layout: Layout::Rgba8,
    })
}

#[cfg(feature = "webp")]
fn decode_webp(bytes: &[u8], limits: &Limits) -> Result<Frame, ImageError> {
    let mut d =
        image_webp::WebPDecoder::new(Cursor::new(bytes)).map_err(|e| decode_err("webp", e))?;
    d.set_memory_limit(limits.bytes());
    let (w, h) = d.dimensions();
    let len = d
        .output_buffer_size()
        .ok_or_else(|| decode_err("webp", "too large"))?;
    let mut raw = buffer(len)?;
    d.read_image(&mut raw).map_err(|e| decode_err("webp", e))?;
    let pixels = if d.has_alpha() {
        raw
    } else {
        expand(&raw, 3, w, h, w as usize * 3)?
    };
    Ok(Frame {
        width: w,
        height: h,
        pixels,
        duration_ms: 0,
        layout: Layout::Rgba8,
    })
}

/// Straight to premultiplied alpha, rounding as Skia's `SkMulDiv255Round`.
pub fn premultiply(rgba: &mut [u8]) {
    for px in rgba.chunks_exact_mut(4) {
        let a = u32::from(px[3]);
        if a == 255 {
            continue;
        }
        for c in &mut px[..3] {
            let p = u32::from(*c) * a + 128;
            *c = ((p + (p >> 8)) >> 8) as u8;
        }
    }
}

/// What the output pixels along a side average.
struct Footprints {
    /// For each, the first pixel it covers and where its weights start; and
    /// one more, where the last one's end.
    starts: Vec<(usize, usize)>,
    weights: Vec<u32>,
}

/// The footprints when `from` pixels become `to`, no more than they were. A
/// pixel covered in part counts for that part. Each one's weights add up to
/// `1 << WEIGHT`, however many they are.
fn footprints(from: usize, to: usize) -> Result<Footprints, ImageError> {
    let mut starts = Vec::new();
    let mut weights = Vec::new();
    starts
        .try_reserve_exact(to + 1)
        .map_err(|_| ImageError::OutOfMemory)?;
    weights
        .try_reserve_exact(from + 2 * to)
        .map_err(|_| ImageError::OutOfMemory)?;
    // Counted in parts of a source pixel, `to` of them each: an output pixel
    // is `from` parts long.
    let (from, to) = (from as u64, to as u64);
    for i in 0..to {
        let (begin, end) = (i * from, (i + 1) * from);
        let first = begin / to;
        starts.push((first as usize, weights.len()));
        // The weight of all before a pixel's end, so that rounding one is
        // made up for by the next.
        let mut before = 0;
        for x in first..end.div_ceil(to) {
            let covered = ((x + 1) * to).min(end) - begin;
            let upto = ((covered << WEIGHT) + from / 2) / from;
            weights.push((upto - before) as u32);
            before = upto;
        }
    }
    starts.push((from as usize, weights.len()));
    Ok(Footprints { starts, weights })
}

/// The bits of a weight: [`footprints`].
const WEIGHT: u32 = 14;
/// The bits past eight kept of a column's average until the row's is taken.
const KEPT: u32 = 4;

/// The longest side [`shrink`] is given, which keeps what it needs beside the
/// two images to 3 MB: it holds a line of sums and each side's weights. No
/// JPEG is longer. A file of a few KB can say it is 67 million pixels by one,
/// and is within the limits.
const LONGEST: usize = 1 << 16;

/// [`shrink`] for a side longer than [`LONGEST`], with nothing held: each
/// output pixel is the average of every pixel it covers any of.
fn shrink_long(src: &[u8], (sw, sh): (usize, usize), (dw, dh): (usize, usize), out: &mut [u8]) {
    let covers = |i: usize, from: usize, to: usize| {
        let at = |i: usize| i as u64 * from as u64;
        let end = at(i + 1).div_ceil(to as u64) as usize;
        (at(i) / to as u64) as usize..end
    };
    for (y, row) in out.chunks_exact_mut(dw * 4).enumerate() {
        for (x, o) in row.chunks_exact_mut(4).enumerate() {
            let (across, down) = (covers(x, sw, dw), covers(y, sh, dh));
            let n = (across.len() * down.len()) as u64;
            let mut sums = [n / 2; 4];
            for sy in down {
                let line = &src[sy * sw * 4..][across.start * 4..across.end * 4];
                for px in line.chunks_exact(4) {
                    for (sum, v) in sums.iter_mut().zip(px) {
                        *sum += u64::from(*v);
                    }
                }
            }
            for (o, sum) in o.iter_mut().zip(sums) {
                *o = (sum / n) as u8;
            }
        }
    }
}

/// [`resize`] to no more pixels either way: each output pixel is the average
/// of the area it covers, columns first.
fn shrink(
    src: &[u8],
    (sw, sh): (usize, usize),
    (dw, dh): (usize, usize),
    out: &mut [u8],
) -> Result<(), ImageError> {
    let columns = footprints(sw, dw)?;
    let rows = footprints(sh, dh)?;
    let mut line: Vec<u32> = Vec::new();
    line.try_reserve_exact(sw * 4)
        .map_err(|_| ImageError::OutOfMemory)?;
    line.resize(sw * 4, 0);
    for (row, span) in out.chunks_exact_mut(dw * 4).zip(rows.starts.windows(2)) {
        let ((first, from), (_, to)) = (span[0], span[1]);
        line.fill(0);
        for (source, weight) in src[first * sw * 4..]
            .chunks_exact(sw * 4)
            .zip(&rows.weights[from..to])
        {
            for (sum, v) in line.iter_mut().zip(source) {
                *sum += u32::from(*v) * weight;
            }
        }
        let half = 1 << (WEIGHT - KEPT - 1);
        for (o, span) in row.chunks_exact_mut(4).zip(columns.starts.windows(2)) {
            let ((first, from), (_, to)) = (span[0], span[1]);
            let mut sums = [0_u32; 4];
            for (px, weight) in line[first * 4..]
                .chunks_exact(4)
                .zip(&columns.weights[from..to])
            {
                for (sum, v) in sums.iter_mut().zip(px) {
                    *sum += ((v + half) >> (WEIGHT - KEPT)) * weight;
                }
            }
            for (o, sum) in o.iter_mut().zip(sums) {
                // At most 255: the weights add up to one.
                *o = ((sum + (1 << (WEIGHT + KEPT - 1))) >> (WEIGHT + KEPT)) as u8;
            }
        }
    }
    Ok(())
}

/// `src` (premultiplied RGBA8, `sw` by `sh`) at `dw` by `dh`. Shrinking
/// averages the area each output pixel covers; enlarging interpolates
/// bilinearly between pixel centers. Skia's resize at decode is linear with
/// mipmaps, which agree with these at the sizes images are drawn at; not
/// bit-exact, and recorded as such.
pub fn resize(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32) -> Result<Vec<u8>, ImageError> {
    let mut out = buffer(rgba_len(dw, dh)?)?;
    if src.len() < rgba_len(sw, sh)? {
        return Err(decode_err("resize", "short pixel data"));
    }
    let (sw, sh, dw, dh) = (sw as usize, sh as usize, dw as usize, dh as usize);
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 {
        return Ok(out);
    }
    if dw <= sw && dh <= sh {
        if sw.max(sh) > LONGEST {
            shrink_long(src, (sw, sh), (dw, dh), &mut out);
        } else {
            shrink(src, (sw, sh), (dw, dh), &mut out)?;
        }
        return Ok(out);
    }
    let px = |x: usize, y: usize, c: usize| f32::from(src[(y * sw + x) * 4 + c]);
    for y in 0..dh {
        for x in 0..dw {
            let o = (y * dw + x) * 4;
            let mut acc = [0f32; 4];
            let fx = ((x as f32 + 0.5) * sw as f32 / dw as f32 - 0.5).clamp(0.0, (sw - 1) as f32);
            let fy = ((y as f32 + 0.5) * sh as f32 / dh as f32 - 0.5).clamp(0.0, (sh - 1) as f32);
            let (x0, y0) = (fx as usize, fy as usize);
            let (x1, y1) = ((x0 + 1).min(sw - 1), (y0 + 1).min(sh - 1));
            let (tx, ty) = (fx - x0 as f32, fy - y0 as f32);
            for (c, a) in acc.iter_mut().enumerate() {
                let top = px(x0, y0, c) * (1.0 - tx) + px(x1, y0, c) * tx;
                let bottom = px(x0, y1, c) * (1.0 - tx) + px(x1, y1, c) * tx;
                *a = top * (1.0 - ty) + bottom * ty;
            }
            for (c, a) in acc.iter().enumerate() {
                out[o + c] = a.round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    Ok(out)
}

/// An EXIF orientation, 1 to 8: how the stored pixels are turned to be
/// shown.
#[cfg(feature = "jpeg")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Orientation(u16);

#[cfg(feature = "jpeg")]
impl Orientation {
    /// 5 to 8 are a quarter turn, with or without a mirror.
    fn swaps_axes(self) -> bool {
        (5..=8).contains(&self.0)
    }
}

/// The orientation tag (0x0112) of a JPEG's EXIF block, the APP1 payload
/// after `Exif\0\0`, or 1 when there is none or it does not parse.
#[cfg(feature = "jpeg")]
fn orientation(exif: Option<&[u8]>) -> Orientation {
    fn read(exif: &[u8]) -> Option<u16> {
        let tiff = exif.strip_prefix(b"Exif\0\0").unwrap_or(exif);
        let le = match tiff.get(..2)? {
            b"II" => true,
            b"MM" => false,
            _ => return None,
        };
        let u16_at = |i: usize| -> Option<u16> {
            let b: [u8; 2] = tiff.get(i..i + 2)?.try_into().ok()?;
            Some(if le {
                u16::from_le_bytes(b)
            } else {
                u16::from_be_bytes(b)
            })
        };
        let u32_at = |i: usize| -> Option<u32> {
            let b: [u8; 4] = tiff.get(i..i + 4)?.try_into().ok()?;
            Some(if le {
                u32::from_le_bytes(b)
            } else {
                u32::from_be_bytes(b)
            })
        };
        let ifd = usize::try_from(u32_at(4)?).ok()?;
        let entries = usize::from(u16_at(ifd)?);
        (0..entries).find_map(|i| {
            let e = ifd + 2 + i * 12;
            (u16_at(e)? == 0x0112).then(|| u16_at(e + 8)).flatten()
        })
    }
    Orientation(
        exif.and_then(read)
            .filter(|o| (1..=8).contains(o))
            .unwrap_or(1),
    )
}

/// `pixels` turned as `o` says, and the new size.
#[cfg(feature = "jpeg")]
fn orient(
    pixels: Vec<u8>,
    w: u32,
    h: u32,
    o: Orientation,
) -> Result<(Vec<u8>, u32, u32), ImageError> {
    if o.0 == 1 {
        return Ok((pixels, w, h));
    }
    let (ow, oh) = if o.swaps_axes() { (h, w) } else { (w, h) };
    let mut out = buffer(pixels.len())?;
    let (w, h, ow) = (w as usize, h as usize, ow as usize);
    for y in 0..h {
        for x in 0..w {
            // Where the stored pixel (x, y) is shown.
            let (dx, dy) = match o.0 {
                2 => (w - 1 - x, y),
                3 => (w - 1 - x, h - 1 - y),
                4 => (x, h - 1 - y),
                5 => (y, x),
                6 => (h - 1 - y, x),
                7 => (h - 1 - y, w - 1 - x),
                8 => (y, w - 1 - x),
                _ => (x, y),
            };
            let s = (y * w + x) * 4;
            let d = (dy * ow + dx) * 4;
            out[d..d + 4].copy_from_slice(&pixels[s..s + 4]);
        }
    }
    Ok((out, ow as u32, oh))
}

// The suite draws on every format, a GIF encoded by the gif crate among
// them, so it is the whole build's; `left_out` is every build's.
#[cfg(all(test, feature = "jpeg", feature = "gif", feature = "webp"))]
mod tests;

#[cfg(test)]
mod left_out {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use std::sync::Arc;

    const FIXTURES: [(Format, &[u8]); 4] = [
        (Format::Png, include_bytes!("../testdata/rgba.png")),
        (Format::Jpeg, include_bytes!("../testdata/halves.jpg")),
        (Format::Gif, include_bytes!("../testdata/still.gif")),
        (Format::Webp, include_bytes!("../testdata/rgba.webp")),
    ];

    /// A format is known by its first bytes in any build; one left out is
    /// refused by name at each entry, and what is built decodes.
    #[test]
    fn a_format_left_out_is_refused_by_name() {
        assert!(Format::Png.built());
        assert_eq!(Format::Jpeg.built(), cfg!(feature = "jpeg"));
        assert_eq!(Format::Gif.built(), cfg!(feature = "gif"));
        assert_eq!(Format::Webp.built(), cfg!(feature = "webp"));
        for (format, bytes) in FIXTURES {
            assert_eq!(format_of(bytes), Some(format));
            let limits = Limits::default();
            if format.built() {
                assert_eq!(header(bytes).unwrap().format, format);
                decode(bytes, None, &limits).unwrap();
                let mut frames = Frames::new(Arc::from(bytes), limits).unwrap();
                frames.next_frame().unwrap();
            } else {
                let refused = ImageError::NotBuilt(format);
                assert_eq!(header(bytes).unwrap_err(), refused);
                assert_eq!(decode(bytes, None, &limits).unwrap_err(), refused);
                assert_eq!(Frames::new(Arc::from(bytes), limits).unwrap_err(), refused);
                assert!(refused.to_string().contains(format.name()));
            }
        }
    }
}
