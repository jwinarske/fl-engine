//! `fl-dart`: run a Dart program in a Rust-hosted VM.
//!
//! ```text
//! fl-dart run hello.dill [args...]       # JIT, dev hosts (--features jit)
//! fl-dart run-aot hello.aot [args...]    # precompiled runtime, every target
//! fl-dart run-app libapp.so [WxH[@dpr]] [--assets DIR] [--png out.png] [--frames-dir DIR] [--ops] [--frame-lines] [--natives] [--styles] [--font FAMILY=PATH]... [--message CHANNEL[=TEXT]]... [--input SCRIPT] [--keymap LAYOUT[:VARIANT]] [--compose LOCALE] [--frames N] [--hz H] [--times] [--record-gpu-pipelines FILE] [--open-urls] [--io-concurrency N] [--decode-threads N] [--old-gen-mib N] [--low-memory N] [--kms [--lease [--lease-device NODE] | --lease-manager NAME] [--connector NAME] [--mode WxH[@HZ]] [--capture out.png]] [--window [--shell auto|xdg|agl|ivi|simple] [--shell-role ROLE] [--activation-area X,Y,WxH] [--ivi-surface ID] [--fullscreen] [--output NAME] [--app-id ID]]
//!                                       # a Flutter app, through dart:ui (M2);
//!                                       # JIT takes the app's kernel instead
//! fl-dart app-cycle libapp.so <n> [run-app options]
//!                                       # leak harness: n app lifecycles
//! fl-dart cycle <program> <n>            # leak harness: n isolate lifecycles
//! fl-dart prepare [--assets DIR [--gpu-pipelines FILE]] # build pipelines ahead of any app,
//!                                       # and a bundle's fragment programs'
//! ```
//!
//! Exit codes follow the standalone `dart` tool: 0 on success, 254 when the
//! program cannot be loaded, 255 when it throws or the VM fails. An app that
//! throws goes on, as on the stock engine: 255 at its end with no display,
//! unless its `PlatformDispatcher.onError` handled it, and 0 on one.

#[cfg(target_os = "macos")]
mod app_bundle;
mod ffi;
#[cfg(feature = "kms")]
mod lease;
#[cfg(target_os = "linux")]
mod pressure;
#[cfg(windows)]
mod process;
#[cfg(target_os = "macos")]
#[path = "process_macos.rs"]
mod process;
mod stop;
#[cfg(all(
    feature = "window",
    any(
        windows,
        target_os = "linux",
        all(target_os = "macos", target_arch = "aarch64")
    )
))]
mod window;
#[cfg(all(feature = "window", target_os = "macos", target_arch = "aarch64"))]
mod window_input;
#[cfg(all(feature = "window", target_os = "linux"))]
mod window_seat;

use std::process::ExitCode;

use fl_dart_vm::{DartError, IsolateConfig, Vm, VmConfig};

const EXIT_COMPILE: u8 = 254;
const EXIT_ERROR: u8 = 255;
const EXIT_OK: u8 = 0;

fn main() -> ExitCode {
    // AppKit's windows are the main thread's, and every other run is as it
    // is anywhere: on this thread.
    #[cfg(all(feature = "window", target_os = "macos", target_arch = "aarch64"))]
    let code = if asks_for_a_window() {
        window::beside_main(command, EXIT_ERROR)
    } else {
        command()
    };
    #[cfg(not(all(feature = "window", target_os = "macos", target_arch = "aarch64")))]
    let code = command();
    // A driver still compiling a pipeline of an application's cannot be
    // interrupted, and takes minutes over a large one. Its exit handlers,
    // which a return from here runs, would run under it: they are passed
    // over, and the system takes back what the process has. The same for a
    // VM whose cleanup waits for a thread that does not return.
    if fl_ui::gpu::building() > 0 || CLEANING_UP.load(std::sync::atomic::Ordering::SeqCst) {
        use std::io::Write;
        // The C library's, on Windows too.
        extern "C" {
            fn _exit(code: std::ffi::c_int) -> !;
        }
        let _ = std::io::stdout().flush();
        let _ = std::io::stderr().flush();
        // SAFETY: it ends the process and does nothing else.
        unsafe { _exit(code.into()) }
    }
    ExitCode::from(code)
}

/// Whether the command is an app's given `--window`.
#[cfg(all(feature = "window", target_os = "macos", target_arch = "aarch64"))]
fn asks_for_a_window() -> bool {
    let args = arguments();
    matches!(
        args.first().map(String::as_str),
        Some("run-app" | "app-cycle")
    ) && args.iter().any(|a| a == "--window")
}

/// What the command line gives, or for a macOS app bundle the system opened,
/// which is given nothing, its app's run in a window.
fn arguments() -> Vec<String> {
    #[cfg(target_os = "macos")]
    if let Some(app) = app_bundle::opened() {
        return vec!["run-app".into(), app.into(), "--window".into()];
    }
    std::env::args().skip(1).collect()
}

fn command() -> u8 {
    // Touch the table so it is not discarded with the functions it holds.
    std::hint::black_box(&ffi::KEEP);

    let args = arguments();
    if args.first().map(String::as_str) == Some("prepare") {
        return match args.as_slice() {
            [_] => prepare(None, None),
            [_, flag, dir] if flag == "--assets" => prepare(Some(std::path::Path::new(dir)), None),
            [_, flag, dir, gpu, file] if flag == "--assets" && gpu == "--gpu-pipelines" => prepare(
                Some(std::path::Path::new(dir)),
                Some(std::path::Path::new(file)),
            ),
            _ => usage(),
        };
    }
    let (cmd, path, rest) = match args.as_slice() {
        [cmd, path, rest @ ..] => (cmd.as_str(), path.as_str(), rest),
        _ => return usage(),
    };
    let rest: Vec<&str> = rest.iter().map(String::as_str).collect();
    let result = match cmd {
        #[cfg(feature = "jit")]
        "run" => run_kernel(path, &rest),
        #[cfg(feature = "aot")]
        "run-aot" => run_aot(path, &rest),
        "run-app" => match app_args(&rest) {
            Some(app) => run_app(path, app),
            None => return usage(),
        },
        "app-cycle" => match (
            rest.first().and_then(|n| n.parse().ok()),
            app_args(rest.get(1..).unwrap_or_default()),
        ) {
            (Some(n), Some(app)) => app_cycle(path, n, app),
            _ => return usage(),
        },
        "cycle" => match rest.first().and_then(|n| n.parse().ok()) {
            Some(n) => cycle(path, n),
            None => return usage(),
        },
        _ => return usage(),
    };
    match result {
        Ok(()) => EXIT_OK,
        Err(e) => {
            eprintln!("fl-dart: {e}");
            match e {
                Failure::Dart(
                    DartError::Compilation(_) | DartError::SnapshotVersionMismatch { .. },
                ) => EXIT_COMPILE,
                _ => EXIT_ERROR,
            }
        }
    }
}

/// `prepare`: builds the pipelines a first frame needs, then exits. On a
/// Pi 5 with Mesa's shader cache empty that is 3.6 s, paid inside an app's
/// first frame otherwise; run once when a board image is built or on its
/// first boot, it fills the cache, and every app after starts from it
/// (m3-status.md, first-use compiles). On a VisionFive 2, whose driver
/// keeps nothing and compiles for each format, 13.9 s for what an app's
/// first frames draw with, kept in the pipelines file (m4-status.md).
///
/// With `--assets`, an app's bundle: each fragment program in it is loaded
/// and drawn once, so the pipeline its first draw would build is built here
/// (the FragmentProgram plan's step 5). A program that does not load is
/// named and left for the app to report.
///
/// With `--gpu-pipelines` too, a file `run-app --record-gpu-pipelines`
/// wrote: each Flutter GPU pipeline in it is built, of the bundle's shaders.
/// The shaders alone do not say what to build, since an app pairs them, and
/// sets what they are drawn with, as it runs; so a run says it, on any
/// machine that draws the app, and this builds it on the one that is slow
/// to. On a Pi 5 flutter_scene's larger materials are a minute to two and a
/// half each, and what they draw is missing meanwhile otherwise. One that
/// cannot be built here is named and left; none that can is a failure.
fn prepare(assets: Option<&std::path::Path>, recipes: Option<&std::path::Path>) -> u8 {
    let started = std::time::Instant::now();
    let listed = recipes.is_some();
    let recipes = match recipes.map(read_recipes).transpose() {
        Ok(recipes) => recipes.unwrap_or_default(),
        Err(e) => {
            eprintln!("fl-dart: prepare: {e}");
            return EXIT_ERROR;
        }
    };
    let mut shaders = fl_ui::gpu::recipe::Shaders::new();
    let programs = match assets.map(fl_assets::Bundle::open).transpose() {
        Ok(Some(bundle)) => {
            let keys = bundle.runtime_stages();
            if !recipes.is_empty() {
                for key in bundle.shader_bundles() {
                    let added = bundle
                        .load(&key)
                        .map_err(|e| e.to_string())
                        .and_then(|b| fl_ui::gpu::recipe::add_bundle(&mut shaders, &recipes, &b));
                    if let Err(e) = added {
                        eprintln!("fl-dart: prepare: {key}: {e}");
                    }
                }
            }
            fl_ui::set_asset_bundle(Some(std::sync::Arc::new(bundle)));
            let loaded: Vec<_> = keys
                .iter()
                .filter_map(|key| match fl_ui::load_fragment_program(key) {
                    Ok(p) => Some(p),
                    Err(e) => {
                        eprintln!("fl-dart: prepare: {e}");
                        None
                    }
                })
                .collect();
            fl_ui::set_asset_bundle(None);
            loaded
        }
        Ok(None) => Vec::new(),
        Err(e) => {
            eprintln!("fl-dart: prepare: assets: {e}");
            return EXIT_ERROR;
        }
    };
    let made = fl_raster::Offscreen::new(1, 1).and_then(|mut t| {
        if let Some(path) = fl_raster::compiled::default_path() {
            t.keep_pipelines(path);
        }
        t.prepare()?;
        let drawn = t.prepare_programs(&programs)?;
        let built = t.prepare_gpu(&recipes, &shaders, &mut |why| {
            eprintln!("fl-dart: prepare: {why}");
        });
        Ok((drawn, built))
    });
    match made {
        Ok((drawn, built)) => {
            if assets.is_some() {
                let gpu = if listed {
                    format!(", {built} of {} Flutter GPU pipeline(s)", recipes.len())
                } else {
                    String::new()
                };
                println!(
                    "prepared in {} ms, {drawn} fragment program(s){gpu}",
                    started.elapsed().as_millis()
                );
            } else {
                println!("prepared in {} ms", started.elapsed().as_millis());
            }
            // Some may be for what this device has not got. None is a file
            // of another app's or another build's, or of a run that drew
            // nothing with Flutter GPU.
            if listed && built == 0 {
                return EXIT_ERROR;
            }
            EXIT_OK
        }
        Err(e) => {
            eprintln!("fl-dart: prepare: {e}");
            EXIT_ERROR
        }
    }
}

/// The Flutter GPU pipelines in the file at `path`, which is of a size
/// such a file could be.
fn read_recipes(path: &std::path::Path) -> Result<Vec<fl_ui::gpu::recipe::Recipe>, String> {
    const LIMIT: u64 = 16 << 20;
    let bytes = fl_assets::read_file(path, LIMIT).map_err(|e| e.to_string())?;
    std::str::from_utf8(&bytes)
        .map_err(|_| "it is not text".to_owned())
        .and_then(fl_ui::gpu::recipe::parse)
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// `--record-gpu-pipelines`: what the file at `path` has already, if there
/// is one, and nothing where there is none. Read before the app runs, so a
/// file that is something else stops the run and is not written over.
fn recorded_recipes(path: &std::path::Path) -> Result<Vec<String>, String> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let recipes = read_recipes(path)?;
    Ok(recipes.iter().map(|r| r.line()).collect())
}

/// Writes `known` and `drawn` to `path`, each pipeline once and in order, by
/// a file beside it renamed over it. How many it has.
fn write_recipes(
    path: &std::path::Path,
    known: &[String],
    drawn: &[String],
) -> std::io::Result<usize> {
    let all: std::collections::BTreeSet<&str> =
        known.iter().chain(drawn).map(String::as_str).collect();
    let count = all.len();
    if count > fl_ui::gpu::recipe::MAX_RECIPES {
        return Err(std::io::Error::other(format!(
            "{count} pipelines, and such a file has {} at most",
            fl_ui::gpu::recipe::MAX_RECIPES
        )));
    }
    // A link to a file is written through, and not over.
    let path = &std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    let mut beside = path.as_os_str().to_owned();
    beside.push(format!(".{}.new", std::process::id()));
    let beside = std::path::PathBuf::from(beside);
    std::fs::write(&beside, fl_ui::gpu::recipe::file(all))
        .and_then(|()| std::fs::rename(&beside, path))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&beside);
        })?;
    Ok(count)
}

fn usage() -> u8 {
    let modes = if cfg!(feature = "jit") {
        "run <file.dill>"
    } else {
        "run-aot <file.aot>"
    };
    let prog = if cfg!(feature = "jit") {
        "file.dill"
    } else {
        "file.aot"
    };
    eprintln!("usage: fl-dart {modes} [args...]\n       fl-dart cycle <{prog}> <n>");
    let app = if cfg!(feature = "jit") {
        "app.dill"
    } else {
        "libapp.so"
    };
    eprintln!(
        "       fl-dart run-app <{app}> [WxH[@dpr]] [--assets DIR] [--png out.png] [--frames-dir DIR] [--ops] [--frame-lines] [--natives] [--styles] [--font FAMILY=PATH]... [--message CHANNEL[=TEXT]]... [--input SCRIPT] [--keymap LAYOUT[:VARIANT]] [--compose LOCALE] [--frames N] [--hz H] [--times] [--record-gpu-pipelines FILE] [--open-urls] [--io-concurrency N] [--decode-threads N] [--old-gen-mib N] [--low-memory N] [--kms [--lease [--lease-device NODE] | --lease-manager NAME] [--connector NAME] [--mode WxH[@HZ]] [--capture out.png]] [--window [--shell auto|xdg|agl|ivi|simple] [--shell-role ROLE] [--activation-area X,Y,WxH] [--ivi-surface ID] [--fullscreen] [--output NAME] [--app-id ID]]\n       fl-dart app-cycle <{app}> <n> [run-app options]\n       fl-dart prepare [--assets DIR [--gpu-pipelines FILE]]"
    );
    64
}

