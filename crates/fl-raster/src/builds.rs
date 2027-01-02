//! Flutter GPU pipelines built on threads of their own.
//!
//! A driver compiles a pipeline's shaders when the pipeline is made, and
//! on a Pi 5 one of flutter_scene's takes it two and a half minutes (#243).
//! Made on the raster thread, nothing else is drawn meanwhile. Here the
//! work is handed to another thread and its result collected, and the
//! raster thread waits for neither.
//!
//! The canvas's own are a part of a second each on some drivers, and a frame
//! needs them: [`missing`] builds those it lacks at the same time, and waits.

use std::collections::VecDeque;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

use emblema::vulkan::gpu::{BuiltPipeline, PipelineJob};
use emblema::{Context, PixelFormat, Recording};
use fl_ui::gpu::Building;

/// How many are built at once. On a Pi 5's four cores, 35 pipelines of
/// flutter_scene's took 483 s one at a time, 302 s two at a time and 287 s
/// four at a time: the few large ones slow each other down, and the board
/// runs hot. Two leave the rest for drawing.
pub(crate) const AT_ONCE: usize = 2;

/// How many threads a frame's own pipelines are built on, the raster thread
/// among them, which has nothing to do until they are there. On an i.MX 8M
/// Plus's four cores one pipeline takes about 470 ms, and four at once 525.
const FOR_A_FRAME: usize = 4;

#[cfg(test)]
thread_local! {
    /// A test's: how many [`missing`] built for this thread's frames.
    pub(crate) static TOGETHER: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Builds the pipelines that drawing `recording` into a target of `format`
/// would, at the same time, where drawing it builds one after another. Back
/// when all are there.
///
/// Called before every frame and snapshot: a first page is not the only one
/// that needs several. Nothing is done where one or none is missing, as the draw builds
/// that as fast, nor where the context or the recording is refused, which the
/// draw says better. One that cannot be built is left for the draw too.
pub(crate) fn missing(ctx: &mut Context, format: PixelFormat, recording: &Recording) {
    let Ok(jobs) = ctx.recording_jobs(format, recording) else {
        return;
    };
    if jobs.len() < 2 {
        return;
    }
    let cores = std::thread::available_parallelism().map_or(1, usize::from);
    let threads = jobs.len().min(FOR_A_FRAME).min(cores);
    let built = Mutex::new(Vec::with_capacity(jobs.len()));
    let jobs = Mutex::new(jobs.into_iter());
    let work = || loop {
        let next = jobs.lock().unwrap_or_else(|e| e.into_inner()).next();
        let Some(job) = next else {
            break;
        };
        let pipeline = job.run();
        built
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(pipeline);
    };
    std::thread::scope(|scope| {
        for _ in 1..threads {
            // On a system that gives no thread this one builds them all.
            let _ = std::thread::Builder::new()
                .name("fl-pipelines".into())
                .spawn_scoped(scope, work);
        }
        work();
    });
    for pipeline in built.into_inner().unwrap_or_else(|e| e.into_inner()) {
        let _ = ctx.keep_prepared(pipeline);
        #[cfg(test)]
        TOGETHER.set(TOGETHER.get() + 1);
    }
}

/// What is to be built, by the name it is asked for under. `None` for its
/// result when the thread building it ended without one.
type Result<K> = (K, Option<BuiltPipeline>);

struct Jobs<K> {
    /// `Building` goes last, once nothing of the job is left.
    waiting: VecDeque<(K, PipelineJob, Building)>,
    /// No more is to be begun: its owner has gone.
    closed: bool,
    /// A test's: nothing is begun while it is set.
    #[cfg(test)]
    frozen: bool,
}

struct Shared<K> {
    jobs: Mutex<Jobs<K>>,
    changed: Condvar,
}

impl<K> Shared<K> {
    fn jobs(&self) -> MutexGuard<'_, Jobs<K>> {
        self.jobs.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Up to [`AT_ONCE`] threads, made as they are first needed.
///
/// Dropped, it waits for nothing: what was not begun is let go of, and a
/// build under way goes on to its end, since a driver cannot be
/// interrupted, and is then destroyed. [`fl_ui::gpu::building`] says
/// whether there is one, which a process must know before it ends.
pub(crate) struct Builds<K: Send + 'static> {
    shared: Arc<Shared<K>>,
    threads: usize,
    built: Receiver<Result<K>>,
    tell: Sender<Result<K>>,
}

impl<K: Send + 'static> Default for Builds<K> {
    fn default() -> Self {
        let (tell, built) = mpsc::channel();
        Self {
            shared: Arc::new(Shared {
                jobs: Mutex::new(Jobs {
                    waiting: VecDeque::new(),
                    closed: false,
                    #[cfg(test)]
                    frozen: false,
                }),
                changed: Condvar::new(),
            }),
            threads: 0,
            built,
            tell,
        }
    }
}

