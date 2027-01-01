//! L5: leaks and soak, through the real binary (brief §11).
//!
//! Slow, so each test is `#[ignore]`d with the command that runs it; a plain
//! `cargo test` lists them as ignored rather than leaving them out. The soak
//! lane runs them in a release build:
//!
//!     cargo test --release -p fl-dart-cli --test soak -- --ignored
//!
//! Same environment as the L2 suite (`FL_DART_SDK_BIN`, and for cross lanes
//! `FL_DART_TEST_RUNNER`). The valgrind test needs `valgrind` on PATH and
//! fails without it.

#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use common::{compile, fl_dart, MODE};
use std::collections::HashMap;

/// The programs every soak runs: the empty case, the event loop with a timer,
/// both FFI crossings, and many threads posting at once.
const PROGRAMS: [&str; 4] = ["hello", "loop", "ffi", "burst"];

/// Growth allowed from a tenth of the way through a run to its end. Over 900
/// cycles this catches a leak of roughly 600 bytes per cycle; measured growth
/// over that span is 0-20 kB, AOT and JIT.
///
/// JIT once grew about 130 bytes per cycle: the VM's default ring timeline
/// recorder kept every thread's metadata. fl-dart-vm turns the recorder off
/// (docs/m2-status.md); this limit is what would catch it coming back.
const RSS_GROWTH_LIMIT_KB: u64 = 512;

/// How far an app's RSS may grow by [`app_growth`], drawn or typed into:
/// [`RSS_GROWTH_LIMIT_KB`], and on Windows twice that. Its working set moves
/// with nothing leaked: gif's 20 cycles grew 112 to 608 kB over five runs,
/// and private commit no less, -348 to 560; fragment_wide's 300 grew -220
/// to 360 alone, and 584 with the other soaks drawing at once. 1 MB over six
/// tenths is about 6 kB a cycle at 300, and at gif's 20 about 85 kB, a
/// fifth of one of its 470 kB frames.
#[cfg(feature = "aot")]
const APP_RSS_GROWTH_LIMIT_KB: u64 = if cfg!(windows) {
    2 * RSS_GROWTH_LIMIT_KB
} else {
    RSS_GROWTH_LIMIT_KB
};

/// How far a drawn app's working set and private commit may each rise on
/// Windows by [`trend_of`], over six tenths, in runs of at least
/// [`TREND_MIN_CYCLES`]: 2 MB.
///
/// On the Arm64 runners text, text_churn's and fragment_wide's working set
/// and private commit swing 2 to 4 MB from one tenth to the next, device
/// memory flat, and [`app_growth`]'s medians of three land on either side of
/// it by chance: failing at 1,140 to 4,188 kB on runs whose private commit's
/// trend was 152 to 738, and passing at -216 to 720 on runs whose trend was
/// -175 to 619. With nine tenths and a swing that large no measure both
/// passes a run with nothing leaked and catches a small leak: against a
/// swing of ±2 MB at random, this fails about 1 in 100 runs with nothing
/// leaked, and catches a leak of 20 kB a cycle over 300 cycles in about 19
/// of 20, of 12 kB in half, of 6 kB in one in six. The median check at 1 MB
/// failed one in five with nothing leaked. In the 100 cycles text_churn's
/// and ticker's runs are, 2 MB is about 34 kB a cycle, where it was 17. More
/// tenths a run would catch more.
#[cfg(all(feature = "aot", windows))]
const DRAWN_TREND_LIMIT_KB: u64 = 4 * RSS_GROWTH_LIMIT_KB;

/// The fewest cycles a drawn app's run is held by its trend in, on Windows:
/// in a shorter one, 2 MB is too much a cycle (gif's 20 would let 170 kB a
/// cycle through), and [`app_growth`] holds it as elsewhere.
#[cfg(all(feature = "aot", windows))]
const TREND_MIN_CYCLES: u32 = 100;

/// text_churn's mean build time a frame, `_beginFrame` to `render` as the
/// engine's `FrameTiming` counts it, over 10,000 frames of text never the
/// same: a quarter of a 60 Hz frame. Raster time is not in it; a full
/// pipeline makes a scene wait after `render`, not before. Locally,
/// release, 4 cores: 0.39 ms mean, 0.27 ms median, 3.6 to 7.8 ms at the
/// 99th percentile, mostly each cycle's first frame building the tree.
#[cfg(feature = "aot")]
const CHURN_BUILD_BUDGET_US: u64 = 4_000;

fn cycle_report(prog: &std::path::Path, n: u32) -> Report {
    report(&["cycle".as_ref(), prog.as_os_str(), n.to_string().as_ref()])
}

/// The `key=value` line a leak-harness command prints: its numbers by key,
/// and the line as printed, which a failure shows whole, `rss_tenths_kb`'s
/// ten samples in order among them.
struct Report {
    line: String,
    values: HashMap<String, u64>,
}

impl std::ops::Index<&str> for Report {
    type Output = u64;

    fn index(&self, key: &str) -> &u64 {
        self.values
            .get(key)
            .unwrap_or_else(|| panic!("no {key} in {}", self.line))
    }
}

impl std::fmt::Debug for Report {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.line)
    }
}

#[cfg(feature = "aot")]
impl Report {
    /// One of the line's lists, `key=a,b,...`, in order; empty if absent.
    fn list(&self, key: &str) -> Vec<u64> {
        self.line
            .split_whitespace()
            .find_map(|kv| kv.strip_prefix(key)?.strip_prefix('='))
            .map(|list| list.split(',').filter_map(|v| v.parse().ok()).collect())
            .unwrap_or_default()
    }
}

/// The report a leak-harness command prints, from `args`.
fn report(args: &[&std::ffi::OsStr]) -> Report {
    // One malloc arena. With glibc's default, burst's threads land in new
    // arenas now and then and RSS steps up 0.5-1.5 MB at random: 3,000
    // cycles measured flat, 6,000 grew 1.5 MB. With one arena 6,000 cycles
    // grow 40 kB. A leak still grows linearly here; valgrind checks the rest.
    //
    // And a fixed mmap threshold. glibc raises it each time a large mmapped
    // block is freed, so the images app's textures, allocated and freed by
    // lavapipe each cycle, move from mmap to the heap and back, and RSS
    // wanders about 1 MB: 300 cycles measured +876 kB, 2,700 cycles ended
    // 696 kB below their tenth. Fixed at 128 kB, glibc's starting value,
    // 300 and 900 cycles grow 0 to 364 kB.
    let begun = std::time::Instant::now();
    let o = common::fl_dart_cmd()
        .env("MALLOC_ARENA_MAX", "1")
        .env("MALLOC_MMAP_THRESHOLD_", "131072")
        .env("MALLOC_TRIM_THRESHOLD_", "131072")
        .args(args)
        .output()
        .unwrap();
    assert!(o.status.success(), "{o:?}{}", gpu_resets_since(begun));
    common::assert_natives_resolved(&o);
    let line = String::from_utf8_lossy(&o.stdout).trim().to_owned();
    let values = line
        .split_whitespace()
        .filter_map(|kv| kv.split_once('='))
        // The lists, read from the line.
        .filter(|(k, _)| {
            !k.ends_with("_tenths_kb") && !k.ends_with("_tenths") && !k.ends_with("_readings_kb")
        })
        .map(|(k, v)| (k.to_owned(), v.parse().unwrap()))
        .collect();
    Report { line, values }
}

