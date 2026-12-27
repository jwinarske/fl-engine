//! A display as the raster thread's target (brief M4 D9): emblema's
//! `DrmScanoutTarget` over an output the platform implements.
//!
//! emblema renders into a ring of buffers it allocates and exports; the
//! output imports each as a framebuffer, commits the one a frame was drawn
//! into, and says when it reached the screen. Nothing here names
//! KMS or the platform: the output is emblema's [`ScanoutOutput`], the
//! trait it keeps for a KMS stack other than its own.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use emblema::drm::{DrmScanoutTarget, DEFAULT_RING_DEPTH};
use emblema::present::PresentTarget;
use emblema::vulkan::{VulkanHal, VulkanTexture};
use emblema::{Context, Image, PixelFormat};
use fl_ui::Scene;

pub use emblema::drm::{CommitRequest, DmaBufPlanes, FbHandle, Mode, OutputEvent, ScanoutOutput};
pub use emblema::{Error, Extent2D};
pub use emblema_hal::{DmaBufPlane, FormatModifierSet, Fourcc, Modifier};

use crate::damage::{self, Damage};
use crate::{patiently, record, Device, RasterError, Target};

/// The display side, made by the platform and used on the raster thread.
pub type Output = Box<dyn ScanoutOutput + Send>;

/// The output as the ring holds it: shared, since the ring is made again
/// over the same output when the output says everything is to be rebuilt,
/// and noting when it says so.
struct Shared {
    output: Arc<Mutex<Output>>,
    /// The output's formats when this was made: with the ring, so as the
    /// card stands.
    formats: Vec<FormatModifierSet>,
    /// The output's card as it was then, its own descriptor: the lock's
    /// guard cannot lend the output's.
    card: Option<std::os::fd::OwnedFd>,
    reconfigured: Arc<AtomicBool>,
    /// The ring's flip, as the raster loop waits for it ([`Flip`]).
    flip: Arc<Mutex<Flip>>,
}

/// A ring's committed flip, which the raster loop waits for before it draws
/// the next frame (#202), rather than emblema's present after it: the events
/// read meanwhile are kept, and handed to the ring when it next asks, so it
/// sees each one as if it had read it itself.
#[derive(Default)]
struct Flip {
    /// A commit has gone out and its flip not yet been seen done.
    pending: bool,
    /// Events read by the raster loop that the ring has not had.
    held: Vec<OutputEvent>,
}

impl Flip {
    /// Keeps `events` for the ring, and notes a flip done among them.
    fn hold(&mut self, events: Vec<OutputEvent>) {
        if events
            .iter()
            .any(|e| matches!(e, OutputEvent::FlipComplete { .. }))
        {
            self.pending = false;
        }
        self.held.extend(events);
    }

    /// What the ring asks for: the events kept for it, then `more`.
    fn hand_over(&mut self, more: Vec<OutputEvent>) -> Vec<OutputEvent> {
        let mut events = std::mem::take(&mut self.held);
        events.extend(more);
        if events
            .iter()
            .any(|e| matches!(e, OutputEvent::FlipComplete { .. }))
        {
            self.pending = false;
        }
        events
    }
}

fn lock_flip(flip: &Mutex<Flip>) -> MutexGuard<'_, Flip> {
    flip.lock().unwrap_or_else(|e| e.into_inner())
}

impl Shared {
    fn new(
        output: &Arc<Mutex<Output>>,
        reconfigured: &Arc<AtomicBool>,
        flip: &Arc<Mutex<Flip>>,
    ) -> Shared {
        let (formats, card) = {
            let output = lock(output);
            let card = output
                .device_fd()
                .and_then(|fd| fd.try_clone_to_owned().ok());
            (output.supported_formats().to_vec(), card)
        };
        Shared {
            output: Arc::clone(output),
            formats,
            card,
            reconfigured: Arc::clone(reconfigured),
            flip: Arc::clone(flip),
        }
    }

    fn note(&self, events: &[OutputEvent]) {
        if events.contains(&OutputEvent::Reconfigured) {
            self.reconfigured.store(true, Ordering::Release);
        }
    }
}

fn lock(output: &Mutex<Output>) -> MutexGuard<'_, Output> {
    output.lock().unwrap_or_else(|e| e.into_inner())
}

impl ScanoutOutput for Shared {
    fn mode(&self) -> Mode {
        lock(&self.output).mode()
    }

    fn modes(&self) -> Vec<Mode> {
        lock(&self.output).modes()
    }

    fn set_mode(&mut self, mode: Mode) -> emblema::Result<()> {
        lock(&self.output).set_mode(mode)
    }

    fn supported_formats(&self) -> &[FormatModifierSet] {
        &self.formats
    }

