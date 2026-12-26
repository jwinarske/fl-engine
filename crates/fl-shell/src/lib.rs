//! The fl-engine embedder (brief M2 §2, §6): what a Flutter framework isolate
//! needs from the engine besides dart:ui's natives.
//!
//! [`isolate_config`] gives an isolate dart:ui's natives; [`prepare`] makes
//! the calls the engine makes between creating the root isolate and running
//! `main` (`RuntimeController`, runtime_controller.cc:594-600, and its
//! `FlushRuntimeStateToIsolate`). Without them `runApp` has no view to draw
//! into. [`run`] is the UI thread's loop: the isolate's messages, and a
//! frame at each vsync the framework asks for.

mod frame_loop;
mod recent;
mod timer;
mod timings;

pub use frame_loop::{
    frame_begun, run, uncaught, Begun, Input, KeyCounts, Lifecycle, PassOver, Report, Wake,
    INPUT_LIMIT,
};
pub use recent::{Recent, RECENT};
pub use timings::FrameTiming;

use fl_dart_vm::{DartError, HandleScope, IsolateConfig};

/// The one view, `implicitView` in the framework's terms.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ViewConfig {
    /// Physical pixels.
    pub width: f64,
    /// Physical pixels.
    pub height: f64,
    pub device_pixel_ratio: f64,
    /// Hz, reported to the framework through `_updateDisplays`.
    pub refresh_rate: f64,
}

impl Default for ViewConfig {
    fn default() -> Self {
        ViewConfig {
            width: 800.0,
            height: 600.0,
            device_pixel_ratio: 1.0,
            refresh_rate: 60.0,
        }
    }
}

/// The implicit view's id, as the engine assigns it.
pub const IMPLICIT_VIEW_ID: i64 = 0;
/// The display the view is on.
pub const DISPLAY_ID: i64 = 0;

/// An isolate configuration with dart:ui's natives, its messages, frame
/// requests and decode replies announced to `wake` for [`run`], from
/// `main` on.
pub fn isolate_config(script_uri: &str, wake: &Wake) -> IsolateConfig {
    frame_loop::connect(wake);
    frame_loop::forget_uncaught();
    // What an isolate asks for of the engine, a new one has not. Here and
    // not as [`run`] begins: a plugin registered before `main` may have
    // asked by then.
    fl_ui::reset_performance_mode();
    fl_ui::reset_needs_timings();
    IsolateConfig {
        script_uri: script_uri.to_owned(),
        natives: Some(fl_ui::resolve),
        notify: Some(wake.notify()),
        ..IsolateConfig::default()
    }
}

/// The engine's calls into `dart:ui` before `main`. Run inside the root
/// isolate's scope, before [`HandleScope::invoke_main`].
pub fn prepare(s: &mut HandleScope<'_>, view: &ViewConfig) -> Result<(), DartError> {
    let ui = s.lookup_library("dart:ui")?;
    // What `drawShadow` scales its elevation by, view 0's as the engine's.
    fl_ui::set_device_pixel_ratio(view.device_pixel_ratio);

    // Without it `PlatformDispatcher.implicitView` is null and `runApp`
    // throws (dart_ui.cc:381; widgets/binding.dart:1628-1650).
    let id = s.new_int(IMPLICIT_VIEW_ID);
    s.set_field(ui, "_implicitViewId", id)?;

    // What the engine sets when Impeller draws (dart_ui.cc), which is what
    // fl-engine's frames are matched against: ImageFilter.shader throws
    // without it, and isShaderFilterSupported reads it.
    let impeller = s.new_bool(true)?;
    s.set_field(ui, "_impellerEnabled", impeller)?;

    add_view(s, view)?;

    // One locale: language, country, script, variant.
    let locales = s.new_string_list(&["en", "US", "", ""])?;
    s.invoke(ui, "_updateLocales", &[locales])?;
    let off = s.new_bool(false)?;
    s.invoke(ui, "_updateSemanticsEnabled", &[off])?;
    let none = s.new_int(0);
    s.invoke(ui, "_updateAccessibilityFeatures", &[none])?;
    // Valid JSON is required; empty means every setting at its default.
    let settings = s.new_string("{}")?;
    s.invoke(ui, "_updateUserSettingsData", &[settings])?;
    // Paused, hidden or detached would stop frames.
    let lifecycle = s.new_string("AppLifecycleState.resumed")?;
    s.invoke(ui, "_updateInitialLifecycleState", &[lifecycle])?;

    update_displays(s, view)?;

    // Last, as the engine binds the plugins in `RunFromLibrary`, the view
    // and settings already given, just before it runs `main`
    // (dart_isolate.cc). The app goes on without one that throws.
    frame_loop::guarded(s, |s| s.register_dart_plugins().map(drop)).map(drop)
}