/// How far the Dart heap's resident pages may end above where they were a
/// tenth of the way in: see [`growth_apart_from_dart`].
#[cfg(feature = "aot")]
const DART_HEAP_STEP_LIMIT_KB: u64 = 2048;

/// A run's growth from its tenth to its end with the Dart heap's pages
/// taken out, and the Dart heap's own, both in kB.
///
/// An app typed into for thousands of frames a cycle is sampled wherever
/// its collector happens to be: text_field's Dart heap reads 5.4 to 6.7 MB
/// from one tenth to the next on the same commit, and a low first sample
/// alone put a run 1.1 MB over a 512 kB limit. The isolate is shut down
/// each cycle, so nothing in its heap outlives one; what a leak across
/// cycles grows is everything else, held to the limit as before, with the
/// heap held to a step of its own.
///
/// Where RSS is not read by kind, as on Windows, the heap cannot be taken
/// out: the whole RSS by [`app_growth`], whose middle samples stand for the
/// tenths where one alone may be off, and no step of the heap's.
#[cfg(feature = "aot")]
fn growth_apart_from_dart(r: &Report) -> (u64, u64) {
    let by_kind = ["heap", "anon", "dart", "memfd", "file"].iter().any(|k| {
        r.list(&format!("rss_{k}_tenths_kb"))
            .iter()
            .any(|&kb| kb != 0)
    });
    if cfg!(windows) || !by_kind {
        return (app_growth(r), 0);
    }
    let dart = r.list("rss_dart_tenths_kb");
    let (first, last) = (
        dart.first().copied().unwrap_or(0),
        dart.last().copied().unwrap_or(0),
    );
    let rest = |total: u64, dart: u64| total.saturating_sub(dart);
    (
        rest(r["rss_end_kb"], last).saturating_sub(rest(r["rss_tenth_kb"], first)),
        last.saturating_sub(first),
    )
}

/// How far scenes' RSS, its memfd pages apart, may grow in
/// [`SCENES_CYCLES`], in kB, by [`scenes_growth`]: about 26 kB a cycle at
/// 120. On a desktop ten runs grew 946 at most, and five with 35 kB leaked
/// each cycle 1,730 at least.
#[cfg(all(feature = "aot", not(target_os = "macos")))]
const SCENES_RSS_GROWTH_LIMIT_KB: u64 = 1536;

/// On a Mac, over 360 cycles: about 17 kB a cycle over the 180 between the
/// halves compared, so 35 kB a cycle leaked would grow twice as much. Three
/// runs grew 410 to 1,518 kB; in some the memory apart from malloc's
/// blocks drifts up about 5 kB a cycle, and in others it is flat.
#[cfg(all(feature = "aot", target_os = "macos"))]
const SCENES_RSS_GROWTH_LIMIT_KB: u64 = 3072;

/// scenes' cycles. On a Mac its RSS rises about 2 MB over the first 80
/// cycles, as KosmicKrisp warms up: over 120 the two halves compared are
/// still in the rise, and grew 1,671 and 3,137 kB in two of three runs.
#[cfg(all(feature = "aot", target_os = "macos"))]
const SCENES_CYCLES: u32 = 360;
#[cfg(all(feature = "aot", not(target_os = "macos")))]
const SCENES_CYCLES: u32 = 120;

/// How far lavapipe's memfd pages may rise in a run whose passes take and
/// give back whole blocks of device memory, in kB, by [`scenes_growth`]:
/// under the smaller block, so one more of either kind that stays is over
/// it.
///
/// A device's blocks are 16 MiB and 8 (fl-raster's `DEVICE_BLOCK` and
/// `HOST_BLOCK`), and all of lavapipe's are memfd pages. Read with what
/// the app that ended made through Flutter GPU off the device
/// (`RasterThread::wait_settled`), scenes' ten tenths are 41,864 or
/// 42,516 kB in each of three runs, 652 kB apart, and grew nothing between
/// the two halves. Read before that, a reading
/// had the block those objects were in or had not, 107 to 108 MB eight
/// times and 124.5 twice in one CI run, and a block more in one half alone
/// failed this at 16 MiB twice, by 16,576 and 16,664 kB, with nothing more
/// allocated (#355).
#[cfg(feature = "aot")]
const MEMFD_STEP_LIMIT_KB: u64 = 5 << 10;

/// How far RSS apart from its memfd pages, and the memfd pages, grew from
/// the second to fifth tenths of a run to its last four, in kB: half the
/// run's cycles.
///
/// Each tenth is one reading of smaps. The RSS at the end, less memfd pages
/// read at the last tenth, failed runs with nothing leaked: it moves by up
/// to 3.8 MB between the two, with no cycle run (#234).
///
/// One tenth alone may be off: RSS by 3.9 MB in CI, so the medians are
/// compared, and memfd pages by 100 MB, always low, so the most are.
#[cfg(feature = "aot")]
fn scenes_growth(r: &Report) -> (u64, u64) {
    let kind = |k: &str| {
        let tenths = r.list(&format!("rss_{k}_tenths_kb"));
        assert_eq!(tenths.len(), 10, "{k}: {r:?}");
        tenths
    };
    let mut rest = [0; 10];
    for k in ["heap", "anon", "dart", "file"] {
        for (sum, kb) in rest.iter_mut().zip(kind(k)) {
            *sum += kb;
        }
    }
    let memfd = kind("memfd");
    let median = |tenths: &[u64]| {
        let mut four = tenths.to_vec();
        four.sort_unstable();
        (four[1] + four[2]) / 2
    };
    let most = |tenths: &[u64]| tenths.iter().copied().max().unwrap_or(0);
    (
        median(&rest[6..]).saturating_sub(median(&rest[1..5])),
        most(&memfd[6..]).saturating_sub(most(&memfd[1..5])),
    )
}

/// How far an app's RSS grew from the second to fourth tenths of its run to
/// the last three, in kB: the middle sample of each three against the
/// other's, six tenths apart. A leak grows with the cycles, and over six
/// tenths 512 kB is still about 3 kB a cycle at 300.
///
/// One sample alone may be off: text's malloc heap read 3 MB low at one
/// tenth and was back at the next, and at the second tenth, the one the
/// run was measured from, that failed CI twice, by 3,152 and 3,156 kB, on
/// runs that ended within 200 kB of their first tenth.
#[cfg(feature = "aot")]
fn app_growth(r: &Report) -> u64 {
    growth_of(r, "rss_tenths_kb")
}