    fn device_fd(&self) -> Option<std::os::fd::BorrowedFd<'_>> {
        self.card.as_ref().map(std::os::fd::AsFd::as_fd)
    }

    fn import_dmabuf(&mut self, buffer: DmaBufPlanes) -> emblema::Result<FbHandle> {
        lock(&self.output).import_dmabuf(buffer)
    }

    fn release_framebuffer(&mut self, fb: FbHandle) {
        lock(&self.output).release_framebuffer(fb);
    }

    fn commit(&mut self, request: CommitRequest) -> emblema::Result<()> {
        let mut output = lock(&self.output);
        let done = output.commit(request);
        if done.is_err() {
            // Refused for being of a card since rebuilt, perhaps: what it
            // has to say is heard before the error is acted on.
            let events = output.poll_events();
            self.note(&events);
            lock_flip(&self.flip).hold(events);
        } else {
            lock_flip(&self.flip).pending = true;
        }
        done
    }

    fn poll_events(&mut self) -> Vec<OutputEvent> {
        let more = lock(&self.output).poll_events();
        self.note(&more);
        lock_flip(&self.flip).hand_over(more)
    }

    fn wait_for_event(&mut self, timeout_nanos: u64) -> emblema::Result<Vec<OutputEvent>> {
        // What the raster loop read already is what the ring waits for:
        // handed over at once, not after a wait for more.
        {
            let mut flip = lock_flip(&self.flip);
            if !flip.held.is_empty() {
                return Ok(flip.hand_over(Vec::new()));
            }
        }
        let more = lock(&self.output).wait_for_event(timeout_nanos)?;
        self.note(&more);
        Ok(lock_flip(&self.flip).hand_over(more))
    }
}

/// The raster thread's device with a display for its target.
pub(crate) struct Scanout {
    device: Device,
    target: Option<DrmScanoutTarget<VulkanHal, Shared>>,
    output: Arc<Mutex<Output>>,
    reconfigured: Arc<AtomicBool>,
    /// The current ring's flip, made again with the ring.
    flip: Arc<Mutex<Flip>>,
    /// Told when a drawn frame waits for that flip.
    waiting: crate::FrameWait,
    repaint: Repaint,
}

/// The most of a buffer drawn alone, one in this many: the frame's pass
/// loads and stores all of it however little is drawn, and past some size
/// drawing everything is the less work. On a Raspberry Pi 5 at 1280x1440 a
/// twentieth takes under half a whole frame's time and a half takes more
/// than it (emblema's figures).
const REPAINT_AT_MOST: u64 = 4;

/// How long only what changes is drawn before every buffer is drawn whole
/// again. Nothing calls for it but a fault: a pixel once wrong, by a driver
/// that lost what a buffer held, say, would otherwise stay for as long as
/// the application changes little. Seldom, as an application whose whole
/// frames are slow is late with each.
const WHOLE_EVERY: Duration = Duration::from_secs(5);

/// So many comparisons in a row that found too much changed to draw only
/// that, and the next frames are not compared but drawn whole: first one,
/// then twice as many each time to [`SKIP_AT_MOST`], until one finds
/// little. Reading two scenes of 11,000 draws took 11 ms of a PC's frame of
/// 65, for nothing where all of it moves.
const FRUITLESS: u32 = 4;

/// The most frames in a row not compared: what an application still drawing
/// may go on being drawn whole for once little of it moves, and as many more
/// as a ring has buffers.
const SKIP_AT_MOST: u32 = 8;

/// So long after the last frame was shown, and the one that comes is
/// compared whatever went before: whatever moved has come to rest, and what
/// is left may be a cursor blinking, whose next eight frames are seconds.
/// An application that is only slow has its next frame sooner after the
/// last, having built it meanwhile.
const RESTED: Duration = Duration::from_millis(250);

/// How far, of 255, a pixel of a frame drawn in part may be from the same
/// drawn whole. The part is drawn in a layer, so its edges are smoothed
/// there and not in place: up to 2. And where a 10-bit display's whole frame
/// keeps ten bits, a layer keeps eight, rounded again by each thing blended:
/// up to 4 there, as measured on a Raspberry Pi 5.
fn levels_allowed(format: PixelFormat) -> u32 {
    match format {
        PixelFormat::Rgb10A2Unorm => 4,
        _ => 2,
    }
}

/// The furthest apart two pixels of `format` are in any channel, in levels
/// of 255, the nearest.
fn levels_off(format: PixelFormat, a: &[u8], b: &[u8]) -> u32 {
    if let (PixelFormat::Rgb10A2Unorm, Ok(a), Ok(b)) = (format, a.try_into(), b.try_into()) {
        let (a, b) = (u32::from_le_bytes(a), u32::from_le_bytes(b));
        let apart = |shift: u32, most: u32| {
            let of = |v: u32| v >> shift & most;
            (of(a).abs_diff(of(b)) * 255 + most / 2) / most
        };
        return apart(0, 1023)
            .max(apart(10, 1023))
            .max(apart(20, 1023))
            .max(apart(30, 3));
    }
    let apart = a.iter().zip(b).map(|(a, b)| u32::from(a.abs_diff(*b)));
    apart.max().unwrap_or(0)
}

