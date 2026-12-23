//! The decode threads (decision D5): one worker by default, as the engine's
//! IO runner, or a few ([`Worker::spawn_pool`]) where a page's images would
//! otherwise wait in a row for one core while others idle.
//!
//! A [`Job`] carries encoded bytes and an id; its [`Done`] goes to the sink
//! the worker was made with, on the thread that decoded it. With more than
//! one thread the results come as they finish, not as they were queued:
//! the id says which is which. An animation's frames are the exception,
//! which only the first thread decodes, in the order they were asked for.
//! A large image ([`ALONE_PIXELS`]) is decoded with no other in flight, so
//! that the threads together take no more memory than one large image may. Nothing here knows the
//! VM: the caller keeps whatever the id stands for (a callback, a persistent
//! handle) and resolves it when the result reaches its own thread.
//!
//! Jobs carry a tag, the isolate generation they belong to. [`Worker::retire`]
//! drops every job of a generation not yet started, and the caller drops
//! results it receives for one: so a result is never delivered to an isolate
//! that is gone (brief M3 §15).

use std::collections::VecDeque;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

use crate::{decode, from_raw, Frame, Frames, ImageError, Limits, Raw};

/// What a job's bytes are.
#[derive(Debug, Clone)]
pub enum Source {
    /// An encoded image, its format from its first bytes.
    Encoded,
    /// Pixels, as [`Raw`] lays them out.
    Raw(Raw),
    /// An animation's next frame. The job's bytes, target and limits are
    /// not used: the frames hold their own, and frames are not resized.
    Next(Arc<Mutex<Frames>>),
}

/// One decode.
#[derive(Debug, Clone)]
pub struct Job {
    pub id: u64,
    /// The isolate generation the job is for.
    pub tag: u64,
    pub bytes: Arc<[u8]>,
    pub source: Source,
    pub target: Option<(u32, u32)>,
    /// A float `TargetPixelFormat`'s layout, or `None` for `dontCare`.
    pub layout: Option<crate::Layout>,
    pub limits: Limits,
}

/// A finished job.
#[derive(Debug)]
pub struct Done {
    pub id: u64,
    pub tag: u64,
    pub result: Result<Frame, ImageError>,
}

/// The most threads a worker has, whatever it is asked for: each decode
/// in flight holds its image whole, 15 MiB for a photo of 1800 by 2064.
pub const MAX_THREADS: usize = 8;

/// An image of more pixels than this is decoded with no other decode in
/// flight, as every image was with one thread: 32 MiB as RGBA8, and twice
/// that while it is resized or turned. So several threads take at the
/// most what one large image may, or this much each, whichever is more,
/// and not a large image each.
pub const ALONE_PIXELS: u64 = 8 << 20;

/// The jobs waiting, and what is being decoded.
#[derive(Default)]
struct Waiting {
    /// Each with whether it is decoded alone ([`ALONE_PIXELS`]).
    jobs: VecDeque<(Job, bool)>,
    /// No more will come: the worker is being dropped.
    closed: bool,
    /// Decodes begun and not finished.
    in_flight: usize,
    /// The one in flight is to be alone: nothing else begins.
    alone: bool,
    /// A job to be decoded alone waits for those in flight to finish:
    /// nothing else begins, so that it is not kept waiting by them.
    holding: bool,
}

struct Queue {
    waiting: Mutex<Waiting>,
    more: Condvar,
    /// The threads that started. One until they all have, which is the
    /// first thread taking every job in turn.
    started: AtomicUsize,
}