/// How far the readings under `key` rose over a run, in kB: their trend
/// over six tenths, after the first tenth's end, the median of the slopes
/// between every two of them (Theil-Sen). A swing that comes and goes from
/// one reading to the next moves it little, where it moves a median of
/// three by all of it, and no one reading high or low moves it much, at
/// either end or between, as one moves a least-squares fit; a leak moves
/// every reading after it, and the slopes with them. The readings are a
/// multiple of ten, tenths or `app-cycle`'s 40, one at the end of each
/// tenth. Each tenth's is read; one between them that is 0 was taken with
/// the device not settled in time and is left out, and most are read.
#[cfg(all(feature = "aot", windows))]
fn trend_of(r: &Report, key: &str) -> u64 {
    let readings = r.list(key);
    let n = readings.len();
    assert!(n >= 10 && n.is_multiple_of(10), "{key}: {r:?}");
    let per_tenth = n / 10;
    assert!(
        readings
            .iter()
            .skip(per_tenth - 1)
            .step_by(per_tenth)
            .all(|&kb| kb > 0),
        "{key} not read: {r:?}"
    );
    // Those up to the first tenth's end are its warm-up, as RSS's is.
    let kb: Vec<(usize, u64)> = readings
        .iter()
        .copied()
        .enumerate()
        .skip(per_tenth)
        .filter(|&(_, kb)| kb > 0)
        .collect();
    assert!(2 * kb.len() > n - per_tenth, "{key}: most not read: {r:?}");
    let mut slopes: Vec<f64> = (0..kb.len())
        .flat_map(|i| (i + 1..kb.len()).map(move |j| (i, j)))
        .map(|(i, j)| (kb[j].1 as f64 - kb[i].1 as f64) / (kb[j].0 - kb[i].0) as f64)
        .collect();
    slopes.sort_unstable_by(f64::total_cmp);
    let mid = slopes.len() / 2;
    let median = if slopes.len().is_multiple_of(2) {
        (slopes[mid - 1] + slopes[mid]) / 2.0
    } else {
        slopes[mid]
    };
    (median * (6 * n / 10) as f64).max(0.0).round() as u64
}

/// [`app_growth`] of the tenths under `key`.
#[cfg(feature = "aot")]
fn growth_of(r: &Report, key: &str) -> u64 {
    let tenths = r.list(key);
    assert_eq!(tenths.len(), 10, "{key}: {r:?}");
    let middle = |three: &[u64]| {
        let mut three = three.to_vec();
        three.sort_unstable();
        three[1]
    };
    middle(&tenths[7..]).saturating_sub(middle(&tenths[1..4]))
}

/// How far a run's device memory may rise from the first half of its tenths
/// to the second, in kB: see [`assert_device_memory_flat`]. A Flutter GPU
/// texture kept on the device past its app raised it 4 MB a cycle.
#[cfg(feature = "aot")]
const DEVICE_MEMORY_RISE_LIMIT_KB: u64 = 1024;

/// The frames of each tenth whose device memory is compared: those that
/// are alike from one tenth to the next.
#[cfg(feature = "aot")]
#[derive(Clone, Copy)]
enum Compared {
    /// The frame with the most, where each cycle draws the same. The least
    /// may come from a frame drawn while Flutter GPU's commands were held
    /// (#133), which some tenths have and others do not: scenes' least is
    /// 39 MB in some and 138 MB in others, and its most 138 MB in all.
    Most,
    /// The frame with the least, where what is dropped waits for Dart's
    /// collector, and the most moves with it: gpu_churn's most is 183 to
    /// 191 MB on lavapipe, and its least under 5 MB.
    Least,
}

/// Holds the run's device memory flat: the least of the compared values
/// over the second half's tenths no more than
/// [`DEVICE_MEMORY_RISE_LIMIT_KB`] above the least over the first half's
/// after its first tenth, which is a warm-up as RSS's is; and at the end,
/// the application gone, no more than that above the least of any frame in
/// the second half. What the renderer makes once and keeps, an atlas grown
/// or the zeros an unbound slot is given, is in both.
#[cfg(feature = "aot")]
fn assert_device_memory_flat(name: &str, r: &Report, compared: Compared) {
    let low = r.list("device_memory_low_tenths_kb");
    let tenths = match compared {
        Compared::Most => r.list("device_memory_high_tenths_kb"),
        Compared::Least => low.clone(),
    };
    assert!(
        tenths.len() >= 4,
        "{name}: too few tenths drew a frame: {r:?}"
    );
    let half = tenths.len() / 2;
    let least = |s: &[u64]| s.iter().copied().min().unwrap_or(0);
    let (first, second) = (least(&tenths[1..half]), least(&tenths[half..]));
    assert!(
        second <= first + DEVICE_MEMORY_RISE_LIMIT_KB,
        "{name}: device memory rose from {first} kB to {second} kB: {r:?}"
    );
    assert!(
        r["device_memory_end_kb"] <= least(&low[half..]) + DEVICE_MEMORY_RISE_LIMIT_KB,
        "{name}: device memory left at the end: {r:?}"
    );
}

/// What the device has from the driver stays as it was: no reading of the
/// second half of a run has more than the most of the first half, the
/// first tenth apart, which has what a first lifecycle alone makes.
///
/// In blocks, which emblema counts, where [`scenes_growth`] reads the
/// pages one driver backs them with: 16 MiB a device block and 8 a host
/// one, and an image given memory of its own by its size. Read with the
/// device settled, every app's ten readings are one number on lavapipe,
/// 16,384 kB for an app that draws little and 49,643 for scenes, in each
/// of three runs. So nothing is allowed. A block more that stays is a
/// leak, or something that outlives the cycles (the image cache, the
/// glyph atlas) placed in a block of its own late in a run, which an
/// allocator may do with nothing lost: either is to be looked at before
/// this is given room (#355).
///
/// `drawn` is whether the app has a device: one that runs the UI side
/// only reads zero throughout, and one that draws must not.
#[cfg(feature = "aot")]
fn assert_reserved_flat(name: &str, r: &Report, drawn: bool) {
    // A reading before the device settled may have a block more.
    assert_eq!(r["unsettled"], 0, "{name}: {r:?}");
    let tenths = r.list("device_reserved_tenths_kb");
    assert_eq!(tenths.len(), 10, "{name}: {r:?}");
    let half = tenths.len() / 2;
    let most = |s: &[u64]| s.iter().copied().max().unwrap_or(0);
    let (first, second) = (most(&tenths[1..half]), most(&tenths[half..]));
    assert!(
        !drawn || first > 0,
        "{name}: nothing reserved on a device that drew: {r:?}"
    );
    assert!(
        second <= first,
        "{name}: the device's reserved memory rose from {first} kB to {second} kB: {r:?}"
    );
}

/// Two frames at 60 Hz (brief M4 §15, latency): from an input event to
/// the end of the frame that shows it.
#[cfg(feature = "aot")]
const INPUT_LATENCY_LIMIT_US: u64 = 33_334;