/// What is known of the buffers' pictures, for a frame to draw only what
/// has changed of the one it is given (#335). The buffer says how many
/// frames ago its picture was shown; what those since changed is kept here.
#[derive(Default)]
struct Repaint {
    /// Unless `FL_RASTER_REPAINT=0`.
    on: bool,
    /// `FL_RASTER_CHECK_DAMAGE=1`: each such frame held to a whole one.
    check: bool,
    /// What each frame shown changed, the last first. No more than a ring
    /// has buffers are asked for.
    shown: std::collections::VecDeque<Damage>,
    /// What was changed since: by the frame being drawn, and those before
    /// it that were drawn and not shown.
    since: Option<Damage>,
    /// When a frame was last shown that changed everything, after which
    /// each buffer is drawn whole.
    whole_at: Option<Instant>,
    /// When a frame was last shown.
    shown_at: Option<Instant>,
    /// Comparisons in a row that found too much changed ([`FRUITLESS`]),
    /// and the frames yet to go without one.
    fruitless: u32,
    skip: u32,
    steady: damage::Steady,
    frames: u64,
    /// Of those, the ones not as a whole frame, where that was looked at.
    wrong: u64,
}

impl Repaint {
    /// More than any ring's buffers.
    const KEPT: usize = 8;

    fn asked() -> Repaint {
        let var = |name| std::env::var(name).unwrap_or_default();
        Repaint {
            on: var("FL_RASTER_REPAINT").trim() != "0",
            check: !matches!(var("FL_RASTER_CHECK_DAMAGE").trim(), "" | "0"),
            ..Repaint::default()
        }
    }

    /// Whether the frame changes little enough to be worth waiting for its
    /// buffer first, which says what else it lacks.
    fn small(&self, size: (u32, u32)) -> bool {
        self.on && is_small(self.since.unwrap_or(Damage::All), size)
    }

    /// The rectangle to draw `scene` in, over a picture shown `age` frames
    /// ago, or `None` for all of it. Also where nothing changed: such a
    /// frame is asked for because something may be amiss with the last.
    fn of(&mut self, scene: &Scene, age: u32, size: (u32, u32)) -> Option<[u32; 4]> {
        let missed = usize::try_from(age).ok()?.checked_sub(1)?;
        if missed > self.shown.len() {
            return None;
        }
        let changed = self
            .shown
            .iter()
            .take(missed)
            .fold(self.since?, |all, one| all.and(*one));
        let fits = |d| is_small(d, size);
        match self.steady.repaint(changed, scene, size, fits) {
            d @ Damage::Rect(rect) if fits(d) => Some(rect),
            _ => None,
        }
    }

    /// Whether the frame about to be drawn is worth comparing with the one
    /// before it. Asked once a frame.
    fn compares(&mut self, now: Instant) -> bool {
        if self
            .shown_at
            .is_some_and(|at| now.saturating_duration_since(at) >= RESTED)
        {
            self.fruitless = 0;
            self.skip = 0;
        }
        let compares = self.skip == 0;
        self.skip = self.skip.saturating_sub(1);
        compares
    }

    /// It was compared, and changes `damage` of a target of `size`.
    fn compared(&mut self, damage: Damage, size: (u32, u32), now: Instant) {
        if damage == Damage::Nothing || is_small(damage, size) {
            self.fruitless = 0;
        } else {
            self.fruitless = self.fruitless.saturating_add(1);
            if let Some(times) = self.fruitless.checked_sub(FRUITLESS) {
                self.skip = 1_u32
                    .checked_shl(times)
                    .map_or(SKIP_AT_MOST, |n| n.min(SKIP_AT_MOST));
            }
        }
        self.changed(damage, now);
    }

    /// The frame about to be drawn changes `damage`, or everything, where
    /// it is time for that ([`WHOLE_EVERY`]).
    fn changed(&mut self, damage: Damage, now: Instant) {
        let due = self
            .whole_at
            .is_none_or(|at| now.saturating_duration_since(at) >= WHOLE_EVERY);
        let damage = if due { Damage::All } else { damage };
        self.since = Some(self.since.unwrap_or(Damage::Nothing).and(damage));
    }