/// `_updateDisplays`: the one display, the view's size, scale and rate.
fn update_displays(s: &mut HandleScope<'_>, view: &ViewConfig) -> Result<(), DartError> {
    let ui = s.lookup_library("dart:ui")?;
    let ids = s.new_i64_list(&[DISPLAY_ID])?;
    let widths = s.new_f64_list(&[view.width])?;
    let heights = s.new_f64_list(&[view.height])?;
    let dprs = s.new_f64_list(&[view.device_pixel_ratio])?;
    let rates = s.new_f64_list(&[view.refresh_rate])?;
    s.invoke(ui, "_updateDisplays", &[ids, widths, heights, dprs, rates])
        .map(drop)
}

/// The view's new size or scale, as the engine tells the framework of one
/// (`PlatformConfiguration::UpdateViewMetrics`): `_updateWindowMetrics`,
/// with `_addView`'s arguments, and the display with it, since the view is
/// the display's here. Then the microtasks that queued; the framework asks
/// for a frame laid out at the new size.
pub(crate) fn update_view(s: &mut HandleScope<'_>, view: &ViewConfig) -> Result<(), DartError> {
    fl_ui::set_device_pixel_ratio(view.device_pixel_ratio);
    update_displays(s, view)?;
    let ui = s.lookup_library("dart:ui")?;
    let args = view_args(s, view)?;
    frame_loop::call(s, ui, "_updateWindowMetrics", &args)
}

/// `_addView`, all 29 arguments (hooks.dart:8-38; the engine's order is
/// platform_configuration.cc:107-140).
fn add_view(s: &mut HandleScope<'_>, view: &ViewConfig) -> Result<(), DartError> {
    let ui = s.lookup_library("dart:ui")?;
    let args = view_args(s, view)?;
    s.invoke(ui, "_addView", &args).map(drop)
}

/// The arguments `_addView` and `_updateWindowMetrics` both take, in their
/// order.
fn view_args<'s>(
    s: &mut HandleScope<'s>,
    view: &ViewConfig,
) -> Result<Vec<fl_dart_vm::Handle<'s>>, DartError> {
    let mut args = vec![s.new_int(IMPLICIT_VIEW_ID)];
    args.push(s.new_double(view.device_pixel_ratio)?);
    args.push(s.new_double(view.width)?);
    args.push(s.new_double(view.height)?);
    // View padding, view insets, system gesture insets: 4 each, all zero.
    for _ in 0..12 {
        args.push(s.new_double(0.0)?);
    }
    // physicalTouchSlop: unset.
    args.push(s.new_double(-1.0)?);
    // Display features: bounds, types, states. None.
    args.push(s.new_f64_list(&[])?);
    args.push(s.new_i64_list(&[])?);
    args.push(s.new_i64_list(&[])?);
    args.push(s.new_int(DISPLAY_ID));
    // Tight constraints. Zero would lay out a 0x0 root that paints nothing
    // (rendering/view.dart:40-47).
    args.push(s.new_double(view.width)?);
    args.push(s.new_double(view.width)?);
    args.push(s.new_double(view.height)?);
    args.push(s.new_double(view.height)?);
    // Display corner radii: none.
    for _ in 0..4 {
        args.push(s.new_double(0.0)?);
    }
    debug_assert_eq!(args.len(), 29);
    Ok(args)
}