#[derive(Debug)]
enum Failure {
    Dart(DartError),
    Other(String),
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Failure::Dart(e) => e.fmt(f),
            Failure::Other(s) => f.write_str(s),
        }
    }
}

impl From<DartError> for Failure {
    fn from(e: DartError) -> Self {
        Failure::Dart(e)
    }
}

/// The VM, checked against the version the bindings and snapshots assume.
/// A VM that is not the pinned one is refused before anything is loaded into
/// it; this is the run-time half of the build script's VERSION check.
/// The VM, dart:io's blocking calls limited to `io_concurrency` at once, or
/// to [`fl_dart_vm::default_io_concurrency`] with `None`, and its heap's
/// old generation to `old_gen_mib` MiB, or to nothing with `None`: the
/// VM's own `--old_gen_heap_size`, past which an allocation is an
/// `OutOfMemoryError` and not the system's memory gone.
fn start_vm(io_concurrency: Option<usize>, old_gen_mib: Option<u32>) -> Result<Vm, Failure> {
    let cfg = VmConfig {
        io_concurrency,
        flags: old_gen_mib
            .map(|mib| format!("--old_gen_heap_size={mib}"))
            .into_iter()
            .collect(),
    };
    let vm = Vm::init(cfg).map_err(|e| Failure::Other(e.to_string()))?;
    let v = vm.version_string();
    let pinned = fl_dart_vm::sys::DART_SDK_VERSION;
    if v.split_whitespace().next() != Some(pinned) {
        return Err(Failure::Dart(DartError::SnapshotVersionMismatch {
            expected: format!("Dart {pinned}"),
            found: format!("linked VM {v}"),
        }));
    }
    Ok(vm)
}

/// An app's VM, cleaned up when dropped for as long as [`CLEANUP_LIMIT`].
struct AppVm(Option<Vm>);

/// How long an app's end waits for the VM's worker threads. What one is
/// writing is written, and one looking up a name with no network, which held
/// the exit for 15 seconds, is left.
const CLEANUP_LIMIT: std::time::Duration = std::time::Duration::from_secs(2);

/// The VM's cleanup is still waiting, on a thread of its own.
static CLEANING_UP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

impl std::ops::Deref for AppVm {
    type Target = Vm;
    fn deref(&self) -> &Vm {
        self.0.as_ref().expect("taken only when dropped")
    }
}