    /// The frame drawn last is shown.
    fn presented(&mut self, now: Instant) {
        let changed = self.since.take().unwrap_or(Damage::All);
        if changed == Damage::All {
            self.whole_at = Some(now);
        }
        self.shown_at = Some(now);
        self.shown.push_front(changed);
        self.shown.truncate(Self::KEPT);
    }
}

fn is_small(damage: Damage, size: (u32, u32)) -> bool {
    match damage {
        Damage::Rect([l, t, r, b]) => {
            let area = u64::from(r - l) * u64::from(b - t);
            area * REPAINT_AT_MOST <= u64::from(size.0) * u64::from(size.1)
        }
        _ => false,
    }
}

impl Scanout {
    /// A ring of the output's mode's size, in a format both sides take.
    pub(crate) fn new(
        output: Output,
        pipelines: Option<std::path::PathBuf>,
        memory: Option<crate::memory::Kept>,
        ahead: Option<crate::DeviceAhead>,
        waiting: crate::FrameWait,
    ) -> Result<Scanout, RasterError> {
        let extent = output.mode().extent;
        let mut device = match ahead {
            Some(ahead) => {
                Device::with_context(ahead.take()?, extent.width, extent.height, memory)?
            }
            None => Device::new(extent.width, extent.height, memory)?,
        };
        if let Some(path) = pipelines {
            device.keep_pipelines(path);
        }
        let mut scanout = Scanout {
            device,
            target: None,
            output: Arc::new(Mutex::new(output)),
            reconfigured: Arc::default(),
            flip: Arc::default(),
            waiting,
            repaint: Repaint::asked(),
        };
        scanout.build()?;
        Ok(scanout)
    }

    /// Makes the ring, over the output as it stands, the old one's
    /// buffers gone first. The device's size is the ring's.
    fn build(&mut self) -> Result<(), RasterError> {
        let Device { ctx, images, .. } = &mut self.device;
        let vk = match ctx {
            Context::Vulkan(vk) => vk,
            #[allow(unreachable_patterns)]
            _ => return Err(RasterError::Unsupported("scanout without Vulkan".into())),
        };
        if let Some(old) = self.target.take() {
            // Its serials go with it, so the images held for its frames are
            // freed once those have finished. If they could not be waited
            // for, the images are held until the new ring's first frame
            // finishes, which on the same queue is after them, or go with
            // the device.
            let finished = old.wait_for_serial(vk, old.last_serial()).is_ok();
            old.destroy(vk);
            images.new_ring(ctx, finished);
        } else {
            images.new_ring(ctx, true);
        }
        let vk = match ctx {
            Context::Vulkan(vk) => vk,
            #[allow(unreachable_patterns)]
            _ => return Err(RasterError::Unsupported("scanout without Vulkan".into())),
        };
        self.reconfigured.store(false, Ordering::Release);
        // A new ring has committed nothing, and the old one's events are
        // not its own.
        self.flip = Arc::default();
        // The renderer's own buffers, handed to the display; and where the
        // display takes none of those (a display controller apart from the
        // GPU, which imports nothing it did not allocate), the display's,
        // allocated by GBM on its card and drawn into by the renderer.
        let shared = Shared::new(&self.output, &self.reconfigured, &self.flip);
        let target = match DrmScanoutTarget::new(vk, shared, DEFAULT_RING_DEPTH) {
            Ok(target) => target,
            Err(own) => {
                let shared = Shared::new(&self.output, &self.reconfigured, &self.flip);
                DrmScanoutTarget::with_gbm(vk, shared, DEFAULT_RING_DEPTH).map_err(|gbm| {
                    RasterError::Unsupported(format!(
                        "no buffers for the display: the renderer's ({own}), nor the card's through GBM ({gbm})"
                    ))
                })?
            }
        };
        let extent = target.extent();
        self.device.width = extent.width;
        self.device.height = extent.height;
        self.target = Some(target);
        // Nothing is known of what the new buffers hold.
        self.repaint.shown.clear();
        Ok(())
    }

