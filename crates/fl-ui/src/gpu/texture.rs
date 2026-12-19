//! `Texture`: an image on the device, for a shader to sample and a pass to
//! draw into.

// The natives are named as the engine exports them.
#![allow(non_snake_case)]

use std::ffi::{c_int, c_void};
use std::sync::Arc;

use fl_dart_ffi::{args, guard, peer, sys};

use super::format::{self, Layout};
use super::{Command, GpuDevice};

/// Where a texture's memory is, at `StorageMode`'s index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Storage {
    /// Mapped by the host.
    HostVisible,
    /// The device's alone.
    DevicePrivate,
    /// The device's, for the length of a pass: an attachment nothing reads
    /// afterwards.
    DeviceTransient,
}

/// What a texture is, at `TextureType`'s index. Its fourth value,
/// `textureExternalOES`, is OpenGL ES's and no texture here, and its fifth,
/// `texture2DArray`, waits on a device that says it has arrays.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Texture2D,
    Texture2DMultisample,
    /// Six square faces.
    Cube,
    /// As many 2D layers of one size as it says, sampled as a
    /// `sampler2DArray` (#121).
    Texture2DArray(u32),
}

/// The most layers an array may have: the fewest Vulkan lets a device
/// take (`maxImageArrayLayers`), so every device makes what is allowed.
pub const MAX_ARRAY_LAYERS: u32 = 256;

/// A texture as the application described it, every part of it checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextureSpec {
    pub storage: Storage,
    /// `PixelFormat`'s index, never 0.
    pub format: u32,
    pub width: u32,
    pub height: u32,
    /// 1, or 4 for [`Kind::Texture2DMultisample`].
    pub samples: u32,
    pub kind: Kind,
    pub render_target: bool,
    pub shader_read: bool,
    pub mip_levels: u32,
    /// Made holding zeros at every level and slice, so it may be sampled,
    /// loaded and copied from before anything has written it, as the stock
    /// engine lets it be (#160). Whether it is, is `zeroable`'s.
    pub zeroed: bool,
}

impl TextureSpec {
    /// How many slices a level has: a cube's six faces, an array's layers,
    /// or one.
    pub fn slices(&self) -> u32 {
        match self.kind {
            Kind::Cube => 6,
            Kind::Texture2DArray(layers) => layers,
            _ => 1,
        }
    }

    /// The size of `level`, each side halved a level and never below one.
    fn level_extent(&self, level: u32) -> (u32, u32) {
        (
            self.width.checked_shr(level).unwrap_or(0).max(1),
            self.height.checked_shr(level).unwrap_or(0).max(1),
        )
    }

    /// The bytes it takes on the device: every level of every slice, each
    /// sample of them.
    fn held(&self, layout: Layout) -> u64 {
        let levels: u64 = (0..self.mip_levels)
            .map(|level| {
                let (w, h) = self.level_extent(level);
                layout.level_held(w, h)
            })
            .sum();
        levels
            .saturating_mul(u64::from(self.slices()))
            .saturating_mul(u64::from(self.samples))
    }
}

/// How many levels a texture of this size has at most: down to one texel
/// on its longer side.
fn full_mip_count(width: u32, height: u32) -> u32 {
    u32::BITS - width.max(height).leading_zeros()
}

/// The arguments of `Texture_Initialize` after the wrapper and the context.
#[derive(Debug, Clone, Copy)]
pub(super) struct Asked {
    pub(super) storage_mode: i64,
    pub(super) format: i64,
    pub(super) width: i64,
    pub(super) height: i64,
    pub(super) sample_count: i64,
    pub(super) texture_type: i64,
    pub(super) render_target: bool,
    pub(super) shader_read: bool,
    pub(super) shader_write: bool,
    pub(super) mip_level_count: i64,
    pub(super) layer_count: i64,
}

/// The texture `asked` describes, if `device` makes one like it, with the
/// format's layout.
///
/// Everything the device would refuse for the shape of what is asked is
/// refused here, where the refusal is the call's answer. What is left for
/// the device is what only it knows: whether it has the memory.
pub(super) fn describe(device: &GpuDevice, asked: &Asked) -> Option<(TextureSpec, Layout)> {
    let storage = match asked.storage_mode {
        0 => Storage::HostVisible,
        1 => Storage::DevicePrivate,
        // A transient texture's contents do not outlive its pass, so one a
        // shader is to read is not transient, whatever was asked: the
        // engine makes it, and `createTexture` says a shader reads a
        // texture unless told it does not. It keeps its contents here.
        2 if asked.shader_read => Storage::DevicePrivate,
        2 => Storage::DeviceTransient,
        _ => return None,
    };
    let kind = match asked.texture_type {
        0 => Kind::Texture2D,
        1 => Kind::Texture2DMultisample,
        2 => Kind::Cube,
        // `texture2DArray`, of `layer_count` layers, where the device has
        // arrays (#121).
        4 if device.texture_arrays => Kind::Texture2DArray(
            u32::try_from(asked.layer_count)
                .ok()
                .filter(|n| (1..=MAX_ARRAY_LAYERS).contains(n))?,
        ),
        _ => return None,
    };
    let format = usize::try_from(asked.format).ok()?;
    let layout = format::layout(format)?;
    let uses = device.formats.get(format)?;
    let side = |v: i64| {
        u32::try_from(v)
            .ok()
            .filter(|v| (1..=device.max_texture_size).contains(v))
    };
    let (width, height) = (side(asked.width)?, side(asked.height)?);
    let mip_levels = u32::try_from(asked.mip_level_count)
        .ok()
        .filter(|n| (1..=full_mip_count(width, height)).contains(n))?;
    // Every other type has one layer.
    if !matches!(kind, Kind::Texture2DArray(_)) && asked.layer_count != 1 {
        return None;
    }
    // Nothing here lets a shader write a texture.
    if asked.shader_write {
        return None;
    }
    let samples = match (kind, asked.sample_count) {
        (Kind::Texture2DMultisample, 4) => {
            if !device.offscreen_msaa
                || mip_levels != 1
                || !asked.render_target
                || layout.compressed()
            {
                return None;
            }
            4
        }
        (Kind::Texture2DMultisample, _) | (_, 4) => return None,
        (_, 1) => 1,
        _ => return None,
    };
    if kind == Kind::Cube && width != height {
        return None;
    }
    if layout.compressed() {
        // Sampled, and nothing else; and whole blocks, as the library asks.
        if asked.render_target
            || !asked.shader_read
            || asked.storage_mode == 2
            || width % layout.block != 0
            || height % layout.block != 0
        {
            return None;
        }
    }
    // A transient one is an attachment, and nothing else.
    if asked.storage_mode == 2 && !asked.render_target {
        return None;
    }
    if (asked.shader_read && !uses.sampled) || (asked.render_target && !uses.render_target) {
        return None;
    }
    // A use, or a format that is written and copied: a texture of neither
    // is one nothing could do anything with.
    if !asked.shader_read && !asked.render_target && layout.bytes.is_none() {
        return None;
    }
    Some((
        TextureSpec {
            storage,
            format: u32::try_from(format).ok()?,
            width,
            height,
            samples,
            kind,
            render_target: asked.render_target,
            shader_read: asked.shader_read,
            mip_levels,
            zeroed: false,
        },
        layout,
    ))
}

