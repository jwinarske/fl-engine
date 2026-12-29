//! A display as the raster thread's target (brief M4 D9): emblema's
//! `DrmScanoutTarget` over an output the platform implements.
//!
//! emblema renders into a ring of buffers it allocates and exports; the
//! output imports each as a framebuffer, commits the one a frame was drawn
//! into, and says when it reached the screen. Nothing here names
//! KMS or the platform: the output is emblema's [`ScanoutOutput`], the
//! trait it keeps for a KMS stack other than its own.

use std::collections::VecDeque;
use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, MutexGuard, OnceLock};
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
    card: Option<OwnedFd>,
    reconfigured: Arc<AtomicBool>,
    /// The ring's flips, as the raster loop waits for them ([`Flip`]).
    flip: Arc<Mutex<Flip>>,
    /// Where a commit may wait for the flip before.
    queue: Option<Queue>,
}

/// A ring's committed flips, which the raster loop waits for before it draws
/// the next frame (#202), rather than emblema's present after it: the events
/// read meanwhile are kept, and handed to the ring when it next asks, so it
/// sees each one as if it had read it itself.
#[derive(Default)]
struct Flip {
    /// The commit that is with the display, its flip not yet seen done.
    pending: Option<FbHandle>,
    /// The commits after that one, the oldest first, for when its flip is
    /// done: none without `FL_RASTER_QUEUE`.
    queued: VecDeque<Queued>,
    /// Since when the display has refused the first of them.
    refused: Option<Instant>,
    /// Events read that the ring has not had.
    held: Vec<OutputEvent>,
    /// A commit was given up on, so the ring's count of them is wrong and it
    /// is to commit nothing more.
    given_up: bool,
    /// Asks for the last scene to be drawn again.
    again: Again,
}

/// Has the raster thread draw its last scene again, for a frame given up on
/// with nothing drawn after it.
#[derive(Default)]
pub(crate) struct Redraw {
    /// Set once the thread is there, before it has a scene.
    pub(crate) raster: OnceLock<mpsc::Sender<crate::Work>>,
    /// Until when it is asked for again, one failing: `None` once a frame
    /// has gone to the display.
    until: Mutex<Option<Instant>>,
    /// The next is on its way.
    due: AtomicBool,
}

pub(crate) type Again = Arc<Redraw>;

/// How long redraws are asked for, `REFUSED_FOR` apart.
const REDRAWN_FOR: Duration = Duration::from_secs(5);

impl Redraw {
    fn until(&self) -> MutexGuard<'_, Option<Instant>> {
        self.until.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn ask(&self) {
        *self.until() = Some(Instant::now() + REDRAWN_FOR);
        self.send();
    }

    fn send(&self) {
        if let Some(raster) = self.raster.get() {
            let _ = raster.send(crate::Work::Again);
        }
    }

    /// A frame drawn, or not for `error`: while one is asked for here, it is
    /// asked for again a little later, as nothing else may be drawn. Whether
    /// it is, so that the frame is only late.
    fn drawn(self: &Arc<Self>, error: Option<&RasterError>) -> bool {
        let mut until = self.until();
        let (Some(at), Some(error)) = (*until, error) else {
            *until = None;
            return false;
        };
        if matches!(error, RasterError::Emblema(emblema::Error::DeviceLost)) {
            *until = None;
            return false;
        }
        if Instant::now() >= at {
            *until = None;
            eprintln!("fl-raster: the frame the display refused is not shown: {error}");
            return false;
        }
        drop(until);
        if self.due.swap(true, Ordering::AcqRel) {
            return true;
        }
        let its = Arc::clone(self);
        let asked = std::thread::Builder::new()
            .name("fl-redraw".into())
            .spawn(move || {
                std::thread::sleep(REFUSED_FOR);
                its.due.store(false, Ordering::Release);
                its.send();
            });
        if asked.is_err() {
            self.due.store(false, Ordering::Release);
        }
        asked.is_ok()
    }
}

/// A commit that waits for the flip before it.
struct Queued {
    request: CommitRequest,
    /// Its framebuffer has been released since. It is not to be shown, and is
    /// said to be done in its turn, as the ring counts what it has waiting.
    dropped: bool,
}

/// How long a queued commit the display refuses is tried again before the
/// ring is made again instead.
const REFUSED_FOR: Duration = Duration::from_secs(1);