    /// Draws `scene` into a free buffer of the ring, to be committed by
    /// [`Scanout::commit`].
    fn prepare(&mut self, scene: &Scene) -> Result<(), RasterError> {
        let Device {
            ctx,
            images,
            glyphs,
            gpu,
            width,
            height,
            stages,
            clipped,
            compiled: _,
            ..
        } = &mut self.device;
        let target = self
            .target
            .as_mut()
            .ok_or_else(|| RasterError::Unsupported("a destroyed target".into()))?;
        let begun = Instant::now();
        // The frames before may still be drawing. An image nothing refers to
        // any more is destroyed once those that may draw it have finished,
        // which is asked without waiting; they are waited for only if this
        // frame destroys an image they may be drawn from.
        let finished = match &*ctx {
            Context::Vulkan(vk) => match target.completed_serial(vk) {
                Ok(serial) => serial.get(),
                // Recorded on the context, where it is looked for.
                Err(e @ emblema::Error::DeviceLost) => return Err(e.into()),
                // Nothing is known to have finished: what waits is held.
                Err(_) => 0,
            },
            #[allow(unreachable_patterns)]
            _ => 0,
        };
        let format = target.format();
        let behind = gpu.unfinished();
        let size = (*width, *height);
        // The buffer before the frame is recorded, only where that may save
        // drawing most of it: the wait for one is otherwise after, the
        // recording done meanwhile.
        let mut waited_ahead = Duration::ZERO;
        let only = if self.repaint.small(size) {
            let vk = match &mut *ctx {
                Context::Vulkan(vk) => vk,
                #[allow(unreachable_patterns)]
                _ => return Err(RasterError::Unsupported("scanout without Vulkan".into())),
            };
            let waited = Instant::now();
            patiently(behind, || target.acquire(vk).map(drop))?;
            waited_ahead = waited.elapsed();
            self.repaint.of(scene, target.buffer_age(), size)
        } else {
            None
        };
        let (recording, slots) = record(
            ctx,
            images,
            glyphs,
            gpu,
            (*width, *height),
            format,
            false,
            scene,
            finished,
            only,
            &mut |_| Ok(patiently(behind, || target.wait_for_rendering())?),
        )?;
        Device::note_clip(clipped, &recording, crate::canvas_samples(ctx));
        // Without that wait, which is in the wait for a buffer below.
        stages.record.add(begun + waited_ahead);
        let vk = match ctx {
            Context::Vulkan(vk) => vk,
            #[allow(unreachable_patterns)]
            _ => return Err(RasterError::Unsupported("scanout without Vulkan".into())),
        };
        let textures = slots
            .table
            .iter()
            .map(|image| match image {
                Image::Vulkan(texture) => Ok(texture),
                #[allow(unreachable_patterns)]
                _ => Err(RasterError::Unsupported(
                    "an image of another backend".into(),
                )),
            })
            .collect::<Result<Vec<&VulkanTexture>, RasterError>>()?;
        // Handed to the GPU and not waited for: the frame's fence goes with
        // its commit, for the kernel to wait on before the flip, and the
        // next frame is recorded while this one is drawn. Where the card or
        // the driver takes no fence, emblema waits before it commits.
        let begun = Instant::now();
        patiently(behind, || target.acquire(vk).map(drop))?;
        stages
            .wait
            .add(begun.checked_sub(waited_ahead).unwrap_or(begun));
        let begun = Instant::now();
        target.submit_recording(vk, &recording, &textures)?;
        drop(textures);
        drop(slots);
        // What the cache holds now, this frame may draw.
        images.submitted(target.last_serial().get());
        images.free_finished(ctx, finished);
        stages.draw.add(begun);
        if let Some(only) = only {
            self.repaint.frames += 1;
            if self.repaint.check {
                self.hold_to_a_whole_frame(scene, only)?;
            }
        }
        Ok(())
    }

    /// Says where the frame just drawn, `only` of it anew, is not as `scene`
    /// drawn whole. It may be [`levels_allowed`] off.
    fn hold_to_a_whole_frame(&mut self, scene: &Scene, only: [u32; 4]) -> Result<(), RasterError> {
        let Device {
            ctx,
            images,
            glyphs,
            gpu,
            width,
            height,
            ..
        } = &mut self.device;
        let Some(target) = self.target.as_mut() else {
            return Ok(());
        };
        let format = target.format();
        let got = match &mut *ctx {
            Context::Vulkan(vk) => {
                let image = target.acquire(vk)?;
                vk.read_texture(image)?
            }
            #[allow(unreachable_patterns)]
            _ => return Ok(()),
        };
        let size = (*width, *height);
        let mut whole = ctx.create_surface(Extent2D::new(size.0, size.1), format)?;
        let drawn = record(
            ctx,
            images,
            glyphs,
            gpu,
            size,
            format,
            false,
            scene,
            0,
            None,
            &mut |_| Ok(target.wait_for_rendering()?),
        )
        .and_then(|(recording, slots)| {
            Ok(ctx.draw_with_images(&mut whole, &recording, &slots.table)?)
        })
        .and_then(|()| Ok(ctx.read(&mut whole)?));
        ctx.destroy_surface(whole);
        let want = drawn?;
        let bytes = format.bytes_per_pixel() as usize;
        let allowed = levels_allowed(format);
        let (mut far, mut most, mut first) = (0, 0, 0);
        for (i, (a, b)) in got
            .chunks_exact(bytes)
            .zip(want.chunks_exact(bytes))
            .enumerate()
        {
            let off = levels_off(format, a, b);
            most = most.max(off);
            if off > allowed {
                if far == 0 {
                    first = i as u32;
                }
                far += 1;
            }
        }
        if far > 0 {
            self.repaint.wrong += 1;
            eprintln!(
                "fl-raster: repaint: {far} pixels are not as in the whole frame, by {most} levels of 255 at the most, {only:?} drawn, the first at {},{}",
                first % size.0,
                first / size.0,
            );
        }
        Ok(())
    }