/// The size `asked`, if a side of it is past what `device` takes.
fn past_the_device(device: &GpuDevice, asked: &Asked) -> Option<(i64, i64)> {
    let most = i64::from(device.max_texture_size);
    (asked.width > most || asked.height > most).then_some((asked.width, asked.height))
}

/// The most sizes [`say_past_the_device`] tells of in a process.
const SIZES_SAID: usize = 16;

/// Whether `size` is to be told of: not twice, as an application may ask
/// for it every frame, and not once [`SIZES_SAID`] others were.
fn first_asked(said: &mut Vec<(i64, i64)>, size: (i64, i64)) -> bool {
    let first = said.len() < SIZES_SAID && !said.contains(&size);
    if first {
        said.push(size);
    }
    first
}

/// Says that a texture [`describe`] refused is larger than the device
/// takes, if it is: the library's exception says only that it was not
/// made.
pub(super) fn say_past_the_device(device: &GpuDevice, asked: &Asked) {
    static SAID: std::sync::Mutex<Vec<(i64, i64)>> = std::sync::Mutex::new(Vec::new());
    let Some(size) = past_the_device(device, asked) else {
        return;
    };
    let first = first_asked(
        &mut SAID
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        size,
    );
    if first {
        eprintln!(
            "fl-ui: Flutter GPU: a texture of {}x{} is larger than this device takes, {most}x{most}",
            size.0,
            size.1,
            most = device.max_texture_size
        );
    }
}

/// A texture's peer.
pub(super) struct Texture {
    pub(super) id: u64,
    pub(super) spec: TextureSpec,
    pub(super) layout: Layout,
    held: u64,
    /// Each level and slice written to, or stored by a pass of a command
    /// buffer that was submitted, a bit each at `level * slices + slice`: until
    /// then that one holds nothing to load or to copy from, as emblema
    /// counts it.
    written: Box<[std::sync::atomic::AtomicU64]>,
    /// As `written`, of what is known to be there: written to here, or
    /// stored by a submission the device took. What a submission that was
    /// only sent stores is in `written` alone until the device has taken
    /// it, and is taken back if it does not (#147).
    surely: Box<[std::sync::atomic::AtomicU64]>,
    /// Whether anything was written to it, or a submitted pass drew into
    /// it however it stored: what sampling it needs, which emblema allows
    /// of a texture a pass has left in its shader-read layout.
    touched: std::sync::atomic::AtomicBool,
    /// As `touched`, of what is known: as `surely` is to `written`.
    surely_touched: std::sync::atomic::AtomicBool,
}

impl Texture {
    /// The bytes it holds on the device, as nearly as is known here.
    pub(super) fn held(&self) -> u64 {
        self.held
    }

    /// The word and bit of `level`, `slice`, if the texture has it: one
    /// bit each at `level * slices + slice`, as many words as its levels
    /// and slices take ([`written_bits`]).
    fn bit(&self, level: u32, slice: u32) -> Option<(usize, u64)> {
        let slices = self.spec.slices();
        if level >= self.spec.mip_levels || slice >= slices {
            return None;
        }
        let index = usize::try_from(level.checked_mul(slices)?.checked_add(slice)?).ok()?;
        (index / 64 < self.written.len()).then(|| (index / 64, 1u64 << (index % 64)))
    }

