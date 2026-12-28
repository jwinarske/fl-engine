//! The device as Flutter GPU sees it (`fl_ui::gpu`), and what it makes
//! there: each command the UI thread sends is carried out here, in the
//! order it was sent.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use crate::builds::{self, Builds};
use emblema::vulkan::gpu::{
    self as device, Buffer, PixelFormat, Program, Shader, ShaderStage, StorageMode, Submission,
    SubmissionWaiter, Texture, TextureDescriptor, TextureType,
};
use emblema::vulkan::VulkanContext;
use emblema::Context;
use fl_ui::gpu::recipe::{Recipe, ShaderId, Shaders, Target, DEFAULT_DEPTH_STENCIL};
use fl_ui::gpu::{
    Command, FormatUses, GpuCopy, GpuDevice, Masks, PipelineSpec, Region, Scalar, StencilMasks,
    Step, TextureKind, TextureSpec, TextureStorage, COMPRESSION_FAMILIES, PIXEL_FORMATS, ZERO_CUBE,
    ZERO_TEXTURE, ZERO_UNIFORMS, ZERO_UNIFORM_BYTES,
};

/// The name of the entry point in a module `impellerc` makes, whatever the
/// bundle calls the shader.
const ENTRY_POINT: &str = "main";

/// The most submissions the device may have been given and not finished
/// before the next is held back until the oldest is. A frame's passes are a
/// few submissions; an application that submits faster than the device
/// draws is held to the device's pace, and what its submissions hold on the
/// device with it. Held back, and not waited for: the commands wait, and
/// the raster thread goes on drawing the frames that show nothing they
/// write (#133).
pub(crate) const MAX_UNFINISHED: usize = 8;

/// How long the device may go on with a submission, since it last finished
/// one, before it is given up on, and with it what was submitted as long
/// ago: the callback is told false, and what waits behind goes on. The device has stopped, or a shader of the
/// application's does not end; the context lets go of what a submission
/// holds if the device ever finishes it.
const GIVEN_UP_AFTER: Duration = fl_ui::gpu::STOPPED_AFTER;

/// How long the raster thread sleeps between asking the device what it
/// has finished while anything is unfinished and nothing else arrives:
/// [`POLL`] at first, and [`SLOW_POLL`] once the oldest has been unfinished
/// for [`SLOW_AFTER`], by when a few milliseconds more are not what it
/// waits on.
const POLL: Duration = Duration::from_millis(2);
const SLOW_POLL: Duration = Duration::from_millis(20);
const SLOW_AFTER: Duration = Duration::from_secs(1);

/// How long a frame waits for the device before that is said.
pub(crate) const SAID_SLOW_AFTER: Duration = Duration::from_secs(5);

/// The most that pipelines the application has let go of, and whose destroys
/// are held, may take on the device before one it makes is held as well.
/// They no longer count against how many it may have.
const LEAVING_LIMIT: u64 = 64 << 20;

/// The least each of them is counted as: a driver keeps more of one than its
/// shaders.
const LEAVING_LEAST: u64 = 16 << 10;

/// Why a pipeline was not built when the thread building it says nothing.
const NO_ANSWER: &str = "the thread building it ended";

/// Whether the pipelines drawn with are noted ([`note_pipelines`]).
static NOTED: AtomicBool = AtomicBool::new(false);

/// Has every device made from now on note the Flutter GPU pipelines it
/// draws with, for `Rastered::gpu_recipes`. Off unless asked for: it keeps
/// each pipeline's shaders, and looks at every draw again.
pub fn note_pipelines() {
    NOTED.store(true, Ordering::Relaxed);
}

/// How many different refusals of the device's are said, each once.
const SAID: usize = 16;

/// The fewest bytes an application's buffers may hold at once, whatever
/// the device: what flutter_scene's Particles example holds at its
/// height, 230 MiB, with room over.
const BUFFER_BUDGET: u64 = 256 << 20;

/// The most bytes an application's buffers may hold at once, which the UI
/// thread refuses a buffer past: a quarter of the device's largest heap of
/// its own memory, and never less than [`BUFFER_BUDGET`]. A buffer made in
/// a loop by mistake stops here, with a Dart error, and not at whatever
/// the driver does when its memory is gone. On a board whose GPU shares
/// the system's memory that heap is the RAM the GPU may use, a quarter to
/// half of it on the boards measured: 256 MiB on an i.MX 8M Plus's 904 MiB
/// heap (of 3.5 GiB) and a BeaglePlay's 1 GiB (of 2 GiB), 490 MiB on an
/// RK3566's 1.92 GiB (of 4 GiB), leaving the rest to textures, the 2D
/// renderer, the display and the application itself.
fn buffer_budget(device_local: u64) -> u64 {
    (device_local / 4).max(BUFFER_BUDGET)
}

/// The fewest bytes an application's textures may hold at once, whatever
/// the device. A 1920x1080 target of eight-bit color is 8 MiB, and with
/// four samples and a depth and stencil attachment beside it 100 MiB, so
/// this is a few passes' worth of full-screen targets with a scene's
/// textures: what a board with a gigabyte for everything can give.
const TEXTURE_BUDGET: u64 = 512 << 20;

/// The same for its textures: a quarter of that heap too, and never less
/// than [`TEXTURE_BUDGET`], so that with the buffers' quarter half is left
/// to the rest. The boards above keep the 512 MiB. What a pass draws into
/// grows with the screen: flutter_scene's Car holds 828 MiB at 2400x1600, a
/// Retina window's size, and 1.6 GiB at 3840x2160.
fn texture_budget(device_local: u64) -> u64 {
    (device_local / 4).max(TEXTURE_BUDGET)
}

/// `FL_GPU_BUFFER_MIB` as read once: the bytes an application's buffers may
/// hold at once, in place of [`buffer_budget`]'s, for a board that must
/// keep Flutter GPU to less, or a test that must reach the end of it.
fn requested_buffer_budget() -> Option<u64> {
    static REQUESTED: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *REQUESTED.get_or_init(|| read_budget("FL_GPU_BUFFER_MIB", BUFFER_BUDGET))
}

/// `FL_GPU_TEXTURE_MIB` as read once: the same for its textures, in place
/// of [`texture_budget`]'s.
fn requested_texture_budget() -> Option<u64> {
    static REQUESTED: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *REQUESTED.get_or_init(|| read_budget("FL_GPU_TEXTURE_MIB", TEXTURE_BUDGET))
}

/// The budget the environment variable `name` asks for, in bytes. One that
/// names no size is said so, with what is taken instead: a quarter of the
/// device's memory, and never less than `least`.
fn read_budget(name: &str, least: u64) -> Option<u64> {
    let value = std::env::var(name).ok();
    parse_budget(value.as_deref()).unwrap_or_else(|value| {
        eprintln!(
            "fl-raster: {name}={value:?} is not a number of MiB above 0; taking a quarter of \
             the device's memory, and never less than {} MiB",
            least >> 20
        );
        None
    })
}

/// `FL_GPU_CHECK_INDICES` as read once: set to anything but nothing or `0`,
/// an indexed draw's largest index is checked against its vertex buffers
/// on every device, as it is on one that does not bound those reads
/// itself. For a test of the check where the device has no need of it.
fn checks_indices() -> bool {
    static ASKED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ASKED.get_or_init(|| {
        let value = std::env::var("FL_GPU_CHECK_INDICES").ok();
        asks_for_the_check(value.as_deref())
    })
}

/// Whether `FL_GPU_CHECK_INDICES` with this value asks for the check, and
/// `FL_GPU_MEASURE_STENCIL` for the measurement.
fn asks_for_the_check(value: Option<&str>) -> bool {
    !matches!(value.map(str::trim), None | Some("" | "0"))
}

/// `FL_GPU_MEASURE_STENCIL` as read once: set to anything but nothing or
/// `0`, the raster thread measures what the device does with a stencil
/// write mask once it has described the device ([`measure_stencil_masks`]).
/// Unset, the device's name answers, and emblema measures a format at the
/// first draw that writes stencil through a mask into it, inside a frame.
pub(crate) fn measures_stencil_masks() -> bool {
    static ASKED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ASKED.get_or_init(|| {
        let value = std::env::var("FL_GPU_MEASURE_STENCIL").ok();
        asks_for_the_check(value.as_deref())
    })
}

/// A budget as `FL_GPU_BUFFER_MIB` and `FL_GPU_TEXTURE_MIB` name it, in bytes: `None` where it is
/// unset or empty, and the value back where it names no size.
fn parse_budget(value: Option<&str>) -> Result<Option<u64>, &str> {
    match value.map(str::trim) {
        None | Some("") => Ok(None),
        Some(v) => v
            .parse::<u64>()
            .ok()
            .filter(|&mib| mib > 0)
            .and_then(|mib| mib.checked_mul(1 << 20))
            .map(Some)
            .ok_or(v),
    }
}

/// `flutter_gpu`'s compression families as ranges of its format indices, in
/// `TextureCompressionFamily`'s order: BC, ETC2, ASTC, HDR ASTC.
const FAMILIES: [std::ops::RangeInclusive<usize>; COMPRESSION_FAMILIES] =
    [14..=20, 21..=24, 25..=28, 29..=30];

/// What `ctx`'s device can do for Flutter GPU, asked of it once: the UI
/// thread answers an application's questions from this without the device.
/// `None` for a context that is not Vulkan's, which Flutter GPU is not
/// drawn with. With `measure`, its stencil write masks are to be measured
/// ([`measure_stencil_masks`]), and a draw that needs them waits for that.
pub(crate) fn describe(ctx: &Context, measure: bool) -> Option<GpuDevice> {
    #[allow(unreachable_patterns, clippy::infallible_destructuring_match)]
    let vulkan = match ctx {
        Context::Vulkan(vulkan) => vulkan,
        _ => return None,
    };
    // Flutter GPU's clip space has `y` up, and is drawn through a viewport
    // turned over. A device that takes none draws it upside down, so it
    // draws none of it.
    if !vulkan.gpu_flips_viewports() {
        return None;
    }
    let caps = ctx.capabilities();
    // What the device takes of a pass and a draw, for the UI thread to
    // refuse at the call what the device would refuse at the submit.
    let limits = vulkan.gpu_limits();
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
            linear: support.filter,
            zeroable: support.transfer && !format.is_compressed(),
        };
    }
    let compression = FAMILIES.map(|family| family.into_iter().all(|f| formats[f].sampled));
    Some(GpuDevice {
        formats,
        compression,
        minimum_uniform_byte_alignment: caps.gpu.min_uniform_buffer_offset_alignment,
        offscreen_msaa: caps.sample_counts.supports(4),
        // A texture of layers, sampled as a `sampler2DArray` (#121).
        texture_arrays: caps.gpu.texture_arrays,
        // 0 where the device has no such feature: 1, which is none.
        max_sampler_anisotropy: caps.gpu.max_sampler_anisotropy.max(1),
        buffer_budget: requested_buffer_budget()
            .unwrap_or_else(|| buffer_budget(caps.gpu.device_local_memory)),
        texture_budget: requested_texture_budget()
            .unwrap_or_else(|| texture_budget(caps.gpu.device_local_memory)),
        max_texture_size: caps.max_texture_size,
        polygon_lines: caps.gpu.fill_mode_non_solid,
        subresource_load: caps.gpu.subresource_load,
        max_color_attachments: limits.max_color_attachments,
        // Where the device has not got it, or the check is asked for, the
        // UI thread checks each indexed draw's largest index (#132).
        pipeline_robustness: caps.gpu.pipeline_robustness && !checks_indices(),
        independent_blend: limits.independent_blend,
        // What the device's name says, until `measure_stencil_masks`.
        stencil_masks: if measure {
            StencilMasks::named(masks(&limits))
        } else {
            StencilMasks::known(masks(&limits))
        },
        max_pipeline_states: limits.max_pipelines_per_program,
        max_viewport: limits.max_viewport_dimensions,
        viewport_bounds: limits.viewport_bounds_range,
        max_uniform_range: limits.max_uniform_buffer_range,
    })
}