    /// Commits the frame [`Scanout::prepare`] drew. Waits for the flip
    /// before, if one is pending: the display takes one commit at a time,
    /// and that wait is what paces the thread. The raster loop waits for it
    /// first ([`Target::wait_flip`]), so here it is pending only when that
    /// gave up.
    fn commit(&mut self) -> Result<(), RasterError> {
        let Device {
            ctx, stages, gpu, ..
        } = &mut self.device;
        let target = self
            .target
            .as_mut()
            .ok_or_else(|| RasterError::Unsupported("a destroyed target".into()))?;
        let vk = match ctx {
            Context::Vulkan(vk) => vk,
            #[allow(unreachable_patterns)]
            _ => return Err(RasterError::Unsupported("scanout without Vulkan".into())),
        };
        let begun = Instant::now();
        // The first commit waits for the frame's drawing itself. A frame
        // that could not be presented stays acquired, to be presented again.
        if lock_flip(&self.flip).pending {
            target.present(vk)?;
        } else {
            patiently(gpu.unfinished(), || target.present(vk))?;
        }
        self.repaint.presented(Instant::now());
        stages.show.add(begun);
        Ok(())
    }

    /// Draws `scene`, or with `commits` commits what was drawn of it; and
    /// where that failed because the output's buffers went, with the card,
    /// while the session was switched away, does it again over a ring made
    /// again, into which the frame is drawn again first. The card may go
    /// again meanwhile, but not time after time.
    fn rebuilt_if_need_be(&mut self, scene: &Scene, commits: bool) -> Result<(), RasterError> {
        let mut done = if commits {
            self.commit()
        } else {
            self.prepare(scene)
        };
        for _ in 0..4 {
            if done.is_ok() || !self.reconfigured.load(Ordering::Acquire) {
                break;
            }
            done = self.build().and_then(|()| self.prepare(scene));
            if commits {
                done = done.and_then(|()| self.commit());
            }
        }
        done
    }
}

impl Target for Scanout {
    fn retire_finished(&mut self) -> usize {
        match (&mut self.target, &mut self.device.ctx) {
            (Some(target), Context::Vulkan(vk)) => target.retire_finished_frames(vk),
            #[allow(unreachable_patterns)]
            _ => 0,
        }
    }

    fn draw(&mut self, scene: &Scene) -> Result<Option<Vec<u8>>, RasterError> {
        self.draw_unshown(scene)?;
        self.show(scene)?;
        Ok(None)
    }

    fn draw_unshown(&mut self, scene: &Scene) -> Result<Option<Vec<u8>>, RasterError> {
        self.rebuilt_if_need_be(scene, false)?;
        Ok(None)
    }

    fn show(&mut self, scene: &Scene) -> Result<(), RasterError> {
        self.rebuilt_if_need_be(scene, true)
    }

    fn device(&mut self) -> &mut Device {
        &mut self.device
    }

    fn format(&self) -> PixelFormat {
        self.target
            .as_ref()
            .map_or(PixelFormat::Bgra8Unorm, PresentTarget::format)
    }

    fn loses_its_frame(&self) -> bool {
        true
    }

    fn is_watched(&self) -> bool {
        true
    }

    /// Not once the output says its buffers are to be made again: the next
    /// frame does that.
    fn still_shows(&self) -> bool {
        self.target.is_some() && !self.reconfigured.load(Ordering::Acquire)
    }

    fn repaints(&self) -> bool {
        self.repaint.on
    }

    fn changed(&mut self, damage: Damage) {
        self.repaint.changed(damage, Instant::now());
    }

    fn compares(&mut self) -> bool {
        self.repaint.compares(Instant::now())
    }

    fn compared(&mut self, damage: Damage) {
        let size = (self.device.width, self.device.height);
        self.repaint.compared(damage, size, Instant::now());
    }

    fn repainted(&self) -> (u64, u64) {
        (self.repaint.frames, self.repaint.wrong)
    }

    fn fence_waits(&self) -> u64 {
        self.target.as_ref().map_or(0, DrmScanoutTarget::cpu_waits)
    }

    fn frame_drawn(&mut self) -> bool {
        match (&self.target, &self.device.ctx) {
            (Some(target), Context::Vulkan(vk)) => target
                .completed_serial(vk)
                .is_ok_and(|done| done.get() >= target.last_serial().get()),
            #[allow(unreachable_patterns)]
            _ => true,
        }
    }