impl Drop for AppVm {
    fn drop(&mut self) {
        if let Some(vm) = self.0.take() {
            if !vm.clean_up_within(CLEANUP_LIMIT) {
                // What it was writing, if it was, is cut short.
                eprintln!(
                    "fl-dart: a thread of the Dart VM's did not return in {} s, and was left",
                    CLEANUP_LIMIT.as_secs()
                );
                CLEANING_UP.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
    }
}

#[cfg(feature = "jit")]
fn run_kernel(path: &str, args: &[&str]) -> Result<(), Failure> {
    let dill = std::fs::read(path).map_err(|e| Failure::Other(format!("{path}: {e}")))?;
    let vm = start_vm(None, None)?;
    // Dropped before `vm`: no poster is in the VM when it is cleaned up.
    let _posters = ffi::Posters;
    let mut isolate = vm.isolate_from_kernel(&dill, config(path))?;
    run_main(&mut isolate, args)?;
    isolate.shutdown();
    Ok(())
}

#[cfg(feature = "aot")]
fn run_aot(path: &str, args: &[&str]) -> Result<(), Failure> {
    let snapshot = std::sync::Arc::new(fl_dart_vm::AotSnapshot::open(path.as_ref())?);
    let vm = start_vm(None, None)?;
    // Dropped before `vm`: no poster is in the VM when it is cleaned up.
    let _posters = ffi::Posters;
    let mut isolate = vm.isolate_from_aot(&snapshot, config(path))?;
    run_main(&mut isolate, args)?;
    isolate.shutdown();
    Ok(())
}

/// A Flutter app's `libapp.so`, with dart:ui's natives, run on fl-shell's
/// frame loop until it has nothing left to do, or until it has rendered
/// `--frames`. Each frame is a line on stdout, on a display or in a window
/// only if asked for; an app that renders none is an error. With `--png`, every frame is drawn by emblema offscreen on
/// the raster thread and the last one written there. With frames begun at
/// vsync, a `vsync:` line reports their spacing.
fn run_app(path: &str, mut app: AppArgs) -> Result<(), Failure> {
    let program = load_app(path)?;
    let native_assets = set_assets(path, &app)?;
    fl_ui::set_style_report(app.styles);
    if let Some(threads) = app.decode_threads {
        fl_ui::set_decode_threads(threads);
    }
    let vm = AppVm(Some(start_vm(app.io_concurrency, app.old_gen_mib)?));
    // Dropped before `vm`: no poster is in the VM when it is cleaned up.
    let _posters = ffi::Posters;
    let (raster, screen) = raster_for(path, &mut app)?;
    let run = match app_once(
        &vm,
        &program,
        path,
        &native_assets,
        &app,
        raster.as_ref(),
        true,
    ) {
        Ok(run) => run,
        Err(e) => return Err(finish_failed(raster, &app, e)),
    };
    if let Some(line) = vsync_line(&run.report.frame_times_us) {
        println!("{line}");
    }
    // `SystemNavigator.pop`, or an exit the app did not cancel.
    if run.report.exited && !fl_ui::gpu::is_lost() {
        println!("exited: the app asked to leave");
    }
    let _stop = stop::while_finishing();
    if let Some(screen) = &screen {
        if let Some(r) = raster.as_ref() {
            r.wait_drawn();
        }
        println!("{}", screen.line());
    }
    // A script's input, or with `--kms` the seat's devices'.
    if app.input.is_some() || app.kms {
        println!(
            "{}",
            input_line(&run.report.input_latency_us, run.input_dropped)
        );
        if run.keys.events > 0 {
            println!("{}", keys_line(run.keys));
        }
    }
    if app.natives {
        println!("natives: {}", fl_ui::resolved().join(","));
    }
    let times = app.times;
    let rastered = finish_raster(raster, &app)?;
    if times {
        println!("{}", build_line(&run.builds_us, run.report.frames_held));
        if rastered.frames > 0 {
            println!("{}", raster_line(&rastered));
            println!("{}", memory_line(&rastered));
            println!(
                "fills: hits={} misses={} evictions={} kept_kib={}",
                rastered.fill_hits,
                rastered.fill_misses,
                rastered.fill_evictions,
                rastered.fill_kept_bytes.div_ceil(1024)
            );
        }
    }
    report_unresolved();
    uncaught(path, &app, run.report.uncaught)
}

/// The exceptions an app with no frame to show for them is given, at least,
/// where `--frames` would have it run on.
const UNCAUGHT_LIMIT: u64 = 100;

/// The failure of a run that left exceptions uncaught. On a display the app
/// was kept going for who looks at it, and that is no failure of the run's; a
/// run with none is asked whether the app works.
fn uncaught(path: &str, app: &AppArgs, count: u64) -> Result<(), Failure> {
    if count == 0 || app.window || app.kms {
        return Ok(());
    }
    Err(Failure::Other(format!(
        "{path}: {count} exception(s) left uncaught"
    )))
}

/// The dart:ui natives the app called that fl-engine does not have, on
/// stderr in one line the app lane looks for. Each was also said as it was
/// first called; this is the list at the end, after the framework's own
/// reports of the exceptions they threw.
fn report_unresolved() {
    let missed = fl_ui::unresolved();
    if !missed.is_empty() {
        eprintln!("fl-dart: unresolved dart:ui natives: {}", missed.join(","));
    }
}

/// The L5 harness for apps: `n` start-and-stop cycles of one app in one VM,
/// each run as `run-app` runs it (to its end, or to `--frames`), quietly.
/// Reports what `cycle` reports, and the frames rendered in all. With
/// `--png` one raster thread draws every cycle's frames, so the raster side
/// churns too; it is made once, as a device is.
fn app_cycle(path: &str, n: u32, mut app: AppArgs) -> Result<(), Failure> {
    let program = load_app(path)?;
    if let Some(threads) = app.decode_threads {
        fl_ui::set_decode_threads(threads);
    }
    let vm = start_vm(app.io_concurrency, app.old_gen_mib)?;
    // Dropped before `vm`: no poster is in the VM when it is cleaned up.
    let _posters = ffi::Posters;
    let (raster, _screen) = raster_for(path, &mut app)?;
    // Sampled as `cycle` samples: after the first cycle, after each tenth,
    // and at the end.
    let tenth = (n / 10).max(1);
    let (mut warm, mut mid, mut frames) = (None, None, 0u64);
    let mut builds: Vec<u64> = Vec::new();
    // What `--input` did, over every cycle.
    let mut latency: Vec<u64> = Vec::new();
    let (mut input_frames, mut dropped) = (0u64, 0u64);
    let mut keys = fl_shell::KeyCounts::default();
    let mut tenths = Vec::with_capacity(10);
    let mut kinds = Vec::with_capacity(10);
    let mut threads = Vec::with_capacity(10);
    let mut warm_threads = 0;
    let mut faces = Vec::with_capacity(10);
    let mut atlas = Vec::with_capacity(10);
    let (mut device_low_kb, mut device_kb, mut host_kb) = (
        Vec::with_capacity(10),
        Vec::with_capacity(10),
        Vec::with_capacity(10),
    );
    let mut gpu_live = Vec::with_capacity(10);
    let mut reserved_kb = Vec::with_capacity(10);
    // RSS and, on Windows, private commit at READINGS points, the tenths'
    // ends among them: a trend over 40 readings is moved less by a swing
    // that comes and goes than one over ten (#419).
    let mut readings = Vec::with_capacity(READINGS as usize);
    let mut private_readings = Vec::with_capacity(READINGS as usize);
    // Sampled with every frame drawn: one in flight holds its pixels and
    // the last frame's, a whole frame more (1,875 kB at 800x600). And with
    // what the app that ended let go of off the device: Flutter GPU's
    // objects are freed on the raster thread, after its frames, and a
    // reading before that has the 16 MiB block they were in or has not
    // (#355). Where the device did not finish in time the reading is as
    // it was before this, and counted, for the soak to refuse.
    //
    // With the reading, what the device has from the driver: blocks, where
    // the pages are one driver's way of backing them.
    let unsettled = std::cell::Cell::new(0u32);
    let reserved = std::cell::Cell::new(0u64);
    // `counted`: whether a device that did not settle in time is counted.
    // The readings between the tenths' are not, and none is reported: see
    // `readings`. With whether it settled.
    let usage_of = |counted: bool| {
        let mut done = true;
        if let Some(r) = raster.as_ref() {
            let settled = r.wait_settled();
            done = settled.done;
            if !done && counted {
                unsettled.set(unsettled.get() + 1);
            }
            reserved.set(settled.reserved);
        }
        // And with the VM's cache of unused heap pages emptied, as
        // `cycle` samples: an isolate that shut down leaves its 512 kB
        // pages there, as many as its last collection left it with, so a
        // reading had 4.6 to 9.7 MB of them from one tenth to the next
        // in CI, and scenes' two halves were 2.7 MB apart once with
        // nothing leaked.
        vm.notify_low_memory();
        (usage_now(), done)
    };
    let usage = || usage_of(true).0;
    // A reading after `usage`'s, again without its settling, with the
    // process's threads, counted just before and just after the handles
    // and taken only where the two agree, so that the count is of the
    // threads the handles were read with; 0 for the threads where they
    // never did or could not be counted. A thread is a handle on Windows
    // while it runs, and a driver's come and go.
    let with_threads = |settled: (u64, usize)| {
        for _ in 0..20 {
            let before = thread_count();
            let now = usage_now();
            if before != 0 && thread_count() == before {
                return (now, before);
            }
        }
        (settled, 0)
    };
    for i in 0..n {
        // Each lifecycle an engine's: the bundle and fonts afresh, so the
        // fonts an app loaded go with it, as with the engine.
        let native_assets = set_assets(path, &app)?;
        let run = match app_once(
            &vm,
            &program,
            path,
            &native_assets,
            &app,
            raster.as_ref(),
            false,
        ) {
            Ok(run) => run,
            Err(e) => return Err(finish_failed(raster, &app, e)),
        };
        if let Err(e) = uncaught(path, &app, run.report.uncaught) {
            return Err(finish_failed(raster, &app, e));
        }
        frames += run.rendered;
        builds.extend(run.builds_us.iter());
        latency.extend(run.report.input_latency_us.iter());
        input_frames += run.report.input_latency_us.count();
        dropped += run.input_dropped;
        keys.events += run.keys.events;
        keys.handled += run.keys.handled;
        keys.unhandled += run.keys.unhandled;
        keys.text += run.keys.text;
        if i == 0 {
            // Begun at the app's launch on a thread of its own, and to be
            // over before what the process holds is first read: its open
            // files and that thread are no part of what an app leaves.
            fl_ui::find_system_fonts();
            // The quietest moment over a fifth of a second: a driver's
            // threads come and go, and their handles with them.
            let settled = usage();
            let (mut u, mut t) = with_threads(settled);
            for _ in 0..10 {
                std::thread::sleep(std::time::Duration::from_millis(20));
                let (u2, t2) = with_threads(settled);
                if t2 != 0 && (t == 0 || t2 < t) {
                    (u, t) = (u2, t2);
                }
            }
            warm = Some(u);
            warm_threads = t;
        }
        if i + 1 == tenth {
            mid = Some(usage());
        }
        let at_tenth = ends_a_tenth(i, n);
        let reading = ends_a_part(i, n, READINGS).then(|| {
            let (u, done) = usage_of(at_tenth);
            (u.0, rss_by_kind(), done)
        });
        if let Some((kb, by_kind, done)) = reading {
            // One between the tenths' with the device not settled in time,
            // 0: not read, for the soak's trend to leave out, as it would
            // move it, high or low, with nothing to refuse it by.
            let read = done || at_tenth;
            readings.push(if read { kb } else { 0 });
            private_readings.push(if read { by_kind[5] } else { 0 });
        }
        let reading = reading.map(|(kb, by_kind, _)| (kb, by_kind));
        if at_tenth {
            // Every tenth's end is a reading's.
            let (kb, by_kind) = reading.unwrap_or_else(|| (usage().0, rss_by_kind()));
            tenths.push(kb);
            reserved_kb.push(reserved.get() / 1024);
            kinds.push(by_kind);
            threads.push(thread_count());
            faces.push(fl_ui::live_faces() as u64);
            atlas.push(
                raster
                    .as_ref()
                    .map(|r| r.atlas_counts())
                    .unwrap_or_default(),
            );
            gpu_live.push(fl_ui::gpu::live_resources() as u64);
            // A tenth with no frame drawn has no memory to say.
            if let Some((low, high)) = raster.as_ref().and_then(|r| r.take_memory_range()) {
                device_low_kb.push(low.device / 1024);
                device_kb.push(high.device / 1024);
                host_kb.push(high.host / 1024);
            }
        }
    }
    let stop = stop::while_finishing();
    // Read with the watcher there, for an interrupt to end the device's
    // wait; the handle of its thread is not one the app left.
    // On Windows, read when the threads are no more than at the warm
    // reading, if they are within ten seconds, for handles that are as
    // comparable as they can be; else the reading with the fewest of those
    // seen, as the warm one was taken.
    let settled = usage();
    let waited = std::time::Instant::now();
    let mut fewest: Option<((u64, usize), u64)> = None;
    let (end, end_threads) = loop {
        let ((kb, handles), t) = with_threads(settled);
        let t = t.saturating_sub(stop.threads());
        let reading = ((kb, handles.saturating_sub(stop.handles())), t);
        if !cfg!(windows) || warm_threads == 0 || (t != 0 && t <= warm_threads) {
            break reading;
        }
        if t != 0 && fewest.is_none_or(|(_, f)| t < f) {
            fewest = Some(reading);
        }
        if waited.elapsed() >= std::time::Duration::from_secs(10) {
            break fewest.unwrap_or(reading);
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    let warm = warm.unwrap_or(end);
    let mid = mid.unwrap_or(end);
    let gpu = finish_raster(raster, &app)?;
    println!(
        "cycles={n} frames={frames} rss_warm_kb={} rss_tenth_kb={} rss_end_kb={} rss_tenths_kb={} {} threads_tenths={} threads_warm={} threads_end={} faces_tenths={} {} {} fds_warm={} fds_end={} persistent_handles={} gpu_images={} gpu_kb={} gpu_buffers={} gpu_buffer_kb={} gpu_textures={} gpu_texture_kb={} gpu_pipelines={} gpu_unsubmitted={} gpu_queued_kb={} gpu_live={} gpu_live_tenths={} device_memory_low_tenths_kb={} device_memory_high_tenths_kb={} host_memory_high_tenths_kb={} device_memory_peak_kb={} host_memory_peak_kb={} device_memory_end_kb={} host_memory_end_kb={} atlas_side={} atlas_glyphs={} atlas_placements={} atlas_uploads={} atlas_upload_bytes={} unsettled={} device_reserved_tenths_kb={} rss_readings_kb={} rss_private_readings_kb={} {}",
        warm.0,
        mid.0,
        end.0,
        joined(&tenths),
        kinds_report(&kinds),
        joined(&threads),
        warm_threads,
        end_threads,
        joined(&faces),
        atlas_report(&atlas),
        builds_report(&mut builds),
        warm.1,
        end.1,
        fl_dart_vm::live_persistent_handles(),
        gpu.gpu_images,
        gpu.gpu_bytes / 1024,
        gpu.gpu_buffers,
        fl_ui::gpu::held_bytes() / 1024,
        gpu.gpu_textures,
        fl_ui::gpu::held_texture_bytes() / 1024,
        gpu.gpu_pipelines,
        fl_ui::gpu::unsubmitted_draws(),
        fl_ui::gpu::queued_bytes() / 1024,
        fl_ui::gpu::live_resources(),
        joined(&gpu_live),
        joined(&device_low_kb),
        joined(&device_kb),
        joined(&host_kb),
        gpu.memory_peak.0 / 1024,
        gpu.memory_peak.1 / 1024,
        gpu.memory_end.device / 1024,
        gpu.memory_end.host / 1024,
        gpu.atlas_side,
        gpu.atlas_glyphs,
        gpu.atlas_placements,
        gpu.atlas_uploads,
        gpu.atlas_upload_bytes,
        unsettled.get(),
        joined(&reserved_kb),
        joined(&readings),
        joined(&private_readings),
        input_report(&mut latency, input_frames, dropped, keys),
    );
    report_unresolved();
    Ok(())
}

/// An app as this build runs it: AOT, its `libapp.so`; JIT, its kernel,
/// built against Flutter's non-product platform with that platform linked
/// in (`tools/flutter-app/build.sh ... kernel`).
#[cfg(feature = "aot")]
type AppProgram = std::sync::Arc<fl_dart_vm::AotSnapshot>;
#[cfg(feature = "jit")]
type AppProgram = Vec<u8>;

/// Sets the asset bundle the app reads: `--assets`, else a bundle's
/// `data/flutter_assets` (a macOS one's, in its `App.framework`), else
/// `<app>.assets` beside the program if it exists, else none (every asset
/// not found). Returns the code assets its `NativeAssetsManifest.json` maps,
/// for the app's isolate group.
fn set_assets(
    path: &str,
    app: &AppArgs,
) -> Result<std::sync::Arc<fl_dart_vm::NativeAssets>, Failure> {
    let dir = app.assets.clone().or_else(|| {
        let path = std::path::Path::new(path);
        #[cfg(target_os = "macos")]
        if let Some(assets) = app_bundle::assets(path) {
            return Some(assets);
        }
        let bundle = path.join("data").join("flutter_assets");
        let beside = path.with_extension("assets");
        [bundle, beside].into_iter().find(|d| d.is_dir())
    });
    let bundle = match dir {
        Some(d) => Some(std::sync::Arc::new(
            fl_assets::Bundle::open(&d).map_err(|e| Failure::Other(format!("assets: {e}")))?,
        )),
        None => None,
    };
    let native_assets = native_assets(path, bundle.as_deref())?;
    fl_ui::set_asset_bundle(bundle);
    // After the bundle, which starts the font collection afresh.
    for (family, file) in &app.fonts {
        let data = std::fs::read(file)
            .map_err(|e| Failure::Other(format!("--font {}: {e}", file.display())))?;
        if !fl_ui::load_font(data, family) {
            return Err(Failure::Other(format!(
                "--font {}: not a font",
                file.display()
            )));
        }
    }
    Ok(native_assets)
}

/// The code assets an app's bundle maps, looked for where `flutter build
/// linux` puts them, the bundle's `lib/` beside the program, and then where
/// `flutter build bundle` stages them, the asset bundle's
/// `native_assets/linux/` (on macOS `native_assets/` itself, which holds
/// a framework for each).
fn native_assets(
    path: &str,
    bundle: Option<&fl_assets::Bundle>,
) -> Result<std::sync::Arc<fl_dart_vm::NativeAssets>, Failure> {
    let Some(bundle) = bundle else {
        return Ok(Default::default());
    };
    let assets = bundle
        .native_assets(fl_assets::NATIVE_ASSETS_TARGET)
        .map_err(|e| Failure::Other(format!("assets: {e}")))?;
    let program = bundle_program(path);
    let beside = program.parent().map(std::path::Path::to_path_buf);
    #[cfg(target_os = "macos")]
    let beside = app_bundle::frameworks(std::path::Path::new(path)).or(beside);
    let search = beside
        .into_iter()
        .chain([if cfg!(target_os = "macos") {
            bundle.root().join("native_assets")
        } else if cfg!(windows) {
            bundle.root().join("native_assets").join("windows")
        } else {
            bundle.root().join("native_assets").join("linux")
        }])
        .collect();
    Ok(std::sync::Arc::new(fl_dart_vm::NativeAssets::new(
        assets, search,
    )))
}

fn load_app(path: &str) -> Result<AppProgram, Failure> {
    let program_path = bundle_program(path);
    // A bundle's own plugins, and never wherever else a program named alone
    // happens to be: the current directory's libraries are not the app's.
    #[cfg(windows)]
    if std::path::Path::new(path).is_dir() {
        if let Some(dir) = program_path.parent() {
            load_libraries_in(&dir.join("plugins"));
        }
    }
    let path = program_path.to_string_lossy();
    #[cfg(feature = "aot")]
    let program = std::sync::Arc::new(fl_dart_vm::AotSnapshot::open(path.as_ref().as_ref())?);
    #[cfg(feature = "jit")]
    let program =
        std::fs::read(path.as_ref()).map_err(|e| Failure::Other(format!("{path}: {e}")))?;
    Ok(program)
}

/// Loads the libraries in `dir`, a bundle's lib/plugins/, by their whole
/// paths, so that one named without a path later
/// (`DynamicLibrary.open('foo.dll')`) is found: Windows hands back a library
/// already loaded under that name. A stock runner's directory holds its
/// plugins' libraries (rive_common_plugin.dll); tools/flutter-app/build.sh
/// puts them there instead. Only those: a library loaded this way is the one
/// any later load of its name in the process gets. Adding `dir` to the search with
/// `SetDllDirectoryW` was not enough: by the time the app asks, something
/// else in the process has set the search again.
#[cfg(windows)]
fn load_libraries_in(dir: &std::path::Path) {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryExW(path: *const u16, file: *mut std::ffi::c_void, flags: u32) -> isize;
    }
    // A library's own dependencies are looked for in its directory.
    const LOAD_WITH_ALTERED_SEARCH_PATH: u32 = 0x8;
    // Whole and with backslashes alone: the flag's search starts from the
    // library's directory only in a path written that way, and a bundle may
    // be named relatively or with forward slashes (C:/out/app).
    let Ok(dir) = std::path::absolute(dir) else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    for path in entries.flatten().map(|e| dir.join(e.file_name())) {
        let is_dll = path
            .extension()
            .is_some_and(|x| x.eq_ignore_ascii_case("dll"));
        if !is_dll {
            continue;
        }
        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .map(|c| {
                if c == u16::from(b'/') {
                    u16::from(b'\\')
                } else {
                    c
                }
            })
            .chain([0])
            .collect();
        // SAFETY: `wide` is NUL-terminated and outlives the call. The library
        // stays loaded for the life of the process, as the app's would.
        let handle = unsafe {
            LoadLibraryExW(
                wide.as_ptr(),
                std::ptr::null_mut(),
                LOAD_WITH_ALTERED_SEARCH_PATH,
            )
        };
        if handle == 0 {
            eprintln!(
                "fl-dart: {} did not load: {}",
                path.display(),
                std::io::Error::last_os_error()
            );
        }
    }
}

/// The program an app path names: the path itself, or for a directory, a
/// Linux bundle as `flutter build linux` lays one out and
/// `tools/flutter-app/build.sh` makes one, its `lib/libapp.so` (its
/// `lib/app.dill`, the kernel, for this build with the JIT VM), or a macOS
/// app bundle's program (`app_bundle`).
fn bundle_program(path: &str) -> std::path::PathBuf {
    let path = std::path::Path::new(path);
    if !path.is_dir() {
        return path.to_path_buf();
    }
    #[cfg(target_os = "macos")]
    if let Some(program) = app_bundle::program(path) {
        return program;
    }
    #[cfg(feature = "aot")]
    let program = path.join("lib").join("libapp.so");
    #[cfg(feature = "jit")]
    let program = path.join("lib").join("app.dill");
    program
}

/// Opens URLs with `xdg-open`, for `--open-urls`: what a desktop has, as
/// ivi-homescreen-plugins' `url_launcher` opens them. Found on the `PATH`
/// once, when the run starts.
struct XdgOpen(std::path::PathBuf);

impl XdgOpen {
    /// `xdg-open` on the `PATH`, if it is there.
    fn find() -> Option<XdgOpen> {
        std::env::var_os("PATH").and_then(|paths| {
            std::env::split_paths(&paths)
                .map(|dir| dir.join("xdg-open"))
                .find(|p| p.is_file())
                .map(XdgOpen)
        })
    }
}

impl fl_ui::UrlLauncher for XdgOpen {
    fn available(&self) -> bool {
        true
    }

    /// Started and waited for on a thread of its own: this runs on the UI
    /// thread, and an opener may not return until what it opened closes.
    /// Its exit status is the answer, as ivi-homescreen-plugins reads it.
    /// The URL is one argument with no shell, and fl-ui passes none that
    /// does not begin with a scheme, so none reads as an option. `done` is
    /// called once whatever happens, so the app's `await` always ends: kept
    /// where this thread can take it back if no thread could be made.
    fn launch(&self, url: &str, done: fl_ui::Launched) {
        let done = std::sync::Arc::new(std::sync::Mutex::new(Some(done)));
        let theirs = std::sync::Arc::clone(&done);
        let (program, url) = (self.0.clone(), url.to_owned());
        let opened = move || -> Result<(), String> {
            let status = std::process::Command::new(&program)
                .arg(&url)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .map_err(|e| format!("xdg-open: {e}"))?;
            match status.code() {
                Some(0) => Ok(()),
                Some(code) => Err(format!("xdg-open exited with status {code}")),
                None => Err(format!("xdg-open ended by {status}")),
            }
        };
        let thread = std::thread::Builder::new()
            .name("fl-xdg-open".into())
            .spawn(move || {
                let result = opened();
                if let Some(done) = theirs.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    done(result);
                }
            });
        if let Err(e) = thread {
            if let Some(done) = done.lock().unwrap_or_else(|e| e.into_inner()).take() {
                done(Err(format!("xdg-open: no thread to run it on: {e}")));
            }
        }
    }
}

/// What one run of an app did.
struct AppRun {
    /// Pointer motion dropped with the input queue at its limit.
    input_dropped: u64,
    /// Key events delivered, and how the framework answered them.
    keys: fl_shell::KeyCounts,
    rendered: u64,
    report: fl_shell::Report,
    /// Each rendered frame's build time in microseconds, `_beginFrame` to
    /// `render`, as the engine's `FrameTiming` counts it.
    builds_us: fl_shell::Recent<u64>,
}

/// One run of an app in `vm`: prepare, `main`, the frame loop, shutdown.
/// With `echo`, frames ([`AppArgs::says_frames`], and `--ops`) go to stdout
/// and `print` to stdout;
/// without, both are dropped. An app that renders nothing is an error.
fn app_once(
    vm: &Vm,
    program: &AppProgram,
    path: &str,
    native_assets: &std::sync::Arc<fl_dart_vm::NativeAssets>,
    app: &AppArgs,
    raster: Option<&std::sync::Arc<fl_raster::RasterThread>>,
    echo: bool,
) -> Result<AppRun, Failure> {
    use std::sync::{Arc, Mutex};

    // While the app loads: its first text in a font it does not carry then
    // has the system's fonts found, or nearly.
    fl_ui::find_system_fonts_ahead();
    let script = app.input.as_deref().map(load_script).transpose()?;
    // Before the app starts: a keymap that cannot be had is no run at all.
    // It is made again on the script's thread, which it does not leave.
    let keymap = match &script {
        Some(script) if script.has_keys() => {
            keymap_for(app.keymap.as_ref())?;
            // What the keys type, where the framework leaves them to text
            // input: the handler starts over with its input method.
            set_input_method(app.compose.as_deref())?;
            Some(app.keymap.clone())
        }
        #[cfg(feature = "kms")]
        None if app.kms => {
            // The seat's keyboards type through it as a script's keys do.
            set_input_method(app.compose.as_deref())?;
            None
        }
        _ => None,
    };
    // A window's keys, which no script's are beside.
    #[cfg(all(feature = "window", target_os = "macos", target_arch = "aarch64"))]
    if app.window && script.is_none() {
        if let Some(typing) = window::typing() {
            fl_ui::text_input::set_input_method(Box::new(typing));
            fl_ui::set_clipboard(Box::new(fl_platform_appkit::Clipboard));
        }
    }
    #[cfg(all(feature = "window", windows))]
    if app.window && script.is_none() {
        if let Some(typing) = window::typing() {
            fl_ui::text_input::set_input_method(Box::new(typing));
        }
        fl_ui::set_clipboard(Box::new(fl_platform_win32::Clipboard::new()));
    }
    #[cfg(all(feature = "window", target_os = "linux"))]
    if app.window && script.is_none() {
        if let Some(clipboard) = window::clipboard() {
            fl_ui::set_clipboard(Box::new(clipboard));
        }
        let keys = compose_by(
            app.compose.as_deref(),
            fl_platform_wayland::Compose::from_locale,
        )?;
        fl_ui::text_input::set_input_method(window::typing(keys));
    }
    let rendered = Arc::new(Mutex::new(0u64));
    let builds = Arc::new(Mutex::new(fl_shell::Recent::default()));
    let sink_raster = raster.map(Arc::clone);
    let say_frames = echo && app.says_frames();
    let (sink_count, sink_builds, ops) = (Arc::clone(&rendered), Arc::clone(&builds), app.ops);
    let wake = fl_shell::Wake::default();
    let sink_wake = wake.clone();
    fl_ui::set_frame_sink(move |f| {
        // First, before printing or a full pipeline makes the scene wait.
        let built = std::time::Instant::now();
        let begun = fl_shell::frame_begun();
        if let Some(begun) = begun {
            let us = u64::try_from((built - begun.at).as_micros()).unwrap_or(u64::MAX);
            sink_builds
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(us);
        }
        let mut n = sink_count.lock().unwrap_or_else(|e| e.into_inner());
        *n += 1;
        if say_frames {
            println!(
                "frame {}: view {} {}x{} {}",
                *n,
                f.view_id,
                f.width,
                f.height,
                summary(&f.scene)
            );
            if ops {
                print!("{}", outline(&f.scene));
            }
        }
        if let Some(raster) = sink_raster.as_ref() {
            // A thread that is gone has its reason in `finish`.
            // In a window on Windows, a resize to the frame's size is held
            // until it has been shown.
            #[cfg(all(feature = "window", windows))]
            let then = window::then_shown(f.width, f.height);
            #[cfg(not(all(feature = "window", windows)))]
            let then = None;
            // Rendered outside a frame, as the framework's warm-up frame is,
            // it is a frame of its own, with no build to time.
            let begun = begun.unwrap_or_else(|| fl_shell::Begun {
                tick: built,
                at: built,
                number: sink_wake.number_frame(),
            });
            let timed = fl_ui::needs_timings().then(|| {
                let wake = sink_wake.clone();
                let told = move |raster_start, raster_finish| {
                    wake.frame_drawn(&fl_shell::FrameTiming {
                        vsync: begun.tick,
                        build_start: begun.at,
                        build_finish: built,
                        raster_start,
                        raster_finish,
                        raster_finish_wall: std::time::SystemTime::now(),
                        number: begun.number,
                    });
                };
                Box::new(told) as fl_raster::Timed
            });
            let _ = raster.submit_timed(Arc::clone(&f.scene), then, timed);
        }
    });
    // Decoded images go to the device as they arrive, not with the frame.
    if let Some(r) = raster {
        fl_ui::set_image_sink(r.uploader());
        fl_ui::set_readback_sink(r.reader());
        // What Flutter GPU's context says of the device it would draw with.
        fl_ui::gpu::set_device(r.gpu_device());
        fl_ui::gpu::set_sink(Some(Box::new(r.gpu_sink())));
        // An external texture's frame, or its unregistering, wakes the
        // raster thread, which draws the last scene that showed one again.
        fl_ui::texture::set_texture_wake(Some(Box::new(r.texture_waker())));
    }
    // Held to the end of the run: a signal before then ends the loop.
    let _stop = stop::on_signal(&wake);
    // A GPU device that is lost draws nothing more: the run ends, with
    // the loss as its failure, so that whoever started it starts it again
    // where the display would stay as it was.
    if let Some(r) = raster {
        let leave = wake.clone();
        // After the callbacks the loss answered have been called, and those
        // of pictures read before it that are still being converted.
        r.if_device_lost(move || {
            fl_ui::after_readbacks(move || leave.request_exit_after_replies())
        });
    }
    // Memory running short, as the kernel says it: the VM, the framework
    // and the raster thread each let go of what they can make again. Held
    // to the end of the run; told once the loop is over, nothing hears.
    let low_memory: Arc<dyn Fn() + Send + Sync> = {
        let wake = wake.clone();
        let trim = raster.map(|r| r.trimmer());
        Arc::new(move || {
            wake.low_memory();
            if let Some(trim) = &trim {
                trim();
            }
        })
    };
    #[cfg(target_os = "linux")]
    let _pressure = {
        let low_memory = Arc::clone(&low_memory);
        pressure::watch(move || low_memory())
    };
    // No frame is begun while the raster thread has yet to take the last:
    // it would only wait behind that one, a refresh older when it is shown.
    if let Some(r) = raster {
        wake.hold_frames_while(r.full());
        let room = wake.clone();
        r.on_taken(move || room.room());
    }
    let mut cfg = fl_shell::isolate_config(path, &wake);
    cfg.native_assets = Some(Arc::clone(native_assets));
    if !echo {
        cfg.print = Arc::new(|_| {});
    }
    #[cfg(feature = "aot")]
    let mut isolate = vm.isolate_from_aot(program, cfg)?;
    #[cfg(feature = "jit")]
    let mut isolate = vm.isolate_from_kernel(program, cfg)?;
    // Queued now, dispatched by the loop: after `main`, in this order.
    for (channel, text) in &app.messages {
        let data = text.as_ref().map(|t| t.clone().into_bytes());
        if echo {
            let name = channel.clone();
            wake.send(channel, data, move |response| {
                println!("{}", response_line(&name, response.as_deref()));
            });
        } else {
            wake.post(channel, data);
        }
    }
    let view = app.view;
    let period = std::time::Duration::from_secs_f64(1.0 / view.refresh_rate);
    let limit = app.frames;
    let report = {
        let mut scope = isolate.enter()?;
        scope.with(|s| {
            fl_shell::prepare(s, &view)?;
            s.invoke_main(&[])
        })?;
        // The script's own thread, as a board's devices have theirs. Made
        // once `main` has run: the loop it waits on is about to. The loop
        // runs while its way in is alive, and ends its waits when it ends.
        let player = script.map(|script| {
            let input = wake.input();
            // What a wheel's notch is measured in: the view's logical pixels.
            let scale = view.device_pixel_ratio;
            std::thread::Builder::new()
                .name("fl-input-script".into())
                .spawn(move || -> Result<(), Failure> {
                    match keymap {
                        Some(names) => {
                            let mut keymap = keymap_for(names.as_ref())?;
                            script.play(&input, Some(keymap.as_mut()), scale);
                        }
                        None => script.play(&input, None, scale),
                    }
                    Ok(())
                })
        });
        // A board's devices, with a display and no script: read from now
        // until the loop ends.
        attach_display(&wake, app)?;
        // A script's mouse has no cursor to show: what the framework asks
        // for is said instead.
        if app.input.is_some() {
            fl_ui::set_mouse_cursor(Some(Box::new(SaidCursor)));
        }
        #[cfg(all(
            feature = "window",
            any(
                windows,
                target_os = "linux",
                all(target_os = "macos", target_arch = "aarch64")
            )
        ))]
        if app.window && app.input.is_none() {
            fl_ui::set_mouse_cursor(window::cursor());
        }
        // Opt in: a test or a kiosk opens nothing an app asks it to.
        if app.open_urls {
            match XdgOpen::find() {
                Some(opener) => fl_ui::set_url_launcher(Some(Box::new(opener))),
                None => eprintln!("fl-dart: --open-urls: no xdg-open on the PATH"),
            }
        }
        // With no display, an app that throws in every frame and renders none
        // would never come to `--frames`.
        let counted = !(app.window || app.kms);
        // `--low-memory`: said once, by the loop's own thread between two
        // of its steps, when that many frames are drawn.
        let mut low_at = app.low_memory;
        let report = fl_shell::run(&mut scope, &wake, period, || {
            let thrown = if counted { fl_shell::uncaught() } else { 0 };
            let rendered = *rendered.lock().unwrap_or_else(|e| e.into_inner());
            if low_at.is_some_and(|at| rendered >= at) {
                low_at = None;
                low_memory();
            }
            limit.is_some_and(|l| {
                rendered >= l || (rendered == 0 && thrown >= l.max(UNCAUGHT_LIMIT))
            })
        });
        detach_display();
        fl_ui::set_mouse_cursor(None);
        fl_ui::set_url_launcher(None);
        match player {
            Some(Ok(thread)) => match thread.join() {
                Ok(played) => played?,
                Err(_) => {
                    return Err(Failure::Other(
                        "--input: the script's thread panicked".into(),
                    ));
                }
            },
            Some(Err(e)) => return Err(Failure::Other(format!("--input: {e}"))),
            None => {}
        }
        report
    };
    isolate.shutdown();
    // Off screen, the last frame is drawn before the sinks go: a texture of
    // Flutter GPU's that it showed, let go of by the raster thread once it
    // has drawn it, is then heard by this app's sink and not kept for the
    // next one's, past where `app-cycle` reads memory (#355). A window or
    // a display may never draw it, minimized or its flip not landing.
    if let (Some(r), false) = (raster, app.window || app.kms) {
        r.wait_drawn();
    }
    // The sinks are the process's, and hold the raster thread: replacing
    // them is what lets `finish` have the thread to itself.
    fl_ui::set_frame_sink(|_| {});
    fl_ui::clear_image_sink();
    fl_ui::clear_readback_sink();
    fl_ui::gpu::set_device(None);
    fl_ui::gpu::set_sink(None);
    fl_ui::texture::set_texture_wake(None);
    // The raster thread outlives this loop, and would keep it.
    if let Some(r) = raster {
        r.forget_taken();
    }
    let report = report?;
    let count = *rendered.lock().unwrap_or_else(|e| e.into_inner());
    if count == 0 {
        return Err(Failure::Other(format!(
            "{path}: ran to completion without rendering a frame"
        )));
    }
    let builds_us = std::mem::take(&mut *builds.lock().unwrap_or_else(|e| e.into_inner()));
    Ok(AppRun {
        input_dropped: wake.input_dropped(),
        keys: wake.keys(),
        rendered: count,
        report,
        builds_us,
    })
}