/// How long the end of a run waits for the frame in line to go to the
/// display: a few of a slow one's refreshes. Where the GPU takes longer than
/// that over the frame before, the last is not shown.
const LAST_SHOWN: Duration = Duration::from_millis(100);

impl Flip {
    /// Keeps `events` for the ring, and notes a flip done among them.
    fn hold(&mut self, events: Vec<OutputEvent>) {
        for event in &events {
            if let OutputEvent::FlipComplete { fb } = event {
                // With none queued a flip is that of the one there is. With
                // some, one of a ring since made again says nothing of it.
                if self.queued.is_empty() || self.pending == Some(*fb) {
                    self.pending = None;
                }
            }
        }
        self.held.extend(events);
    }

    /// Forgets what is queued, and has the ring made again and the last scene
    /// drawn into it.
    fn give_up(&mut self, reconfigured: &AtomicBool) {
        self.queued.clear();
        self.given_up = true;
        reconfigured.store(true, Ordering::Release);
        self.again.ask();
    }

    /// Whether the ring has as many commits waiting as it may, of `ahead`.
    fn full(&self, ahead: usize) -> bool {
        usize::from(self.pending.is_some()) + self.queued.len() >= ahead
    }
}

/// `request` again, for a commit that may be refused; `None` with a fence
/// that cannot be had twice.
fn again(request: &CommitRequest) -> Option<CommitRequest> {
    let in_fence_fd = match &request.in_fence_fd {
        Some(fence) => Some(fence.try_clone().ok()?),
        None => None,
    };
    Some(CommitRequest {
        fb: request.fb,
        in_fence_fd,
        allow_modeset: request.allow_modeset,
    })
}

/// Keeps `events`, just read from `output`, for the ring, and gives the
/// display the commit that waited for the flip among them. One it refuses
/// stays, to be tried again as this is next called.
fn heard(
    output: &mut Output,
    flip: &Mutex<Flip>,
    reconfigured: &AtomicBool,
    mut events: Vec<OutputEvent>,
) {
    let mut flip = lock_flip(flip);
    loop {
        let rebuilt = events.contains(&OutputEvent::Reconfigured);
        flip.hold(events);
        if rebuilt {
            reconfigured.store(true, Ordering::Release);
            // What is queued has a framebuffer of the card before.
            if !flip.queued.is_empty() {
                flip.give_up(reconfigured);
            }
        }
        if flip.pending.is_some() {
            return;
        }
        let Some(Queued { request, dropped }) = flip.queued.pop_front() else {
            return;
        };
        if dropped {
            let fb = request.fb;
            flip.held.push(OutputEvent::FlipComplete { fb });
            flip.refused = None;
            events = Vec::new();
            continue;
        }
        let (fb, kept) = (request.fb, again(&request));
        if let Err(e) = output.commit(request) {
            let since = *flip.refused.get_or_insert_with(Instant::now);
            match kept {
                Some(request) if since.elapsed() < REFUSED_FOR => {
                    flip.queued.push_front(Queued {
                        request,
                        dropped: false,
                    });
                }
                _ => {
                    eprintln!(
                        "fl-raster: the display refused a frame ({e}); its buffers are made again"
                    );
                    flip.held.push(OutputEvent::Reconfigured);
                    flip.give_up(reconfigured);
                }
            }
            // Refused for being of a card since had again, perhaps, which it
            // says. Otherwise it is tried again as this is next called.
            let events = output.poll_events();
            if events.contains(&OutputEvent::Reconfigured) && !flip.given_up {
                flip.give_up(reconfigured);
            }
            flip.hold(events);
            return;
        }
        (flip.pending, flip.refused) = (Some(fb), None);
        // Done at once where the card is away: no event is to come.
        events = output.poll_events();
        if events.is_empty() {
            return;
        }
    }
}

/// What the thread of a [`Queue`] is asked for.
#[derive(Default)]
struct Asked {
    /// To look for the flip before a queued commit.
    look: bool,
    end: bool,
}