    fn drawn_and_waiting(&mut self, at: Option<Instant>) {
        self.waiting.set(at);
    }

    fn flip_pending(&mut self) -> bool {
        if !lock_flip(&self.flip).pending {
            return false;
        }
        let events = lock(&self.output).poll_events();
        self.read(events)
    }

    fn wait_flip(&mut self, timeout: Duration) {
        if !lock_flip(&self.flip).pending {
            return;
        }
        let nanos = u64::try_from(timeout.as_nanos()).unwrap_or(u64::MAX).max(1);
        let waited = lock(&self.output).wait_for_event(nanos);
        match waited {
            Ok(events) => {
                self.read(events);
            }
            // The frame's commit meets it in a wait of its own; until then,
            // a wait that fails at once is not let spin the loop.
            Err(_) => std::thread::sleep(timeout),
        }
    }

    fn settle(&mut self) -> bool {
        // A wait that fails is the next frame's to report: it submits to the
        // same ring. Whoever asked is told that the frames may be drawing
        // still.
        match &self.target {
            Some(target) => {
                match patiently(self.device.gpu.unfinished(), || target.wait_for_rendering()) {
                    Ok(()) => true,
                    Err(e) => {
                        // A loss met here is the context's too, where it is
                        // looked for: this wait does not say so itself.
                        if matches!(e, emblema::Error::DeviceLost) {
                            self.device.ctx.mark_lost();
                        }
                        false
                    }
                }
            }
            None => true,
        }
    }
}

impl Scanout {
    /// Keeps `events`, read for the raster loop, for the ring; whether its
    /// flip is still pending. Not once the output says it is to be rebuilt:
    /// the frame that rebuilds it is drawn at once.
    fn read(&self, events: Vec<OutputEvent>) -> bool {
        if events.contains(&OutputEvent::Reconfigured) {
            self.reconfigured.store(true, Ordering::Release);
        }
        let mut flip = lock_flip(&self.flip);
        flip.hold(events);
        flip.pending && !self.reconfigured.load(Ordering::Acquire)
    }
}