    /// Whether it holds anything to sample: something was written to it,
    /// or a submitted pass drew into it.
    pub(super) fn holds_something(&self) -> bool {
        // Either: what is known is never taken back, though a submission
        // refused as it was written to may have cleared the other.
        self.touched.load(std::sync::atomic::Ordering::Relaxed)
            || self
                .surely_touched
                .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Whether `level`, `slice` holds something: what loading it as an
    /// attachment, or copying from it, needs.
    pub(super) fn holds(&self, level: u32, slice: u32) -> bool {
        self.bit(level, slice).is_some_and(|(word, bit)| {
            let taken = self.written[word].load(std::sync::atomic::Ordering::Relaxed);
            let known = self.surely[word].load(std::sync::atomic::Ordering::Relaxed);
            (taken | known) & bit != 0
        })
    }

    /// Where it was made holding zeros, every level and slice holds
    /// something from the start.
    pub(super) fn holds_zeros(&self) {
        if self.spec.zeroed {
            // Every bit at once: past its levels and slices a bit is never
            // asked of, as `bit` asks of none.
            for word in self.written.iter().chain(self.surely.iter()) {
                word.store(u64::MAX, std::sync::atomic::Ordering::Relaxed);
            }
            self.surely_touched
                .store(true, std::sync::atomic::Ordering::Relaxed);
            self.now_touched();
        }
    }

    /// `level`, `slice` holds something from now, and is known to: a
    /// write to it was sent, which leaves it holding that or the texture
    /// refused ([`super::failed`]); or the device took a submission that
    /// stores it.
    pub(super) fn now_holds(&self, level: u32, slice: u32) {
        if let Some((word, bit)) = self.bit(level, slice) {
            self.surely[word].fetch_or(bit, std::sync::atomic::Ordering::Relaxed);
            self.written[word].fetch_or(bit, std::sync::atomic::Ordering::Relaxed);
        }
        self.surely_touched
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.now_touched();
    }

    /// `level`, `slice` is taken to hold something from now: a submission
    /// that stores it was sent, and the device has not said it took it.
    pub(super) fn sent_to_hold(&self, level: u32, slice: u32) {
        if let Some((word, bit)) = self.bit(level, slice) {
            self.written[word].fetch_or(bit, std::sync::atomic::Ordering::Relaxed);
        }
        self.now_touched();
    }

    /// The device took no submission that was to store `level`, `slice`:
    /// it holds what it is known to, and no more.
    pub(super) fn not_stored(&self, level: u32, slice: u32) {
        if let Some((word, bit)) = self.bit(level, slice) {
            let known = self.surely[word].load(std::sync::atomic::Ordering::Relaxed);
            self.written[word].fetch_and(known | !bit, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// The device took a submission that draws into it.
    pub(super) fn surely_touched(&self) {
        self.surely_touched
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.now_touched();
    }

    /// The device took no submission that was to draw into it: it may be
    /// sampled if it is known to hold something, and not otherwise.
    pub(super) fn not_touched(&self) {
        if !self
            .surely_touched
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            self.touched
                .store(false, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// A submitted pass drew into it, whatever it stored: from now it may
    /// be sampled.
    pub(super) fn now_touched(&self) {
        self.touched
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// Every level and slice holds something from now, as a test has it.
    #[cfg(test)]
    pub(super) fn now_holds_something(&self) {
        for level in 0..self.spec.mip_levels {
            for slice in 0..self.spec.slices() {
                self.now_holds(level, slice);
            }
        }
    }
}

/// The texture whose peer `raw` is. Shared, as a buffer is, with every pass
/// that names it and has not been submitted.
///
/// # Safety
/// `raw` is the VM's pointer for a `Texture`.
pub(super) unsafe fn of(raw: *mut c_void) -> Option<Arc<Texture>> {
    // SAFETY: per this function's contract.
    unsafe { peer::with::<Arc<Texture>, _>(raw, |t| Arc::clone(t)) }
}

/// A Flutter GPU texture held by something that is not its `Texture`: the
/// image `Texture.asImage` made of it. The texture is let go of on the
/// device once this and every other holder is gone.
#[derive(Clone)]
pub struct TextureRef(Arc<Texture>);

impl TextureRef {
    /// What the raster thread knows the texture by.
    pub fn id(&self) -> u64 {
        self.0.id
    }

    pub(crate) fn size(&self) -> (u32, u32) {
        (self.0.spec.width, self.0.spec.height)
    }

    /// How an image says its texels are laid out, as nearly as it can.
    pub(crate) fn texels(&self) -> crate::TexelFormat {
        match self.0.spec.format {
            R32G32B32A32_FLOAT => crate::TexelFormat::Rgba32Float,
            R32_FLOAT => crate::TexelFormat::R32Float,
            _ => crate::TexelFormat::Rgba8,
        }
    }

    /// `flutter_gpu`'s index for its pixel format.
    pub fn format(&self) -> u32 {
        self.0.spec.format
    }

    /// Whether `level`, `slice` is taken to hold something, and whether
    /// the texture may be sampled: for fl-raster's tests to ask.
    #[doc(hidden)]
    pub fn holds_for_test(&self, level: u32, slice: u32) -> (bool, bool) {
        (self.0.holds(level, slice), self.0.holds_something())
    }

    /// As a submission of `steps` about to be sent: what they store in
    /// `textures` is taken to be held, and the token is the submission's.
    /// For fl-raster's tests, which send it themselves.
    #[doc(hidden)]
    pub fn sent_for_test(steps: &[super::Step], textures: &[&TextureRef]) -> u64 {
        let kept: Vec<Arc<dyn std::any::Any + Send + Sync>> = textures
            .iter()
            .map(|texture| Arc::clone(&texture.0) as Arc<dyn std::any::Any + Send + Sync>)
            .collect();
        super::pass::now_drawn(super::pass::drawn_by(steps), &kept)
    }

    /// One for a test of whoever draws it: texture `id` of `spec`, which
    /// the test makes on the device itself. Nothing of the budget, and no
    /// `Texture` of an application's.
    #[doc(hidden)]
    pub fn for_test(id: u64, spec: TextureSpec) -> Option<TextureRef> {
        let layout = format::layout(spec.format as usize)?;
        Some(TextureRef(Arc::new(Texture {
            id,
            spec,
            layout,
            held: 0,
            written: written_bits(&spec),
            surely: written_bits(&spec),
            touched: std::sync::atomic::AtomicBool::new(false),
            surely_touched: std::sync::atomic::AtomicBool::new(false),
        })))
    }
}

impl std::fmt::Debug for TextureRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "TextureRef({})", self.0.id)
    }
}

const R8G8B8A8: u32 = 4;
const B8G8R8A8_SRGB: u32 = 7;
const R32G32B32A32_FLOAT: u32 = 8;
const R16G16B16A16_FLOAT: u32 = 9;
const R32_FLOAT: u32 = 10;

/// Whether the 2D renderer draws a texture of `spec` as an image: a
/// single-sampled 2D texture a shader reads, of four channels of eight
/// bits, of four floats, or of one.
pub(super) fn drawn_as_an_image(spec: &TextureSpec) -> bool {
    spec.kind == Kind::Texture2D
        && spec.samples == 1
        && spec.shader_read
        && spec.storage != Storage::DeviceTransient
        && matches!(
            spec.format,
            R8G8B8A8..=B8G8R8A8_SRGB | R32G32B32A32_FLOAT | R16G16B16A16_FLOAT | R32_FLOAT
        )
}

/// What `Texture.fromImage` is told of an image's texture, in the order
/// `Texture._fromImage` reads it.
fn image_info(spec: &TextureSpec) -> [i32; 11] {
    let int = |v: u32| i32::try_from(v).unwrap_or(i32::MAX);
    [
        match spec.storage {
            Storage::HostVisible => 0,
            Storage::DevicePrivate => 1,
            Storage::DeviceTransient => 2,
        },
        int(spec.format),
        int(spec.width),
        int(spec.height),
        int(spec.samples),
        match spec.kind {
            Kind::Texture2D => 0,
            Kind::Texture2DMultisample => 1,
            Kind::Cube => 2,
            Kind::Texture2DArray(_) => 4,
        },
        i32::from(spec.render_target),
        i32::from(spec.shader_read),
        // Nothing here lets a shader write a texture.
        0,
        int(spec.mip_levels),
        match spec.kind {
            Kind::Texture2DArray(layers) => int(layers),
            _ => 1,
        },
    ]
}

/// A bit for each level and slice of a texture of `spec`, none set: at
/// most 16 levels of as many layers as the device takes, a few KiB.
pub(super) fn written_bits(spec: &TextureSpec) -> Box<[std::sync::atomic::AtomicU64]> {
    let bits = u64::from(spec.mip_levels).saturating_mul(u64::from(spec.slices()));
    let words = usize::try_from(bits.div_ceil(64)).unwrap_or(0);
    (0..words)
        .map(|_| std::sync::atomic::AtomicU64::new(0))
        .collect()
}

/// Whether a texture of `spec` is made holding zeros (#160): every one the
/// device can clear, which emblema does for a texture of one sample, kept
/// past a pass, in a format it can copy into and that is not compressed.
/// The rest hold nothing until they are written or drawn, as before.
pub(super) fn zeroable(device: &GpuDevice, spec: &TextureSpec) -> bool {
    spec.samples == 1
        && spec.storage != Storage::DeviceTransient
        && device
            .formats
            .get(spec.format as usize)
            .is_some_and(|uses| uses.zeroable)
}

/// A texture of `spec` with no `Texture` of an application's yet: a
/// surface's. `None` past what Flutter GPU's textures may hold, or with
/// no one to make it.
pub(super) fn make(device: &GpuDevice, spec: TextureSpec, layout: Layout) -> Option<Arc<Texture>> {
    let spec = TextureSpec {
        zeroed: zeroable(device, &spec),
        ..spec
    };
    let held = spec.held(layout);
    if !super::hold_texture(held, device.texture_budget) {
        eprintln!(
            "fl-ui: a {}x{} texture of {held} bytes is past what Flutter GPU's textures may \
             hold, {} bytes",
            spec.width, spec.height, device.texture_budget
        );
        return None;
    }
    let texture = Arc::new(Texture {
        id: super::new_id(),
        spec,
        layout,
        held,
        written: written_bits(&spec),
        surely: written_bits(&spec),
        touched: std::sync::atomic::AtomicBool::new(false),
        surely_touched: std::sync::atomic::AtomicBool::new(false),
    });
    texture.holds_zeros();
    // Dropped where it is not sent, which gives the budget back. A unit
    // test has no one to send to, and what it tests is what is kept.
    let sent = super::send(Command::CreateTexture {
        id: texture.id,
        spec,
    });
    (sent || cfg!(test)).then_some(texture)
}

/// The image `Texture.asImage` gives of `texture`, or `None` where the 2D
/// renderer has no image of such a texture.
pub(super) fn as_image(texture: &Arc<Texture>) -> Option<Arc<crate::ImageData>> {
    drawn_as_an_image(&texture.spec).then(|| {
        Arc::new(crate::ImageData::of_texture(TextureRef(Arc::clone(
            texture,
        ))))
    })
}

#[cfg(test)]
impl Texture {
    /// One for a test: no object, nothing of the budget.
    pub(super) fn of_spec(id: u64, spec: TextureSpec) -> Arc<Texture> {
        let layout = super::format::layout(spec.format as usize).expect("a format");
        Arc::new(Texture {
            id: crate::gpu::TEST_IDS + id,
            spec,
            layout,
            held: 0,
            written: written_bits(&spec),
            surely: written_bits(&spec),
            touched: std::sync::atomic::AtomicBool::new(false),
            surely_touched: std::sync::atomic::AtomicBool::new(false),
        })
    }
}

impl Drop for Texture {
    /// The object was collected, or never finished being made.
    fn drop(&mut self) {
        super::send(Command::DestroyTexture { id: self.id });
        super::forget(self.id);
        super::release_texture(self.held);
    }
}

/// The bytes a write of `level` and `slice` takes, if the texture has
/// them and is one an application writes.
fn write_size(spec: &TextureSpec, layout: Layout, level: i64, slice: i64) -> Option<u64> {
    let level = u32::try_from(level).ok().filter(|l| *l < spec.mip_levels)?;
    u32::try_from(slice).ok().filter(|s| *s < spec.slices())?;
    // A multisampled texture is resolved from, and a transient one has no
    // contents between passes.
    if spec.samples != 1 || spec.storage == Storage::DeviceTransient {
        return None;
    }
    let (width, height) = spec.level_extent(level);
    layout.level_bytes(width, height)
}

/// `Bool Function(Handle, Pointer<Void>, Int, Int, Int, Int, Int, Int, Bool,
/// Bool, Bool, Int, Int)`.
#[no_mangle]
#[allow(clippy::too_many_arguments)]
pub extern "C" fn InternalFlutterGpu_Texture_Initialize(
    wrapper: sys::Dart_Handle,
    context: *mut c_void,
    storage_mode: c_int,
    format: c_int,
    width: c_int,
    height: c_int,
    sample_count: c_int,
    texture_type: c_int,
    enable_render_target_usage: bool,
    enable_shader_read_usage: bool,
    enable_shader_write_usage: bool,
    mip_level_count: c_int,
    layer_count: c_int,
) -> bool {
    guard(false, || {
        // SAFETY: `context` is the VM's pointer for the `GpuContext`.
        let Some(device) = (unsafe { super::context::device_of(context) }) else {
            return false;
        };
        let asked = Asked {
            storage_mode: i64::from(storage_mode),
            format: i64::from(format),
            width: i64::from(width),
            height: i64::from(height),
            sample_count: i64::from(sample_count),
            texture_type: i64::from(texture_type),
            render_target: enable_render_target_usage,
            shader_read: enable_shader_read_usage,
            shader_write: enable_shader_write_usage,
            mip_level_count: i64::from(mip_level_count),
            layer_count: i64::from(layer_count),
        };
        let Some((spec, layout)) = describe(&device, &asked) else {
            say_past_the_device(&device, &asked);
            return false;
        };
        let spec = TextureSpec {
            zeroed: zeroable(&device, &spec),
            ..spec
        };
        let held = spec.held(layout);
        if !super::hold_texture(held, device.texture_budget) {
            eprintln!(
                "fl-ui: a {}x{} texture of {held} bytes is past what Flutter GPU's textures may \
                 hold, {} bytes",
                spec.width, spec.height, device.texture_budget
            );
            return false;
        }
        let texture = Arc::new(Texture {
            id: super::new_id(),
            spec,
            layout,
            held,
            written: written_bits(&spec),
            surely: written_bits(&spec),
            touched: std::sync::atomic::AtomicBool::new(false),
            surely_touched: std::sync::atomic::AtomicBool::new(false),
        });
        texture.holds_zeros();
        let id = texture.id;
        let external = usize::try_from(held).unwrap_or(usize::MAX);
        // SAFETY: a Handle-parameter native. A peer not attached is
        // dropped, which gives the budget back.
        if let Err(e) = unsafe { peer::attach(wrapper, texture, external) } {
            eprintln!("fl-ui: Texture: {e}");
            return false;
        }
        super::send(Command::CreateTexture { id, spec })
    })
}

/// `Bool Function(Pointer<Void>, Pointer<Void>, Handle, Int, Int)`: one
/// level of one slice, whole.
///
/// The engine submits the copy here and now. This sends the bytes after
/// whatever was sent before them.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_Texture_Overwrite(
    texture: *mut c_void,
    _context: *mut c_void,
    source_byte_data: sys::Dart_Handle,
    mip_level: c_int,
    slice: c_int,
) -> bool {
    guard(false, || {
        let (mip_level, slice) = (i64::from(mip_level), i64::from(slice));
        // SAFETY: `texture` is the VM's pointer for the receiver.
        let Some((id, size)) = (unsafe {
            peer::with::<Arc<Texture>, _>(texture, |t| {
                (t.id, write_size(&t.spec, t.layout, mip_level, slice))
            })
        }) else {
            return false;
        };
        let Some(size) = size else {
            return false;
        };
        if super::has_failed(id) {
            return false;
        }
        // SAFETY: a Handle-parameter native; a live handle.
        let Some(bytes) = (unsafe { args::bytes(source_byte_data) }) else {
            return false;
        };
        if u64::try_from(bytes.len()).ok() != Some(size) {
            return false;
        }
        // In range: both were checked against the texture above.
        let (Ok(level), Ok(slice)) = (u32::try_from(mip_level), u32::try_from(slice)) else {
            return false;
        };
        let sent = super::send(Command::WriteTexture {
            id,
            level,
            slice,
            bytes,
        });
        if sent {
            // SAFETY: `texture` is the VM's pointer for the receiver.
            if let Some(texture) = unsafe { of(texture) } {
                texture.now_holds(level, slice);
            }
        }
        sent
    })
}

/// `Handle Function(Pointer<Void>)`: the texture as a `dart:ui` image, the
/// texture itself and not a copy. Where the 2D renderer has no image of
/// such a texture, an exception: the engine makes an image of any.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_Texture_AsImage(texture: *mut c_void) -> sys::Dart_Handle {
    // An exception the caller can catch, as a handle to return: nothing
    // of this frame's is skipped over, as a throw from here would skip it.
    // SAFETY: a Handle-returning native: isolate current, scope open; the
    // bytes are valid UTF-8 of that length.
    let fail = |why: &str| unsafe {
        sys::Dart_NewUnhandledExceptionError(sys::Dart_NewStringFromUTF8(
            why.as_ptr(),
            why.len() as isize,
        ))
    };
    guard(fail("Texture.asImage failed"), || {
        // SAFETY: `texture` is the VM's pointer for the receiver.
        let Some(image) = (unsafe { of(texture) }).and_then(|t| as_image(&t)) else {
            return fail(
                "Texture.asImage: only a single-sampled 2D texture a shader reads, of an RGBA, \
                 BGRA or float format, is drawn as an image here.",
            );
        };
        // SAFETY: a Handle-returning native.
        match unsafe { crate::image::new_wrapped_image(&image) } {
            Ok(handle) => handle,
            Err(e) => fail(&format!("Texture.asImage: {e}")),
        }
    })
}

/// `Handle Function(Pointer<Void>, Handle)`: what the texture behind
/// `image` is, as an `Int32List` of eleven, or an empty one for an image
/// that is not a Flutter GPU texture. Here that is every image but one
/// `Texture.asImage` or a `GpuImageSurface` made: a decoded image and a
/// snapshot are the 2D renderer's own.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_Texture_ImageTextureInfo(
    _context: *mut c_void,
    image: sys::Dart_Handle,
) -> sys::Dart_Handle {
    // SAFETY: a Handle-returning native; the isolate is current.
    let list = |info: &[i32]| unsafe { args::new_i32s(info) };
    guard(list(&[]), || {
        // SAFETY: a Handle-parameter native; a live handle.
        let texture = unsafe { crate::image::image_of_wrapper(image) }
            .and_then(|image| image.texture().cloned());
        match texture {
            Some(texture) => list(&image_info(&texture.0.spec)),
            None => list(&[]),
        }
    })
}

/// `Bool Function(Handle, Pointer<Void>, Handle)`: makes `wrapper` the
/// texture behind `image`, the same one and not a copy.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_Texture_InitializeFromImage(
    wrapper: sys::Dart_Handle,
    _context: *mut c_void,
    image: sys::Dart_Handle,
) -> bool {
    guard(false, || {
        // SAFETY: a Handle-parameter native; a live handle.
        let Some(texture) = (unsafe { crate::image::image_of_wrapper(image) })
            .and_then(|image| image.texture().cloned())
        else {
            return false;
        };
        // Its first wrapper told the collector of its bytes.
        // SAFETY: a Handle-parameter native.
        match unsafe { peer::attach(wrapper, texture.0, 0) } {
            Ok(()) => true,
            Err(e) => {
                eprintln!("fl-ui: Texture.fromImage: {e}");
                false
            }
        }
    })
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::gpu::{FormatUses, PIXEL_FORMATS};

    const RGBA: i64 = 4;
    const D32S8: i64 = 13;
    const BC1: i64 = 14;

    pub(crate) fn device() -> GpuDevice {
        let mut formats = [FormatUses::default(); PIXEL_FORMATS];
        formats[RGBA as usize] = FormatUses {
            sampled: true,
            render_target: true,
            linear: true,
            zeroable: false,
        };
        formats[D32S8 as usize] = FormatUses {
            sampled: false,
            render_target: true,
            linear: false,
            zeroable: false,
        };
        formats[BC1 as usize] = FormatUses {
            sampled: true,
            render_target: false,
            linear: true,
            zeroable: false,
        };
        GpuDevice {
            formats,
            compression: [true, false, false, false],
            minimum_uniform_byte_alignment: 16,
            offscreen_msaa: true,
            texture_arrays: false,
            max_sampler_anisotropy: 1,
            buffer_budget: 1 << 20,
            texture_budget: 1 << 20,
            max_texture_size: 4096,
            polygon_lines: true,
            subresource_load: true,
            max_color_attachments: 4,
            pipeline_robustness: true,
            independent_blend: true,
            stencil_masks: crate::gpu::StencilMasks::known(crate::gpu::Masks {
                held_back: true,
                per_face: true,
            }),
            max_pipeline_states: 1024,
            max_viewport: [4096, 4096],
            viewport_bounds: [-8192.0, 8191.0],
            max_uniform_range: 16384,
        }
    }

    /// `createTexture`'s defaults: a private 2D render target a shader
    /// samples, one level.
    fn asked() -> Asked {
        Asked {
            storage_mode: 1,
            format: RGBA,
            width: 64,
            height: 32,
            sample_count: 1,
            texture_type: 0,
            render_target: true,
            shader_read: true,
            shader_write: false,
            mip_level_count: 1,
            layer_count: 1,
        }
    }

    /// A side past the device's is what is said of a refusal, and a size
    /// the device takes, or one that is no size, is not.
    #[test]
    fn a_size_past_the_device_is_told_from_other_refusals() {
        let sized = |width, height| Asked {
            width,
            height,
            ..asked()
        };
        for (width, height) in [(4097, 64), (64, 4097), (8192, 3072), (i64::MAX, 1)] {
            let a = sized(width, height);
            assert!(describe(&device(), &a).is_none());
            assert_eq!(past_the_device(&device(), &a), Some((width, height)));
        }
        assert!(describe(&device(), &sized(4096, 4096)).is_some());
        for (width, height) in [(4096, 4096), (0, 64), (-1, 64)] {
            assert_eq!(past_the_device(&device(), &sized(width, height)), None);
        }
    }

    #[test]
    fn a_size_is_told_of_once_and_not_without_end() {
        let mut said = Vec::new();
        assert!(first_asked(&mut said, (8192, 3072)));
        assert!(first_asked(&mut said, (9000, 64)));
        // Two in turn, as two surfaces ask.
        assert!(!first_asked(&mut said, (8192, 3072)));
        assert!(!first_asked(&mut said, (9000, 64)));
        let more = (0..100).filter(|n| first_asked(&mut said, (10_000 + n, 1)));
        assert_eq!(more.count(), SIZES_SAID - 2);
    }

    fn made(change: impl FnOnce(&mut Asked)) -> bool {
        let mut a = asked();
        change(&mut a);
        describe(&device(), &a).is_some()
    }

    /// A texture the device can clear is made holding zeros, and holds
    /// something at every level and slice from the start; one of more than
    /// one sample, a transient one, and one in a format the device cannot
    /// clear hold nothing until written, as before (#160).
    #[test]
    fn a_texture_the_device_can_clear_is_made_holding_zeros() {
        let mut device = device();
        device.formats[RGBA as usize].zeroable = true;
        let spec = |storage, samples, format: i64, kind| TextureSpec {
            storage,
            format: format as u32,
            width: 8,
            height: 8,
            samples,
            kind,
            render_target: true,
            shader_read: true,
            mip_levels: 2,
            zeroed: false,
        };
        let plain = spec(Storage::DevicePrivate, 1, RGBA, Kind::Texture2D);
        assert!(zeroable(&device, &plain));
        assert!(zeroable(
            &device,
            &spec(Storage::HostVisible, 1, RGBA, Kind::Cube)
        ));
        assert!(!zeroable(
            &device,
            &spec(Storage::DeviceTransient, 1, RGBA, Kind::Texture2D)
        ));
        assert!(!zeroable(
            &device,
            &spec(Storage::DevicePrivate, 4, RGBA, Kind::Texture2DMultisample)
        ));
        assert!(
            !zeroable(
                &device,
                &spec(Storage::DevicePrivate, 1, BC1, Kind::Texture2D)
            ),
            "a format the device does not clear"
        );

        let cube = Texture::of_spec(
            70,
            TextureSpec {
                zeroed: true,
                ..spec(Storage::DevicePrivate, 1, RGBA, Kind::Cube)
            },
        );
        assert!(!cube.holds_something());
        cube.holds_zeros();
        assert!(cube.holds_something());
        for level in 0..2 {
            for slice in 0..6 {
                assert!(cube.holds(level, slice), "level {level} slice {slice}");
            }
        }
        // Not zeroed: nothing until it is written.
        let unzeroed = Texture::of_spec(71, plain);
        unzeroed.holds_zeros();
        assert!(!unzeroed.holds_something() && !unzeroed.holds(0, 0));
    }

    /// A `texture2DArray` is made of the layers asked, as many as every
    /// device takes, where the device has arrays; each layer is a slice,
    /// held and tracked as its own (#121).
    #[test]
    fn an_array_is_made_of_its_layers() {
        let mut arrays = device();
        arrays.texture_arrays = true;
        let array = |layers: i64| {
            let mut a = asked();
            a.texture_type = 4;
            a.layer_count = layers;
            describe(&arrays, &a)
        };
        let (spec, layout) = array(12).unwrap();
        assert_eq!(spec.kind, Kind::Texture2DArray(12));
        assert_eq!(spec.slices(), 12);
        assert_eq!(spec.held(layout), 12 * 64 * 32 * 4);
        assert_eq!(image_info(&spec)[5], 4, "texture2DArray");
        assert_eq!(image_info(&spec)[10], 12, "its layers");
        assert!(array(1).is_some(), "one layer is an array too");
        assert!(array(i64::from(MAX_ARRAY_LAYERS)).is_some());
        assert!(array(i64::from(MAX_ARRAY_LAYERS) + 1).is_none());
        assert!(array(0).is_none());
        let mut a = asked();
        a.texture_type = 4;
        a.layer_count = 2;
        assert!(describe(&device(), &a).is_none(), "a device without arrays");

        // Every layer of every level is tracked, past the six a cube has.
        let texture = Texture::of_spec(
            80,
            TextureSpec {
                mip_levels: 2,
                ..spec
            },
        );
        assert!(!texture.holds(1, 11));
        texture.now_holds(1, 11);
        assert!(texture.holds(1, 11));
        assert!(!texture.holds(0, 11) && !texture.holds(1, 10));
        assert!(!texture.holds(1, 12), "no such layer");
        assert!(!texture.holds(2, 0), "no such level");
    }

    #[test]
    fn a_texture_is_made_as_it_is_described() {
        let (spec, layout) = describe(&device(), &asked()).unwrap();
        assert_eq!((spec.width, spec.height, spec.samples), (64, 32, 1));
        assert_eq!(spec.slices(), 1);
        assert_eq!(spec.held(layout), 64 * 32 * 4);
        // A full chain of a 64x32: seven levels, down to 1x1.
        assert!(made(|a| a.mip_level_count = 7));
        let mut chain = asked();
        chain.mip_level_count = 7;
        let (spec, layout) = describe(&device(), &chain).unwrap();
        assert_eq!(
            spec.held(layout),
            4 * (64 * 32 + 32 * 16 + 16 * 8 + 8 * 4 + 4 * 2 + 2 + 1)
        );
        // A cube: six square faces.
        let mut cube = asked();
        cube.texture_type = 2;
        cube.height = 64;
        let (spec, layout) = describe(&device(), &cube).unwrap();
        assert_eq!(spec.slices(), 6);
        assert_eq!(spec.held(layout), 6 * 64 * 64 * 4);
    }

    /// Each thing a texture cannot be, refused by its shape before the
    /// device is asked for anything.
    #[test]
    fn a_texture_that_is_not_one_is_refused() {
        assert!(!made(|a| a.width = 0));
        assert!(!made(|a| a.height = -1));
        assert!(!made(|a| a.width = 4097), "past the device's side");
        assert!(!made(|a| a.width = i64::MAX));
        assert!(!made(|a| a.format = 0), "unknown");
        assert!(!made(|a| a.format = 31));
        assert!(
            !made(|a| a.format = 2),
            "a format the device has no use for"
        );
        assert!(!made(|a| a.storage_mode = 3));
        assert!(
            !made(|a| a.texture_type = 3),
            "an OpenGL ES external texture"
        );
        assert!(
            !made(|a| a.texture_type = 4),
            "an array, on a device without them"
        );
        assert!(!made(|a| a.layer_count = 2));
        assert!(!made(|a| a.layer_count = 0));
        assert!(!made(|a| a.mip_level_count = 0));
        assert!(!made(|a| a.mip_level_count = 8), "past a 64x32's chain");
        assert!(!made(|a| a.shader_write = true));
        assert!(!made(|a| a.sample_count = 2));
        assert!(
            !made(|a| a.sample_count = 4),
            "four samples of a 2D texture"
        );
        assert!(!made(|a| a.texture_type = 1), "a multisampled one of one");
        assert!(
            !made(|a| {
                a.texture_type = 2;
            }),
            "a cube that is not square"
        );
        // Depth and stencil is drawn into and not sampled on this device.
        assert!(made(|a| {
            a.format = D32S8;
            a.shader_read = false;
        }));
        assert!(!made(|a| a.format = D32S8));
        // Neither read nor drawn into, and not a format that is written.
        assert!(!made(|a| {
            a.format = D32S8;
            a.shader_read = false;
            a.render_target = false;
        }));
    }

    #[test]
    fn a_multisampled_texture_is_a_render_target_of_one_level() {
        let msaa = |change: fn(&mut Asked)| {
            made(|a| {
                a.texture_type = 1;
                a.sample_count = 4;
                change(a);
            })
        };
        assert!(msaa(|_| {}));
        assert!(msaa(|a| {
            a.storage_mode = 2;
            a.shader_read = false;
        }));
        assert!(!msaa(|a| a.render_target = false));
        assert!(!msaa(|a| a.mip_level_count = 2));
        let mut none = device();
        none.offscreen_msaa = false;
        let mut a = asked();
        a.texture_type = 1;
        a.sample_count = 4;
        assert!(describe(&none, &a).is_none());
    }

    #[test]
    fn a_transient_texture_is_only_an_attachment() {
        let transient = |change: fn(&mut Asked)| {
            made(|a| {
                a.storage_mode = 2;
                a.shader_read = false;
                change(a);
            })
        };
        assert!(transient(|_| {}));
        assert!(!transient(|a| a.render_target = false));
        // One a shader reads is made, and is not transient.
        let mut read = asked();
        read.storage_mode = 2;
        let (spec, _) = describe(&device(), &read).unwrap();
        assert_eq!(spec.storage, Storage::DevicePrivate);
        read.shader_read = false;
        let (spec, _) = describe(&device(), &read).unwrap();
        assert_eq!(spec.storage, Storage::DeviceTransient);
    }

    #[test]
    fn a_compressed_texture_is_sampled_and_whole_blocks() {
        let bc1 = |change: fn(&mut Asked)| {
            made(|a| {
                a.format = BC1;
                a.render_target = false;
                change(a);
            })
        };
        assert!(bc1(|_| {}));
        assert!(!bc1(|a| a.render_target = true));
        assert!(!bc1(|a| a.shader_read = false));
        assert!(!bc1(|a| a.width = 66));
        assert!(!bc1(|a| a.storage_mode = 2));
    }

    /// A write is one level of one slice the texture has, of a texture that
    /// keeps what is written, and its size is that level's.
    #[test]
    fn a_write_is_of_a_level_and_slice_the_texture_has() {
        let mut a = asked();
        a.mip_level_count = 3;
        let (spec, layout) = describe(&device(), &a).unwrap();
        assert_eq!(write_size(&spec, layout, 0, 0), Some(64 * 32 * 4));
        assert_eq!(write_size(&spec, layout, 2, 0), Some(16 * 8 * 4));
        assert_eq!(write_size(&spec, layout, 3, 0), None);
        assert_eq!(write_size(&spec, layout, -1, 0), None);
        assert_eq!(
            write_size(&spec, layout, 0, 1),
            None,
            "a 2D texture has one slice"
        );
        assert_eq!(write_size(&spec, layout, 0, -1), None);
        assert_eq!(write_size(&spec, layout, i64::MAX, 0), None);

        let mut cube = asked();
        cube.texture_type = 2;
        cube.height = 64;
        let (spec, layout) = describe(&device(), &cube).unwrap();
        assert_eq!(write_size(&spec, layout, 0, 5), Some(64 * 64 * 4));
        assert_eq!(write_size(&spec, layout, 0, 6), None);

        // Not written: four samples, transient, and depth with stencil.
        for change in [
            (|a: &mut Asked| {
                a.texture_type = 1;
                a.sample_count = 4;
            }) as fn(&mut Asked),
            |a| {
                a.storage_mode = 2;
                a.shader_read = false;
            },
            |a| {
                a.format = D32S8;
                a.shader_read = false;
            },
        ] {
            let mut a = asked();
            change(&mut a);
            let (spec, layout) = describe(&device(), &a).unwrap();
            assert_eq!(write_size(&spec, layout, 0, 0), None);
        }
    }
}
