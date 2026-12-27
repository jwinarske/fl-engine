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

use crate::damage::Damage;
use crate::repaint::Repaint;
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
            repaint: Repaint::asked(true),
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
                let got = match &mut *ctx {
                    Context::Vulkan(vk) => {
                        let image = target.acquire(vk)?;
                        vk.read_texture(image)?
                    }
                    #[allow(unreachable_patterns)]
                    _ => return Ok(()),
                };
                let mut settle = |_: &Context| Ok(target.wait_for_rendering()?);
                self.repaint.hold(
                    &mut self.device,
                    format,
                    &got,
                    scene,
                    only,
                    &mut settle,
                    |_| Ok(()),
                )?;
            }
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
    use super::{Flip, OutputEvent};
    use crate::patiently;
    use emblema::drm::FbHandle;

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