/// `input: frames=… latency_us_max=… dropped=…`: the frames input asked
/// for, the longest from an event to the end of the frame that shows it,
/// on the UI thread, and the motion dropped with the queue full.
fn input_line(latency_us: &fl_shell::Recent<u64>, dropped: u64) -> String {
    format!(
        "input: frames={} latency_us_max={} dropped={dropped}",
        latency_us.count(),
        latency_us.max().unwrap_or(0)
    )
}

/// `keys: events=… handled=… unhandled=… text=…`: the key events the
/// script delivered, those the framework said it handled on either
/// channel, those it did not, and of those the ones text input took.
fn keys_line(keys: fl_shell::KeyCounts) -> String {
    format!(
        "keys: events={} handled={} unhandled={} text={}",
        keys.events, keys.handled, keys.unhandled, keys.text
    )
}

/// The input method keys type through: the compose table for `--compose`'s
/// locale, or the environment's (brief M4 D6), which `from_locale` reads. A
/// locale named and not to be had is no run; the environment's is done
/// without, with a word on stderr, and dead keys then compose nothing.
#[cfg(any(feature = "kms", all(feature = "window", target_os = "linux")))]
fn compose_by<C, E>(
    locale: Option<&str>,
    from_locale: impl Fn(&str) -> Result<C, E>,
) -> Result<Box<dyn fl_input::text::InputMethod>, Failure>
where
    C: fl_input::text::InputMethod + 'static,
    E: std::fmt::Display,
{
    let environment = fl_input::text::compose_locale();
    match (from_locale(locale.unwrap_or(&environment)), locale) {
        (Ok(compose), _) => Ok(Box::new(compose)),
        (Err(e), Some(_)) => Err(Failure::Other(format!("--compose: {e}"))),
        (Err(e), None) => {
            eprintln!("fl-dart: {e}; keys type with no dead keys or compose sequences");
            Ok(Box::new(fl_input::text::Direct))
        }
    }
}

/// The input method a script's or a board's keys type through
/// ([`compose_by`]).
#[cfg(feature = "kms")]
fn set_input_method(locale: Option<&str>) -> Result<(), Failure> {
    let compose = compose_by(locale, fl_platform_kms::Compose::from_locale)?;
    fl_ui::text_input::set_input_method(compose);
    Ok(())
}