/// Input in the soak (brief M4 §10, §15, exit criterion 7): apps cycled
/// with a script of input each lifecycle, its own thread started and
/// joined each time, held to the bounds of [`app_cycles_stay_flat`]. Every
/// key's two answers leave no persistent handle behind, and no motion is
/// dropped.
///
/// * counter: three taps a cycle at 60 Hz, each tap's ripple run to its
///   end; nine tenths of the frames input asked for show it within two
///   frames of its event. The UI side only: the latency is the UI
///   thread's, and drawn, the glyph atlas is still filling at 20 cycles
///   (the counter's own soak is the one that draws, 300 times)
/// * pointer: a mouse, its wheel, two fingers and a touchpad's gestures,
///   300 times over
/// * scroll: the wheel, a drag, a fling and a pan each cycle, the fling's
///   frames among them
/// * with the KMS platform's keymap, keys: 40 key events a cycle through
///   the tracker and both of the framework's keyboards; and text_field
///   typed into, 100 characters a cycle and 10,000 in all, each an
///   editing state told to the framework and a frame laid out anew within
///   M3's 4 ms a frame; every ten, the field is selected and cleared, by
///   keys the framework handles
#[cfg(feature = "aot")]
#[test]
#[ignore = "soak lane: needs FLUTTER_ROOT"]
fn input_cycles_stay_flat() {
    let fonts = material_fonts();
    let fonts: Vec<&str> = fonts.iter().map(String::as_str).collect();
    let apps = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../apps");
    let script =
        |app: &str, name: &str| apps.join(app).join("test").join(name).display().to_string();
    let taps = script("counter", "taps.txt");
    let pointers = script("pointer", "pointers.txt");
    let scroll = script("scroll", "scroll.txt");
    let mut counter = vec!["1200x900@3", "--input", &taps];
    counter.extend(fonts.iter().copied());
    #[allow(unused_mut)]
    let mut runs: Vec<(&str, u32, Vec<&str>)> = vec![
        ("counter", 20, counter),
        ("pointer", 300, vec!["400x300", "--input", &pointers]),
        ("scroll", 20, vec!["1200x900@3", "--input", &scroll]),
    ];
    // A hundred characters, a frame for each: the field is asked where it
    // is, told the new text, and laid out again, a key at a time. Ten at
    // a time, then all selected and deleted, so the text stays inside the
    // field: past its edge every key starts a 100 ms scroll to the caret,
    // 100 frames at 1 kHz, and the run is those frames and not the typing.
    #[cfg(feature = "kms")]
    let (typing, typed) = {
        // Beside the apps, which may not have been built yet.
        let dir = common::out_dir().join("apps");
        std::fs::create_dir_all(&dir).unwrap();
        let typed = dir.join("text_field-soak.txt");
        let mut text = String::new();
        for i in 0..100 {
            let key = ["keyF", "keyL", "keyU", "keyT", "keyE", "keyR", "space"][i % 7];
            text.push_str(&format!("key {key}\nidle\n"));
            if i % 10 == 9 {
                text.push_str(
                    "key controlLeft down\nkey keyA\nkey controlLeft up\nkey backspace\nidle\n",
                );
            }
        }
        std::fs::write(&typed, text).unwrap();
        (script("keys", "typing.txt"), typed.display().to_string())
    };
    #[cfg(feature = "kms")]
    {
        runs.push(("keys", 300, vec!["200x100", "--input", &typing]));
        let mut field = vec!["1200x900@3", "--input", &typed, "--hz", "1000"];
        field.extend(fonts.iter().copied());
        runs.push(("text_field", 100, field));
    }
    for (name, n, opts) in runs {
        let app = common::build_app(name);
        let n_str = n.to_string();
        let mut args: Vec<&std::ffi::OsStr> =
            vec!["app-cycle".as_ref(), app.as_os_str(), n_str.as_ref()];
        args.extend(opts.iter().map(std::ffi::OsStr::new));
        let r = report(&args);
        let n = u64::from(n);
        assert!(r["frames"] >= n, "{name}: {r:?}");
        let (growth, dart) = growth_apart_from_dart(&r);
        assert!(
            growth <= APP_RSS_GROWTH_LIMIT_KB,
            "{name}: RSS apart from the Dart heap grew {growth} kB over {n} cycles (the whole RSS where it is not read by kind): {r:?}"
        );
        assert!(
            dart <= DART_HEAP_STEP_LIMIT_KB,
            "{name}: the Dart heap ended {dart} kB above its tenth over {n} cycles: {r:?}"
        );
        assert_descriptors_level(name, &r);
        // A key's two answers, and a message's, are kept by id until the
        // framework responds or the isolate goes: none outlives it.
        assert_eq!(r["persistent_handles"], 0, "{name}: {r:?}");
        assert_eq!(r["gpu_images"], 0, "{name}: {r:?}");
        assert_eq!(r["input_dropped"], 0, "{name}: {r:?}");
        match name {
            "counter" => {
                // Each tap asked for a frame.
                assert_eq!(r["input_frames"], 3 * n, "{name}: {r:?}");
                assert!(
                    r["input_latency_us_p90"] <= INPUT_LATENCY_LIMIT_US,
                    "{name}: input took {} us to show, over two frames: {r:?}",
                    r["input_latency_us_p90"]
                );
            }
            "scroll" => assert!(r["frames"] >= 30 * n, "{name}: {r:?}"),
            "keys" => {
                assert_eq!(r["keys_events"], 40 * n, "{name}: {r:?}");
                assert_eq!(
                    r["keys_handled"] + r["keys_unhandled"],
                    40 * n,
                    "{name}: {r:?}"
                );
            }
            "text_field" => {
                assert_eq!(r["keys_text"], 100 * n, "{name}: {r:?}");
                assert!(r["frames"] >= 100 * n, "{name}: {r:?}");
                assert!(
                    r["build_us_mean"] <= CHURN_BUILD_BUDGET_US,
                    "{name}: frames took {} us to build on average, over the {} us budget: {r:?}",
                    r["build_us_mean"],
                    CHURN_BUILD_BUDGET_US
                );
            }
            _ => {}
        }
        println!("{name}: {r:?}");
    }
}

/// The handles Windows may count at the end of a run past those after its
/// first cycle with nothing leaked. Each soak runs at least 20 cycles, so a
/// handle leaked in each is still more than this.
const WINDOWS_HANDLE_SLACK: u64 = 4;

/// The threads a run may end with past those after its first cycle, on
/// Windows, a handle each: a driver's, not yet gone. A thread leaked each
/// of 20 cycles is more.
const WINDOWS_THREAD_SLACK: u64 = 16;

/// The run ends with the descriptors it held after its first cycle: as many
/// on Linux and macOS, and on Windows, whose handles stand for them, up to
/// [`WINDOWS_HANDLE_SLACK`] more, and one for each thread more; and its
/// threads no more than [`WINDOWS_THREAD_SLACK`] above.
///
/// A thread is a handle on Windows while it runs, and a driver's come and
/// go: lavapipe's, drawing scenes on an x86_64 runner, from 19 to 69
/// between tenths, the handles 18 more at the end than after the first
/// cycle. So an app's report gives its threads at both readings, taken
/// with the handles: the first at the quietest moment over a fifth of a
/// second, the last when there are no more than then, if that is within
/// ten seconds, else at the fewest seen.
fn assert_descriptors_level(name: &str, r: &Report) {
    let (warm, end) = (r["fds_warm"], r["fds_end"]);
    if cfg!(windows) {
        let threads = |k: &str| r.values.get(k).copied().unwrap_or(0);
        let (tw, te) = (threads("threads_warm"), threads("threads_end"));
        let more = if tw == 0 || te == 0 {
            0
        } else {
            te.saturating_sub(tw)
        };
        assert!(
            more <= WINDOWS_THREAD_SLACK,
            "{name}: threads leaked, {tw} to {te}: {r:?}"
        );
        assert!(
            end <= warm + WINDOWS_HANDLE_SLACK + more,
            "{name}: handles leaked, {warm} to {end}, threads {tw} to {te}: {r:?}"
        );
    } else {
        assert_eq!(end, warm, "{name}: descriptors leaked: {r:?}");
    }
}