/// What `limits` say of stencil write masks.
fn masks(limits: &device::Limits) -> Masks {
    Masks {
        held_back: limits.stencil_write_mask,
        per_face: limits.stencil_write_mask_per_face,
    }
}

/// Measures what `ctx`'s device does with a stencil write mask, and says so
/// to `masks`, which [`describe`] gave the device's name's answer (#193).
/// Left to the first draw that needs it, the wait would land inside a
/// frame. Where it fails, the answer is the formats measured before the
/// failure with the name's, and the first draw into a format not measured
/// measures it.
pub(crate) fn measure_stencil_masks(ctx: &mut Context, masks: &StencilMasks) {
    #[allow(unreachable_patterns, clippy::infallible_destructuring_match)]
    let vulkan = match ctx {
        Context::Vulkan(vulkan) => vulkan,
        _ => return,
    };
    if let Err(e) = vulkan.gpu_measure_stencil_write_masks() {
        eprintln!("fl-raster: Flutter GPU: stencil write masks not measured: {e}");
    }
    masks.measured(self::masks(&vulkan.gpu_limits()));
}

/// A pipeline on the device: the program, and the two shaders it is made
/// of, which it needs for as long as it may build a pipeline for a draw.
struct Made {
    program: Program,
    vertex: Shader,
    fragment: Shader,
    /// The bytes of the two shaders, which the device keeps.
    size: u64,
    /// What it was made of and its two shaders' ids, where the pipelines
    /// drawn with are noted.
    noted: Option<(Arc<PipelineSpec>, [ShaderId; 2])>,
}

/// A texture's format, width, height and sample count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Kind {
    format: PixelFormat,
    width: u32,
    height: u32,
    samples: u32,
}

/// Pipelines the application has let go of, whose destroys are held: what each
/// takes on the device, 0 until it is there, and the sum.
#[derive(Default)]
struct Leaving {
    of: HashMap<u64, u64>,
    size: u64,
}

impl Leaving {
    /// `id` is one of them, of `size` if it is there.
    fn add(&mut self, id: u64, size: Option<u64>) {
        self.of.entry(id).or_insert(0);
        if let Some(size) = size {
            self.made(id, size);
        }
    }

    /// Counts `id`, which is there, as taking `size`, if it is one of them.
    fn made(&mut self, id: u64, size: u64) {
        if let Some(counted) = self.of.get_mut(&id) {
            let size = size.max(LEAVING_LEAST);
            self.size = self.size.saturating_sub(*counted).saturating_add(size);
            *counted = size;
        }
    }

    fn remove(&mut self, id: u64) {
        if let Some(counted) = self.of.remove(&id) {
            self.size = self.size.saturating_sub(counted);
        }
    }
}

/// A pipeline as a draw needs it built: the application's, with a state and
/// in a kind of pass. The stencil masks, which none is built for, are left
/// as they are by default, so that draws that differ in them ask for one.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Wanted {
    pipeline: u64,
    state: fl_ui::gpu::DrawState,
    colors: Vec<device::ColorFormat>,
    depth_stencil: Option<PixelFormat>,
    samples: u32,
}

impl Wanted {
    fn new(pipeline: u64, state: &fl_ui::gpu::DrawState, pass: &device::PassFormats<'_>) -> Self {
        let mut state = state.clone();
        for face in [&mut state.stencil_front, &mut state.stencil_back] {
            (face.read_mask, face.write_mask) = (u32::MAX, u32::MAX);
        }
        Self {
            pipeline,
            state,
            colors: pass.colors.to_vec(),
            depth_stencil: pass.depth_stencil,
            samples: pass.sample_count,
        }
    }
}

/// What became of a pipeline asked for and not on the device.
enum Asked {
    Building,
    /// Why it could not be built: it is not tried again, which could take
    /// as long again, and a submission that draws with it is refused.
    Failed(String),
}

/// A sixteen-bit float as the thirty-two-bit one of the same value.
fn widened(half: u16) -> f32 {
    let sign = u32::from(half >> 15) << 31;
    let exponent = u32::from(half >> 10) & 0x1f;
    let fraction = u32::from(half) & 0x3ff;
    let bits = match (exponent, fraction) {
        (0, 0) => 0,
        // Subnormal: made normal, the exponent taking up each shift.
        (0, _) => {
            let shift = fraction.leading_zeros() - 21;
            ((113 - shift) << 23) | ((fraction << shift) & 0x3ff) << 13
        }
        // Infinity and not-a-number keep what they carry.
        (0x1f, _) => (0xff << 23) | (fraction << 13),
        _ => ((exponent + 112) << 23) | (fraction << 13),
    };
    f32::from_bits(sign | bits)
}

/// A submission the device has not been seen to finish, and the buffers a
/// copy in it fills: until it has, those bytes are the device's to write,
/// and not the application's.
struct Unfinished {
    /// `None` for a submission of nothing, which is finished once those
    /// before it are.
    submission: Option<Submission>,
    fills: Vec<u64>,
    /// Its completion callback's token, told when the device has finished
    /// it.
    done: Option<u64>,
    // Not its `sent`: the UI thread was told the device took it when it
    // did.
    /// When it was given to the device.
    since: Instant,
}

/// How long [`Watch`]'s thread waits for the device before it looks at
/// whether the raster thread has let go of the submission, or is closing.
const WATCH_SLICE: Duration = Duration::from_millis(20);

/// A submission for [`Watch`]'s thread: what waits for it, nothing for a
/// submission of nothing, its callback's token, and which it is of those
/// given to the device.
struct Watched {
    waiter: Option<SubmissionWaiter>,
    done: Option<u64>,
    seq: u64,
}

/// Tells completion callbacks from a thread of its own, as the device
/// finishes each submission (#326). The raster thread asks what has
/// finished between frames only, and a frame is mostly a wait for the
/// display: a callback told from there is a frame or two late, and an
/// application that renders again when it is told renders that much less
/// often.
///
/// Only the telling is done here. The raster thread lets go of the
/// submission when it next asks, as before, and tells the callback then
/// if this has not: a callback is told once, by whichever is first
/// (`fl_ui::gpu::submitted`). One the device is not seen to finish is the
/// raster thread's to give up on.
///
/// What is queued for the thread is what the device has been given and
/// has not finished, at most [`MAX_UNFINISHED`], and what the raster
/// thread let go of before the thread came to it, which it passes over
/// without waiting.
#[derive(Default)]
struct Watch {
    /// To the thread, once a submission has needed it.
    tx: Option<mpsc::Sender<Watched>>,
    /// The thread could not be started: not tried again.
    failed: bool,
    thread: Option<std::thread::JoinHandle<()>>,
    /// How many submissions have been given to the device.
    given: u64,
    /// How many of them the raster thread has let go of: the thread waits
    /// for none of those.
    over: Arc<AtomicU64>,
    /// How many callbacks the thread told.
    told: Arc<AtomicU64>,
}

impl Watch {
    /// The device has been given `submission`: the thread waits for it,
    /// if it `watches`. Counted either way, as [`Self::over`] counts.
    fn given(&mut self, submission: Option<&Submission>, done: Option<u64>, watches: bool) {
        self.given += 1;
        if !watches || self.failed {
            return;
        }
        if self.tx.is_none() {
            let (tx, rx) = mpsc::channel::<Watched>();
            let (over, told) = (self.over.clone(), self.told.clone());
            // Without the thread the raster thread tells them, as before.
            let Ok(thread) = std::thread::Builder::new()
                .name("fl-gpu-wait".into())
                .spawn(move || Self::run(&rx, &over, &told))
            else {
                self.failed = true;
                return;
            };
            self.tx = Some(tx);
            self.thread = Some(thread);
        }
        let watched = Watched {
            waiter: submission.map(Submission::waiter),
            done,
            seq: self.given,
        };
        if self.tx.as_ref().is_some_and(|tx| tx.send(watched).is_err()) {
            self.tx = None;
        }
    }

    /// The raster thread has let go of the oldest submission.
    fn over(&self) {
        self.over.fetch_add(1, Ordering::Release);
    }