/// Without the KMS platform there are no keys to type with: `keymap_for`
/// has refused the script already.
#[cfg(not(feature = "kms"))]
fn set_input_method(_locale: Option<&str>) -> Result<(), Failure> {
    Ok(())
}

/// The keymap a script's keys are resolved against: `--keymap`'s layout and
/// variant, or `us`, as the boards' keys will be (brief M4 §5). Not `Send`:
/// xkbcommon's state stays on the thread that made it.
#[cfg(feature = "kms")]
fn keymap_for(names: Option<&(String, String)>) -> Result<Box<dyn fl_input::xkb::Keymap>, Failure> {
    let (layout, variant) = names.map_or(("us", ""), |(l, v)| (l.as_str(), v.as_str()));
    fl_platform_kms::XkbKeymap::from_layout(layout, variant)
        .map(|k| Box::new(k) as Box<dyn fl_input::xkb::Keymap>)
        .map_err(|e| Failure::Other(format!("--keymap: {e}")))
}

/// Without the KMS platform there is no keymap to resolve a key against.
#[cfg(not(feature = "kms"))]
fn keymap_for(
    _names: Option<&(String, String)>,
) -> Result<Box<dyn fl_input::xkb::Keymap>, Failure> {
    Err(Failure::Other(
        "--input: the script has key steps, which need a keymap: build fl-dart with `--features kms`"
            .into(),
    ))
}

/// `--input`'s script, read and parsed. A file over the script's size limit
/// is not read past it.
fn load_script(path: &std::path::Path) -> Result<fl_input_script::Script, Failure> {
    use std::io::Read;
    let name = path.display();
    let file = std::fs::File::open(path).map_err(|e| Failure::Other(format!("{name}: {e}")))?;
    let mut text = String::new();
    file.take(fl_input_script::MAX_BYTES as u64 + 1)
        .read_to_string(&mut text)
        .map_err(|e| Failure::Other(format!("{name}: {e}")))?;
    fl_input_script::Script::parse(&text).map_err(|e| Failure::Other(format!("{name}: {e}")))
}

/// `response CHANNEL: ...` for the framework's response to a `--message`:
/// `null` for none, its text quoted if it is UTF-8, its bytes in hex if not.
fn response_line(channel: &str, response: Option<&[u8]>) -> String {
    let what = match response {
        None => "null".to_owned(),
        Some(bytes) => match std::str::from_utf8(bytes) {
            Ok(text) => format!("{text:?}"),
            Err(_) => bytes.iter().map(|b| format!("{b:02x}")).collect(),
        },
    };
    format!("response {channel}: {what}")
}

/// What `raster_for` makes: the thread, and the display if it draws to one.
type Raster = (
    Option<std::sync::Arc<fl_raster::RasterThread>>,
    Option<Screen>,
);

/// A raster thread at the view's size if `--png` asks for pixels or
/// `--record-gpu-pipelines` for what draws them, or with
/// `--kms` one that draws to a display: the view is then the display's size
/// and its frames are begun at the display's rate.
fn raster_for(app_path: &str, app: &mut AppArgs) -> Result<Raster, Failure> {
    if let Some((path, known)) = &mut app.gpu_pipelines {
        *known = recorded_recipes(path)
            .map_err(|e| Failure::Other(format!("--record-gpu-pipelines: {e}")))?;
        // As it is, so that one that cannot be written is found before the
        // app has run.
        write_recipes(path, known, &[])
            .map_err(|e| Failure::Other(format!("{}: {e}", path.display())))?;
        fl_raster::note_gpu_pipelines();
    }
    if app.kms && app.window {
        return Err(Failure::Other(
            "--kms and --window: frames go to one or the other".into(),
        ));
    }
    if app.lease && !app.kms {
        return Err(Failure::Other(
            "--lease: a leased display is drawn to with --kms".into(),
        ));
    }
    if app.lease_manager.is_some() && app.lease_device.is_some() {
        return Err(Failure::Other(
            "--lease-device: the lease manager has one card".into(),
        ));
    }
    if app.kms {
        if app.lease && app.capture.is_some() {
            return Err(Failure::Other(
                "--capture: a leased display has no keyboard to press Print Screen on".into(),
            ));
        }
        if app.png.is_some() || app.frames_dir.is_some() {
            return Err(Failure::Other(
                "--kms: a display's frames are not read back; drop --png and --frames-dir".into(),
            ));
        }
        return screen_for(app_path, app);
    }
    if app.window {
        if app.png.is_some() || app.frames_dir.is_some() {
            return Err(Failure::Other(
                "--window: a window's frames are not read back; drop --png and --frames-dir".into(),
            ));
        }
        return window_for(app_path, app);
    }
    if app.png.is_none() && app.frames_dir.is_none() && app.gpu_pipelines.is_none() {
        return Ok((None, None));
    }
    if let Some(dir) = &app.frames_dir {
        std::fs::create_dir_all(dir)
            .map_err(|e| Failure::Other(format!("{}: {e}", dir.display())))?;
    }
    let (w, h) = (
        app.view.width.round() as u32,
        app.view.height.round() as u32,
    );
    fl_raster::RasterThread::spawn_capturing(w, h, app.frames_dir.clone())
        .map(|r| (Some(std::sync::Arc::new(r)), None))
        .map_err(|e| Failure::Other(format!("offscreen target: {e}")))
}

/// The display `--kms` draws to, and what it did.
struct Screen {
    /// What it is: `kms` or `window`.
    kind: &'static str,
    /// `card=… mode=WxH@Hz`, or a window's `WxH@dpr`.
    what: String,
    /// A display's flips; none for a window.
    #[cfg(feature = "kms")]
    pacing: Option<std::sync::Arc<fl_platform_kms::Pacing>>,
    /// The blanks asked to be passed over ([`fl_shell::PassOver`]).
    #[cfg(feature = "kms")]
    passed_over: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl Screen {
    /// `kms: card=… mode=WxH@Hz flips=… vblanks=… dropped=… passed_over=…`:
    /// the frames that reached the screen, the vertical blanks from the
    /// first of them to the last, one fewer when none was missed between,
    /// the frames drawn while another session had the card, and the blanks
    /// asked to be passed over, no frame begun on them, so that those after
    /// are seen sooner. One asked for counts though no frame was due on it.
    fn line(&self) -> String {
        #[cfg(feature = "kms")]
        let did = match &self.pacing {
            Some(pacing) => format!(
                " flips={} vblanks={} dropped={} passed_over={}",
                pacing.flips(),
                pacing.vblanks(),
                pacing.dropped(),
                self.passed_over.load(std::sync::atomic::Ordering::Relaxed)
            ),
            None => String::new(),
        };
        #[cfg(not(feature = "kms"))]
        let did = "";
        format!("{}: {}{did}", self.kind, self.what)
    }
}

/// The display's seat, and the loop its flips are the vsync of: the run's,
/// while it runs.
#[cfg(feature = "kms")]
struct Kms {
    held: Held,
    wake: Option<fl_shell::Wake>,
    /// Where the display's cursor goes, and the cursor while devices are
    /// read.
    cursor_target: fl_platform_kms::CursorTarget,
    cursor: Option<fl_platform_kms::Cursor>,
}

/// What a display is held through.
#[cfg(feature = "kms")]
enum Held {
    Seat(std::sync::Arc<fl_platform_kms::Seat>),
    /// With what keeps the run going until it is stopped, where a seat's
    /// devices would.
    Lease {
        lessor: lease::Lessor,
        input: Option<fl_shell::Input>,
    },
}

#[cfg(feature = "kms")]
static KMS: std::sync::Mutex<Option<Kms>> = std::sync::Mutex::new(None);

/// The mouse cursor of a run with no cursor to show: each one the framework
/// asks for is a line, `mouse cursor: NAME`, the cursor theme's name for it.
struct SaidCursor;

impl fl_input::MouseCursor for SaidCursor {
    fn activate(&mut self, name: &str) {
        println!("mouse cursor: {name}");
    }
}

/// With a display, tells its flips to `wake`'s loop and, unless a script
/// is the run's input, reads the seat's devices for it: the loop then runs
/// until it is stopped, as an app on a board does.
fn attach_display(wake: &fl_shell::Wake, app: &AppArgs) -> Result<(), Failure> {
    #[cfg(all(
        feature = "window",
        any(
            windows,
            target_os = "linux",
            all(target_os = "macos", target_arch = "aarch64")
        )
    ))]
    if app.window {
        // As a display's devices are read only without a script.
        window::attach(wake, app.input.is_none(), &app.view);
    }
    #[cfg(feature = "kms")]
    {
        let mut kms = KMS.lock().unwrap_or_else(|e| e.into_inner());
        let Some(kms) = kms.as_mut() else {
            return Ok(());
        };
        kms.wake = Some(wake.clone());
        let seat = match &mut kms.held {
            Held::Seat(seat) => seat,
            Held::Lease { input, .. } => {
                *input = app.input.is_none().then(|| wake.input());
                // Told under the lock held here: one or the other sees it.
                if lease::lost().is_some() {
                    wake.request_exit();
                }
                return Ok(());
            }
        };
        if app.input.is_none() {
            let (layout, variant) = app
                .keymap
                .clone()
                .unwrap_or_else(|| ("us".to_owned(), String::new()));
            // A mouse's pointer is drawn where the card has a cursor and
            // the machine a cursor theme; without, the app runs the same.
            kms.cursor = match fl_platform_kms::Cursor::open(
                seat,
                &kms.cursor_target,
                app.view.device_pixel_ratio,
            ) {
                Ok(cursor) => Some(cursor),
                Err(e) => {
                    eprintln!("fl-dart: --kms: no mouse cursor: {e}");
                    None
                }
            };
            let pointer = kms.cursor.as_ref().map(fl_platform_kms::Cursor::pointer);
            fl_ui::set_mouse_cursor(
                pointer
                    .clone()
                    .map(|p| Box::new(p) as Box<dyn fl_input::MouseCursor>),
            );
            let config = fl_platform_kms::DevicesConfig {
                layout,
                variant,
                width: app.view.width.round() as u32,
                height: app.view.height.round() as u32,
                scale: app.view.device_pixel_ratio,
                cursor: pointer,
                print_screen: app
                    .capture
                    .clone()
                    .map(|path| captures(seat, &kms.cursor_target, path)),
            };
            seat.read_devices(config, std::sync::Arc::new(wake.input()))
                .map_err(|e| Failure::Other(format!("--kms: {e}")))?;
        }
    }
    #[cfg(not(feature = "kms"))]
    let _ = (wake, app);
    Ok(())
}

/// `--capture`: each time it is told, what the display shows is written to
/// `path`, the first as it is named and those after numbered (`shot.png`,
/// `shot-2.png`). On a thread of its own, which ends when nobody is left
/// to tell it: reading the planes back takes longer than a key should.
#[cfg(feature = "kms")]
fn captures(
    seat: &std::sync::Arc<fl_platform_kms::Seat>,
    target: &fl_platform_kms::CursorTarget,
    path: std::path::PathBuf,
) -> std::sync::mpsc::Sender<()> {
    let (tx, rx) = std::sync::mpsc::channel();
    let (seat, target) = (std::sync::Arc::clone(seat), target.clone());
    let spawned = std::thread::Builder::new()
        .name("fl-capture".into())
        .spawn(move || {
            for n in 1u32.. {
                if rx.recv().is_err() {
                    break;
                }
                let to = if n == 1 {
                    path.clone()
                } else {
                    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
                    let ext = path.extension().unwrap_or_default().to_string_lossy();
                    path.with_file_name(format!("{stem}-{n}.{ext}"))
                };
                match fl_platform_kms::capture(&seat, &target, &to) {
                    Ok((w, h)) => println!("capture: {} {w}x{h}", to.display()),
                    Err(e) => eprintln!("fl-dart: --capture: {e}"),
                }
            }
        });
    if let Err(e) = spawned {
        eprintln!("fl-dart: --capture: {e}");
    }
    tx
}

/// The run's loop has ended: its devices are let go, and the display's
/// flips are told to none.
fn detach_display() {
    #[cfg(all(
        feature = "window",
        any(
            windows,
            target_os = "linux",
            all(target_os = "macos", target_arch = "aarch64")
        )
    ))]
    window::detach();
    #[cfg(feature = "kms")]
    if let Some(kms) = KMS.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        match &mut kms.held {
            Held::Seat(seat) => seat.release_devices(),
            Held::Lease { input, .. } => *input = None,
        }
        fl_ui::set_mouse_cursor(None);
        kms.cursor = None;
        kms.wake = None;
    }
}

/// `--window`: a window opened at the view's size, which the view becomes,
/// and a raster thread drawing to it.
#[cfg(all(
    feature = "window",
    any(
        windows,
        target_os = "linux",
        all(target_os = "macos", target_arch = "aarch64")
    )
))]
fn window_for(app_path: &str, app: &mut AppArgs) -> Result<Raster, Failure> {
    let opened = window::open(
        app_path,
        &mut app.view,
        app.dpr_given,
        app.hz_given,
        #[cfg(target_os = "linux")]
        &app.shell,
        #[cfg(windows)]
        app.fullscreen,
    );
    let (raster, what) = opened.map_err(|e| Failure::Other(format!("--window: {e}")))?;
    let screen = Screen {
        kind: "window",
        what,
        #[cfg(feature = "kms")]
        pacing: None,
        #[cfg(feature = "kms")]
        passed_over: std::sync::Arc::default(),
    };
    Ok((Some(raster), Some(screen)))
}

#[cfg(not(all(
    feature = "window",
    any(
        windows,
        target_os = "linux",
        all(target_os = "macos", target_arch = "aarch64")
    )
)))]
fn window_for(_: &str, _: &mut AppArgs) -> Result<Raster, Failure> {
    Err(Failure::Other(
        if cfg!(any(
            windows,
            target_os = "linux",
            all(target_os = "macos", target_arch = "aarch64")
        )) {
            "--window: build fl-dart with `--features window`".into()
        } else {
            "--window: Linux, Windows and Apple silicon Macs only".into()
        },
    ))
}