impl<K: Send + 'static> Drop for Builds<K> {
    fn drop(&mut self) {
        let waiting = {
            let mut jobs = self.shared.jobs();
            jobs.closed = true;
            std::mem::take(&mut jobs.waiting)
        };
        self.shared.changed.notify_all();
        drop(waiting);
    }
}

/// Tells of a build whatever becomes of it, so that nothing waits for one
/// whose thread has ended.
struct Answer<K: Send + 'static> {
    key: Option<K>,
    tell: Sender<Result<K>>,
}

impl<K: Send + 'static> Answer<K> {
    fn built(mut self, built: BuiltPipeline) {
        if let Some(key) = self.key.take() {
            // To no one, it is destroyed here.
            let _ = self.tell.send((key, Some(built)));
        }
    }
}

impl<K: Send + 'static> Drop for Answer<K> {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            let _ = self.tell.send((key, None));
        }
    }
}

fn run<K: Send + 'static>(key: K, job: PipelineJob, tell: &Sender<Result<K>>) {
    let answer = Answer {
        key: Some(key),
        tell: tell.clone(),
    };
    // One that panics is said to have failed, and the thread goes on: with
    // none left, what is asked for after it would wait for ever.
    if let Ok(built) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job.run())) {
        answer.built(built);
    }
}

fn work<K: Send + 'static>(shared: &Shared<K>, tell: &Sender<Result<K>>) {
    loop {
        let mut jobs = shared.jobs();
        let (key, job, building) = loop {
            if jobs.closed {
                return;
            }
            #[cfg(test)]
            let frozen = jobs.frozen;
            #[cfg(not(test))]
            let frozen = false;
            if !frozen {
                if let Some(next) = jobs.waiting.pop_front() {
                    break next;
                }
            }
            jobs = shared.changed.wait(jobs).unwrap_or_else(|e| e.into_inner());
        };
        drop(jobs);
        run(key, job, tell);
        // Not before what was built is the context's, or is gone.
        drop(building);
    }
}

impl<K: Send + 'static> Builds<K> {
    /// Has `job` built, after those asked for before it. Its result comes
    /// from [`Self::take`] under `key`. On a system that gives no thread it
    /// is built here.
    pub(crate) fn begin(&mut self, key: K, job: PipelineJob) {
        if self.threads < AT_ONCE {
            let shared = Arc::clone(&self.shared);
            let tell = self.tell.clone();
            let spawned = std::thread::Builder::new()
                .name("fl-pipelines".into())
                .spawn(move || work(&shared, &tell));
            // Not joined: it may be in the driver for minutes.
            self.threads += usize::from(spawned.is_ok());
        }
        if self.threads == 0 {
            run(key, job, &self.tell);
            return;
        }
        self.shared
            .jobs()
            .waiting
            .push_back((key, job, Building::begin()));
        self.shared.changed.notify_one();
    }

    /// Lets go of those not begun whose key is `unwanted`, whose results
    /// never come.
    pub(crate) fn forget(&mut self, unwanted: impl Fn(&K) -> bool) {
        let mut gone = Vec::new();
        let mut jobs = self.shared.jobs();
        for job in std::mem::take(&mut jobs.waiting) {
            if unwanted(&job.0) {
                gone.push(job);
            } else {
                jobs.waiting.push_back(job);
            }
        }
        drop(jobs);
        // Not under the lock: each destroys what it holds.
        drop(gone);
    }

    /// One that is built, waiting up to `timeout` for it.
    pub(crate) fn take(&self, timeout: Duration) -> Option<Result<K>> {
        if timeout.is_zero() {
            self.built.try_recv().ok()
        } else {
            self.built.recv_timeout(timeout).ok()
        }
    }

    /// A test's: how many no thread has begun.
    #[cfg(test)]
    pub(crate) fn waiting(&self) -> usize {
        self.shared.jobs().waiting.len()
    }

    /// A test's: from here nothing is begun, or is again.
    #[cfg(test)]
    pub(crate) fn freeze(&self, frozen: bool) {
        self.shared.jobs().frozen = frozen;
        self.shared.changed.notify_all();
    }
}