    fn run(rx: &mpsc::Receiver<Watched>, over: &AtomicU64, told: &AtomicU64) {
        for watched in rx {
            let finished = loop {
                // Let go of already, and told there.
                if over.load(Ordering::Acquire) >= watched.seq {
                    break false;
                }
                let Some(waiter) = &watched.waiter else {
                    // Of nothing: finished once those before it are.
                    break true;
                };
                match waiter.wait(WATCH_SLICE) {
                    Ok(true) => break true,
                    Ok(false) => {}
                    // A lost device, or one that cannot say: the raster
                    // thread finds the same, says it and tells the
                    // callback, and nothing after it is told from here
                    // until it has. A driver may call what follows on a
                    // lost device finished.
                    Err(_) => {
                        while over.load(Ordering::Acquire) < watched.seq {
                            std::thread::sleep(WATCH_SLICE);
                        }
                        break false;
                    }
                }
            };
            if let (true, Some(token)) = (finished, watched.done) {
                fl_ui::gpu::submitted(token, true);
                told.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

impl Drop for Watch {
    /// Ends the thread and waits for it: it keeps no waiter, and so no
    /// device, past this.
    fn drop(&mut self) {
        self.tx = None;
        self.over.store(u64::MAX, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// What a draw is given for a uniform block or a texture nothing is bound
/// to (#158): zeros, made once for the device and none of the
/// application's.
struct Zeros {
    uniforms: Buffer,
    texture: Texture,
    cube: Texture,
}

impl Zeros {
    fn make(vulkan: &mut VulkanContext) -> Result<Self, String> {
        const RGBA: PixelFormat = PixelFormat::R8G8B8A8Unorm;
        let mut uniforms = vulkan
            .gpu_create_buffer(StorageMode::HostVisible, u64::from(ZERO_UNIFORM_BYTES))
            .map_err(|e| format!("zeros for unbound uniforms: {e}"))?;
        let bytes = vec![0u8; ZERO_UNIFORM_BYTES as usize];
        if let Err(e) = vulkan.gpu_write_buffer(&mut uniforms, 0, &bytes) {
            vulkan.gpu_destroy_buffer(uniforms);
            return Err(format!("zeros for unbound uniforms: {e}"));
        }
        let texture = match Self::texture(vulkan, TextureType::Texture2D, RGBA, 1) {
            Ok(texture) => texture,
            Err(e) => {
                vulkan.gpu_destroy_buffer(uniforms);
                return Err(e);
            }
        };
        let cube = match Self::texture(vulkan, TextureType::Cube, RGBA, 6) {
            Ok(cube) => cube,
            Err(e) => {
                vulkan.gpu_destroy_buffer(uniforms);
                vulkan.gpu_destroy_texture(texture);
                return Err(e);
            }
        };
        Ok(Self {
            uniforms,
            texture,
            cube,
        })
    }

    /// A 1x1 texture of zeros, each of its `slices` written: of four bytes
    /// a texel, or of a stencil's one.
    fn texture(
        vulkan: &mut VulkanContext,
        ty: TextureType,
        format: PixelFormat,
        slices: u32,
    ) -> Result<Texture, String> {
        let bytes: &[u8] = match format {
            PixelFormat::S8Uint => &[0],
            _ => &[0; 4],
        };
        let mut desc = TextureDescriptor::sampled(format, 1, 1);
        desc.ty = ty;
        let texture = vulkan
            .gpu_create_texture(&desc)
            .map_err(|e| format!("zeros for an unbound texture: {e}"))?;
        for slice in 0..slices {
            if let Err(e) = vulkan.gpu_write_texture(&texture, 0, slice, bytes) {
                vulkan.gpu_destroy_texture(texture);
                return Err(format!("zeros for an unbound texture: {e}"));
            }
        }
        Ok(texture)
    }

    fn destroy(self, vulkan: &mut VulkanContext) {
        vulkan.gpu_destroy_buffer(self.uniforms);
        vulkan.gpu_destroy_texture(self.texture);
        vulkan.gpu_destroy_texture(self.cube);
    }
}

/// What Flutter GPU has made on the device, by the ids the UI thread gave.
#[derive(Default)]
pub(crate) struct Resources {
    buffers: HashMap<u64, Buffer>,
    textures: HashMap<u64, Texture>,
    /// For what a draw leaves unbound, once a submission has needed it.
    zeros: Option<Zeros>,
    pipelines: HashMap<u64, Made>,
    /// Submissions the device has not been seen to finish, oldest first.
    unfinished: VecDeque<Unfinished>,
    /// How many are over, finished or given up on, and when the device was
    /// last seen to finish one.
    finished: u64,
    progressed: Option<Instant>,
    /// Whether a frame's long wait for the device has been said.
    slow_said: bool,
    /// Commands not yet carried out, oldest first: one that must follow
    /// something the device has not finished, and every command after it,
    /// since they are carried out in the order they were sent.
    held: VecDeque<Command>,
    /// The textures and the pipelines whose destroys are among them.
    leaving_textures: HashSet<u64>,
    leaving_pipelines: Leaving,
    /// The textures that are still to be made by one of them, and as what:
    /// enough to build the pipelines that draw into them, and to find what
    /// stands in for them.
    coming: HashMap<u64, Kind>,
    /// The pipelines asked for and not on the device, until they are, or
    /// the application lets go of them.
    asked: HashMap<Wanted, Asked>,
    /// The threads that build them.
    builds: Builds<Wanted>,
    /// Of those, the ones the first command held waits for, and since when.
    front: HashSet<Wanted>,
    front_since: Option<Instant>,
    /// Why the submission about to be carried out is refused: a pipeline it
    /// draws with could not be built.
    unbuilt: Option<String>,
    /// Whether a frame's long wait for a build has been said.
    building_said: bool,
    /// The textures the last frame that showed nothing unfinished showed,
    /// in the order it drew them.
    complete: Vec<u64>,
    /// What is drawn in place of a texture whose drawing is held, or
    /// nothing: for the frame being drawn ([`Self::stand_in`]).
    stand_ins: HashMap<u64, Option<u64>>,
    /// Whether the last frame drawn showed such a texture.
    standing: bool,
    /// How many submissions were given up on.
    given_up: u64,
    /// Tells completion callbacks as the device finishes.
    watch: Watch,
    /// A test's: whether [`Self::watch`] is used. Most tests are of what
    /// the raster thread does when the device is not seen to finish.
    #[cfg(test)]
    watches: bool,
    /// A test's: the device is not asked what it has finished.
    #[cfg(test)]
    frozen: bool,
    /// A test's: the least a submission is seen to take.
    #[cfg(test)]
    takes: Duration,
    #[cfg(test)]
    gives_up_after: Option<Duration>,
    /// The textures given to the 2D renderer to draw since its frames were
    /// last waited for.
    shown: HashSet<u64>,
    /// What the device has refused, each different thing as it was said.
    said: Vec<String>,
    /// How many times it has refused anything.
    refusals: u64,
    /// The pipelines drawn with, each a [`Recipe::line`], where they are
    /// noted.
    recipes: BTreeSet<String>,
}

impl Resources {
    /// Takes one command, and carries it out unless it must follow
    /// something the device has not finished, or a pipeline not built yet:
    /// then it is held, with every command after it, until [`Self::poll`]
    /// finds it done. Neither is ever waited for here. What makes a
    /// pipeline is not held behind either: nothing sent before it can name
    /// it, and the builds of the submissions after it are begun at once
    /// only if it is there. Each command's bytes stop being
    /// counted as waiting when it is carried out, and not before.
    pub(crate) fn apply(&mut self, ctx: &mut Context, command: Command) {
        #[allow(unreachable_patterns, clippy::infallible_destructuring_match)]
        let vulkan = match ctx {
            Context::Vulkan(vulkan) => vulkan,
            _ => {
                // No device of Flutter GPU's: whoever waits is told.
                command.refused();
                fl_ui::gpu::carried_out(command.bytes());
                return;
            }
        };
        self.advance(vulkan);
        if !self.held.is_empty() {
            // What it will wait for is begun now, where it is known: more
            // is then built at once.
            match &command {
                Command::Submit { steps, .. } => {
                    self.begin_builds(vulkan, steps);
                }
                // Not only during a build: held behind a device that is
                // behind, it would hide the builds of what comes after it
                // until the first of them is done.
                Command::CreatePipeline { .. } if self.leaving_pipelines.size < LEAVING_LIMIT => {
                    self.carry_out(vulkan, command);
                    return;
                }
                _ => {}
            }
            self.hold(command);
        } else if self.waits(vulkan, &command) {
            self.hold(command);
        } else {
            self.carry_out(vulkan, command);
        }
    }

    /// Holds `command`, behind those held already.
    fn hold(&mut self, command: Command) {
        match &command {
            Command::DestroyTexture { id } => {
                self.leaving_textures.insert(*id);
            }
            // There already, unless its create was held: then it is counted
            // when it is made.
            Command::DestroyPipeline { id } => {
                let size = self.pipelines.get(id).map(|made| made.size);
                self.leaving_pipelines.add(*id, size);
            }
            Command::CreateTexture { id, spec } => {
                if let Some(format) = PixelFormat::from_index(spec.format) {
                    let kind = Kind {
                        format,
                        width: spec.width,
                        height: spec.height,
                        samples: spec.samples,
                    };
                    self.coming.insert(*id, kind);
                }
            }
            _ => {}
        }
        self.held.push_back(command);
    }

    /// What texture `id` is, made or still to be.
    fn kind(&self, id: u64) -> Option<Kind> {
        match self.textures.get(&id) {
            Some(texture) => {
                let desc = texture.descriptor();
                Some(Kind {
                    format: desc.format,
                    width: desc.width,
                    height: desc.height,
                    samples: desc.sample_count,
                })
            }
            None => self.coming.get(&id).copied(),
        }
    }

    /// Whether anything waits: a submission the device has not finished, or
    /// a command held behind one or behind a pipeline being built. While it does, the raster
    /// thread asks again between frames ([`Self::poll`]).
    pub(crate) fn pending(&self) -> bool {
        !self.unfinished.is_empty() || !self.held.is_empty()
    }

    /// Whether commands are held, not yet carried out: what was sent
    /// before now is then not all on the device, and what reads a texture
    /// of Flutter GPU's, a readback or a frame, would read it as it was
    /// before them.
    pub(crate) fn holds(&self) -> bool {
        !self.held.is_empty()
    }

    /// Whether a held command writes a texture `shown` is true of.
    pub(crate) fn holds_write(&self, shown: impl Fn(u64) -> bool) -> bool {
        self.held.iter().any(|c| c.writes_texture(&shown))
    }

    /// How many submissions were given up on, the device not having
    /// finished them, or were not known to finish.
    pub(crate) fn given_up(&self) -> u64 {
        self.given_up
    }

    /// How long to sleep before [`Self::poll`] is next worth calling.
    pub(crate) fn poll_interval(&self) -> Duration {
        match self.unfinished.front() {
            None if self.front_since.is_some_and(|s| s.elapsed() >= SLOW_AFTER) => SLOW_POLL,
            Some(oldest) if oldest.since.elapsed() >= SLOW_AFTER => SLOW_POLL,
            _ => POLL,
        }
    }

    /// Asks the device, without waiting, what it has finished: each
    /// submission it has is let go of and its callback told, in order, what
    /// has been built is taken, and the commands held behind either are
    /// carried out.
    pub(crate) fn poll(&mut self, ctx: &mut Context) {
        #[allow(unreachable_patterns, clippy::infallible_destructuring_match)]
        let vulkan = match ctx {
            Context::Vulkan(vulkan) => vulkan,
            _ => return,
        };
        self.advance(vulkan);
    }

    /// Whether `command` must follow something the device has not
    /// finished: a submission, when as many as may be are unfinished; a
    /// write to a buffer a copy still fills, whose bytes are the device's
    /// until it has; and a texture write or a zeroed texture's clear when
    /// the context has as many of those waiting as it keeps, where it
    /// would wait for the oldest itself. Or a pipeline it draws with, which
    /// is then being built: asked only of the command to be carried out
    /// next.
    fn waits(&mut self, vulkan: &mut VulkanContext, command: &Command) -> bool {
        if let Command::Submit { steps, .. } = command {
            self.unbuilt = None;
            if self.unfinished.len() >= MAX_UNFINISHED || !self.front.is_empty() {
                return true;
            }
            let (wanted, unbuilt) = self.begin_builds(vulkan, steps);
            self.unbuilt = unbuilt;
            // Refused already, whatever becomes of the rest.
            if self.unbuilt.is_some() || wanted.is_empty() {
                self.front_since = None;
                return false;
            }
            self.front = wanted;
            self.front_since.get_or_insert_with(Instant::now);
            return true;
        }
        let writes_wait = || vulkan.gpu_adopted_count() >= device::MAX_PENDING_WRITES;
        match command {
            Command::WriteBuffer { id, .. } => self.unfinished.iter().any(|u| u.fills.contains(id)),
            Command::WriteTexture { .. } => writes_wait(),
            Command::CreateTexture { spec, .. } => spec.zeroed && writes_wait(),
            _ => false,
        }
    }

    /// Has each pipeline that `steps` draws with and that is not on the
    /// device built, if it is not being: those not there yet, and why one
    /// never will be, if one will not. What the submission would be refused
    /// for is left to it: a pipeline or a texture not made, or a state or a
    /// kind of pass the device does not have.
    fn begin_builds(
        &mut self,
        vulkan: &mut VulkanContext,
        steps: &[Step],
    ) -> (HashSet<Wanted>, Option<String>) {
        let mut wanted = HashSet::new();
        let mut unbuilt = None;
        let mut begun = false;
        for step in steps {
            let Step::Pass(pass) = step else {
                continue;
            };
            let Some((colors, depth_stencil, sample_count)) = self.formats(pass) else {
                continue;
            };
            let formats = device::PassFormats {
                colors: &colors,
                depth_stencil,
                sample_count,
            };
            let mut last = None;
            for draw in &pass.draws {
                // Draws that follow one another mostly share both. A draw
                // of nothing needs no pipeline.
                let this = (draw.pipeline, Arc::as_ptr(&draw.state));
                if draw.count == 0 || last == Some(this) {
                    continue;
                }
                last = Some(this);
                let Some(made) = self.pipelines.get(&draw.pipeline) else {
                    continue;
                };
                let Some(state) = draw_state(&draw.state) else {
                    continue;
                };
                if !matches!(
                    vulkan.gpu_has_pipeline(&made.program, &state, &formats),
                    Ok(false)
                ) {
                    continue;
                }
                let key = Wanted::new(draw.pipeline, &draw.state, &formats);
                match self.asked.get(&key) {
                    Some(Asked::Building) => {
                        wanted.insert(key);
                    }
                    Some(Asked::Failed(why)) => {
                        unbuilt.get_or_insert_with(|| format!("a draw: {why}"));
                    }
                    None => {
                        let Ok(job) = vulkan.gpu_pipeline_job(&made.program, &state, &formats)
                        else {
                            continue;
                        };
                        self.builds.begin(key.clone(), job);
                        self.asked.insert(key.clone(), Asked::Building);
                        wanted.insert(key);
                        begun = true;
                    }
                }
            }
        }
        // Noted now, and not only once it is drawn with: a run that ends
        // first would leave out the ones that take longest.
        if begun && NOTED.load(Ordering::Relaxed) {
            self.note(steps, default_depth_stencil(vulkan));
        }
        (wanted, unbuilt)
    }

    /// What `pass` draws into, as a pipeline is built for it, if all of it
    /// is the device's, or will be: one held back is no reason for a
    /// build to be.
    #[allow(clippy::type_complexity)]
    fn formats(
        &self,
        pass: &fl_ui::gpu::Pass,
    ) -> Option<(Vec<device::ColorFormat>, Option<PixelFormat>, u32)> {
        let mut samples = 1;
        let mut colors = Vec::with_capacity(pass.colors.len());
        for color in &pass.colors {
            let kind = self.kind(color.texture)?;
            samples = kind.samples;
            let mut format = device::ColorFormat::new(kind.format);
            format.resolved = color.resolve.is_some();
            colors.push(format);
        }
        let depth_stencil = match &pass.depth_stencil {
            Some(depth) => {
                let kind = self.kind(depth.texture)?;
                samples = kind.samples;
                Some(kind.format)
            }
            None => None,
        };
        Some((colors, depth_stencil, samples))
    }

    /// Takes what has been built, waiting up to `timeout` for one if there
    /// is none.
    fn collect(&mut self, vulkan: &mut VulkanContext, timeout: Duration) {
        let mut timeout = timeout;
        while let Some((key, built)) = self.builds.take(timeout) {
            timeout = Duration::ZERO;
            let kept = match built {
                Some(built) => vulkan.gpu_keep_pipeline(built).map_err(|e| e.to_string()),
                None => Err(NO_ANSWER.to_owned()),
            };
            self.front.remove(&key);
            // Let go of meanwhile: no one asks for it.
            let Some(asked) = self.asked.get_mut(&key) else {
                continue;
            };
            match kept {
                Ok(_) => {
                    self.asked.remove(&key);
                }
                Err(why) => *asked = Asked::Failed(why),
            }
        }
    }

    /// Whether the first command held waits for a pipeline to be built, and
    /// not for the device.
    pub(crate) fn builds(&self) -> bool {
        !self.front.is_empty()
    }

    /// From here until it is next called, the frames drawn show the
    /// Flutter GPU textures `shown`, in the order they draw them, each as
    /// the last finished picture where what draws its own is held: what was
    /// shown in its place in the last frame that waited for nothing, or
    /// nothing. [`Self::stands_in`] says whether any waited.
    ///
    /// Its own content would not do: an application that draws into two
    /// textures in turn would have the picture before the last one shown.
    /// Where it was itself shown last, its own content is the finished
    /// picture, unless its next one is drawn by several submissions and
    /// some of them are carried out: then it is shown as they leave it,
    /// in its own place or in another's.
    pub(crate) fn stand_in(&mut self, shown: &[u64]) {
        self.stand_ins.clear();
        self.standing = false;
        for (i, id) in shown.iter().enumerate() {
            if !self.holds_write(|written| written == *id) {
                continue;
            }
            self.standing = true;
            // Its own picture is the last finished one.
            if self.complete.contains(id) {
                continue;
            }
            let other = self
                .complete
                .get(i)
                .copied()
                .filter(|_| self.complete.len() == shown.len())
                .filter(|other| self.alike(*id, *other))
                // Its destroy is held, and does not wait for a frame that
                // draws from it when its turn comes.
                .filter(|other| !self.leaving_textures.contains(other));
            self.stand_ins.insert(*id, other);
        }
        if !self.standing && !shown.is_empty() {
            self.complete.clear();
            self.complete.extend_from_slice(shown);
        }
    }

    /// [`Self::stand_in`] for a frame already drawn with it, that may have
    /// to be drawn over. Whether it waited for anything is as it was: what
    /// is held since was sent after it.
    pub(crate) fn stand_in_again(&mut self, shown: &[u64]) {
        let standing = self.standing;
        self.stand_in(shown);
        self.standing = standing;
    }

    /// The frame is drawn: from here each texture is itself again, to a
    /// snapshot read back between two frames among others.
    pub(crate) fn stood_in(&mut self) {
        self.stand_ins.clear();
    }

    /// Whether the last frame drawn showed something whose drawing was
    /// held, and so is to be drawn again.
    pub(crate) fn stands_in(&self) -> bool {
        self.standing
    }

    /// Whether the textures are of one size and format.
    fn alike(&self, one: u64, other: u64) -> bool {
        let of = |id| self.kind(id).map(|k| (k.format, k.width, k.height));
        of(one).is_some_and(|one| of(other) == Some(one))
    }

    /// Lets go of each submission the device has finished, oldest first,
    /// takes what has been built, and carries out the commands that were
    /// held behind either.
    fn advance(&mut self, vulkan: &mut VulkanContext) {
        self.collect(vulkan, Duration::ZERO);
        if self.builds()
            && self
                .front_since
                .is_some_and(|s| s.elapsed() >= SAID_SLOW_AFTER)
        {
            self.say_building();
        }
        loop {
            while let Some(oldest) = self.unfinished.front() {
                let finished = match &oldest.submission {
                    // A test's device that is never seen to finish.
                    #[cfg(test)]
                    Some(_) if self.frozen || oldest.since.elapsed() < self.takes => Ok(false),
                    Some(submission) => vulkan
                        .gpu_wait(submission, Duration::ZERO)
                        .map_err(|e| e.to_string()),
                    None => Ok(true),
                };
                // Counted from when it was next, and not from when it was
                // queued behind others.
                let since = self
                    .progressed
                    .map_or(oldest.since, |p| p.max(oldest.since));
                let finished = match finished {
                    Ok(false) if since.elapsed() < self.given_up_after() => break,
                    Ok(false) => Err(format!(
                        "the device has not finished it in {:?}",
                        self.given_up_after()
                    )),
                    other => other,
                };
                let Some(oldest) = self.unfinished.pop_front() else {
                    break;
                };
                self.finished += 1;
                if finished.is_ok() {
                    self.progressed = Some(Instant::now());
                } else {
                    self.given_up += 1;
                }
                // Finished, so let go of at once. One the device could not
                // say so of, or has not finished in time, is dropped, and
                // is the context's from here.
                let drawn = match (finished, oldest.submission) {
                    (Ok(_), Some(submission)) => vulkan
                        .gpu_retire(submission)
                        .map(drop)
                        .map_err(|e| e.to_string()),
                    (Ok(_), None) => Ok(()),
                    (Err(e), _) => Err(e),
                };
                if let Err(e) = &drawn {
                    self.say(&format!("a submission: {e}"));
                }
                finished_submission(oldest.done, drawn.is_ok());
                // After its callback: the thread passes over it only once
                // it is told, and so tells none after it first.
                self.watch.over();
            }
            if self.held.is_empty() {
                return;
            }
            // What the context waits on of its own, texture writes and
            // clears, is let go of as the device finishes it: asked, and
            // not waited for.
            let _ = vulkan.gpu_settle(Duration::ZERO);
            let Some(next) = self.held.pop_front() else {
                return;
            };
            if self.waits(vulkan, &next) {
                self.held.push_front(next);
                return;
            }
            self.carry_out(vulkan, next);
        }
    }

    /// From here the device is not seen to finish anything, or is again:
    /// for a test of what waits on it, which a fast device gives no time
    /// to see.
    #[cfg(test)]
    pub(crate) fn freeze(&mut self, frozen: bool) {
        self.frozen = frozen;
    }

    /// From here completion callbacks are told from [`Watch`]'s thread too,
    /// as outside tests.
    #[cfg(test)]
    pub(crate) fn watch_completions(&mut self) {
        self.watches = true;
    }

    /// How many callbacks [`Watch`]'s thread told.
    #[cfg(test)]
    pub(crate) fn told_by_watch(&self) -> u64 {
        self.watch.told.load(Ordering::Relaxed)
    }

    /// From here each submission is seen to take the device `time` or more.
    #[cfg(test)]
    pub(crate) fn take_at_least(&mut self, time: Duration) {
        self.takes = time;
    }

    /// From here no pipeline is begun to be built, or they are again: for
    /// a test of what waits for one.
    #[cfg(test)]
    pub(crate) fn freeze_builds(&mut self, frozen: bool) {
        self.builds.freeze(frozen);
    }

    /// How many of them no thread has begun.
    #[cfg(test)]
    pub(crate) fn waiting_builds(&self) -> usize {
        self.builds.waiting()
    }

    /// Has the pipelines being built taken for ones that cannot be.
    #[cfg(test)]
    pub(crate) fn fail_builds(&mut self, why: &str) {
        for (wanted, asked) in &mut self.asked {
            *asked = Asked::Failed(why.to_owned());
            self.front.remove(wanted);
        }
    }

    /// How many pipelines are asked for and not there, and not failed.
    #[cfg(test)]
    pub(crate) fn building(&self) -> usize {
        let building = |a: &&Asked| matches!(a, Asked::Building);
        self.asked.values().filter(building).count()
    }

    /// How many textures and pipelines have a destroy held, and what the
    /// pipelines are counted as taking.
    #[cfg(test)]
    pub(crate) fn leaving(&self) -> (usize, usize, u64) {
        let pipelines = &self.leaving_pipelines;
        (
            self.leaving_textures.len(),
            pipelines.of.len(),
            pipelines.size,
        )
    }

    /// How many commands are held behind what the device has not finished.
    #[cfg(test)]
    pub(crate) fn held(&self) -> usize {
        self.held.len()
    }

    /// Waits up to `timeout` for the device to finish everything, and
    /// carries out every command held; whether nothing is left. For the
    /// end of a run, and a test that reads what was drawn: never for a
    /// frame. A pipeline being built is waited for only with `builds`: one
    /// may take minutes.
    pub(crate) fn settle(&mut self, ctx: &mut Context, timeout: Duration, builds: bool) -> bool {
        #[allow(unreachable_patterns, clippy::infallible_destructuring_match)]
        let vulkan = match ctx {
            Context::Vulkan(vulkan) => vulkan,
            _ => return true,
        };
        let deadline = Instant::now() + timeout;
        loop {
            self.advance(vulkan);
            if !self.pending() {
                return true;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            let step = left.min(Duration::from_millis(50));
            if self.builds() {
                if !builds || fl_ui::gpu::ending() {
                    return false;
                }
                self.collect(vulkan, step);
                continue;
            }
            match self.unfinished.front().and_then(|u| u.submission.as_ref()) {
                Some(submission) => {
                    let _ = vulkan.gpu_wait(submission, step);
                }
                // Held behind the context's own writes alone.
                None => {
                    let _ = vulkan.gpu_settle(step);
                }
            }
        }
    }

    /// [`Self::settle`], and then what the context itself waits on: texture
    /// writes and zeroed textures' clears, and submissions given up on. An
    /// object destroyed while one of those used it is kept until the
    /// context is next asked for something, which between two applications
    /// it is not. Whether nothing is left of either.
    pub(crate) fn settle_all(
        &mut self,
        ctx: &mut Context,
        timeout: Duration,
        builds: bool,
    ) -> bool {
        let begun = Instant::now();
        let settled = self.settle(ctx, timeout, builds);
        #[allow(unreachable_patterns, clippy::infallible_destructuring_match)]
        let vulkan = match ctx {
            Context::Vulkan(vulkan) => vulkan,
            _ => return settled,
        };
        let left = timeout.saturating_sub(begun.elapsed());
        // A lost device has finished everything: nothing is left on it.
        let context = match vulkan.gpu_settle(left) {
            Ok(none_left) => none_left,
            Err(emblema::Error::DeviceLost) => true,
            Err(_) => false,
        };
        settled && context
    }

    /// The count of submissions over that there will be once the device has
    /// finished all it has now, for [`Self::progressed`].
    pub(crate) fn given(&self) -> u64 {
        self.finished + self.unfinished.len() as u64
    }

    /// When the device was last seen to finish a submission, if it has, and
    /// that was one of the first `given`.
    pub(crate) fn progressed(&self, given: u64) -> Option<Instant> {
        self.progressed.filter(|_| self.finished <= given)
    }

    /// Says, once, that the 3D waits for the driver.
    fn say_building(&mut self) {
        if !std::mem::replace(&mut self.building_said, true) {
            eprintln!(
                "fl-raster: Flutter GPU: the driver has been building shaders for {} s; what they \
                 draw is shown when it is done (`fl-dart prepare` with `--gpu-pipelines` builds \
                 them ahead)",
                SAID_SLOW_AFTER.as_secs()
            );
        }
    }

    /// Says, once, that a frame waits for a device that is behind; not for
    /// a build, which is said by itself.
    pub(crate) fn say_slow(&mut self) {
        if !self.builds() && !std::mem::replace(&mut self.slow_said, true) {
            eprintln!(
                "fl-raster: a frame has waited {} s for the device or the display; frames go on when \
                 it does",
                SAID_SLOW_AFTER.as_secs()
            );
        }
    }

    /// How long the device may finish nothing before it is given up on.
    pub(crate) fn given_up_after(&self) -> Duration {
        #[cfg(test)]
        if let Some(after) = self.gives_up_after {
            return after;
        }
        GIVEN_UP_AFTER
    }

    /// A test's: the device is seen to finish again, and everything is
    /// waited for.
    #[cfg(test)]
    pub(crate) fn finish(&mut self, ctx: &mut Context) {
        self.frozen = false;
        // Again where another test says the run is to end.
        let begun = Instant::now();
        while !self.settle(ctx, Duration::from_secs(60), true) {
            assert!(begun.elapsed() < Duration::from_secs(60));
        }
    }

    /// A test's: how long the device may finish nothing before it is given
    /// up on, in place of [`GIVEN_UP_AFTER`].
    #[cfg(test)]
    pub(crate) fn give_up_after(&mut self, after: Duration) {
        self.gives_up_after = Some(after);
    }

    /// Carries out one command. What the device refuses is said of the
    /// resource to the UI thread, which then refuses to use it, and is no
    /// reason to stop: the frame goes on without it.
    fn carry_out(&mut self, vulkan: &mut VulkanContext, command: Command) {
        // Carried out or refused, its bytes no longer wait.
        fl_ui::gpu::carried_out(command.bytes());
        let (id, done) = match command {
            Command::CreatePipeline { id, spec } => (id, self.create_pipeline(vulkan, id, &spec)),
            Command::DestroyPipeline { id } => {
                self.leaving_pipelines.remove(id);
                if let Some(made) = self.pipelines.remove(&id) {
                    destroy_pipeline(vulkan, made);
                }
                self.asked.retain(|wanted, _| wanted.pipeline != id);
                self.builds.forget(|wanted| wanted.pipeline == id);
                return;
            }
            Command::Submit {
                steps, sent, done, ..
            } => {
                // Its callback is told when the device has finished it and
                // everything submitted before it, which [`Self::advance`]
                // finds out; or now, if nothing was given to the device.
                // Whether the device took it is said now: all of it or
                // none, and what none of it was to store the UI thread
                // takes back (#147).
                let submitted = match self.unbuilt.take() {
                    Some(why) => Err(why),
                    None => self.submit(vulkan, &steps),
                };
                match submitted {
                    Ok((submission, fills)) => {
                        fl_ui::gpu::taken(sent, true);
                        #[cfg(test)]
                        let watches = self.watches;
                        #[cfg(not(test))]
                        let watches = true;
                        self.watch.given(submission.as_ref(), done, watches);
                        self.unfinished.push_back(Unfinished {
                            submission,
                            fills,
                            done,
                            since: Instant::now(),
                        });
                    }
                    Err(why) => {
                        self.say(&why);
                        fl_ui::gpu::taken(sent, false);
                        finished_submission(done, false);
                    }
                }
                return;
            }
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
                // No copy is filling it still: a write to one that is
                // being filled is held until the device has ([`waits`]).
                let done = match self.buffers.get_mut(&id) {
                    Some(buffer) => vulkan
                        .gpu_write_buffer(buffer, offset, &bytes)
                        .map_err(|e| e.to_string()),
                    // Not made: said when it was not.
                    None => Ok(()),
                };
                // A write not carried out leaves the buffer holding what
                // it held, which is not what the UI thread takes it to
                // hold: it checked the draws that follow against these
                // bytes, an indexed draw's largest index among them
                // (#132). So the buffer goes, and what draws from it is
                // refused here and said to have failed there.
                if done.is_err() {
                    if let Some(buffer) = self.buffers.remove(&id) {
                        vulkan.gpu_destroy_buffer(buffer);
                    }
                }
                (id, done)
            }
            Command::DestroyBuffer { id } => {
                if let Some(buffer) = self.buffers.remove(&id) {
                    vulkan.gpu_destroy_buffer(buffer);
                }
                return;
            }
            Command::CreateTexture { id, spec } => {
                self.coming.remove(&id);
                (id, self.create_texture(vulkan, id, &spec))
            }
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
                self.leaving_textures.remove(&id);
                if let Some(texture) = self.textures.remove(&id) {
                    vulkan.gpu_destroy_texture(texture);
                }
                return;
            }
        };
        if let Err(why) = done {
            self.say(&why);
            fl_ui::gpu::failed(id);
        }
    }

    /// Says a thing the device refused the first time it refuses it, and
    /// counts it after that: an application that gets one thing wrong gets
    /// it wrong every frame, and its log is not to fill with it. How many
    /// times in all is said when the count doubles, so that a refusal that
    /// goes on is still seen to.
    fn say(&mut self, why: &str) {
        self.refusals += 1;
        if self.said.len() < SAID && !self.said.iter().any(|said| said == why) {
            self.said.push(why.to_owned());
            eprintln!("fl-raster: Flutter GPU: {why}");
        } else if self.refusals.is_power_of_two() && self.refusals >= 8 {
            eprintln!(
                "fl-raster: Flutter GPU: the device has refused {} things, {} of them different",
                self.refusals,
                self.said.len()
            );
        }
    }

    fn create_pipeline(
        &mut self,
        vulkan: &mut VulkanContext,
        id: u64,
        spec: &Arc<PipelineSpec>,
    ) -> Result<(), String> {
        let mut made = make_pipeline(vulkan, spec)?;
        made.noted = NOTED.load(Ordering::Relaxed).then(|| {
            let ids = [&spec.vertex, &spec.fragment].map(|s| ShaderId::of(&s.spirv));
            (Arc::clone(spec), ids)
        });
        self.leaving_pipelines.made(id, made.size);
        if let Some(old) = self.pipelines.insert(id, made) {
            destroy_pipeline(vulkan, old);
        }
        Ok(())
    }

    /// Records `steps` and gives them to the device, all or none, without
    /// waiting for it: the submission, if there was anything to submit, and
    /// the buffers its copies fill, which a write to one of them is held
    /// for.
    fn submit(
        &mut self,
        vulkan: &mut VulkanContext,
        steps: &[Step],
    ) -> Result<(Option<Submission>, Vec<u64>), String> {
        if steps.is_empty() {
            return Ok((None, Vec::new()));
        }
        if self.zeros.is_none() && binds_zeros(steps) {
            self.zeros = Some(Zeros::make(vulkan)?);
        }
        let mut encoder = vulkan
            .gpu_begin()
            .map_err(|e| format!("a submission: {e}"))?;
        if let Err(why) = self.record(vulkan, &mut encoder, steps) {
            vulkan.gpu_discard(encoder);
            return Err(why);
        }
        let submission = vulkan
            .gpu_submit_deferred(encoder)
            .map_err(|e| format!("a submission: {e}"))?;
        if NOTED.load(Ordering::Relaxed) {
            self.note(steps, default_depth_stencil(vulkan));
        }
        let fills = steps
            .iter()
            .filter_map(|step| match step {
                Step::Copy(GpuCopy::TextureToBuffer { buffer, .. }) => Some(*buffer),
                _ => None,
            })
            .collect();
        Ok((Some(submission), fills))
    }

    fn record(
        &self,
        vulkan: &mut VulkanContext,
        encoder: &mut device::Encoder,
        steps: &[Step],
    ) -> Result<(), String> {
        let none = |what: &str| format!("a pass: {what} that is not one");
        let texture = |id: u64| {
            self.textures
                .get(&id)
                .ok_or("a pass: a texture the device did not make")
        };
        let buffer = |id: u64| {
            self.buffers
                .get(&id)
                .ok_or("a draw: a buffer the device did not make")
        };
        // A draw's own bindings, and only those, may be the zeros kept for
        // what it leaves unbound: never an attachment or a vertex buffer.
        let zeros = self.zeros.as_ref();
        let sampled = |id: u64| match (id, zeros) {
            (ZERO_TEXTURE, Some(zeros)) => Ok(&zeros.texture),
            (ZERO_CUBE, Some(zeros)) => Ok(&zeros.cube),
            _ => texture(id),
        };
        let uniform = |id: u64| match (id, zeros) {
            (ZERO_UNIFORMS, Some(zeros)) => Ok(&zeros.uniforms),
            _ => buffer(id),
        };
        let load =
            |index| device::LoadAction::from_index(index).ok_or_else(|| none("a load action"));
        let store =
            |index| device::StoreAction::from_index(index).ok_or_else(|| none("a store action"));
        for step in steps {
            let pass = match step {
                Step::Pass(pass) => pass,
                Step::Copy(copy) => {
                    self.copy(vulkan, encoder, copy)?;
                    continue;
                }
            };
            let mut colors = Vec::with_capacity(pass.colors.len());
            for color in &pass.colors {
                colors.push(device::ColorAttachment {
                    texture: texture(color.texture)?,
                    level: color.level,
                    slice: color.slice,
                    resolve: color.resolve.map(texture).transpose()?,
                    load: load(color.load)?,
                    store: store(color.store)?,
                    clear: color.clear,
                });
            }
            let depth_stencil = match &pass.depth_stencil {
                Some(depth) => Some(device::DepthStencilAttachment {
                    texture: texture(depth.texture)?,
                    level: depth.level,
                    slice: depth.slice,
                    depth_load: load(depth.depth_load)?,
                    depth_store: store(depth.depth_store)?,
                    depth_clear: depth.depth_clear,
                    stencil_load: load(depth.stencil_load)?,
                    stencil_store: store(depth.stencil_store)?,
                    stencil_clear: depth.stencil_clear,
                }),
                None => None,
            };
            vulkan
                .gpu_begin_pass(
                    encoder,
                    &device::PassTarget {
                        colors,
                        depth_stencil,
                    },
                )
                .map_err(|e| format!("a pass: {e}"))?;
            // Draws that follow one another mostly share their state.
            let mut state: Option<(&Arc<fl_ui::gpu::DrawState>, device::DrawState)> = None;
            for draw in &pass.draws {
                let made = self
                    .pipelines
                    .get(&draw.pipeline)
                    .ok_or("a draw: a pipeline the device did not make")?;
                if !state
                    .as_ref()
                    .is_some_and(|(of, _)| Arc::ptr_eq(of, &draw.state))
                {
                    let converted =
                        draw_state(&draw.state).ok_or_else(|| none("a draw's state"))?;
                    state = Some((&draw.state, converted));
                }
                let Some((_, draw_state)) = &state else {
                    continue;
                };
                let mut vertex_buffers = Vec::with_capacity(draw.vertex_buffers.len());
                for bound in &draw.vertex_buffers {
                    vertex_buffers.push(device::VertexBufferBinding {
                        binding: bound.slot,
                        buffer: buffer(bound.buffer)?,
                        offset: bound.offset,
                    });
                }
                let indices = match &draw.indices {
                    Some(bound) => Some(device::IndexBinding {
                        buffer: buffer(bound.buffer)?,
                        offset: bound.offset,
                        ty: if bound.wide {
                            device::IndexType::Int32
                        } else {
                            device::IndexType::Int16
                        },
                    }),
                    None => None,
                };
                let mut uniforms = Vec::with_capacity(draw.uniforms.len());
                for bound in &draw.uniforms {
                    uniforms.push(device::UniformBinding {
                        binding: bound.binding,
                        buffer: uniform(bound.buffer)?,
                        offset: bound.offset,
                        length: bound.length,
                    });
                }
                let mut textures = Vec::with_capacity(draw.textures.len());
                for bound in &draw.textures {
                    textures.push(device::TextureBinding {
                        binding: bound.binding,
                        texture: sampled(bound.texture)?,
                        sampler: sampler(&bound.sampler).ok_or_else(|| none("a sampler"))?,
                    });
                }
                let viewport = &draw.viewport;
                vulkan
                    .gpu_draw(
                        encoder,
                        &device::Draw {
                            program: &made.program,
                            state: draw_state,
                            vertex_buffers: &vertex_buffers,
                            indices,
                            uniforms: &uniforms,
                            textures: &textures,
                            viewport: Some(device::Viewport {
                                x: viewport.x,
                                y: viewport.y,
                                width: viewport.width,
                                height: viewport.height,
                                min_depth: viewport.min_depth,
                                max_depth: viewport.max_depth,
                            }),
                            scissor: draw.scissor.map(|s| device::Scissor {
                                x: s.x,
                                y: s.y,
                                width: s.width,
                                height: s.height,
                            }),
                            stencil_reference: draw.stencil_reference,
                            first: 0,
                            count: draw.count,
                            instance_count: draw.instances,
                        },
                    )
                    .map_err(|e| format!("a draw: {e}"))?;
            }
            vulkan
                .gpu_end_pass(encoder)
                .map_err(|e| format!("a pass: {e}"))?;
        }
        Ok(())
    }

    /// Records one copy, outside any pass.
    fn copy(
        &self,
        vulkan: &mut VulkanContext,
        encoder: &mut device::Encoder,
        copy: &GpuCopy,
    ) -> Result<(), String> {
        let texture = |id: u64| {
            self.textures
                .get(&id)
                .ok_or("a copy: a texture the device did not make")
        };
        let buffer = |id: u64| {
            self.buffers
                .get(&id)
                .ok_or("a copy: a buffer the device did not make")
        };
        let region = |r: &Region| device::TextureRegion {
            x: r.x,
            y: r.y,
            width: r.width,
            height: r.height,
            level: r.level,
            slice: r.slice,
        };
        match copy {
            GpuCopy::BufferToTexture {
                buffer: from,
                offset,
                texture: to,
                region: at,
            } => vulkan.gpu_copy_buffer_to_texture(
                encoder,
                buffer(*from)?,
                *offset,
                texture(*to)?,
                region(at),
            ),
            GpuCopy::TextureToBuffer {
                texture: from,
                region: of,
                buffer: to,
                offset,
            } => vulkan.gpu_copy_texture_to_buffer(
                encoder,
                texture(*from)?,
                region(of),
                buffer(*to)?,
                *offset,
            ),
            GpuCopy::TextureToTexture {
                source,
                from,
                destination,
                to,
            } => vulkan.gpu_copy_texture_to_texture(
                encoder,
                texture(*source)?,
                region(from),
                texture(*destination)?,
                region(to),
            ),
        }
        .map_err(|e| format!("a copy: {e}"))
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
        // From a sampled texture, every field then set: the descriptor is
        // emblema's to grow (non-exhaustive).
        let mut desc = TextureDescriptor::sampled(format, spec.width, spec.height);
        desc.storage = match spec.storage {
            TextureStorage::HostVisible => StorageMode::HostVisible,
            TextureStorage::DevicePrivate => StorageMode::DevicePrivate,
            TextureStorage::DeviceTransient => StorageMode::DeviceTransient,
        };
        desc.sample_count = spec.samples;
        desc.ty = match spec.kind {
            TextureKind::Texture2D => TextureType::Texture2D,
            TextureKind::Texture2DMultisample => TextureType::Texture2DMultisample,
            TextureKind::Cube => TextureType::Cube,
            TextureKind::Texture2DArray(_) => TextureType::Texture2DArray,
        };
        desc.render_target = spec.render_target;
        desc.shader_read = spec.shader_read;
        desc.shader_write = false;
        desc.mip_levels = spec.mip_levels;
        // A cube's faces are its type's; an array's layers are counted.
        desc.layers = match spec.kind {
            TextureKind::Texture2DArray(layers) => layers,
            _ => 1,
        };
        desc.zeroed = spec.zeroed;
        let texture = vulkan
            .gpu_create_texture(&desc)
            .map_err(|e| format!("{}: {e}", what()))?;
        if let Some(old) = self.textures.insert(id, texture) {
            vulkan.gpu_destroy_texture(old);
        }
        Ok(())
    }

    /// Notes what each draw of `steps`, which the device took, was drawn
    /// with, on a device whose depth and stencil format is `default`.
    fn note(&mut self, steps: &[Step], default: u32) {
        for step in steps {
            let Step::Pass(pass) = step else {
                continue;
            };
            let Some(target) = self.target(pass, default) else {
                continue;
            };
            let mut last = None;
            for draw in &pass.draws {
                // Draws that follow one another mostly share both.
                let this = (draw.pipeline, &draw.state);
                if last == Some(this) {
                    continue;
                }
                last = Some(this);
                let made = self.pipelines.get(&draw.pipeline);
                if let Some((spec, ids)) = made.and_then(|made| made.noted.as_ref()) {
                    let line = Recipe::with(*ids, spec, &draw.state, target.clone()).line();
                    self.recipes.insert(line);
                }
            }
        }
    }

    /// What kind of pass `pass` is, if its attachments are the device's or
    /// will be.
    fn target(&self, pass: &fl_ui::gpu::Pass, default: u32) -> Option<Target> {
        let index = |format: PixelFormat| {
            (1..PIXEL_FORMATS as u32).find(|i| PixelFormat::from_index(*i) == Some(format))
        };
        let mut samples = 1;
        let mut colors = Vec::with_capacity(pass.colors.len());
        for color in &pass.colors {
            let kind = self.kind(color.texture)?;
            samples = kind.samples;
            colors.push(index(kind.format)?);
        }
        let depth_stencil = match &pass.depth_stencil {
            Some(depth) => {
                let kind = self.kind(depth.texture)?;
                samples = kind.samples;
                let format = index(kind.format)?;
                // An application that takes the device's own is given
                // another's elsewhere.
                Some(if format == default {
                    DEFAULT_DEPTH_STENCIL
                } else {
                    format
                })
            }
            None => None,
        };
        Some(Target {
            colors,
            depth_stencil,
            samples,
        })
    }

    /// The pipelines drawn with since the last call, where they are noted.
    pub(crate) fn take_recipes(&mut self) -> Vec<String> {
        std::mem::take(&mut self.recipes).into_iter().collect()
    }

    /// Has the driver build the pipeline of each of `recipes`, of the
    /// shaders in `shaders`, for `fl-dart prepare`, [`builds::AT_ONCE`] at
    /// a time. How many were built; what stopped each of the others is
    /// given to `said`.
    pub(crate) fn prepare(
        &mut self,
        vulkan: &mut VulkanContext,
        recipes: &[Recipe],
        shaders: &Shaders,
        said: &mut dyn FnMut(String),
    ) -> usize {
        let mut building: Builds<usize> = Builds::default();
        let mut rest = recipes.iter().enumerate();
        let mut under_way = 0;
        let mut built = 0;
        let mut failed = |at: usize, why: &str| {
            if let Some(recipe) = recipes.get(at) {
                said(format!(
                    "a Flutter GPU pipeline of {} and {}: {why}",
                    recipe.vertex, recipe.fragment
                ));
            }
        };
        loop {
            // One waiting for each being built, and no more: each keeps its
            // shaders on the device.
            while under_way < builds::AT_ONCE * 2 {
                let Some((at, recipe)) = rest.next() else {
                    break;
                };
                let job = match recipe.spec(shaders) {
                    Ok(Some(spec)) => prepared(vulkan, &spec, recipe),
                    Ok(None) => Err("its shaders are not in the bundle".to_owned()),
                    Err(why) => Err(why),
                };
                match job {
                    Ok(job) => {
                        building.begin(at, job);
                        under_way += 1;
                    }
                    Err(why) => failed(at, &why),
                }
            }
            if under_way == 0 {
                return built;
            }
            let Some((at, done)) = building.take(Duration::from_secs(1)) else {
                continue;
            };
            under_way -= 1;
            // Its program has gone, so it is destroyed: the driver keeps
            // what it compiled.
            match done.map(|done| vulkan.gpu_keep_pipeline(done)) {
                Some(Ok(_)) => built += 1,
                Some(Err(e)) => failed(at, &e.to_string()),
                None => failed(at, NO_ANSWER),
            }
        }
    }

    /// How many pipelines there are.
    pub(crate) fn pipelines(&self) -> usize {
        self.pipelines.len()
    }

    /// Texture `id` as the 2D renderer samples it, for an image
    /// `Texture.asImage` made of it: the texture itself. `None` for one
    /// with nothing in it yet, one the device never made, and one of a
    /// kind the renderer has no image of.
    ///
    /// The texture must outlast the frames that draw the image: it is
    /// noted as shown, and [`Resources::shown`] says so to whoever is
    /// about to destroy it.
    pub(crate) fn lend(&mut self, ctx: &Context, id: u64) -> Option<emblema::Image> {
        #[allow(unreachable_patterns, clippy::infallible_destructuring_match)]
        let vulkan = match ctx {
            Context::Vulkan(vulkan) => vulkan,
            _ => return None,
        };
        // Another's picture, or none, while its own waits for a pipeline.
        let id = match self.stand_ins.get(&id) {
            Some(other) => (*other)?,
            None => id,
        };
        let image = vulkan.gpu_texture_image(self.textures.get(&id)?).ok()?;
        self.shown.insert(id);
        Some(emblema::Image::Vulkan(image))
    }

    /// Whether a frame may still be drawing texture `id`: one was given it
    /// since the frames were last waited for ([`Resources::settled`]).
    pub(crate) fn shown(&self, id: u64) -> bool {
        self.shown.contains(&id)
    }

    /// Every frame drawn so far is done.
    pub(crate) fn settled(&mut self) {
        self.shown.clear();
    }

    /// Texture `id`'s first level read back, and how its texels are laid
    /// out: `Image.toByteData` of an image `Texture.asImage` made.
    pub(crate) fn read(
        &mut self,
        ctx: &mut Context,
        id: u64,
        format: u32,
    ) -> Result<(Vec<u8>, fl_ui::Texels), String> {
        // `flutter_gpu`'s `PixelFormat`, by index.
        let texels = match format {
            4 | 5 => fl_ui::Texels::Rgba8,
            6 | 7 => fl_ui::Texels::Bgra8,
            // Sixteen-bit floats are read as thirty-two, which an image's
            // bytes can be given as.
            8 | 9 => fl_ui::Texels::Rgba32Float,
            10 => fl_ui::Texels::R32Float,
            other => return Err(format!("reading back a texture of format {other}")),
        };
        #[allow(unreachable_patterns, clippy::infallible_destructuring_match)]
        let vulkan = match ctx {
            Context::Vulkan(vulkan) => vulkan,
            _ => return Err("no device of Flutter GPU's".into()),
        };
        let texture = self
            .textures
            .get(&id)
            .ok_or("a texture the device never made")?;
        let mut bytes = vulkan
            .gpu_read_texture(texture, 0, 0)
            .map_err(|e| e.to_string())?;
        if format == 9 {
            bytes = bytes
                .chunks_exact(2)
                .flat_map(|half| widened(u16::from_le_bytes([half[0], half[1]])).to_le_bytes())
                .collect();
        }
        Ok((bytes, texels))
    }

    /// How many submissions the device has not been seen to finish.
    #[cfg(any(test, feature = "scanout", feature = "window"))]
    pub(crate) fn unfinished(&self) -> usize {
        self.unfinished.len()
    }

    /// Whether the device has something of the application's still to finish,
    /// asked of it now, without waiting: a submission, one given up on, or a
    /// write to a texture.
    #[cfg(feature = "window")]
    pub(crate) fn keeps_the_device(&self, vulkan: &mut VulkanContext) -> bool {
        let runs = |u: &Unfinished| {
            #[cfg(test)]
            if self.frozen || u.since.elapsed() < self.takes {
                return true;
            }
            u.submission
                .as_ref()
                .is_some_and(|s| matches!(vulkan.gpu_wait(s, Duration::ZERO), Ok(false)))
        };
        self.unfinished.iter().any(runs) || matches!(vulkan.gpu_settle(Duration::ZERO), Ok(false))
    }

    /// How many textures there are.
    pub(crate) fn textures(&self) -> usize {
        self.textures.len()
    }

    /// A level of a texture, for a test to read what a command wrote.
    #[cfg(test)]
    pub(crate) fn read_texture(
        &mut self,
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
        // What draws into it may wait for a pipeline to be built.
        while self.builds() {
            self.collect(vulkan, Duration::from_millis(50));
            self.advance(vulkan);
        }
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
    pub(crate) fn read_buffer(&mut self, ctx: &mut Context, id: u64) -> Option<Vec<u8>> {
        // What a copy is filling it with is there once the device has.
        self.finish(ctx);
        #[allow(unreachable_patterns, clippy::infallible_destructuring_match)]
        let vulkan = match ctx {
            Context::Vulkan(vulkan) => vulkan,
            _ => return None,
        };
        let buffer = self.buffers.get(&id)?;
        vulkan.gpu_read_buffer(buffer, 0, buffer.size()).ok()
    }

    /// Destroys the textures that are no one's any more and that no
    /// command said so of: at an application's end, when the last to name
    /// one was a scene let go of after anyone was there to be told. The
    /// frames that drew them are done.
    pub(crate) fn sweep(&mut self, ctx: &mut Context) {
        #[allow(unreachable_patterns, clippy::infallible_destructuring_match)]
        let vulkan = match ctx {
            Context::Vulkan(vulkan) => vulkan,
            _ => return,
        };
        let gone: Vec<u64> = self
            .textures
            .keys()
            .copied()
            .filter(|id| !fl_ui::gpu::is_live(*id))
            .collect();
        for id in gone {
            self.shown.remove(&id);
            if let Some(texture) = self.textures.remove(&id) {
                vulkan.gpu_destroy_texture(texture);
            }
        }
    }

    /// Lets go of what waits on the device, which is not waited for: the
    /// context finishes with each submission as the device does, or never
    /// where the device is lost. Whoever waits to be told of one is told it
    /// was not seen to finish, and what was held behind them is not
    /// carried out.
    pub(crate) fn abandon(&mut self) {
        for unfinished in self.unfinished.drain(..) {
            finished_submission(unfinished.done, false);
            self.watch.over();
        }
        for held in self.held.drain(..) {
            held.refused();
            fl_ui::gpu::carried_out(held.bytes());
        }
        self.leaving_textures.clear();
        self.leaving_pipelines = Leaving::default();
        self.coming.clear();
        // What is being built is no one's: the threads are left to it.
        self.builds = Builds::default();
        self.asked.clear();
        self.front.clear();
        self.front_since = None;
    }

    /// Destroys everything, before the context goes.
    pub(crate) fn clear(&mut self, ctx: &mut Context) {
        self.abandon();
        #[allow(unreachable_patterns, clippy::infallible_destructuring_match)]
        let vulkan = match ctx {
            Context::Vulkan(vulkan) => vulkan,
            _ => return,
        };
        // The next application's refusals are its own to be told of.
        self.said.clear();
        self.refusals = 0;
        self.building_said = false;
        self.complete.clear();
        self.stand_ins.clear();
        self.standing = false;
        for (_, made) in self.pipelines.drain() {
            destroy_pipeline(vulkan, made);
        }
        for (_, buffer) in self.buffers.drain() {
            vulkan.gpu_destroy_buffer(buffer);
        }
        for (_, texture) in self.textures.drain() {
            vulkan.gpu_destroy_texture(texture);
        }
        if let Some(zeros) = self.zeros.take() {
            zeros.destroy(vulkan);
        }
    }
}

/// The depth and stencil format the device gives an application that names
/// none, as the UI thread answers it.
fn default_depth_stencil(vulkan: &VulkanContext) -> u32 {
    fl_ui::gpu::default_depth_stencil(|f| draws_depth_stencil(vulkan, f as u32)) as u32
}

/// `s8UInt`'s index, which is one past emblema's: `unknown` is the first.
const S8_UINT: u32 = PixelFormat::S8Uint as u32 + 1;

/// Whether the device draws into the depth or stencil format of this index.
fn draws_depth_stencil(vulkan: &VulkanContext, format: u32) -> bool {
    PixelFormat::from_index(format)
        .is_some_and(|f| vulkan.gpu_format_support(f).depth_stencil_target)
}

/// A submission is over: the device finished it, or it was never given to
/// the device. The UI thread counts one fewer unfinished, and its callback,
/// if it has one, is told whether everything in it was carried out.
fn finished_submission(done: Option<u64>, drawn: bool) {
    fl_ui::gpu::finished();
    if let Some(token) = done {
        fl_ui::gpu::submitted(token, drawn);
    }
}

/// Whether a draw of `steps` is given zeros for something left unbound.
fn binds_zeros(steps: &[Step]) -> bool {
    steps.iter().any(|step| match step {
        Step::Pass(pass) => pass.draws.iter().any(|draw| {
            draw.uniforms.iter().any(|u| u.buffer == ZERO_UNIFORMS)
                || draw
                    .textures
                    .iter()
                    .any(|t| t.texture == ZERO_TEXTURE || t.texture == ZERO_CUBE)
        }),
        Step::Copy(_) => false,
    })
}

/// The program of `spec` and its two shaders, on the device.
fn make_pipeline(vulkan: &mut VulkanContext, spec: &PipelineSpec) -> Result<Made, String> {
    let shader = |vulkan: &mut VulkanContext, stage, bytes: &[u8], what: &str| {
        let words = words(bytes).ok_or_else(|| format!("{what}: not whole words"))?;
        vulkan
            .gpu_create_shader(stage, &words, ENTRY_POINT)
            .map_err(|e| format!("{what} '{ENTRY_POINT}': {e}"))
    };
    if spec.strides.len() != spec.instanced.len() {
        return Err("a vertex layout without a step for each buffer".to_owned());
    }
    let layout = device::VertexLayout {
        buffers: (0u32..)
            .zip(spec.strides.iter().zip(&spec.instanced))
            .map(
                |(binding, (stride, instanced))| device::VertexBufferLayout {
                    binding,
                    stride: *stride,
                    step: if *instanced {
                        device::VertexStep::Instance
                    } else {
                        device::VertexStep::Vertex
                    },
                },
            )
            .collect(),
        attributes: spec
            .attributes
            .iter()
            .map(|a| {
                Some(device::VertexAttribute {
                    location: a.location,
                    binding: a.buffer,
                    format: vertex_format(a.scalar, a.components)?,
                    offset: a.offset,
                })
            })
            .collect::<Option<_>>()
            .ok_or("a pipeline: a vertex attribute of no format")?,
    };
    let bindings = spec
        .bindings
        .iter()
        .map(|b| device::Binding {
            binding: b.binding,
            kind: if b.texture {
                device::BindingKind::SampledTexture
            } else {
                device::BindingKind::UniformBuffer
            },
            vertex: b.vertex,
            fragment: b.fragment,
        })
        .collect();
    let vertex = shader(
        vulkan,
        ShaderStage::Vertex,
        &spec.vertex.spirv,
        "a vertex shader",
    )?;
    let fragment = match shader(
        vulkan,
        ShaderStage::Fragment,
        &spec.fragment.spirv,
        "a fragment shader",
    ) {
        Ok(fragment) => fragment,
        Err(why) => {
            vulkan.gpu_destroy_shader(vertex);
            return Err(why);
        }
    };
    let program = match vulkan.gpu_create_program(&vertex, &fragment, layout, bindings) {
        Ok(program) => program,
        Err(e) => {
            vulkan.gpu_destroy_shader(vertex);
            vulkan.gpu_destroy_shader(fragment);
            return Err(format!("a pipeline: {e}"));
        }
    };
    Ok(Made {
        program,
        vertex,
        fragment,
        size: (spec.vertex.spirv.len() + spec.fragment.spirv.len()) as u64,
        noted: None,
    })
}

/// The building of `recipe`'s pipeline, of `spec`'s shaders, on its own:
/// its program has gone, which the job does not need.
fn prepared(
    vulkan: &mut VulkanContext,
    spec: &PipelineSpec,
    recipe: &Recipe,
) -> Result<device::PipelineJob, String> {
    let of = |index: u32| {
        PixelFormat::from_index(index).ok_or_else(|| format!("format {index} is none"))
    };
    let colors = recipe
        .target
        .colors
        .iter()
        .map(|index| of(*index).map(device::ColorFormat::new))
        .collect::<Result<Vec<_>, _>>()?;
    let depth_stencil = recipe
        .target
        .depth_stencil
        .map(|index| match index {
            DEFAULT_DEPTH_STENCIL => default_depth_stencil(vulkan),
            // An application that takes the device's stencil format is given
            // the depth and stencil one where there is no stencil alone.
            S8_UINT if !draws_depth_stencil(vulkan, S8_UINT) => default_depth_stencil(vulkan),
            index => index,
        })
        .map(of)
        .transpose()?;
    let state = draw_state(&recipe.state).ok_or("a draw's state that is not one")?;
    let made = make_pipeline(vulkan, spec)?;
    let job = vulkan
        .gpu_pipeline_job(
            &made.program,
            &state,
            &device::PassFormats {
                colors: &colors,
                depth_stencil,
                sample_count: recipe.target.samples,
            },
        )
        .map_err(|e| e.to_string());
    destroy_pipeline(vulkan, made);
    job
}

/// A program goes before the shaders it is made of.
fn destroy_pipeline(vulkan: &mut VulkanContext, made: Made) {
    vulkan.gpu_destroy_program(made.program);
    vulkan.gpu_destroy_shader(made.vertex);
    vulkan.gpu_destroy_shader(made.fragment);
}

/// A module's bytes as its words, if they are whole words.
fn words(bytes: &[u8]) -> Option<Vec<u32>> {
    bytes.len().is_multiple_of(4).then(|| {
        bytes
            .chunks_exact(4)
            .map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]]))
            .collect()
    })
}

fn vertex_format(scalar: Scalar, components: u32) -> Option<device::VertexFormat> {
    use device::VertexFormat::*;
    Some(match (scalar, components) {
        (Scalar::Float, 1) => Float1,
        (Scalar::Float, 2) => Float2,
        (Scalar::Float, 3) => Float3,
        (Scalar::Float, 4) => Float4,
        (Scalar::Uint, 1) => Uint1,
        (Scalar::Uint, 2) => Uint2,
        (Scalar::Uint, 3) => Uint3,
        (Scalar::Uint, 4) => Uint4,
        (Scalar::Sint, 1) => Int1,
        (Scalar::Sint, 2) => Int2,
        (Scalar::Sint, 3) => Int3,
        (Scalar::Sint, 4) => Int4,
        _ => return None,
    })
}

/// A draw's state as the device has it: each index is `flutter_gpu`'s, and
/// the device's lists are in its order.
fn draw_state(state: &fl_ui::gpu::DrawState) -> Option<device::DrawState> {
    let face = |face: &fl_ui::gpu::StencilFace| {
        Some(device::StencilFace {
            compare: device::CompareFunction::from_index(face.compare)?,
            stencil_failure: device::StencilOperation::from_index(face.stencil_failure)?,
            depth_failure: device::StencilOperation::from_index(face.depth_failure)?,
            depth_stencil_pass: device::StencilOperation::from_index(face.depth_stencil_pass)?,
            read_mask: face.read_mask,
            write_mask: face.write_mask,
        })
    };
    Some(device::DrawState {
        primitive: device::PrimitiveType::from_index(state.primitive)?,
        polygon_mode: device::PolygonMode::from_index(state.polygon_mode)?,
        cull_mode: device::CullMode::from_index(state.cull_mode)?,
        winding: device::WindingOrder::from_index(state.winding)?,
        blend: state
            .blend
            .iter()
            .map(|blend| {
                Some(device::ColorBlend {
                    enabled: blend.enabled,
                    color_operation: device::BlendOperation::from_index(blend.color_operation)?,
                    source_color: device::BlendFactor::from_index(blend.source_color)?,
                    destination_color: device::BlendFactor::from_index(blend.destination_color)?,
                    alpha_operation: device::BlendOperation::from_index(blend.alpha_operation)?,
                    source_alpha: device::BlendFactor::from_index(blend.source_alpha)?,
                    destination_alpha: device::BlendFactor::from_index(blend.destination_alpha)?,
                })
            })
            .collect::<Option<_>>()?,
        depth_write: state.depth_write,
        depth_compare: device::CompareFunction::from_index(state.depth_compare)?,
        stencil_front: face(&state.stencil_front)?,
        stencil_back: face(&state.stencil_back)?,
    })
}

fn sampler(sampler: &fl_ui::gpu::Sampler) -> Option<device::SamplerDescriptor> {
    // Every field set on the default: the descriptor is emblema's to grow.
    let mut desc = device::SamplerDescriptor::default();
    desc.min_filter = device::MinMagFilter::from_index(sampler.min_filter)?;
    desc.mag_filter = device::MinMagFilter::from_index(sampler.mag_filter)?;
    desc.mip_filter = device::MipFilter::from_index(sampler.mip_filter)?;
    desc.width_address_mode = device::SamplerAddressMode::from_index(sampler.width_address_mode)?;
    desc.height_address_mode = device::SamplerAddressMode::from_index(sampler.height_address_mode)?;
    desc.max_anisotropy = sampler.max_anisotropy;
    Some(desc)
}

#[cfg(test)]
mod tests {
    /// The stencil format's index is Flutter GPU's.
    #[test]
    fn the_stencil_format_s_index_is_flutter_gpu_s() {
        use super::{PixelFormat, S8_UINT};
        assert_eq!(PixelFormat::from_index(S8_UINT), Some(PixelFormat::S8Uint));
    }

    /// A quarter of the device's own memory, and never less than 256 MiB.
    #[test]
    fn an_app_s_buffers_may_hold_a_quarter_of_the_device_s_memory() {
        const MIB: u64 = 1 << 20;
        assert_eq!(buffer_budget(0), 256 * MIB, "a device that reports none");
        // i.MX 8M Plus (Vivante), BeaglePlay (PowerVR) and RK3566 (PanVK),
        // as their drivers report.
        assert_eq!(buffer_budget(948_032_512), 256 * MIB);
        assert_eq!(buffer_budget(1_073_741_824), 256 * MIB);
        assert_eq!(buffer_budget(2_056_257_536), 514_064_384);
        assert_eq!(buffer_budget(u64::MAX), u64::MAX / 4);
    }

    /// A quarter of the device's own memory, and never less than 512 MiB,
    /// which is what the small boards keep.
    #[test]
    fn an_app_s_textures_may_hold_a_quarter_of_the_device_s_memory() {
        const MIB: u64 = 1 << 20;
        assert_eq!(texture_budget(0), 512 * MIB, "a device that reports none");
        assert_eq!(texture_budget(948_032_512), 512 * MIB);
        assert_eq!(texture_budget(1_073_741_824), 512 * MIB);
        assert_eq!(texture_budget(2_056_257_536), 512 * MIB);
        // An M5 Pro with 64 GiB, as KosmicKrisp reports it.
        assert_eq!(texture_budget(55_662_788_608), 13_915_697_152);
        assert_eq!(texture_budget(u64::MAX), u64::MAX / 4);
    }

    /// `FL_GPU_CHECK_INDICES` asks for the check with anything but nothing
    /// or `0`.
    #[test]
    fn the_index_check_is_asked_for_by_name() {
        assert!(!asks_for_the_check(None));
        assert!(!asks_for_the_check(Some("")));
        assert!(!asks_for_the_check(Some(" 0 ")));
        assert!(asks_for_the_check(Some("1")));
        assert!(asks_for_the_check(Some("yes")));
    }

    /// `FL_GPU_BUFFER_MIB` and `FL_GPU_TEXTURE_MIB` name a budget in MiB;
    /// anything else is no budget, and is said so.
    #[test]
    fn a_budget_is_named_in_mib() {
        assert_eq!(parse_budget(None), Ok(None));
        assert_eq!(parse_budget(Some(" ")), Ok(None));
        assert_eq!(parse_budget(Some("64")), Ok(Some(64 << 20)));
        assert_eq!(parse_budget(Some(" 1024 ")), Ok(Some(1 << 30)));
        assert_eq!(parse_budget(Some("0")), Err("0"));
        assert_eq!(parse_budget(Some("-1")), Err("-1"));
        assert_eq!(parse_budget(Some("64M")), Err("64M"));
        assert_eq!(
            parse_budget(Some("18446744073709551615")),
            Err("18446744073709551615"),
            "too many MiB to be bytes"
        );
    }

    use super::*;

    /// A sixteen-bit float is read as the thirty-two-bit one of its value:
    /// zero of either sign, the smallest there is, one, the largest, and
    /// what is not a number at all.
    #[test]
    fn a_half_float_widens_to_its_value() {
        assert_eq!(widened(0x0000).to_bits(), 0.0f32.to_bits());
        assert_eq!(widened(0x8000).to_bits(), (-0.0f32).to_bits());
        assert_eq!(widened(0x3c00), 1.0);
        assert_eq!(widened(0xc000), -2.0);
        assert_eq!(widened(0x3800), 0.5);
        assert_eq!(widened(0x3555), 0.333_251_95);
        assert_eq!(widened(0x7bff), 65504.0);
        // The smallest subnormal, 2^-24, and the largest, just under 2^-14.
        assert_eq!(widened(0x0001), 2.0f32.powi(-24));
        assert_eq!(widened(0x03ff), 1023.0 * 2.0f32.powi(-24));
        assert_eq!(widened(0x0400), 2.0f32.powi(-14));
        assert_eq!(widened(0x7c00), f32::INFINITY);
        assert_eq!(widened(0xfc00), f32::NEG_INFINITY);
        assert!(widened(0x7e00).is_nan());
    }

    /// A refusal is said the first time, counted after that, and no more
    /// than a few different ones are said at all.
    #[test]
    fn a_refusal_is_said_once_and_counted_after() {
        let mut resources = Resources::default();
        resources.say("a buffer: too large");
        resources.say("a buffer: too large");
        resources.say("a draw: no such pipeline");
        assert_eq!(
            resources.said,
            ["a buffer: too large", "a draw: no such pipeline"]
        );
        assert_eq!(resources.refusals, 3);
        for n in 0..100 {
            resources.say(&format!("refusal {n}"));
        }
        assert_eq!(resources.said.len(), SAID);
        assert_eq!(resources.refusals, 103);
    }

    /// The UI thread takes an index for one of an enum's values by its
    /// count, and the device turns it into the value: the counts are the
    /// device's lists' lengths, each of which is `flutter_gpu`'s enum.
    #[test]
    fn the_ui_thread_s_counts_are_the_device_s_lists() {
        use fl_ui::gpu::counts;
        for (count, list) in [
            (counts::BLEND_FACTOR, device::BlendFactor::ALL.len()),
            (counts::BLEND_OPERATION, device::BlendOperation::ALL.len()),
            (counts::LOAD_ACTION, device::LoadAction::ALL.len()),
            (counts::MIN_MAG_FILTER, device::MinMagFilter::ALL.len()),
            (counts::MIP_FILTER, device::MipFilter::ALL.len()),
            (
                counts::SAMPLER_ADDRESS_MODE,
                device::SamplerAddressMode::ALL.len(),
            ),
            (counts::INDEX_TYPE, device::IndexType::ALL.len()),
            (counts::PRIMITIVE_TYPE, device::PrimitiveType::ALL.len()),
            (counts::CULL_MODE, device::CullMode::ALL.len()),
            (counts::WINDING_ORDER, device::WindingOrder::ALL.len()),
            (counts::POLYGON_MODE, device::PolygonMode::ALL.len()),
            (counts::COMPARE_FUNCTION, device::CompareFunction::ALL.len()),
            (
                counts::STENCIL_OPERATION,
                device::StencilOperation::ALL.len(),
            ),
        ] {
            assert_eq!(count as usize, list);
        }
        assert!(device::StoreAction::from_index(counts::STORE_ACTION - 1).is_some());
        // And in `flutter_gpu`'s order, which a length does not say: one
        // of each that is not first, by the index its Dart enum has.
        assert_eq!(
            device::BlendFactor::from_index(5),
            Some(device::BlendFactor::OneMinusSourceAlpha)
        );
        assert_eq!(
            device::BlendOperation::from_index(2),
            Some(device::BlendOperation::ReverseSubtract)
        );
        assert_eq!(
            device::LoadAction::from_index(2),
            Some(device::LoadAction::Clear)
        );
        assert_eq!(
            device::StoreAction::from_index(2),
            Some(device::StoreAction::MultisampleResolve)
        );
        assert_eq!(
            device::SamplerAddressMode::from_index(2),
            Some(device::SamplerAddressMode::Mirror)
        );
        assert_eq!(
            device::PrimitiveType::from_index(4),
            Some(device::PrimitiveType::Point)
        );
        assert_eq!(
            device::CullMode::from_index(2),
            Some(device::CullMode::BackFace)
        );
        assert_eq!(
            device::WindingOrder::from_index(1),
            Some(device::WindingOrder::CounterClockwise)
        );
        assert_eq!(
            device::PolygonMode::from_index(1),
            Some(device::PolygonMode::Line)
        );
        assert_eq!(
            device::CompareFunction::from_index(1),
            Some(device::CompareFunction::Always)
        );
        assert_eq!(
            device::CompareFunction::from_index(7),
            Some(device::CompareFunction::GreaterEqual)
        );
        assert_eq!(
            device::StencilOperation::from_index(2),
            Some(device::StencilOperation::SetToReferenceValue)
        );
        assert_eq!(
            device::StencilOperation::from_index(7),
            Some(device::StencilOperation::DecrementWrap)
        );
        assert!(device::StoreAction::from_index(counts::STORE_ACTION).is_none());
        // And a state of defaults is the device's own but for blending,
        // which starts as Impeller's does and is sent whole.
        let ours = draw_state(&fl_ui::gpu::DrawState::default()).unwrap();
        assert_eq!(ours, device::DrawState::default());
        assert_eq!(
            sampler(&fl_ui::gpu::Sampler {
                min_filter: 0,
                mag_filter: 0,
                mip_filter: 0,
                width_address_mode: 0,
                height_address_mode: 0,
                max_anisotropy: 1,
            }),
            Some(device::SamplerDescriptor::default())
        );
        assert_eq!(words(&[1, 0, 0, 0, 2, 0, 0, 0]), Some(vec![1, 2]));
        assert_eq!(words(&[1, 0, 0]), None);
    }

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