#[cfg(feature = "kms")]
fn screen_for(app_path: &str, app: &mut AppArgs) -> Result<Raster, Failure> {
    use fl_platform_kms::{Display, Seat};
    let kms = |e: &dyn std::fmt::Display| Failure::Other(format!("--kms: {e}"));
    let mode = app
        .mode
        .map(|(width, height, hz)| fl_platform_kms::WantedMode { width, height, hz });
    if app.lease {
        let (lessor, leased) =
            lease::open(app).map_err(|e| Failure::Other(format!("--lease: {e}")))?;
        let display = Display::leased(&leased, mode).map_err(|e| {
            let e = lease::instead_of(e.to_string());
            Failure::Other(format!("--lease: {}: {e}", lessor.name()))
        })?;
        let held = Held::Lease {
            lessor,
            input: None,
        };
        let again = move |f: Redraw| leased.on_return(f);
        return drawn_to(app_path, app, display, held, None, again);
    }
    let seat = std::sync::Arc::new(Seat::open().map_err(|e| kms(&e))?);
    // The device is made while the display's connector is found, each
    // about 100 ms of a Raspberry Pi 5's start, and not one after the
    // other; begun once the seat holds the card (#331).
    let mut ahead = None;
    let display = Display::open_then(&seat, app.connector.as_deref(), mode, || {
        ahead = fl_raster::DeviceAhead::begin();
    })
    .map_err(|e| kms(&e))?;
    let held = Held::Seat(std::sync::Arc::clone(&seat));
    drawn_to(app_path, app, display, held, ahead, move |f| {
        seat.on_resume(f)
    })
}

/// Gives a leased display back, once nothing draws to it.
#[cfg(feature = "kms")]
fn give_back() {
    let kms = KMS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(Held::Lease { lessor, .. }) = kms.as_ref().map(|k| &k.held) {
        lessor.release();
    }
}

/// Has the last frame drawn again.
#[cfg(feature = "kms")]
type Redraw = Box<dyn Fn() + Send>;