/// The thread that gives the display a queued commit as the flip before it
/// is done, the raster thread being at work on the next frame.
struct Queue {
    asked: Arc<(Mutex<Asked>, Condvar)>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Queue {
    fn new(
        output: &Arc<Mutex<Output>>,
        flip: &Arc<Mutex<Flip>>,
        reconfigured: &Arc<AtomicBool>,
        card: Option<OwnedFd>,
    ) -> std::io::Result<Queue> {
        let asked = Arc::<(Mutex<Asked>, Condvar)>::default();
        let (output, flip, reconfigured) = (
            Arc::clone(output),
            Arc::clone(flip),
            Arc::clone(reconfigured),
        );
        let its = Arc::clone(&asked);
        let thread = std::thread::Builder::new()
            .name("fl-scanout".into())
            .spawn(move || loop {
                {
                    let (asked, told) = &*its;
                    let mut asked = lock_asked(asked);
                    while !asked.look && !asked.end {
                        asked = told.wait(asked).unwrap_or_else(|e| e.into_inner());
                    }
                    if asked.end {
                        return;
                    }
                    asked.look = false;
                }
                // A display that does not flip keeps it no longer than asked.
                while !lock_flip(&flip).queued.is_empty() && !lock_asked(&its.0).end {
                    // Waited for with nothing locked. Another may read the
                    // event first, and then commits what is queued itself.
                    wait_readable(card.as_ref());
                    let mut output = lock(&output);
                    let events = output.poll_events();
                    heard(&mut output, &flip, &reconfigured, events);
                }
            })?;
        Ok(Queue {
            asked,
            thread: Some(thread),
        })
    }

    fn ask(&self) {
        let (asked, told) = &*self.asked;
        lock_asked(asked).look = true;
        told.notify_one();
    }
}

impl Drop for Queue {
    fn drop(&mut self) {
        {
            let (asked, told) = &*self.asked;
            lock_asked(asked).end = true;
            told.notify_one();
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Waits a little for the card to have an event, or, with no descriptor of
/// it, for a millisecond.
fn wait_readable(card: Option<&OwnedFd>) {
    use rustix::event::{poll, PollFd, PollFlags, Timespec};
    let Some(card) = card else {
        std::thread::sleep(Duration::from_millis(1));
        return;
    };
    let timeout = Timespec {
        tv_sec: 0,
        tv_nsec: 4_000_000,
    };
    let mut fds = [PollFd::new(card, PollFlags::IN)];
    if poll(&mut fds, Some(&timeout)).is_err()
        || !fds[0].revents().is_empty() && !fds[0].revents().contains(PollFlags::IN)
    {
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// How many commits may wait for their flips: two with `FL_RASTER_QUEUE=1`.
fn commits_ahead() -> usize {
    1 + usize::from(std::env::var_os("FL_RASTER_QUEUE").is_some_and(|v| v == "1"))
}

fn lock_asked(asked: &Mutex<Asked>) -> MutexGuard<'_, Asked> {
    asked.lock().unwrap_or_else(|e| e.into_inner())
}

fn lock_flip(flip: &Mutex<Flip>) -> MutexGuard<'_, Flip> {
    flip.lock().unwrap_or_else(|e| e.into_inner())
}

impl Shared {
    fn new(
        output: &Arc<Mutex<Output>>,
        reconfigured: &Arc<AtomicBool>,
        flip: &Arc<Mutex<Flip>>,
        ahead: usize,
    ) -> Shared {
        let (formats, card) = {
            let output = lock(output);
            let card = output
                .device_fd()
                .and_then(|fd| fd.try_clone_to_owned().ok());
            (output.supported_formats().to_vec(), card)
        };
        let queue = (ahead > 1)
            .then(|| {
                let card = card.as_ref().and_then(|c| c.try_clone().ok());
                Queue::new(output, flip, reconfigured, card).ok()
            })
            .flatten();
        Shared {
            queue,
            output: Arc::clone(output),
            formats,
            card,
            reconfigured: Arc::clone(reconfigured),
            flip: Arc::clone(flip),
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
        let mut output = lock(&self.output);
        lock_flip(&self.flip)
            .queued
            .iter_mut()
            .filter(|queued| queued.request.fb == fb)
            .for_each(|queued| queued.dropped = true);
        output.release_framebuffer(fb);
        heard(&mut output, &self.flip, &self.reconfigured, Vec::new());
    }

    fn commits_ahead(&self) -> usize {
        1 + usize::from(self.queue.is_some())
    }

    fn commit(&mut self, request: CommitRequest) -> emblema::Result<()> {
        let mut output = lock(&self.output);
        if let Some(queue) = &self.queue {
            // A flip done and not yet heard of leaves room at once.
            if lock_flip(&self.flip).pending.is_some() {
                let events = output.poll_events();
                heard(&mut output, &self.flip, &self.reconfigured, events);
            }
            let mut flip = lock_flip(&self.flip);
            if flip.given_up {
                return Err(emblema::Error::Unsupported(
                    "a commit after one given up on",
                ));
            }
            if flip.pending.is_some() || !flip.queued.is_empty() {
                if flip.full(self.commits_ahead()) {
                    return Err(emblema::Error::Unsupported("a commit past those in line"));
                }
                flip.queued.push_back(Queued {
                    request,
                    dropped: false,
                });
                queue.ask();
                return Ok(());
            }
        }
        let fb = request.fb;
        let done = output.commit(request);
        if done.is_err() {
            // Refused for being of a card since rebuilt, perhaps: what it
            // has to say is heard before the error is acted on.
            let events = output.poll_events();
            heard(&mut output, &self.flip, &self.reconfigured, events);
        } else {
            lock_flip(&self.flip).pending = Some(fb);
        }
        done
    }

    fn poll_events(&mut self) -> Vec<OutputEvent> {
        let mut output = lock(&self.output);
        let events = output.poll_events();
        heard(&mut output, &self.flip, &self.reconfigured, events);
        std::mem::take(&mut lock_flip(&self.flip).held)
    }

    fn wait_for_event(&mut self, timeout_nanos: u64) -> emblema::Result<Vec<OutputEvent>> {
        // What was read already is what the ring waits for: handed over at
        // once, not after a wait for more. Looked for with the output locked,
        // so that nothing is read between that and the wait.
        let mut output = lock(&self.output);
        {
            let mut flip = lock_flip(&self.flip);
            if !flip.held.is_empty() {
                return Ok(std::mem::take(&mut flip.held));
            }
        }
        let events = output.wait_for_event(timeout_nanos)?;
        heard(&mut output, &self.flip, &self.reconfigured, events);
        Ok(std::mem::take(&mut lock_flip(&self.flip).held))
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
    /// How many commits may wait for their flips.
    ahead: usize,
    /// Told when a drawn frame waits for that flip.
    waiting: crate::FrameWait,
    again: Again,
    /// The last frame is not shown, and is to be drawn again ([`Redraw`]).
    late: bool,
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
        again: Again,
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
            ahead: commits_ahead(),
            waiting,
            again,
            late: false,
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
        self.flip = Arc::new(Mutex::new(Flip {
            again: Arc::clone(&self.again),
            ..Flip::default()
        }));
        // The renderer's own buffers, handed to the display; and where the
        // display takes none of those (a display controller apart from the
        // GPU, which imports nothing it did not allocate), the display's,
        // allocated by GBM on its card and drawn into by the renderer.
        // A buffer more where a commit may wait: it is one the display has
        // yet to show.
        let depth = DEFAULT_RING_DEPTH + self.ahead - 1;
        let shared = Shared::new(&self.output, &self.reconfigured, &self.flip, self.ahead);
        let mut target = match DrmScanoutTarget::new(vk, shared, depth) {
            Ok(target) => target,
            Err(own) => {
                let shared = Shared::new(&self.output, &self.reconfigured, &self.flip, self.ahead);
                DrmScanoutTarget::with_gbm(vk, shared, depth).map_err(|gbm| {
                    RasterError::Unsupported(format!(
                        "no buffers for the display: the renderer's ({own}), nor the card's through GBM ({gbm})"
                    ))
                })?
            }
        };
        if self.ahead > 1 && target.set_frame_in_line(true).is_err() {
            // No thread for it: one at a time, as without.
            self.ahead = 1;
        }
        if self.repaint.on {
            // Drawn in part, the frames go without the buffers of a whole
            // one, which made again hold it up: 18 to 24 ms on a Raspberry
            // Pi 5.
            target.set_keep_pass_buffers(vk, true);
        }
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
    /// before, if one is pending, or with a frame in line for the one before
    /// that: the display takes one commit at a time, and that wait is what
    /// paces the thread. The raster loop waits for it first
    /// ([`Target::wait_flip`]), so here it is pending only when that gave up.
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
        if lock_flip(&self.flip).full(self.ahead) {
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
    /// again meanwhile, but not time after time. A ring that could not be
    /// made is tried again likewise.
    ///
    /// While a frame given up on is being drawn again, one that fails too is
    /// late and no error: the display may take the next.
    fn rebuilt_if_need_be(&mut self, scene: &Scene, commits: bool) -> Result<(), RasterError> {
        if commits && self.late {
            // Not drawn.
            return Ok(());
        }
        self.late = false;
        let mut done = if commits {
            self.commit()
        } else {
            self.prepare(scene)
        };
        for _ in 0..4 {
            let lost = matches!(done, Err(RasterError::Emblema(emblema::Error::DeviceLost)));
            let rebuilds = self.reconfigured.load(Ordering::Acquire) || self.target.is_none();
            if done.is_ok() || lost || !rebuilds {
                break;
            }
            done = self.build().and_then(|()| self.prepare(scene));
            if commits {
                done = done.and_then(|()| self.commit());
            }
        }
        if done.is_ok() && !commits {
            return done;
        }
        {
            // Asked with the flip held, as a frame is given up on: one given
            // up on since it was committed is late, its redraw asked for.
            let flip = lock_flip(&self.flip);
            self.late = done.is_ok() && flip.given_up || self.again.drawn(done.as_ref().err());
        }
        if self.late {
            return Ok(());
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
    /// frame does that. Nor where the last was not shown.
    fn still_shows(&self) -> bool {
        self.target.is_some() && !self.late && !self.reconfigured.load(Ordering::Acquire)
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
        if !lock_flip(&self.flip).full(self.ahead) {
            return false;
        }
        let mut output = lock(&self.output);
        let events = output.poll_events();
        self.read(&mut output, events)
    }

    fn wait_flip(&mut self, timeout: Duration) {
        if !lock_flip(&self.flip).full(self.ahead) {
            return;
        }
        let nanos = u64::try_from(timeout.as_nanos()).unwrap_or(u64::MAX).max(1);
        let mut output = lock(&self.output);
        match output.wait_for_event(nanos) {
            Ok(events) => {
                self.read(&mut output, events);
            }
            // The frame's commit meets it in a wait of its own; until then,
            // a wait that fails at once is not let spin the loop.
            Err(_) => {
                drop(output);
                std::thread::sleep(timeout);
            }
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
    fn read(&self, output: &mut Output, events: Vec<OutputEvent>) -> bool {
        heard(output, &self.flip, &self.reconfigured, events);
        lock_flip(&self.flip).full(self.ahead) && !self.reconfigured.load(Ordering::Acquire)
    }
}

impl Drop for Scanout {
    /// The ring goes before the images, and both before their context. A
    /// frame in line is given a little time to be shown first.
    fn drop(&mut self) {
        let until = Instant::now() + LAST_SHOWN;
        while !lock_flip(&self.flip).queued.is_empty() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(1));
        }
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
    use super::*;
    use emblema::Error;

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
    fn a_flip_heard_makes_room_for_a_commit() {
        let done = |fb| OutputEvent::FlipComplete { fb: FbHandle(fb) };
        let mut flip = Flip {
            pending: Some(FbHandle(1)),
            ..Flip::default()
        };
        assert!(flip.full(1) && !flip.full(2));
        flip.queued.push_back(Queued {
            request: CommitRequest {
                fb: FbHandle(2),
                in_fence_fd: None,
                allow_modeset: false,
            },
            dropped: false,
        });
        assert!(flip.full(2));
        // Not its flip, nor a flip at all.
        flip.hold(vec![OutputEvent::Reconfigured, done(9)]);
        assert!(flip.full(2));
        flip.hold(vec![done(1)]);
        assert!(flip.pending.is_none() && !flip.full(2));
        assert_eq!(flip.held.len(), 3);
    }

    /// A display whose flips land when told, and what it was given.
    #[derive(Default)]
    struct Told {
        given: Vec<(u64, bool, bool)>,
        flips: Vec<OutputEvent>,
        refuses: bool,
    }

    struct Fake(Arc<Mutex<Told>>);

    impl ScanoutOutput for Fake {
        fn mode(&self) -> Mode {
            Mode {
                extent: emblema::Extent2D::new(4, 4),
                refresh_mhz: 60_000,
            }
        }
        fn supported_formats(&self) -> &[FormatModifierSet] {
            &[]
        }
        fn import_dmabuf(&mut self, _: DmaBufPlanes) -> emblema::Result<FbHandle> {
            Err(Error::Unsupported("none here"))
        }
        fn release_framebuffer(&mut self, _: FbHandle) {}
        fn commit(&mut self, request: CommitRequest) -> emblema::Result<()> {
            let mut told = self.0.lock().unwrap();
            if told.refuses {
                return Err(Error::Unsupported("refused"));
            }
            let fence = request.in_fence_fd.is_some();
            told.given
                .push((request.fb.0, fence, request.allow_modeset));
            Ok(())
        }
        fn poll_events(&mut self) -> Vec<OutputEvent> {
            std::mem::take(&mut self.0.lock().unwrap().flips)
        }
        fn wait_for_event(&mut self, _: u64) -> emblema::Result<Vec<OutputEvent>> {
            Ok(self.poll_events())
        }
    }

    fn in_line(told: &Arc<Mutex<Told>>) -> Shared {
        let output: Output = Box::new(Fake(Arc::clone(told)));
        let output = Arc::new(Mutex::new(output));
        Shared::new(&output, &Arc::default(), &Arc::default(), 2)
    }

    fn request(fb: u64, fence: bool, allow_modeset: bool) -> CommitRequest {
        CommitRequest {
            fb: FbHandle(fb),
            in_fence_fd: fence.then(|| std::fs::File::open("/dev/null").unwrap().into()),
            allow_modeset,
        }
    }

    fn until(what: impl Fn() -> bool) {
        let end = Instant::now() + Duration::from_secs(10);
        while !what() {
            assert!(Instant::now() < end, "in vain");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// A commit in line keeps its fence and its mode through a refusal, a
    /// third is refused, and the ring hears of each once and in order, one
    /// whose framebuffer went among them.
    #[test]
    fn commits_in_line_are_whole_and_told_of_in_order() {
        let done = |fb| OutputEvent::FlipComplete { fb: FbHandle(fb) };
        let told = Arc::new(Mutex::new(Told::default()));
        let mut ring = in_line(&told);
        assert_eq!(ring.commits_ahead(), 2);
        ring.commit(request(1, false, false)).unwrap();
        ring.commit(request(2, true, true)).unwrap();
        assert!(ring.commit(request(3, false, false)).is_err());
        assert_eq!(told.lock().unwrap().given, [(1, false, false)]);
        {
            let mut told = told.lock().unwrap();
            (told.refuses, told.flips) = (true, vec![done(1)]);
        }
        until(|| lock_flip(&ring.flip).refused.is_some());
        told.lock().unwrap().refuses = false;
        until(|| told.lock().unwrap().given.len() == 2);
        assert_eq!(told.lock().unwrap().given[1], (2, true, true));
        ring.commit(request(3, false, false)).unwrap();
        ring.release_framebuffer(FbHandle(3));
        assert_eq!(ring.poll_events(), [done(1)]);
        told.lock().unwrap().flips = vec![done(2)];
        until(|| lock_flip(&ring.flip).held.len() == 2);
        assert_eq!(ring.poll_events(), [done(2), done(3)]);
        assert_eq!(told.lock().unwrap().given.len(), 2);
    }

    /// After a commit is given up on the display is given nothing more, even
    /// if it would take it, and a redraw is asked for.
    #[test]
    fn nothing_is_committed_after_one_given_up_on() {
        let done = |fb| OutputEvent::FlipComplete { fb: FbHandle(fb) };
        let told = Arc::new(Mutex::new(Told::default()));
        let mut ring = in_line(&told);
        let (raster, asked) = mpsc::channel();
        lock_flip(&ring.flip).again.raster.set(raster).unwrap();
        ring.commit(request(1, false, false)).unwrap();
        ring.commit(request(2, false, false)).unwrap();
        {
            let mut told = told.lock().unwrap();
            (told.refuses, told.flips) = (true, vec![done(1)]);
        }
        let work = asked.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(matches!(work, crate::Work::Again));
        assert!(ring.reconfigured.load(Ordering::Acquire));
        told.lock().unwrap().refuses = false;
        assert!(ring.commit(request(3, false, false)).is_err());
        assert_eq!(ring.poll_events(), [done(1), OutputEvent::Reconfigured]);
        assert_eq!(told.lock().unwrap().given.len(), 1);
        assert!(asked.try_recv().is_err(), "asked for once");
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