/// The cycles a soak program runs, and how far its RSS may grow over the
/// last nine tenths of them, in kB.
///
/// burst on Windows runs longer, to a wider limit. Its working set swings
/// about 3 MB from one tenth to the next: 1,000 cycles grew 2.5 MB, and two
/// runs of 10,000 grew 2.3 and 1.6 MB. That is not a leak. Private commit
/// moves the same way, and 30,000 cycles of it ended where their tenth was,
/// 13.8 MB to 13.7, with 16.3 MB the highest sample. 4 MB over 9,000 cycles
/// catches about 450 bytes leaked a cycle, near what 512 kB over 900 does.
fn cycles_and_limit(name: &str) -> (u32, u64) {
    if cfg!(windows) && name == "burst" {
        (10_000, 4096)
    } else {
        (1000, RSS_GROWTH_LIMIT_KB)
    }
}

#[test]
#[ignore = "soak lane: cargo test --release -p fl-dart-cli --test soak -- --ignored"]
fn isolate_cycles_stay_flat() {
    for name in PROGRAMS {
        let prog = compile(name, MODE.0);
        let (cycles, limit) = cycles_and_limit(name);
        let r = cycle_report(&prog, cycles);
        let growth = r["rss_end_kb"].saturating_sub(r["rss_tenth_kb"]);
        assert!(
            growth <= limit,
            "{name}: RSS grew {growth} kB over the last {} cycles: {r:?}",
            cycles - cycles / 10
        );
        assert_descriptors_level(name, &r);
        assert_eq!(r["persistent_handles"], 0, "{name}: {r:?}");
        println!("{name}: {r:?}");
    }
}

/// `--font` options for Roboto and MaterialIcons from the Flutter release's
/// cache, as the counter golden is given them.
fn material_fonts() -> [String; 4] {
    let root = std::env::var("FLUTTER_ROOT").expect("FLUTTER_ROOT names the Flutter release");
    let fonts = format!("{root}/bin/cache/artifacts/material_fonts");
    [
        "--font".into(),
        format!("Roboto={fonts}/Roboto-Regular.ttf"),
        "--font".into(),
        format!("MaterialIcons={fonts}/MaterialIcons-Regular.otf"),
    ]
}

/// One app's `app-cycle` run in the soak: cycles, frames each renders, its
/// options; with `--png`, drawn on the raster thread.
#[cfg(feature = "aot")]
struct Soak {
    name: &'static str,
    cycles: u32,
    per_cycle: Frames,
    opts: Vec<String>,
}

/// The frames an app renders a cycle.
#[cfg(feature = "aot")]
#[derive(Clone, Copy)]
enum Frames {
    Exactly(u64),
    /// As many as the app asks for before it is idle, which varies: the
    /// run's total is held to at least one a cycle.
    AtLeastOne,
}

#[cfg(feature = "aot")]
fn soak(name: &'static str, cycles: u32, per_cycle: Frames, opts: &[&str], draw: bool) -> Soak {
    let mut opts: Vec<String> = opts.iter().map(|o| (*o).to_owned()).collect();
    if draw {
        let png = common::out_dir().join(format!("apps/{name}-soak.png"));
        opts.extend(["--png".to_owned(), png.display().to_string()]);
    }
    Soak {
        name,
        cycles,
        per_cycle,
        opts,
    }
}