/// A raster thread drawing to `display`, whose size and rate the view's
/// become. `again` is given what is to be done whenever the display comes
/// back from having been another's.
#[cfg(feature = "kms")]
fn drawn_to(
    app_path: &str,
    app: &mut AppArgs,
    mut display: fl_platform_kms::Display,
    held: Held,
    ahead: Option<fl_raster::DeviceAhead>,
    again: impl FnOnce(Redraw),
) -> Result<Raster, Failure> {
    let (w, h) = display.size();
    let hz = display.refresh_hz();
    let waiting = fl_raster::FrameWait::default();
    let passed_over = std::sync::Arc::<std::sync::atomic::AtomicU64>::default();
    let flips = {
        let waiting = waiting.clone();
        let passing = fl_shell::PassOver::default();
        let passed_over = std::sync::Arc::clone(&passed_over);
        move |flip: fl_platform_kms::Flip| {
            let kms = KMS.lock().unwrap_or_else(|e| e.into_inner());
            let Some(wake) = kms.as_ref().and_then(|k| k.wake.as_ref()) else {
                return;
            };
            wake.vsync(flip.at, flip.period);
            // One frame more in flight than the display needs (#339): the
            // frame held for this flip was finished at least half a period
            // before it, and so were those before. The blank after this
            // one is passed over, which lets the held frame out with
            // nothing behind it; frames then go out as they are drawn. A
            // run whose frames take longer keeps the one in hand, and its
            // threads go on overlapping.
            let sat_idle = waiting.since().is_some_and(|since| {
                fl_shell::PassOver::idle_long_enough(since, flip.at, flip.period)
            });
            if passing.at_flip(sat_idle) {
                wake.skip_tick(flip.at + flip.period);
                passed_over.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
    };
    display.on_flip(flips);
    let screen = Screen {
        kind: "kms",
        what: format!("card={} mode={w}x{h}@{hz:.3}", display.path().display()),
        pacing: Some(display.pacing()),
        passed_over,
    };
    app.view.width = f64::from(w);
    app.view.height = f64::from(h);
    if hz > 0.0 {
        app.view.refresh_rate = hz;
    }
    *KMS.lock().unwrap_or_else(|e| e.into_inner()) = Some(Kms {
        held,
        wake: None,
        cursor_target: display.cursor_target(),
        cursor: None,
    });
    // What this app needed of the device's memory in a run before, kept
    // beside the pipelines and by the app's file.
    let memory = fl_raster::memory::default_path().map(|path| fl_raster::memory::Kept {
        path,
        key: fl_raster::memory::key(std::path::Path::new(app_path)),
    });
    let raster = fl_raster::RasterThread::spawn_scanout_paced(
        Box::new(display),
        fl_raster::compiled::default_path(),
        memory,
        ahead,
        waiting,
    )
    .map_err(|e| {
        give_back();
        Failure::Other(format!("--kms: {e}"))
    })?;
    // Back from another terminal, the display has nothing of ours on it,
    // and an app with nothing new to say draws nothing: its last frame is
    // shown again.
    again(Box::new(raster.redrawer()));
    Ok((Some(std::sync::Arc::new(raster)), Some(screen)))
}

#[cfg(not(feature = "kms"))]
fn screen_for(_: &str, _: &mut AppArgs) -> Result<Raster, Failure> {
    Err(Failure::Other(
        "--kms: build fl-dart with `--features kms`".into(),
    ))
}

/// A run the app failed, `e`, which is still the run's failure: the
/// Flutter GPU pipelines drawn with before that are written, if asked for.
fn finish_failed(
    raster: Option<std::sync::Arc<fl_raster::RasterThread>>,
    app: &AppArgs,
    e: Failure,
) -> Failure {
    let _stop = stop::while_finishing();
    if app.gpu_pipelines.is_some() {
        if let Err(also) = finish_raster(raster, app) {
            eprintln!("fl-dart: {also}");
        }
    } else {
        // While an interrupt is watched for.
        drop(raster);
        #[cfg(feature = "kms")]
        give_back();
    }
    // Lost before its first frame, the display is why there was none.
    #[cfg(feature = "kms")]
    if let Some(why) = lease::lost() {
        return Failure::Other(why);
    }
    e
}

/// Stops the raster thread and writes its last frame to `--png`. Its first
/// failure is the run's. What it did: the images still on the device, and
/// the glyph atlas.
fn finish_raster(
    raster: Option<std::sync::Arc<fl_raster::RasterThread>>,
    app: &AppArgs,
) -> Result<fl_raster::Rastered, Failure> {
    let Some(raster) = raster else {
        return Ok(fl_raster::Rastered::default());
    };
    let r = std::sync::Arc::try_unwrap(raster)
        .map_err(|_| {
            #[cfg(feature = "kms")]
            give_back();
            Failure::Other("the raster thread is still shared".into())
        })?
        .finish();
    #[cfg(feature = "kms")]
    give_back();
    // Before the run's failure is told: what it drew with until then is
    // as good.
    let written = match &app.gpu_pipelines {
        Some((path, known)) => write_recipes(path, known, &r.gpu_recipes)
            .map(|count| println!("gpu pipelines: {count} in {}", path.display()))
            .map_err(|e| format!("{}: {e}", path.display())),
        None => Ok(()),
    };
    #[cfg(all(feature = "window", target_os = "linux"))]
    let lost = window::lost();
    #[cfg(not(all(feature = "window", target_os = "linux")))]
    let lost = false;
    #[cfg(feature = "kms")]
    let unleased = lease::lost();
    #[cfg(not(feature = "kms"))]
    let unleased = None::<String>;
    // First: a frame that could not be shown then is of its making.
    let error = if lost {
        Some("the Wayland compositor is gone, and the window with it".to_owned())
    } else if unleased.is_some() {
        unleased
    } else {
        r.error.clone()
    };
    if let Some(e) = error {
        if let Err(unwritten) = written {
            eprintln!("fl-dart: {unwritten}");
        }
        return Err(Failure::Other(e));
    }
    written.map_err(Failure::Other)?;
    if let (Some(png), Some(pixels)) = (app.png.as_ref(), r.last.as_ref()) {
        fl_raster::write_png(png, r.width, r.height, pixels)
            .map_err(|e| Failure::Other(e.to_string()))?;
    }
    Ok(r)
}

/// `build: frames=… median_us=… max_us=… held=…`: the UI thread's time a
/// frame, `_beginFrame` to `render`. The median is of the last
/// [`fl_shell::RECENT`] frames, the rest of them all. `held` is the frames
/// begun at a later tick than their own, the raster thread not having
/// taken the one before by then.
fn build_line(builds_us: &fl_shell::Recent<u64>, held: u64) -> String {
    let mut us: Vec<u64> = builds_us.iter().collect();
    us.sort_unstable();
    format!(
        "build: frames={} median_us={} max_us={} held={held}",
        builds_us.count(),
        us.get(us.len() / 2).copied().unwrap_or(0),
        builds_us.max().unwrap_or(0)
    )
}

/// `raster: frames=… record_us=… wait_us=… draw_us=… flip_us=… show_us=…
/// queue_us=… fence_waits=… pipelines=… unchanged=… repainted=…`: the raster thread's
/// time a frame by stage, each the median and the longest of its last frames
/// (`fl_raster::Stages`), and the frames a display committed only after
/// waiting for their drawing itself. `flip_us` is a display's wait for the
/// frame before, counted when there was one; `queue_us` a scene's wait to be
/// taken by the thread, which comes before the others. `unchanged` is how
/// many of the frames were not drawn, being the same as the one on the
/// screen (#335): no stage but the queue counts them. `repainted` is how
/// many had only what changed drawn; with `FL_RASTER_CHECK_DAMAGE=1`,
/// `repainted_wrong` is how many of those were not as the whole frame.
fn raster_line(r: &fl_raster::Rastered) -> String {
    let stage = |s: &fl_raster::Stage| format!("{}/{}", s.median_us(), s.max_us());
    let s = &r.stages;
    format!(
        "raster: frames={} record_us={} wait_us={} draw_us={} flip_us={} show_us={} queue_us={} fence_waits={} pipelines={} unchanged={} repainted={}",
        r.frames,
        stage(&s.record),
        stage(&s.wait),
        stage(&s.draw),
        stage(&s.flip),
        stage(&s.show),
        stage(&s.queue),
        r.fence_waits,
        if r.pipelines_loaded { "kept" } else { "new" },
        r.unchanged,
        r.repainted
    ) + &match std::env::var("FL_RASTER_CHECK_DAMAGE") {
        Ok(v) if !matches!(v.trim(), "" | "0") => {
            format!(" repainted_wrong={}", r.repainted_wrong)
        }
        _ => String::new(),
    }
}

/// `memory: block_mib=… peak_device_mib=… peak_host_mib=… need=… ahead_ms=…
/// reserved_mib=… uploads_released_mib=… trims=…`: the block the device took its own memory in, the most
/// that was allocated at once from the blocks, of each kind, whether what a
/// run of this app before needed was known: `kept` or `new`, how long
/// making the pass's buffers took once the app was first idle, `-` where no
/// run before clipped or needed that much, this run had made them by then,
/// or the app was never idle, and the
/// most memory the device had from the driver at once, blocks and the
/// memory of images given their own: no less than either peak, and what
/// it is above what was allocated then is in blocks and unused (#341).
/// Then the upload and readback buffers given back while the raster thread
/// had nothing to do (#352) or memory was short, and last how many times memory was
/// said to be short and what could be made again let go of (#343).
fn memory_line(r: &fl_raster::Rastered) -> String {
    let mib = |bytes: u64| bytes.div_ceil(1 << 20);
    format!(
        "memory: block_mib={} peak_device_mib={} peak_host_mib={} need={} ahead_ms={} reserved_mib={} uploads_released_mib={} trims={}",
        mib(r.memory_block),
        mib(r.memory_peak.0),
        mib(r.memory_peak.1),
        if r.memory_remembered { "kept" } else { "new" },
        r.pass_buffers_ahead.map_or_else(
            || "-".to_owned(),
            |d| format!("{:.1}", d.as_secs_f64() * 1e3)
        ),
        mib(r.memory_reserved),
        mib(r.upload_buffers_released),
        r.trims
    )
}

/// `vsync: frames=… interval_us=…`: how many frames were begun at vsync, and
/// the spacing of the last [`fl_shell::RECENT`] of their times, each interval
/// in microseconds. `None` with fewer than two.
fn vsync_line(times: &fl_shell::Recent<i64>) -> Option<String> {
    if times.count() < 2 {
        return None;
    }
    let gaps: Vec<String> = times
        .iter()
        .zip(times.iter().skip(1))
        .map(|(a, b)| (b - a).to_string())
        .collect();
    Some(format!(
        "vsync: frames={} interval_us={}",
        times.count(),
        gaps.join(",")
    ))
}

/// `layers=… pictures=… draws=…` for a frame line.
fn summary(scene: &fl_ui::Scene) -> String {
    use fl_ui::LayerOp;
    let (mut layers, mut pictures, mut draws) = (0, 0, 0);
    for op in &scene.ops {
        match op {
            LayerOp::AddPicture { picture, .. } => {
                pictures += 1;
                draws += picture.draws().len();
            }
            // A leaf, as a picture is, and no picture.
            LayerOp::Pop | LayerOp::AddTexture { .. } => {}
            _ => layers += 1,
        }
    }
    format!("layers={layers} pictures={pictures} draws={draws}")
}

/// A scene's operations, one per line, each picture's draws indented under
/// it: the kinds only, no geometry, so a test can check the structure the
/// framework built while the golden checks the pixels.
fn outline(scene: &fl_ui::Scene) -> String {
    use fl_ui::{Draw, LayerOp};
    use std::fmt::Write;
    // The variant name of a Debug rendering: `Rect { .. }` is `Rect`.
    fn kind(d: &impl std::fmt::Debug) -> String {
        let s = format!("{d:?}");
        s.split(|c: char| !c.is_alphanumeric())
            .next()
            .unwrap_or_default()
            .to_owned()
    }
    fn draws(out: &mut String, depth: usize, list: &[Draw]) {
        for d in list {
            let _ = writeln!(out, "{:w$}{}", "", kind(d), w = depth * 2);
            if let Draw::Picture(p) = d {
                draws(out, depth + 1, p.draws());
            }
        }
    }
    let mut out = String::new();
    let mut depth = 1usize;
    for op in &scene.ops {
        if matches!(op, LayerOp::Pop) {
            depth = depth.saturating_sub(1).max(1);
        }
        let _ = writeln!(out, "{:w$}{}", "", kind(op), w = depth * 2);
        match op {
            LayerOp::Pop | LayerOp::AddTexture { .. } => {}
            LayerOp::AddPicture { picture, .. } => draws(&mut out, depth + 1, picture.draws()),
            _ => depth += 1,
        }
    }
    out
}

/// `run-app`'s options.
#[derive(Debug, Default)]
struct AppArgs {
    view: fl_shell::ViewConfig,
    png: Option<std::path::PathBuf>,
    frames_dir: Option<std::path::PathBuf>,
    assets: Option<std::path::PathBuf>,
    ops: bool,
    /// `--frame-lines`: a line for each frame on a display or in a window
    /// too.
    frame_lines: bool,
    natives: bool,
    styles: bool,
    fonts: Vec<(String, std::path::PathBuf)>,
    /// `--message`: a channel, and the message's text, `None` for null.
    messages: Vec<(String, Option<String>)>,
    /// `--input`: a script of input events.
    input: Option<std::path::PathBuf>,
    /// `--keymap`: the XKB layout and variant a script's keys are resolved
    /// against.
    keymap: Option<(String, String)>,
    /// `--compose`: the locale whose compose table the keys compose by, a
    /// script's, a board's or a Wayland window's; the environment's if not
    /// given.
    compose: Option<String>,
    frames: Option<u64>,
    /// `--kms`: frames go to a display, not offscreen.
    kms: bool,
    /// `--window`: frames go to a window of their own, not offscreen.
    window: bool,
    /// `--shell` and the options beside it: how a Wayland compositor is to
    /// show the window.
    #[cfg(all(feature = "window", target_os = "linux"))]
    shell: window::How,
    /// `--fullscreen`: the window has no frame and is the whole of the
    /// primary monitor.
    #[cfg(all(feature = "window", windows))]
    fullscreen: bool,
    /// A size given with `@dpr`: the view's scale is that, not the
    /// window's display's.
    dpr_given: bool,
    /// `--hz` given: frames are begun at that rate, not the window's
    /// display's.
    hz_given: bool,
    /// `--lease`: the display is leased, from the Wayland compositor if
    /// `lease_manager` is none.
    lease: bool,
    /// `--lease-manager`: the lease of AGL's lease manager by this name.
    lease_manager: Option<String>,
    /// `--lease-device`: of the compositor's cards, the one by this node.
    lease_device: Option<std::path::PathBuf>,
    /// `--connector`: which display, `HDMI-A-1`; the first with one if not
    /// given.
    connector: Option<String>,
    /// `--mode`: the display's mode of this size, and of the rate nearest
    /// this one; its preferred mode if not given.
    mode: Option<(u32, u32, Option<f64>)>,
    /// `--capture`: Print Screen writes what the display shows here.
    capture: Option<std::path::PathBuf>,
    /// `--times`: where the frames' time went, at the end.
    times: bool,
    /// `--record-gpu-pipelines`: the Flutter GPU pipelines the run draws
    /// with are added to this file, which has these already.
    gpu_pipelines: Option<(std::path::PathBuf, Vec<String>)>,
    /// `--open-urls`: an app's `url_launcher` opens URLs with `xdg-open`;
    /// without it none is opened, and the plugin says so.
    open_urls: bool,
    /// `--io-concurrency`: how many of dart:io's blocking calls run at
    /// once; [`fl_dart_vm::default_io_concurrency`] if not given.
    io_concurrency: Option<usize>,
    /// `--decode-threads`: how many threads decode images;
    /// [`fl_ui::default_decode_threads`] if not given.
    decode_threads: Option<usize>,
    /// `--old-gen-mib`: the most the Dart heap's old generation may hold,
    /// in MiB; no limit if not given.
    old_gen_mib: Option<u32>,
    /// `--low-memory`: memory is said to be short, once, when this many
    /// frames have been drawn.
    low_memory: Option<u64>,
}

impl AppArgs {
    /// Whether each frame is a line on stdout. On a display or in a window
    /// an app runs for as long as its user likes, with no one reading them,
    /// and the UI thread would wait for a slow console at each.
    fn says_frames(&self) -> bool {
        self.ops || self.frame_lines || !(self.kms || self.window)
    }
}

/// `[WxH[@dpr]] [--assets DIR] [--png out.png] [--frames-dir DIR] [--ops] [--frame-lines] [--natives] [--styles] [--font FAMILY=PATH]... [--message CHANNEL[=TEXT]]... [--input SCRIPT] [--keymap LAYOUT[:VARIANT]] [--compose LOCALE] [--frames N] [--hz H] [--times] [--record-gpu-pipelines FILE] [--open-urls] [--io-concurrency N] [--decode-threads N] [--old-gen-mib N] [--low-memory N] [--kms [--lease [--lease-device NODE] | --lease-manager NAME] [--connector NAME] [--mode WxH[@HZ]] [--capture out.png]] [--window [--shell auto|xdg|agl|ivi|simple] [--shell-role ROLE] [--activation-area X,Y,WxH] [--ivi-surface ID] [--fullscreen] [--output NAME] [--app-id ID]]`,
/// in any order; no size is the default view. Sizes are physical pixels.
/// `--assets` names the app's asset bundle; without it, `<app>.assets` beside
/// the program is used if it is there, as `tools/flutter-app/build.sh` puts
/// it. The app may be a Linux bundle's directory instead, `lib/libapp.so`
/// and `data/flutter_assets` in it, as `flutter build linux` and build.sh
/// lay one out: a plugin that looks beside the running executable
/// (`package_info_plus` reads `data/flutter_assets/version.json` there)
/// finds the app's own when fl-dart is copied into the bundle and run from
/// it. `--open-urls` lets `url_launcher` open URLs with `xdg-open`.
/// `--io-concurrency` sets how many of dart:io's blocking calls (files,
/// directories, DNS lookups) run at once, each on a VM worker; twice the
/// CPUs, from 4 to 32, if not given.
/// `--decode-threads` sets how many threads decode images, from 1 to 8;
/// half the CPUs, from 1 to 4, if not given.
/// `--old-gen-mib` limits the Dart heap's old generation, in MiB: past it
/// the app gets an `OutOfMemoryError` it may catch, where without one the
/// heap grows until the system has no more. Where the VM itself finds no
/// room, its collector moving an object or the error being made, it ends
/// the run: a limit is for the large allocation refused, not a guarantee.
/// `--low-memory` says memory is short once N frames have been drawn, as
/// the kernel's report of it would: to see what an app does when told.
/// `--frames-dir` writes every frame there, `frame-NNNN.png`, as `--png`
/// writes the last. Each frame drawn off screen is a line on stdout, `frame N: ...`; on a display
/// or in a window, where frames go on for as long as the app does, only with `--frame-lines` or
/// `--ops`, which prints each frame's [`outline`] after its line; `--natives`, at the end, every
/// dart:ui native the app called; `--styles`, each paragraph and text
/// style as fl-text decoded it; `--font` registers a font file under a
/// family before the app starts, as a test harness loads one; `--message` sends the framework a
/// message on a channel, its text as UTF-8 or null without one, once `main` has run, in the order
/// given, and prints each response as `response CHANNEL: ...` ([`response_line`]); `--input` plays a
/// script of input events (fl-input-script) once the app has drawn its first frame, and the app runs
/// until the script has ended and it has nothing left to do, each mouse cursor the framework asks
/// for meanwhile printed as `mouse cursor: NAME`; `--keymap` names the XKB layout, and a
/// variant of it, that the script's keys are resolved against (`us` by default; needs the `kms`
/// feature); `--frames` stops after N frames rendered;
/// `--hz` sets the vsync rate (60 by default); `--times` prints, at the end, where the frames'
/// time went: the UI thread's builds and the raster thread's stages.
/// `--record-gpu-pipelines` adds the Flutter GPU pipelines the run draws with to a file, for
/// `prepare --gpu-pipelines` to build on another machine. `--kms` draws to a display, held through the seat,
/// at its mode's size and rate, a size given being ignored but for its `@dpr`, which may stand
/// alone; `--connector` names the display (`HDMI-A-1`), the first with one if not given, and
/// `--mode` one of its modes by size, at the rate nearest the one said or its fastest, where its
/// preferred mode is more than the board draws at (needs the `kms` feature). With `--kms` and no `--input` the seat's keyboards, mice and touch screens are
/// the app's input, on `--keymap`'s layout, and the app runs until `--frames` or until it is
/// stopped; `--capture` then makes Print Screen write what the display shows, the mouse's cursor
/// with it, to a PNG, the first as named and those after numbered. `--lease` draws to a display
/// the Wayland compositor leases out, not to one of the seat's, `--connector` naming it where
/// there are several: the compositor keeps the seat, so it has no input but `--input`'s (needs
/// the `window` feature too). `--lease-manager` has the display from AGL's drm-lease-manager
/// instead, by the name of one of its leases.
/// `--window` draws to a window of its own, opened at the size given and
/// at its display's scale unless an `@dpr` says otherwise; without `--input` the app runs
/// until `--frames` or until the window is closed, and closing it ends a run in any case (needs the `window`
/// feature). Minimized, the app is told it is hidden and builds no frame, as under any embedder: a run for
/// `--frames` waits there until the window is back or closed. On Linux it is a Wayland compositor's, shown by the shell `--shell` names: `xdg`, `agl`,
/// `ivi` or `simple`, or `auto`, the one that fits. `--fullscreen` is the whole of the output
/// `--output` names, by name or by number, the first if not given; `--app-id` is what the compositor knows the app by.
/// On Windows `--fullscreen` is a window with no frame over the whole of the primary monitor, the taskbar's part too,
/// and the view is that size, whatever size is given.
/// `--shell-role` makes it AGL's `background` or a panel, `panel-top`, `panel-bottom`, `panel-left` or `panel-right`,
/// and `--activation-area X,Y,WxH` says where over a background apps are shown. `--ivi-surface` is
/// the ID ivi-shell's controller knows it by. It has no input but a script's yet.
fn app_args(args: &[&str]) -> Option<AppArgs> {
    let mut app = AppArgs::default();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match *a {
            "--png" => app.png = Some(std::path::PathBuf::from(it.next()?)),
            "--frames-dir" => app.frames_dir = Some(std::path::PathBuf::from(it.next()?)),
            "--assets" => app.assets = Some(std::path::PathBuf::from(it.next()?)),
            "--ops" => app.ops = true,
            "--frame-lines" => app.frame_lines = true,
            "--natives" => app.natives = true,
            "--styles" => app.styles = true,
            "--font" => {
                let (family, file) = it.next()?.split_once('=')?;
                app.fonts
                    .push((family.to_owned(), std::path::PathBuf::from(file)));
            }
            "--message" => {
                let m = it.next()?;
                app.messages.push(match m.split_once('=') {
                    Some((channel, text)) => (channel.to_owned(), Some(text.to_owned())),
                    None => ((*m).to_owned(), None),
                });
            }
            "--input" => app.input = Some(std::path::PathBuf::from(it.next()?)),
            "--keymap" => {
                let k = it.next()?;
                let (layout, variant) = k.split_once(':').unwrap_or((k, ""));
                if layout.is_empty() {
                    return None;
                }
                app.keymap = Some((layout.to_owned(), variant.to_owned()));
            }
            "--compose" => app.compose = Some(it.next().filter(|l| !l.is_empty())?.to_string()),
            "--frames" => app.frames = Some(it.next()?.parse().ok().filter(|n| *n > 0)?),
            "--hz" => {
                app.view.refresh_rate = it.next()?.parse().ok().filter(|v: &f64| *v > 0.0)?;
                app.hz_given = true;
            }
            "--kms" => app.kms = true,
            "--lease" => app.lease = true,
            "--lease-manager" => {
                app.lease = true;
                app.lease_manager = Some(it.next()?.to_string());
            }
            "--lease-device" => {
                app.lease = true;
                app.lease_device = Some(std::path::PathBuf::from(it.next()?));
            }
            "--window" => app.window = true,
            #[cfg(all(feature = "window", target_os = "linux"))]
            "--fullscreen" => app.shell.fullscreen = true,
            #[cfg(all(feature = "window", windows))]
            "--fullscreen" => app.fullscreen = true,
            #[cfg(all(feature = "window", target_os = "linux"))]
            "--shell" | "--shell-role" | "--ivi-surface" | "--activation-area" | "--output"
            | "--app-id" => app.shell.take(a, it.next()?)?,
            "--times" => app.times = true,
            "--record-gpu-pipelines" => {
                app.gpu_pipelines = Some((std::path::PathBuf::from(it.next()?), Vec::new()));
            }
            "--open-urls" => app.open_urls = true,
            "--io-concurrency" => {
                app.io_concurrency = Some(it.next()?.parse().ok().filter(|n| *n > 0)?)
            }
            "--low-memory" => app.low_memory = Some(it.next()?.parse().ok()?),
            "--old-gen-mib" => app.old_gen_mib = Some(it.next()?.parse().ok().filter(|n| *n > 0)?),
            "--decode-threads" => {
                app.decode_threads = Some(
                    it.next()?
                        .parse()
                        .ok()
                        .filter(|n| (1..=fl_ui::MAX_DECODE_THREADS).contains(n))?,
                )
            }
            "--capture" => app.capture = Some(std::path::PathBuf::from(it.next()?)),
            "--mode" => {
                let said = it.next()?;
                let (size, hz) = match said.split_once('@') {
                    Some((size, hz)) => (size, Some(hz.parse().ok().filter(|v: &f64| *v > 0.0)?)),
                    None => (*said, None),
                };
                let (w, h) = size.split_once('x')?;
                app.mode = Some((w.parse().ok()?, h.parse().ok()?, hz));
            }
            "--connector" => {
                app.connector = Some(it.next().filter(|c| !c.is_empty())?.to_string());
            }
            _ => {
                let (size, dpr) = match a.split_once('@') {
                    Some((size, dpr)) => (size, Some(dpr)),
                    None => (*a, None),
                };
                // `@dpr` alone: a display's size is its mode's.
                if !size.is_empty() {
                    let (w, h) = size.split_once('x')?;
                    app.view.width = w.parse().ok().filter(|v: &f64| *v >= 1.0)?;
                    app.view.height = h.parse().ok().filter(|v: &f64| *v >= 1.0)?;
                }
                if let Some(dpr) = dpr {
                    app.view.device_pixel_ratio = dpr.parse().ok().filter(|v: &f64| *v > 0.0)?;
                    app.dpr_given = true;
                }
            }
        }
    }
    Some(app)
}

fn config(path: &str) -> IsolateConfig {
    IsolateConfig {
        script_uri: path.to_owned(),
        ..IsolateConfig::default()
    }
}

fn run_main(isolate: &mut fl_dart_vm::Isolate<'_>, args: &[&str]) -> Result<(), DartError> {
    isolate.enter()?.with(|s| {
        s.invoke_main(args)?;
        s.run_loop()
    })
}

/// The L5 harness's in-process half (brief §11): create, run and shut down
/// `n` isolates from one program in one VM, and report resident memory and
/// open descriptors before and after. The lane compares the two, under ASan
/// or valgrind; a count that grows with `n` is the leak.
fn cycle(path: &str, n: u32) -> Result<(), Failure> {
    let vm = start_vm(None, None)?;
    // Dropped before `vm`: no poster is in the VM when it is cleaned up.
    let _posters = ffi::Posters;
    #[cfg(feature = "jit")]
    let program = std::fs::read(path).map_err(|e| Failure::Other(format!("{path}: {e}")))?;
    #[cfg(feature = "aot")]
    let program = std::sync::Arc::new(fl_dart_vm::AotSnapshot::open(path.as_ref())?);
    let quiet = IsolateConfig {
        print: std::sync::Arc::new(|_| {}),
        ..config(path)
    };

    // Samples after the first cycle (which warms caches the VM keeps for its
    // lifetime), after a tenth of the run, and at the end. Growth from the
    // tenth to the end is what a per-cycle leak shows up in; the first
    // cycle's one-time growth does not count against it.
    // Each tenth's end sampled too, to tell a step from a slope.
    let tenth = (n / 10).max(1);
    let (mut warm, mut mid) = (None, None);
    let mut tenths = Vec::with_capacity(10);
    let mut kinds = Vec::with_capacity(10);
    let mut threads = Vec::with_capacity(10);
    // Sampled with the VM's page cache emptied. It keeps the 512 kB
    // pages of an isolate that shut down for the next, up to one new
    // space's worth for the process's life, and fills to the most any
    // cycle gave back: burst's racing posters reached that at cycle 850
    // of 1,000 once, a 512 kB step, and every sample held about 17 MB
    // of it. In an app the frame loop's idle notifications empty it, as
    // the engine's; a cycle here ends before one would.
    let sample = || {
        vm.notify_low_memory();
        usage_now()
    };
    for i in 0..n {
        #[cfg(feature = "jit")]
        let mut isolate = vm.isolate_from_kernel(&program, quiet.clone())?;
        #[cfg(feature = "aot")]
        let mut isolate = vm.isolate_from_aot(&program, quiet.clone())?;
        run_main(&mut isolate, &[])?;
        isolate.shutdown();
        // A cycle's posters go with it, so none accumulate over a run.
        ffi::join_posters();
        if i == 0 {
            warm = Some(sample());
        }
        if i + 1 == tenth {
            mid = Some(sample());
        }
        if ends_a_tenth(i, n) {
            tenths.push(sample().0);
            kinds.push(rss_by_kind());
            threads.push(thread_count());
        }
    }
    let end = sample();
    let warm = warm.unwrap_or(end);
    let mid = mid.unwrap_or(end);
    println!(
        "cycles={n} rss_warm_kb={} rss_tenth_kb={} rss_end_kb={} rss_tenths_kb={} {} threads_tenths={} fds_warm={} fds_end={} persistent_handles={}",
        warm.0,
        mid.0,
        end.0,
        joined(&tenths),
        kinds_report(&kinds),
        joined(&threads),
        warm.1,
        end.1,
        fl_dart_vm::live_persistent_handles()
    );
    Ok(())
}

/// Whether cycle `i` of `n` is the last of a tenth of them: cycles
/// (k n / 10) for k of 1 to 10, so ten samples, the last at the end, or
/// fewer if `n` is under ten.
fn ends_a_tenth(i: u32, n: u32) -> bool {
    ends_a_part(i, n, 10)
}

/// How many readings of memory `app-cycle` takes over a run, for a trend:
/// a multiple of ten, so that each tenth's end is one of them. On Windows,
/// whose soak holds a drawn run by the trend of 40 (#419); elsewhere the
/// tenths alone, for no reading more to settle the device for or to empty
/// the VM's page cache at.
const READINGS: u32 = if cfg!(windows) { 40 } else { 10 };

/// Whether cycle `i` of `n` is the last of one of `parts` parts of them:
/// cycles (k n / parts) for k of 1 to `parts`, the last at the end, fewer
/// if `n` is under `parts`.
fn ends_a_part(i: u32, n: u32, parts: u32) -> bool {
    let (c, n, parts) = (u64::from(i) + 1, u64::from(n), u64::from(parts));
    (1..=parts).any(|k| (k * n / parts).max(1) == c)
}

/// Which kind of mapping RSS is in, from `/proc/self/smaps`: the malloc
/// heap, anonymous mappings, the Dart VM's own (`dart-heap`, `dart-code`,
/// `dart-zone`, named by the VM on Linux 5.17 and later; counted as
/// anonymous on an older kernel), `memfd` mappings (a software Vulkan
/// driver's device memory) and mapped files.
///
/// On Windows, whose mappings are not of these kinds, the bytes in the
/// heap's blocks in use as the heap, what is committed outside it as
/// anonymous, and `private`: the private commit, which beside the two tells
/// how much more the heap holds free. Zero elsewhere.
const RSS_KINDS: [&str; 6] = ["heap", "anon", "dart", "memfd", "file", "private"];

/// RSS in kB by [`RSS_KINDS`] on macOS, as `usage_now` reads it: the bytes
/// malloc's blocks in use hold as the heap, and the rest as anonymous. The
/// Dart VM's mappings are not told apart there, files' pages are not
/// counted apart, and a GPU's memory is not in the resident size at all.
#[cfg(target_os = "macos")]
fn rss_by_kind() -> [u64; 6] {
    let (total, heap) = process::in_use_kb();
    [heap, total.saturating_sub(heap), 0, 0, 0, 0]
}

/// The memory in use in kB by [`RSS_KINDS`] on Windows, as `usage_now` reads
/// it, and the private commit. The Dart VM's pages are not told apart.
#[cfg(windows)]
fn rss_by_kind() -> [u64; 6] {
    let (total, heap) = process::in_use_kb();
    [heap, total - heap, 0, 0, 0, process::private_kb()]
}

/// RSS in kB by [`RSS_KINDS`], for telling which one a step in a soak is
/// in; zeros where procfs cannot be read.
#[cfg(not(any(windows, target_os = "macos")))]
fn rss_by_kind() -> [u64; 6] {
    let mut kb = [0u64; 6];
    let Ok(smaps) = std::fs::read_to_string("/proc/self/smaps") else {
        return kb;
    };
    let mut kind = 1usize;
    for line in smaps.lines() {
        if let Some(rest) = line.strip_prefix("Rss:") {
            kb[kind] += rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0);
            continue;
        }
        // A mapping's header: an address range, then perms, offset,
        // device, inode and an optional name.
        let mut fields = line.split_whitespace();
        let Some(range) = fields.next() else { continue };
        if !range.contains('-') || !range.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
            continue;
        }
        let name = fields.nth(4).unwrap_or("");
        kind = if name == "[heap]" {
            0
        } else if name.starts_with("[anon:dart-") {
            2
        } else if name.starts_with("/memfd:") {
            3
        } else if name.starts_with('/') {
            4
        } else {
            1
        };
    }
    kb
}