impl Queue {
    fn waiting(&self) -> std::sync::MutexGuard<'_, Waiting> {
        // A decode's panic is caught outside the lock, which is held only
        // to move a job: nothing is left half done under it.
        self.waiting.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The next job for thread `index`, waited for, and whether it is
    /// decoded alone; `None` once the worker is dropped and nothing of
    /// this thread's is left. [`Queue::finished`] is owed for each.
    ///
    /// An animation's next frame is the first thread's alone, so that two
    /// asked for in a row are decoded in that order. With other threads to
    /// take the rest it takes those first, so that a frame does not wait
    /// behind a photo; alone it takes every job in turn.
    fn take(&self, index: usize) -> Option<(Job, bool)> {
        let mut w = self.waiting();
        loop {
            let frame = |j: &(Job, bool)| matches!(j.0.source, Source::Next(_));
            let at = if w.alone {
                None
            } else if w.holding {
                // The one waited for, by whichever thread comes first: it
                // is never a frame. Retired meanwhile, nothing is.
                let at = w.jobs.iter().position(|j| j.1);
                w.holding = at.is_some();
                at
            } else if index > 0 {
                w.jobs.iter().position(|j| !frame(j))
            } else if self.started.load(Ordering::Acquire) > 1 {
                w.jobs
                    .iter()
                    .position(frame)
                    .or(if w.jobs.is_empty() { None } else { Some(0) })
            } else if w.jobs.is_empty() {
                None
            } else {
                Some(0)
            };
            match at {
                Some(at) if !w.jobs[at].1 || w.in_flight == 0 => {
                    let (job, alone) = w.jobs.remove(at)?;
                    w.in_flight += 1;
                    w.alone = alone;
                    if alone {
                        w.holding = false;
                    }
                    return Some((job, alone));
                }
                // To be alone, with others in flight: they finish first,
                // and nothing behind it is begun meanwhile.
                Some(_) => w.holding = true,
                // What is in flight may be what keeps a job from this
                // thread; with nothing in flight and nothing to take, a
                // closed queue is done with.
                None if w.closed && !w.alone && !w.holding => return None,
                None => {}
            }
            w = self.more.wait(w).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// A job [`Queue::take`] gave is finished, or was dropped unstarted.
    fn finished(&self, alone: bool) {
        let mut w = self.waiting();
        w.in_flight = w.in_flight.saturating_sub(1);
        if alone {
            w.alone = false;
        }
        drop(w);
        // A job waiting to be alone, or one waiting behind it.
        self.more.notify_all();
    }
}

/// Tells the queue a job is finished, however its decode ends.
struct InFlight<'a>(&'a Queue, bool);

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.0.finished(self.1);
    }
}

/// How many pixels `job` decodes to, or is resized to if that is more: 0
/// where its bytes do not say, as an animation's next frame's do not, and
/// those of a format not read, which is refused before anything is
/// allocated.
fn pixels_of(job: &Job) -> u64 {
    let own = match &job.source {
        Source::Encoded => crate::header(&job.bytes)
            .map(|h| u64::from(h.width) * u64::from(h.height))
            .unwrap_or(0),
        Source::Raw(raw) => u64::from(raw.width) * u64::from(raw.height),
        Source::Next(_) => return 0,
    };
    let target = job.target.map_or(0, |(w, h)| u64::from(w) * u64::from(h));
    own.max(target)
}

/// The decode threads. Dropping it lets queued jobs finish and joins them.
pub struct Worker {
    queue: Arc<Queue>,
    threads: Vec<JoinHandle<()>>,
    /// Jobs tagged below this are dropped unstarted.
    live_from: Arc<AtomicU64>,
}

impl Worker {
    /// Starts one thread; each finished job goes to `sink`, there, in the
    /// order the jobs were queued.
    pub fn spawn(sink: impl Fn(Done) + Send + Sync + 'static) -> std::io::Result<Worker> {
        Worker::spawn_pool(1, sink)
    }