/// App lifecycles (brief M2 §10, M3 §10, L5): each app started and stopped
/// in one VM, `app-cycle`, with RSS, descriptors and handles held to the
/// same bounds as isolate cycles, through one raster thread whose GPU
/// image cache and glyph atlas outlive the cycles.
///
/// * colored_box, material and shapes run to their own end, the UI side
///   only: the warm-up frame and the one scheduled after it
/// * ticker: 100 frames a cycle at 1 kHz, 10,000 in all, picture and
///   scene churn on both sides of the raster thread
/// * images decodes and uploads its nine images each cycle, 2,700 decodes
///   and disposes, and draws them twice
/// * text and counter: static text, its glyphs written to the device once
///   a cycle (each cycle's fonts are new), none on the frame after. Each
///   cycle's glyphs are new to the atlas, so it fills over the first thirty
///   or so before it evicts; 300 cycles put the tenth past that, as the
///   warm-up it is
/// * gif: 16 frames a cycle of four animations decoded frame by frame
/// * fragment_wide: a program loaded, three shaders made and an image
///   uploaded each cycle, 300 programs, drawn from emblema's effect block
/// * to_image: five snapshots made and drawn each cycle, 1,500 in all, each
///   a texture the raster thread draws and frees as its image goes
/// * text_churn: 100 frames a cycle of text never the same, 10,000 in all;
///   the atlas evicts, stays within its limit, and so do the placements
///   kept beside it
/// * scenes: flutter_scene's twelve scenes through Flutter GPU (exit
///   criterion 4 of Flutter GPU's plan), their shaders, pipelines, render
///   targets and buffers made each cycle; none outlives its app, and the
///   device's memory stays flat
///
/// RSS is held from the second of the ten samples, not the first. text's
/// malloc heap steps up once between them, in some runs and not others,
/// and is flat after it: in CI 3.3 MB at the second tenth, then within
/// 200 kB to the end, with descriptors, threads and GPU images unchanged.
/// Measured from the first, that step failed CI now and then, last on #84.
/// Each end is the middle of three samples: see [`app_growth`]. scenes' is
/// measured in its own way: see [`scenes_growth`].
#[cfg(feature = "aot")]
#[test]
#[ignore = "soak lane: needs FLUTTER_ROOT"]
fn app_cycles_stay_flat() {
    let fonts = material_fonts();
    let fonts: Vec<&str> = fonts.iter().map(String::as_str).collect();
    let with_fonts = |base: &[&'static str]| -> Vec<&str> {
        base.iter().copied().chain(fonts.iter().copied()).collect()
    };
    let runs = [
        soak("colored_box", 1000, Frames::Exactly(2), &[], false),
        soak("material", 1000, Frames::Exactly(2), &[], false),
        soak("shapes", 300, Frames::Exactly(2), &[], false),
        soak(
            "ticker",
            100,
            Frames::Exactly(100),
            &["200x100", "--frames", "100", "--hz", "1000"],
            true,
        ),
        soak("images", 300, Frames::Exactly(2), &["800x800@2"], true),
        soak("text", 300, Frames::Exactly(2), &["1600x1200@2"], true),
        soak(
            "counter",
            300,
            Frames::Exactly(2),
            &with_fonts(&["1200x900@3"]),
            true,
        ),
        soak(
            "gif",
            20,
            Frames::Exactly(16),
            &["400x300", "--frames", "16"],
            true,
        ),
        soak("fragment_wide", 300, Frames::Exactly(2), &["800x600"], true),
        soak("to_image", 300, Frames::Exactly(2), &["800x600"], true),
        soak(
            "text_churn",
            100,
            Frames::Exactly(100),
            &with_fonts(&["400x300", "--frames", "100", "--hz", "1000"]),
            true,
        ),
        soak(
            "scenes",
            SCENES_CYCLES,
            Frames::AtLeastOne,
            &["1200x900@1"],
            true,
        ),
    ];
    for Soak {
        name,
        cycles: n,
        per_cycle,
        opts,
    } in runs
    {
        let app = common::build_app(name);
        let n_str = n.to_string();
        let mut args: Vec<&std::ffi::OsStr> =
            vec!["app-cycle".as_ref(), app.as_os_str(), n_str.as_ref()];
        args.extend(opts.iter().map(std::ffi::OsStr::new));
        let r = report(&args);
        match per_cycle {
            Frames::Exactly(f) => assert_eq!(r["frames"], u64::from(n) * f, "{name}: {r:?}"),
            Frames::AtLeastOne => assert!(r["frames"] >= u64::from(n), "{name}: {r:?}"),
        }
        if name == "scenes" && cfg!(windows) {
            // Not by RSS on Windows. The driver's device memory is in the
            // working set there, not apart from it, and moves with nothing
            // leaked: on lavapipe 168 to 198 MB from one tenth to the next,
            // ending 17 MB below its first, and on an Adreno X1-85 one step
            // of 17 MB, with emblema's reserved and allocated memory flat
            // through both. Those are held below, as everywhere.
            println!("{name}: RSS not held on Windows, the device's memory in it");
        } else if name == "scenes" {
            // lavapipe's device memory is memfd pages, and flutter_scene's
            // passes take and give back whole blocks of it: held apart, to
            // a step of its own. emblema's count of what is allocated from
            // the blocks is held flat below.
            let (rest, memfd) = scenes_growth(&r);
            assert!(
                memfd <= MEMFD_STEP_LIMIT_KB,
                "{name}: the device's memfd pages grew {memfd} kB over half of {n} cycles: {r:?}"
            );
            assert!(
                rest <= SCENES_RSS_GROWTH_LIMIT_KB,
                "{name}: RSS apart from memfd grew {rest} kB over half of {n} cycles: {r:?}"
            );
        } else {
            let growth = app_growth(&r);
            // On Windows, a drawn app's run long enough is held by the
            // trend of its working set and of its private commit, which a
            // swing from tenth to tenth does not move as it moves a median
            // of three.
            #[cfg(windows)]
            let by_trend = opts.iter().any(|o| o == "--png") && n >= TREND_MIN_CYCLES;
            #[cfg(not(windows))]
            let by_trend = false;
            #[cfg(windows)]
            if by_trend {
                let working = trend_of(&r, "rss_readings_kb");
                let private = trend_of(&r, "rss_private_readings_kb");
                let list = |key: &str| {
                    r.list(key)
                        .iter()
                        .map(u64::to_string)
                        .collect::<Vec<_>>()
                        .join(",")
                };
                println!(
                    "{name}: working set grew {growth} kB; trends: working set {working} kB, private commit {private} kB; over tenths: {} kB, {} kB; private readings {}",
                    trend_of(&r, "rss_tenths_kb"),
                    trend_of(&r, "rss_private_tenths_kb"),
                    list("rss_private_readings_kb")
                );
                assert!(
                    working <= DRAWN_TREND_LIMIT_KB && private <= DRAWN_TREND_LIMIT_KB,
                    "{name}: over six tenths of {n} cycles the working set's trend rose {working} kB and private commit's {private}: {r:?}"
                );
            }
            if !by_trend {
                assert!(
                    growth <= APP_RSS_GROWTH_LIMIT_KB,
                    "{name}: RSS grew {growth} kB over six tenths of {n} cycles: {r:?}"
                );
            }
        }
        // Every tenth's reading with the device settled, and no block more held at
        // the end than at the start, whatever the driver backs one with.
        assert_reserved_flat(name, &r, opts.iter().any(|o| o == "--png"));
        assert_descriptors_level(name, &r);
        assert_eq!(r["persistent_handles"], 0, "{name}: {r:?}");
        // Every image freed with its isolate is gone from the device too,
        // and so is everything made through Flutter GPU.
        assert_eq!(r["gpu_images"], 0, "{name}: GPU images leaked: {r:?}");
        for key in ["gpu_buffers", "gpu_textures", "gpu_pipelines", "gpu_live"] {
            assert_eq!(r[key], 0, "{name}: {key}: {r:?}");
        }
        // Drawn, on a device whose memory is measured.
        if opts.iter().any(|o| o == "--png") {
            assert_device_memory_flat(name, &r, Compared::Most);
        }
        // The atlas within its limit, and the placements beside it pruned
        // as it evicts (glyphs.rs).
        assert!(r["atlas_side"] <= 4096, "{name}: {r:?}");
        assert!(
            r["atlas_placements"] <= 2 * r["atlas_glyphs"] + 1024,
            "{name}: placements outgrew the atlas: {r:?}"
        );
        // Static text: no atlas write on a frame that draws only glyphs
        // already in it (brief M3 §15, atlas uploads).
        if matches!(name, "text" | "counter") {
            assert!(r["atlas_uploads"] <= u64::from(n), "{name}: {r:?}");
        }
        // Text that changes every frame writes the rectangle around the
        // glyphs that are new, not the page. One rectangle around all of
        // them, and they land on several shelves, so it is a good part of
        // the page: a third on average here, measured, against all of it.
        if name == "text_churn" {
            let page = r["atlas_side"] * r["atlas_side"];
            assert!(r["atlas_uploads"] > 0, "{name}: {r:?}");
            assert!(
                r["atlas_upload_bytes"] <= r["atlas_uploads"] * page / 2,
                "{name}: atlas writes carried {} bytes over {} writes of a {page}-byte page: {r:?}",
                r["atlas_upload_bytes"],
                r["atlas_uploads"],
            );
        }
        // Text that changes every frame laid out within its time (brief M3
        // §15, UI-thread layout).
        if name == "text_churn" {
            assert!(
                r["build_us_mean"] <= CHURN_BUILD_BUDGET_US,
                "{name}: frames took {} us to build on average, over the {} us budget: {r:?}",
                r["build_us_mean"],
                CHURN_BUILD_BUDGET_US
            );
        }
        println!("{name}: {r:?}");
    }
}