/// `malloc_trim(0)`: glibc gives back the free pages anywhere in its heap,
/// not only above the last block in use. Nothing elsewhere.
#[cfg(not(any(windows, target_os = "macos")))]
fn trim_malloc() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        extern "C" {
            fn malloc_trim(pad: usize) -> std::ffi::c_int;
        }
        // SAFETY: glibc's malloc_trim takes no pointer and is safe to call
        // from any thread at any time; it only takes malloc's own locks.
        unsafe {
            malloc_trim(0);
        }
    }
}

/// The process's threads, as the system counts them.
#[cfg(any(windows, target_os = "macos"))]
fn thread_count() -> u64 {
    process::thread_count()
}

/// The process's threads, from `/proc/self/status`; zero where it cannot
/// be read. A thread pool that grows once keeps the stacks it started.
#[cfg(not(any(windows, target_os = "macos")))]
fn thread_count() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix("Threads:"))
                .and_then(|v| v.trim().parse().ok())
        })
        .unwrap_or(0)
}

/// `build_us_mean`, `build_us_p50`, `build_us_p99` and `build_us_max`: the
/// frames' build times, `_beginFrame` to `render`, over the whole run; all
/// zero if none rendered. Of a cycle past [`fl_shell::RECENT`] frames, its
/// last so many.
fn builds_report(builds: &mut [u64]) -> String {
    builds.sort_unstable();
    let at = |q: usize| builds.get((builds.len() * q / 100).min(builds.len().saturating_sub(1)));
    let mean = if builds.is_empty() {
        0
    } else {
        builds.iter().sum::<u64>() / builds.len() as u64
    };
    format!(
        "build_us_mean={mean} build_us_p50={} build_us_p99={} build_us_max={}",
        at(50).copied().unwrap_or(0),
        at(99).copied().unwrap_or(0),
        builds.last().copied().unwrap_or(0),
    )
}

/// What a script of input did over an `app-cycle`: the frames input asked
/// for and how long each took to show it, from its oldest event to the end
/// of its `_drawFrame` (brief M4 §15), the motion dropped, and the keys.
/// All zero with no `--input`.
fn input_report(
    latency_us: &mut [u64],
    frames: u64,
    dropped: u64,
    keys: fl_shell::KeyCounts,
) -> String {
    latency_us.sort_unstable();
    let at = |q: usize| {
        let i = (latency_us.len() * q / 100).min(latency_us.len().saturating_sub(1));
        latency_us.get(i).copied().unwrap_or(0)
    };
    format!(
        "input_frames={frames} input_latency_us_p50={} input_latency_us_p90={} input_latency_us_max={} \
         input_dropped={dropped} keys_events={} keys_handled={} keys_unhandled={} keys_text={}",
        at(50),
        at(90),
        latency_us.last().copied().unwrap_or(0),
        keys.events,
        keys.handled,
        keys.unhandled,
        keys.text,
    )
}

/// `atlas_compactions_tenths`, `atlas_growths_tenths` and
/// `atlas_overflow_tenths`, from the raster thread's counters at each
/// sample: whether a step in a soak lands with the atlas's first repack,
/// which is how it evicts.
fn atlas_report(samples: &[fl_raster::AtlasCounts]) -> String {
    let series =
        |f: fn(&fl_raster::AtlasCounts) -> u64| joined(&samples.iter().map(f).collect::<Vec<_>>());
    format!(
        "atlas_compactions_tenths={} atlas_growths_tenths={} atlas_overflow_tenths={}",
        series(|a| a.compactions),
        series(|a| a.growths),
        series(|a| a.overflow_pages as u64),
    )
}

/// One `rss_<kind>_tenths_kb=a,b,c` per kind, from samples of
/// [`rss_by_kind`].
fn kinds_report(samples: &[[u64; 6]]) -> String {
    RSS_KINDS
        .iter()
        .enumerate()
        .map(|(i, kind)| {
            let v: Vec<u64> = samples.iter().map(|s| s[i]).collect();
            format!("rss_{kind}_tenths_kb={}", joined(&v))
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// `v` as `a,b,c`, one report value.
fn joined(v: &[u64]) -> String {
    v.iter().map(u64::to_string).collect::<Vec<_>>().join(",")
}

/// (The private memory in use in kB, open handles): Windows's nearest to
/// RSS after `malloc_trim`, which it has nothing like (see
/// `process::in_use_kb`), and to open descriptors. The handles are of every
/// kernel object the process holds, threads and events among them, not of
/// files alone.
#[cfg(windows)]
fn usage_now() -> (u64, usize) {
    (process::in_use_kb().0, process::handle_count())
}

/// (The resident size in kB with malloc's free pages taken out, open
/// descriptors), as macOS counts them for the process: what Linux's are
/// after `malloc_trim`, which macOS has nothing like (see
/// `process::in_use_kb`).
#[cfg(target_os = "macos")]
fn usage_now() -> (u64, usize) {
    (process::in_use_kb().0, process::descriptor_count())
}

/// (VmRSS in kB, open descriptors), from procfs, with malloc's free pages
/// given back first.
///
/// glibc returns free memory to the system only from the top of its heap.
/// A large block freed in the middle stays resident, and whether the next
/// one of that size reuses the hole or takes a mapping of its own depends
/// on what else was allocated meanwhile: text's 1.6 MB font copy, made
/// each cycle, sat in such a hole in most runs and moved out of it in one
/// of four or five, between cycle 30 and 60, leaving the hole behind. Read
/// after `malloc_trim`, RSS is memory in use, not memory malloc keeps for
/// reuse, as the VM's page cache is emptied for `cycle`'s samples.
#[cfg(not(any(windows, target_os = "macos")))]
fn usage_now() -> (u64, usize) {
    trim_malloc();
    let rss = std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix("VmRSS:"))
                .and_then(|v| v.split_whitespace().next()?.parse().ok())
        })
        .unwrap_or(0);
    let fds = std::fs::read_dir("/proc/self/fd")
        .map(|d| d.count())
        .unwrap_or(0);
    (rss, fds)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_is_a_line_off_screen_or_where_asked_for() {
        let says = |args: &[&str]| app_args(args).unwrap().says_frames();
        assert!(says(&[]));
        assert!(says(&["--png", "out.png"]));
        for shown in ["--kms", "--window"] {
            assert!(!says(&[shown]), "{shown}");
            assert!(!says(&[shown, "--frames", "30", "--times"]), "{shown}");
            assert!(says(&[shown, "--frame-lines"]), "{shown}");
            assert!(says(&[shown, "--ops"]), "{shown}");
        }
    }
}