impl Drop for Scanout {
    /// The ring goes before the images, and both before their context.
    fn drop(&mut self) {
        // `if let` with one backend built in is irrefutable, and with two
        // is not: a match holds for both.
        #[allow(clippy::single_match)]
        match (self.target.take(), &mut self.device.ctx) {
            (Some(target), Context::Vulkan(vk)) => target.destroy(vk),
            #[allow(unreachable_patterns)]
            _ => {}
        }
        self.device.clear();
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{Flip, OutputEvent, Repaint, WHOLE_EVERY};
    use crate::damage::Damage;
    use crate::patiently;
    use emblema::drm::FbHandle;

    /// An application that never changes but a little: each buffer of a
    /// ring of three is drawn whole once in [`WHOLE_EVERY`], and no more.
    #[test]
    fn every_buffer_is_drawn_whole_now_and_then() {
        let size = (1280, 1440);
        let scene = fl_ui::Scene { ops: Vec::new() };
        let mut repaint = Repaint {
            on: true,
            ..Repaint::default()
        };
        let begun = Instant::now();
        let mut whole = Vec::new();
        // At 60 Hz, for two turns of it and a little.
        for frame in 0..620_u32 {
            let now = begun + Duration::from_micros(16_667) * frame;
            repaint.changed(Damage::Rect([64, 64, 128, 128]), now);
            // A buffer comes round again after the other two.
            let age = if frame < 3 { 0 } else { 3 };
            let only = repaint
                .small(size)
                .then(|| repaint.of(&scene, age, size))
                .flatten();
            if only.is_none() {
                whole.push(frame);
            }
            repaint.presented(now);
        }
        let turn = (WHOLE_EVERY.as_micros() / 16_667 + 1) as u32;
        let of = |first: u32| [first, first + 1, first + 2];
        assert_eq!(whole, [of(0), of(turn), of(2 * turn)].concat());
    }

    /// An application all of which moves is compared ever more seldom, and
    /// one that comes to rest is drawn in part again soon after.
    #[test]
    fn a_scene_that_all_moves_is_seldom_compared() {
        let size = (1280, 1440);
        let mut repaint = Repaint::default();
        let mut frame = |damage| {
            let compares = repaint.compares(Instant::now());
            if compares {
                repaint.compared(damage, size, Instant::now());
            }
            compares
        };
        let large = Damage::Rect([0, 0, 1280, 1000]);
        let compared: Vec<u32> = (0..50).filter(|_| frame(large)).collect();
        assert_eq!(compared, [0, 1, 2, 3, 5, 8, 13, 22, 31, 40, 49]);
        // Once one finds little, each is.
        let small = Damage::Rect([64, 64, 128, 128]);
        let first = (0..50).position(|_| frame(small));
        assert_eq!(first, Some(super::SKIP_AT_MOST as usize));
        assert!((0..50).all(|_| frame(small)));
        // A frame now and then that changes much puts none off.
        assert!((0..50).all(|n| frame(if n % 4 == 0 { small } else { large })));
        assert!((0..50).all(|_| frame(Damage::Nothing)));
    }

    /// What is not compared counts as all changed: a buffer that missed such
    /// a frame is drawn whole, however little those after it change.
    #[test]
    fn a_buffer_that_missed_a_frame_not_compared_is_drawn_whole() {
        let size = (1280, 1440);
        let scene = fl_ui::Scene { ops: Vec::new() };
        let small = Damage::Rect([64, 64, 128, 128]);
        let mut repaint = Repaint {
            on: true,
            ..Repaint::default()
        };
        let now = Instant::now();
        let mut in_part = Vec::new();
        for frame in 0..12 {
            if frame == 5 {
                repaint.changed(Damage::All, now);
            } else {
                repaint.compared(small, size, now);
            }
            in_part.push(repaint.of(&scene, 3, size).is_some());
            repaint.presented(now);
        }
        // The first is whole as nothing was shown before it, and so are the
        // two after for having missed it.
        let whole = |from: usize| from..from + 3;
        for (frame, in_part) in in_part.into_iter().enumerate() {
            let expected = !whole(0).contains(&frame) && !whole(5).contains(&frame);
            assert_eq!(in_part, expected, "frame {frame}");
        }
    }

    /// An application come to rest is compared at once, where frames alone
    /// would have a cursor's blinks drawn whole for seconds; one that is
    /// only slow is not.
    #[test]
    fn a_frame_after_a_rest_is_compared() {
        let size = (1280, 1440);
        let mut repaint = Repaint::default();
        let mut now = Instant::now();
        let mut compared = |frames: u32, apart: Duration, damage| -> u32 {
            (0..frames)
                .filter(|_| {
                    now += apart;
                    let compares = repaint.compares(now);
                    if compares {
                        repaint.compared(damage, size, now);
                    } else {
                        repaint.changed(Damage::All, now);
                    }
                    repaint.presented(now);
                    compares
                })
                .count() as u32
        };
        let slow = Duration::from_millis(200);
        assert_eq!(compared(50, slow, Damage::All), 11);
        let small = Damage::Rect([64, 64, 128, 128]);
        assert_eq!(compared(4, Duration::from_millis(500), small), 4);
    }

    /// A device begun ahead and never asked for is waited for where it is
    /// dropped, made or not, and one asked for gives what making it gave:
    /// an error where there is no Vulkan driver, and not a wait without end.
    #[test]
    fn a_device_begun_ahead_is_waited_for() {
        drop(crate::DeviceAhead::begin());
        if let Some(ahead) = crate::DeviceAhead::begin() {
            if let Err(e) = ahead.take() {
                assert!(!e.to_string().contains("ended early"), "{e}");
            }
        }
    }

    #[test]
    fn events_read_for_the_loop_are_handed_to_the_ring() {
        let mut flip = Flip {
            pending: true,
            ..Flip::default()
        };
        flip.hold(vec![OutputEvent::Reconfigured]);
        assert!(flip.pending);
        flip.hold(vec![OutputEvent::FlipComplete { fb: FbHandle(1) }]);
        assert!(!flip.pending);
        flip.pending = true;
        let events = flip.hand_over(vec![OutputEvent::FlipComplete { fb: FbHandle(2) }]);
        assert_eq!(
            events,
            vec![
                OutputEvent::Reconfigured,
                OutputEvent::FlipComplete { fb: FbHandle(1) },
                OutputEvent::FlipComplete { fb: FbHandle(2) },
            ]
        );
        assert!(!flip.pending);
        assert!(flip.hand_over(Vec::new()).is_empty());
    }

    /// A wait that runs out of time is done again; one that fails otherwise,
    /// or once the run is to end, is not.
    #[test]
    fn a_wait_for_a_slow_device_is_done_again() {
        let timeout = || Err(emblema::Error::Timeout { what: "a test" });
        let mut waits = 0;
        let done = patiently(0, || {
            waits += 1;
            if waits < 3 {
                timeout()
            } else {
                Ok(())
            }
        });
        assert!(done.is_ok());
        assert_eq!(waits, 3);
        let mut waits = 0;
        let lost = patiently(0, || {
            waits += 1;
            Err(emblema::Error::DeviceLost)
        });
        assert!(matches!(lost, Err(emblema::Error::DeviceLost)));
        assert_eq!(waits, 1);
    }
}