    /// Starts `threads` threads, at least one and at most [`MAX_THREADS`];
    /// each finished job goes to `sink` on the thread that decoded it, so
    /// `sink` may be called from several at once. As many decodes are in
    /// flight as there are threads, each holding its image whole, and an
    /// image over [`ALONE_PIXELS`] is decoded with no other in flight: so
    /// the count times that bounds the memory a page's images take while
    /// they load, where one image's own is not more.
    ///
    /// If a thread after the first cannot be started the worker has those
    /// that could; only none at all is an error.
    pub fn spawn_pool(
        threads: usize,
        sink: impl Fn(Done) + Send + Sync + 'static,
    ) -> std::io::Result<Worker> {
        let threads = threads.clamp(1, MAX_THREADS);
        let queue = Arc::new(Queue {
            waiting: Mutex::default(),
            more: Condvar::new(),
            started: AtomicUsize::new(1),
        });
        let live_from = Arc::new(AtomicU64::new(0));
        let sink = Arc::new(sink);
        let mut started = Vec::with_capacity(threads);
        for index in 0..threads {
            let (queue, live, sink) = (
                Arc::clone(&queue),
                Arc::clone(&live_from),
                Arc::clone(&sink),
            );
            let name = if index == 0 {
                "fl-image".to_owned()
            } else {
                format!("fl-image-{index}")
            };
            let thread = std::thread::Builder::new().name(name).spawn(move || {
                while let Some((job, alone)) = queue.take(index) {
                    let _in_flight = InFlight(&queue, alone);
                    if job.tag < live.load(Ordering::Acquire) {
                        continue;
                    }
                    run(job, &*sink);
                }
            });
            match thread {
                Ok(thread) => started.push(thread),
                // The first takes every kind of job, so with it the
                // worker is whole, if slower than asked.
                Err(_) if index > 0 => break,
                Err(e) => return Err(e),
            }
        }
        queue.started.store(started.len(), Ordering::Release);
        Ok(Worker {
            queue,
            threads: started,
            live_from,
        })
    }

    /// How many threads decode.
    pub fn threads(&self) -> usize {
        self.threads.len()
    }

    /// Queues `job`. False if the worker is being dropped.
    ///
    /// Reads the image's size from its header, here, on the caller's
    /// thread: what says whether it is decoded alone.
    pub fn submit(&self, job: Job) -> bool {
        let alone = pixels_of(&job) > ALONE_PIXELS;
        let mut w = self.queue.waiting();
        if w.closed {
            return false;
        }
        w.jobs.push_back((job, alone));
        drop(w);
        // All of them: which may take it depends on what it is.
        self.queue.more.notify_all();
        true
    }

    /// Drops, unstarted and unanswered, every queued job tagged `tag` or
    /// lower. A job already decoding still finishes; its result carries the
    /// tag, for the caller to drop.
    pub fn retire(&self, tag: u64) {
        let live = tag.saturating_add(1);
        self.live_from.fetch_max(live, Ordering::AcqRel);
        // Their bytes go now, not when a thread comes to each, and not
        // under the lock.
        let mut w = self.queue.waiting();
        let (kept, retired): (VecDeque<_>, VecDeque<_>) = std::mem::take(&mut w.jobs)
            .into_iter()
            .partition(|j| j.0.tag >= live);
        w.jobs = kept;
        drop(w);
        drop(retired);
        // One waited for may be among them.
        self.queue.more.notify_all();
    }
}

/// Decodes `job` and gives the result to `sink`, a panic of either caught.
fn run(job: Job, sink: &(impl Fn(Done) + ?Sized)) {
    let result = catch_unwind(AssertUnwindSafe(|| match &job.source {
        Source::Encoded => decode(&job.bytes, job.target, &job.limits),
        Source::Raw(raw) => from_raw(&job.bytes, raw, job.target, &job.limits),
        Source::Next(frames) => {
            let mut f = frames.lock().unwrap_or_else(|e| {
                // A panic mid-frame left the decoder there.
                frames.clear_poison();
                let mut f = e.into_inner();
                f.restart();
                f
            });
            f.next_frame()
        }
    }))
    .map(|r| r.and_then(|f| crate::converted(f, job.layout)))
    .unwrap_or_else(|p| {
        let why = p
            .downcast_ref::<&str>()
            .map(|s| (*s).to_owned())
            .or_else(|| p.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "a panic".to_owned());
        Err(ImageError::Decode(format!("the decoder failed: {why}")))
    });
    // The bytes are the caller's; this job's share goes now, not when the
    // next job replaces it.
    let (id, tag) = (job.id, job.tag);
    drop(job);
    // A panicking sink must not end the thread for every job after it.
    let _ = catch_unwind(AssertUnwindSafe(|| sink(Done { id, tag, result })));
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.queue.waiting().closed = true;
        self.queue.more.notify_all();
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}