/// Flutter GPU's render targets and buffers made and dropped for minutes
/// (exit criterion 7 of Flutter GPU's plan): gpu_churn, 18,000 frames
/// asked for at 1 kHz, three minutes on lavapipe. Each frame makes a color
/// target from 64 to 1024 texels a side, a transient multisampled one and
/// a transient depth one, a vertex buffer of a new size and a uniform
/// buffer, draws into them, shows the target as an image and lets go of it
/// all; each cycle of 1,000 frames is a new app. Nothing outlives its app,
/// no frame fails, and device memory stays flat and within a ceiling.
#[cfg(feature = "aot")]
#[test]
#[ignore = "soak lane: needs FLUTTER_ROOT"]
fn gpu_resources_stay_flat() {
    let app = common::build_app("gpu_churn");
    let png = common::out_dir().join("apps/gpu_churn-soak.png");
    let r = report(&[
        "app-cycle".as_ref(),
        app.as_os_str(),
        "18".as_ref(),
        "800x600".as_ref(),
        "--frames".as_ref(),
        "1000".as_ref(),
        "--hz".as_ref(),
        "1000".as_ref(),
        "--png".as_ref(),
        png.as_os_str(),
    ]);
    // A frame that fails is the app's last: the count comes up short.
    assert_eq!(r["frames"], 18_000, "{r:?}");
    for key in ["gpu_buffers", "gpu_textures", "gpu_pipelines", "gpu_live"] {
        assert_eq!(r[key], 0, "{key}: {r:?}");
    }
    assert_device_memory_flat("gpu_churn", &r, Compared::Least);
    // The most of the device's own at once: Flutter GPU's textures, with the
    // 2D renderer's besides, and room for the textures dropped and not yet
    // destroyed. Measured 198 to 220 MiB, far under the 512 MiB the textures
    // may hold on any device. Its buffers are the host's to write, and
    // counted apart.
    assert!(
        r["device_memory_peak_kb"] <= 768 << 10,
        "the most at once: {r:?}"
    );
    println!("gpu_churn: {r:?}");
}

#[test]
#[ignore = "soak lane: cargo test --release -p fl-dart-cli --test soak -- --ignored"]
fn vm_start_stop_in_100_processes() {
    // A Vm is once per process, so a full init/cleanup cycle is a process.
    let prog = compile("hello", MODE.0);
    for i in 0..100 {
        let o = fl_dart(&[MODE.1.as_ref(), prog.as_os_str()]);
        assert!(o.status.success(), "run {i}: {o:?}");
        assert_eq!(
            String::from_utf8_lossy(&o.stdout),
            "Hello World\n",
            "run {i}"
        );
    }
}

/// AOT only. The JIT VM's code-memory reservation is an `mmap` valgrind
/// refuses (`virtual_memory_posix.cc: mmap failed: 22`), so a JIT run aborts
/// at startup under it.
#[cfg(feature = "aot")]
#[test]
#[ignore = "soak lane: cargo test --release -p fl-dart-cli --test soak -- --ignored"]
fn valgrind_finds_no_errors_or_leaks() {
    use std::process::Command;

    let valgrind = |args: &[&std::ffi::OsStr]| {
        let log = common::out_dir().join("valgrind.log");
        let o = Command::new("valgrind")
            .env("FL_MEMORY_PRESSURE", "off")
            .args([
                "--leak-check=full",
                "--show-leak-kinds=definite,indirect",
                "--errors-for-leak-kinds=definite,indirect",
                "--error-exitcode=99",
                "--num-callers=30",
            ])
            .arg(format!("--log-file={}", log.display()))
            // The binary itself, never FL_DART_TEST_RUNNER: this lane is host-only.
            .arg(env!("CARGO_BIN_EXE_fl-dart"))
            .args(args)
            .output()
            .expect("valgrind must be on PATH for the soak lane");
        (o, std::fs::read_to_string(&log).unwrap_or_default())
    };
    let check = |what: &str, o: &std::process::Output, log: &str, want: i32| {
        assert_ne!(
            o.status.code(),
            Some(99),
            "{what}: valgrind reported errors:\n{log}"
        );
        assert_eq!(o.status.code(), Some(want), "{what}: {o:?}\n{log}");
        assert!(log.contains("ERROR SUMMARY: 0 errors"), "{what}:\n{log}");
    };
    for name in PROGRAMS {
        let prog = compile(name, MODE.0);
        let (o, log) = valgrind(&[MODE.1.as_ref(), prog.as_os_str()]);
        check(name, &o, &log, 0);
    }
    // An uncaught exception exits 255 by design; the error path must be as
    // clean as the success path.
    let prog = compile("throws", MODE.0);
    let (o, log) = valgrind(&[MODE.1.as_ref(), prog.as_os_str()]);
    check("throws", &o, &log, 255);
    // Isolate lifecycles under memcheck, where a per-cycle leak is named.
    let prog = compile("ffi", MODE.0);
    let (o, log) = valgrind(&["cycle".as_ref(), prog.as_os_str(), "100".as_ref()]);
    check("cycle ffi x100", &o, &log, 0);
}

/// App lifecycles under memcheck: ten cycles each of the apps whose peers
/// differ (pictures, scenes and layers; paths; reply callbacks; images,
/// codecs and the decode thread; paragraphs and fonts; an animation's
/// frames). A peer a finalizer misses, or a retained layer never freed, is
/// named here.
#[cfg(feature = "aot")]
#[test]
#[ignore = "soak lane: needs FLUTTER_ROOT and valgrind"]
fn valgrind_finds_no_errors_or_leaks_in_app_cycles() {
    use std::process::Command;

    let runs: [(&str, &[&str]); 6] = [
        ("colored_box", &[]),
        ("shapes", &[]),
        ("material", &[]),
        ("images", &[]),
        ("text", &[]),
        ("gif", &["--frames", "4"]),
    ];
    for (name, opts) in runs {
        let app = common::build_app(name);
        let log = common::out_dir().join(format!("valgrind-{name}.log"));
        let o = Command::new("valgrind")
            .env("FL_MEMORY_PRESSURE", "off")
            .args([
                "--leak-check=full",
                "--show-leak-kinds=definite,indirect",
                "--errors-for-leak-kinds=definite,indirect",
                "--error-exitcode=99",
                "--num-callers=30",
            ])
            .arg(format!("--log-file={}", log.display()))
            .arg(env!("CARGO_BIN_EXE_fl-dart"))
            .args(["app-cycle".as_ref(), app.as_os_str(), "10".as_ref()])
            .args(opts)
            .output()
            .expect("valgrind must be on PATH for the soak lane");
        let log = std::fs::read_to_string(&log).unwrap_or_default();
        assert_ne!(
            o.status.code(),
            Some(99),
            "{name}: valgrind reported errors:\n{log}"
        );
        assert!(o.status.success(), "{name}: {o:?}\n{log}");
        assert!(log.contains("ERROR SUMMARY: 0 errors"), "{name}:\n{log}");
    }
}

/// The sanitizer lanes' app check: the M2 and M3 apps, JIT from kernel,
/// through a few lifecycles each and short ticker, gif and text_churn
/// runs, under ASan or TSan. The UI
/// side only: no `--png`, so no raster thread, whose Vulkan driver is not
/// instrumented. That leaves dart:ui's natives, the peers and their
/// finalizers, the frame loop and the notify callback that reaches it from
/// the VM's own threads.
#[test]
#[ignore = "sanitizer lanes: see .github/workflows/sanitize.yml"]
fn apps_under_a_sanitizer() {
    let fonts = material_fonts();
    let fonts: Vec<&str> = fonts.iter().map(String::as_str).collect();
    let counter: Vec<&str> = ["2"].into_iter().chain(fonts.iter().copied()).collect();
    let churn: Vec<&str> = ["2", "400x300", "--frames", "50", "--hz", "1000"]
        .into_iter()
        .chain(fonts.iter().copied())
        .collect();
    let apps = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../apps");
    let script =
        |app: &str, name: &str| apps.join(app).join("test").join(name).display().to_string();
    let (taps, pointers, scroll) = (
        script("counter", "taps.txt"),
        script("pointer", "pointers.txt"),
        script("scroll", "scroll.txt"),
    );
    let tapped: Vec<&str> = ["2", "1200x900@3", "--input", &taps]
        .into_iter()
        .chain(fonts.iter().copied())
        .collect();
    let pointed = ["3", "400x300", "--input", &pointers];
    let scrolled = ["2", "1200x900@3", "--input", &scroll];
    #[allow(unused_mut)]
    let mut runs: Vec<(&str, &[&str])> = vec![
        ("colored_box", &["3"]),
        ("shapes", &["3", "--frames", "2"]),
        ("material", &["3"]),
        // The decode thread, and its results crossing to the UI thread.
        ("images", &["3"]),
        (
            "ticker",
            &["2", "200x100", "--frames", "20", "--hz", "1000"],
        ),
        // Paragraphs, fonts loaded from lists and from files.
        ("text", &["2"]),
        ("counter", &counter),
        // An animation's frames, decoded in turn on the decode thread.
        ("gif", &["2", "400x300", "--frames", "8"]),
        ("text_churn", &churn),
        // A script of input on its own thread, delivering to the loop:
        // the queue, the idle wait, the packets (brief M4 §10).
        ("counter", &tapped),
        ("pointer", &pointed),
        ("scroll", &scrolled),
    ];
    // With the KMS platform's keymap: keys through the tracker to both of
    // the framework's keyboards, and a field typed into, composed in,
    // selected in, copied from and pasted into.
    #[cfg(feature = "kms")]
    let (typing, edit) = {
        let dir = common::out_dir().join("apps");
        std::fs::create_dir_all(&dir).unwrap();
        let edit = dir.join("text_field-sanitizer.txt");
        let parts = ["typed", "selected", "pasted", "submitted"].map(|p| {
            std::fs::read_to_string(apps.join(format!("text_field/test/{p}.txt"))).unwrap()
        });
        std::fs::write(&edit, parts.concat()).unwrap();
        (script("keys", "typing.txt"), edit.display().to_string())
    };
    #[cfg(feature = "kms")]
    let keyed = ["3", "200x100", "--input", &typing];
    #[cfg(feature = "kms")]
    let edited: Vec<&str> = [
        "2",
        "1200x900@3",
        "--input",
        &edit,
        "--keymap",
        "us:intl",
        "--compose",
        "en_US.UTF-8",
    ]
    .into_iter()
    .chain(fonts.iter().copied())
    .collect();
    #[cfg(feature = "kms")]
    {
        runs.push(("keys", &keyed));
        runs.push(("text_field", &edited));
    }
    for (name, args) in runs {
        let app = common::build_app(name);
        let mut a: Vec<&std::ffi::OsStr> = vec!["app-cycle".as_ref(), app.as_os_str()];
        a.extend(args.iter().map(std::ffi::OsStr::new));
        let o = fl_dart(&a);
        assert!(
            o.status.success(),
            "{name}: {}\n{}",
            o.status,
            String::from_utf8_lossy(&o.stderr)
        );
    }
}

/// The sanitizer lanes' lifecycle check: every soak program through a short
/// run of isolate cycles. Instrumented JIT is several times slower, so 25
/// cycles, not 1,000; the sanitizer reports the first bad access or race, and
/// at exit LeakSanitizer any leak. Either makes fl-dart exit non-zero.
#[test]
#[ignore = "sanitizer lanes: see .github/workflows/sanitize.yml"]
fn cycles_under_a_sanitizer() {
    for name in PROGRAMS {
        let prog = compile(name, MODE.0);
        let o = fl_dart(&["cycle".as_ref(), prog.as_os_str(), "25".as_ref()]);
        assert!(
            o.status.success(),
            "{name}: {}\n{}",
            o.status,
            String::from_utf8_lossy(&o.stderr)
        );
    }
}

/// On Windows, what the system logged since `begun` of the GPU being reset,
/// for a run that failed: a reset under it (a TDR) tells a lost device from
/// anything else (#418). Two places say so: the System log's display driver
/// events, and Windows Error Reporting's live kernel events, whose dump is
/// named for the minute of the reset (`WATCHDOG-20261225-2036`); a report is
/// sent again later, so one is taken only if its dump's minute is in the run.
/// Windows makes few such dumps a week, so none found is not proof of none.
/// Empty elsewhere.
fn gpu_resets_since(begun: std::time::Instant) -> String {
    if !cfg!(windows) {
        return String::new();
    }
    // A minute before the run, for the dump's minute and the clocks.
    let seconds = begun.elapsed().as_secs() + 60;
    let script = format!(
        r#"$since = (Get-Date).AddSeconds(-{seconds})
$from = $since.ToString('yyyyMMdd-HHmm')
Get-WinEvent -FilterHashtable @{{LogName='System'; StartTime=$since}} -ErrorAction SilentlyContinue |
  Where-Object {{ $_.ProviderName -in 'Display','Microsoft-Windows-DxgKrnl' }} |
  ForEach-Object {{ "$($_.TimeCreated.ToString('o')) $($_.ProviderName) $($_.Id): " + ($_.Message -split "`n")[0] }}
Get-WinEvent -FilterHashtable @{{LogName='Application'; ProviderName='Windows Error Reporting'; StartTime=$since}} -ErrorAction SilentlyContinue |
  Where-Object {{ $_.Message -match 'LiveKernelEvent' }} |
  ForEach-Object {{
    $m = $_.Message
    $code = [regex]::Match($m, 'P1: (\S+)').Groups[1].Value
    [regex]::Matches($m, 'WATCHDOG\d*-(\d{{8}}-\d{{4}})') | Where-Object {{ $_.Groups[1].Value -ge $from }} |
      ForEach-Object {{ "LiveKernelEvent $code, dump $($_.Value)" }}
  }} | Sort-Object -Unique"#
    );
    let Ok(o) = std::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .output()
    else {
        return "\nGPU resets: the system's logs could not be read".into();
    };
    let events = String::from_utf8_lossy(&o.stdout);
    let events = events.trim();
    if events.is_empty() {
        "\nGPU resets logged since the run began: none found".into()
    } else {
        format!("\nGPU resets logged since the run began:\n{events}")
    }
}
