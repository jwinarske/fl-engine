//! dart:ui's natives (brief M2 §3): the `@Native` functions the Flutter
//! framework calls, resolved through [`resolve`].
//!
//! The platform natives that need nothing are stubs, listed in [`STUBS`]
//! with what each returns. The drawing ones keep what they are given, a
//! picture's draws and a scene's layers, as plain data; fl-raster turns
//! that into pixels.
//!
//! `PlatformConfigurationNativeApi::Render` hands each frame to the sink set
//! with [`set_frame_sink`], on the UI thread.

use std::collections::BTreeSet;
use std::ffi::c_void;
use std::sync::Mutex;

use fl_dart_ffi::{lookup, Symbol};

mod buffer;
mod clipboard;
mod color_filter;
mod compositing;
mod effect;
mod flatbuffer;
mod fragment;
#[cfg(test)]
mod fuzz;
pub mod gpu;
mod gradient;
mod image;
mod image_filter;
mod json;
pub mod key;
mod mouse_cursor;
mod painting;
mod path;
mod path_op;
mod platform;
pub mod pointer;
mod readback;
mod runtime_stage;
mod semantics;
mod snapshot;
mod spirv_images;
pub mod system;
mod text;
pub mod text_input;
pub mod texture;
mod url_launcher;
mod vertices;

pub use buffer::{asset_bundle, set_asset_bundle};
pub use clipboard::set_clipboard;
pub use color_filter::ColorFilter;
pub use compositing::{Clip, LayerOp, Scene};
pub use effect::Effect;
pub use fl_text::font::live_faces;
pub use fl_text::font::{find_system_fonts, find_system_fonts_ahead};
pub use fragment::{
    load_program as load_fragment_program, FragmentDraw, Program as FragmentProgram,
    RUNTIME_FLOATS, RUNTIME_IMAGES,
};
pub use gradient::{Gradient, GradientKind};
pub use image::{
    awaiting_decodes, clear_image_sink, default_decode_threads, set_decode_threads, set_image_sink,
    set_max_image_pixels, ImageData, ImageShader, Snapshot, TexelFormat, MAX_DECODE_THREADS,
};
pub use image_filter::ImageFilter;
pub use mouse_cursor::set_mouse_cursor;
pub use painting::{Cap, ClipOp, Contents, Draw, Join, Paint, Picture, PointMode, Shader, Style};
pub use path::{Affine, FillType, Path, Point, RRect, Seg};
pub use platform::{
    awaiting_replies, deliver_replies, discard_replies, has_pending_replies, latency_mode,
    needs_timings, reset_needs_timings, reset_performance_mode, set_device_pixel_ratio,
    set_frame_scheduler, set_frame_sink, set_reply_waker, set_response_sink, Frame,
};
pub use readback::{
    after_readbacks, clear_readback_sink, convert, set_readback_sink, ByteFormat, Readback, Texels,
};
pub use text::{load_font, set_style_report, trim_text_caches};
pub use url_launcher::{set_url_launcher, Launched, UrlLauncher};
pub use vertices::Vertices;

/// Every dart:ui native this crate implements.
pub static NATIVES: &[Symbol] = &[
    // PlatformConfigurationNativeApi (platform_dispatcher.dart, window.dart)
    fl_dart_ffi::symbol!(
        "PlatformConfigurationNativeApi::GetRootIsolateToken",
        0,
        platform::get_root_isolate_token
    ),
    fl_dart_ffi::symbol!(
        "PlatformConfigurationNativeApi::SendChannelUpdate",
        2,
        platform::send_channel_update
    ),
    fl_dart_ffi::symbol!(
        "PlatformConfigurationNativeApi::SendPlatformMessage",
        3,
        platform::send_platform_message
    ),
    fl_dart_ffi::symbol!(
        "PlatformConfigurationNativeApi::RespondToPlatformMessage",
        2,
        platform::respond_to_platform_message
    ),
    fl_dart_ffi::symbol!(
        "PlatformConfigurationNativeApi::SetSemanticsTreeEnabled",
        1,
        platform::set_semantics_tree_enabled
    ),
    fl_dart_ffi::symbol!(
        "PlatformConfigurationNativeApi::RequestDartPerformanceMode",
        1,
        platform::request_dart_performance_mode
    ),
    fl_dart_ffi::symbol!(
        "PlatformConfigurationNativeApi::ScheduleFrame",
        0,
        platform::schedule_frame
    ),
    fl_dart_ffi::symbol!(
        "PlatformConfigurationNativeApi::SetNeedsReportTimings",
        1,
        platform::set_needs_report_timings
    ),
    fl_dart_ffi::symbol!(
        "PlatformConfigurationNativeApi::ResetInternalState",
        0,
        platform::reset_internal_state
    ),
    fl_dart_ffi::symbol!(
        "PlatformConfigurationNativeApi::EndWarmUpFrame",
        0,
        platform::end_warm_up_frame
    ),
    fl_dart_ffi::symbol!(
        "PlatformConfigurationNativeApi::DefaultRouteName",
        0,
        platform::default_route_name
    ),
    fl_dart_ffi::symbol!(
        "PlatformConfigurationNativeApi::SetApplicationLocale",
        1,
        platform::set_application_locale
    ),
    fl_dart_ffi::symbol!(
        "PlatformConfigurationNativeApi::RequestViewFocusChange",
        3,
        platform::request_view_focus_change
    ),
    fl_dart_ffi::symbol!(
        "PlatformConfigurationNativeApi::Render",
        4,
        platform::render
    ),
    // painting.dart
    fl_dart_ffi::symbol!("ImmutableBuffer::init", 3, buffer::init),
    fl_dart_ffi::symbol!("ImmutableBuffer::initFromAsset", 3, buffer::init_from_asset),
    fl_dart_ffi::symbol!("ImmutableBuffer::initFromFile", 3, buffer::init_from_file),
    fl_dart_ffi::symbol!("ImmutableBuffer::dispose", 1, buffer::dispose),
    fl_dart_ffi::symbol!(
        "ImageDescriptor::initEncoded",
        3,
        image::descriptor_init_encoded
    ),
    fl_dart_ffi::symbol!("ImageDescriptor::initRaw", 6, image::descriptor_init_raw),
    fl_dart_ffi::symbol!("ImageDescriptor::width", 1, image::descriptor_width),
    fl_dart_ffi::symbol!("ImageDescriptor::height", 1, image::descriptor_height),
    fl_dart_ffi::symbol!(
        "ImageDescriptor::bytesPerPixel",
        1,
        image::descriptor_bytes_per_pixel
    ),
    fl_dart_ffi::symbol!("ImageDescriptor::dispose", 1, image::descriptor_dispose),
    fl_dart_ffi::symbol!(
        "ImageDescriptor::instantiateCodec",
        5,
        image::descriptor_instantiate_codec
    ),
    fl_dart_ffi::symbol!("Codec::frameCount", 1, image::codec_frame_count),
    fl_dart_ffi::symbol!("Codec::repetitionCount", 1, image::codec_repetition_count),
    fl_dart_ffi::symbol!("Codec::getNextFrame", 2, image::codec_get_next_frame),
    fl_dart_ffi::symbol!("Codec::dispose", 1, image::codec_dispose),
    fl_dart_ffi::symbol!("Image::width", 1, image::image_width),
    fl_dart_ffi::symbol!("Image::height", 1, image::image_height),
    fl_dart_ffi::symbol!("Image::toByteData", 3, readback::image_to_byte_data),
    fl_dart_ffi::symbol!("Image::dispose", 1, image::image_dispose),
    fl_dart_ffi::symbol!("Image::colorSpace", 1, image::image_color_space),
    fl_dart_ffi::symbol!("ImageShader::Create", 1, image::image_shader_create),
    fl_dart_ffi::symbol!("ImageShader::initWithImage", 6, image::image_shader_init),
    fl_dart_ffi::symbol!("ImageShader::dispose", 1, image::image_shader_dispose),
    fl_dart_ffi::symbol!("FragmentProgram::Create", 1, fragment::program_create),
    fl_dart_ffi::symbol!(
        "FragmentProgram::initFromAsset",
        2,
        fragment::program_init_from_asset
    ),
    fl_dart_ffi::symbol!("ReusableFragmentShader::Create", 4, fragment::shader_create),
    fl_dart_ffi::symbol!(
        "ReusableFragmentShader::SetImageSampler",
        4,
        fragment::shader_set_image_sampler
    ),
    fl_dart_ffi::symbol!(
        "ReusableFragmentShader::ValidateSamplers",
        1,
        fragment::shader_validate_samplers
    ),
    fl_dart_ffi::symbol!(
        "ReusableFragmentShader::ValidateImageFilter",
        1,
        fragment::shader_validate_image_filter
    ),
    fl_dart_ffi::symbol!(
        "ReusableFragmentShader::Dispose",
        1,
        fragment::shader_dispose
    ),
    fl_dart_ffi::symbol!("ColorFilter::Create", 1, color_filter::create),
    fl_dart_ffi::symbol!("ColorFilter::initMode", 3, color_filter::init_mode),
    fl_dart_ffi::symbol!("ColorFilter::initMatrix", 2, color_filter::init_matrix),
    fl_dart_ffi::symbol!(
        "ColorFilter::initLinearToSrgbGamma",
        1,
        color_filter::init_linear_to_srgb_gamma
    ),
    fl_dart_ffi::symbol!(
        "ColorFilter::initSrgbToLinearGamma",
        1,
        color_filter::init_srgb_to_linear_gamma
    ),
    fl_dart_ffi::symbol!(
        "SceneBuilder::pushColorFilter",
        4,
        compositing::push_color_filter
    ),
    fl_dart_ffi::symbol!(
        "SceneBuilder::pushShaderMask",
        10,
        compositing::push_shader_mask
    ),
    fl_dart_ffi::symbol!("Vertices::init", 6, vertices::init),
    fl_dart_ffi::symbol!("Vertices::dispose", 1, vertices::dispose),
    fl_dart_ffi::symbol!("Canvas::drawVertices", 5, painting::draw_vertices),
    fl_dart_ffi::symbol!("Canvas::drawPoints", 5, painting::draw_points),
    fl_dart_ffi::symbol!("ImageFilter::Create", 1, image_filter::create),
    fl_dart_ffi::symbol!("ImageFilter::initBlur", 9, image_filter::init_blur),
    fl_dart_ffi::symbol!("ImageFilter::initDilate", 3, image_filter::init_dilate),
    fl_dart_ffi::symbol!("ImageFilter::initErode", 3, image_filter::init_erode),
    fl_dart_ffi::symbol!("ImageFilter::initMatrix", 3, image_filter::init_matrix),
    fl_dart_ffi::symbol!(
        "ImageFilter::initColorFilter",
        2,
        image_filter::init_color_filter
    ),
    fl_dart_ffi::symbol!(
        "ImageFilter::initComposeFilter",
        3,
        image_filter::init_compose
    ),
    fl_dart_ffi::symbol!("ImageFilter::initShader", 3, image_filter::init_shader),
    fl_dart_ffi::symbol!(
        "SceneBuilder::pushImageFilter",
        6,
        compositing::push_image_filter
    ),
    fl_dart_ffi::symbol!(
        "SceneBuilder::pushBackdropFilter",
        6,
        compositing::push_backdrop_filter
    ),
    fl_dart_ffi::symbol!("Gradient::Create", 1, gradient::create),
    fl_dart_ffi::symbol!("Gradient::initLinear", 6, gradient::init_linear),
    fl_dart_ffi::symbol!("Gradient::initRadial", 8, gradient::init_radial),
    fl_dart_ffi::symbol!("Gradient::initTwoPointConical", 11, gradient::init_conical),
    fl_dart_ffi::symbol!("Gradient::initSweep", 9, gradient::init_sweep),
    fl_dart_ffi::symbol!("Canvas::drawImage", 7, painting::draw_image),
    fl_dart_ffi::symbol!("Canvas::drawImageRect", 13, painting::draw_image_rect),
    fl_dart_ffi::symbol!("Canvas::drawImageNine", 13, painting::draw_image_nine),
    fl_dart_ffi::symbol!("Canvas::drawAtlas", 10, painting::draw_atlas),
    fl_dart_ffi::symbol!("PictureRecorder::Create", 1, painting::recorder_create),
    fl_dart_ffi::symbol!("PictureRecorder::endRecording", 2, painting::recorder_end),
    fl_dart_ffi::symbol!("Picture::dispose", 1, painting::picture_dispose),
    fl_dart_ffi::symbol!("Picture::toImage", 4, snapshot::picture_to_image),
    fl_dart_ffi::symbol!("Picture::toImageSync", 5, snapshot::picture_to_image_sync),
    fl_dart_ffi::symbol!("Canvas::Create", 6, painting::canvas_create),
    fl_dart_ffi::symbol!("Canvas::save", 1, painting::save),
    fl_dart_ffi::symbol!(
        "Canvas::saveLayerWithoutBounds",
        3,
        painting::save_layer_without_bounds
    ),
    fl_dart_ffi::symbol!("Canvas::saveLayer", 7, painting::save_layer),
    fl_dart_ffi::symbol!("Canvas::restore", 1, painting::restore),
    fl_dart_ffi::symbol!("Canvas::restoreToCount", 2, painting::restore_to_count),
    fl_dart_ffi::symbol!("Canvas::getSaveCount", 1, painting::get_save_count),
    fl_dart_ffi::symbol!("Canvas::translate", 3, painting::translate),
    fl_dart_ffi::symbol!("Canvas::scale", 3, painting::scale),
    fl_dart_ffi::symbol!("Canvas::rotate", 2, painting::rotate),
    fl_dart_ffi::symbol!("Canvas::skew", 3, painting::skew),
    fl_dart_ffi::symbol!("Canvas::transform", 2, painting::transform),
    fl_dart_ffi::symbol!("Canvas::clipRect", 7, painting::clip_rect),
    fl_dart_ffi::symbol!("Canvas::clipRRect", 3, painting::clip_rrect),
    fl_dart_ffi::symbol!("Canvas::clipPath", 3, painting::clip_path),
    fl_dart_ffi::symbol!("Canvas::drawColor", 3, painting::draw_color),
    fl_dart_ffi::symbol!("Canvas::drawLine", 7, painting::draw_line),
    fl_dart_ffi::symbol!("Canvas::drawPaint", 3, painting::draw_paint),
    fl_dart_ffi::symbol!("Canvas::drawRect", 7, painting::draw_rect),
    fl_dart_ffi::symbol!("Canvas::drawRRect", 4, painting::draw_rrect),
    fl_dart_ffi::symbol!("Canvas::drawDRRect", 5, painting::draw_drrect),
    fl_dart_ffi::symbol!("Canvas::drawOval", 7, painting::draw_oval),
    fl_dart_ffi::symbol!("Canvas::drawCircle", 6, painting::draw_circle),
    fl_dart_ffi::symbol!("Canvas::drawArc", 10, painting::draw_arc),
    fl_dart_ffi::symbol!("Canvas::drawPath", 4, painting::draw_path),
    fl_dart_ffi::symbol!("Canvas::drawPicture", 2, painting::draw_picture),
    fl_dart_ffi::symbol!("Path::Create", 1, path::create),
    fl_dart_ffi::symbol!("Path::clone", 2, path::clone),
    fl_dart_ffi::symbol!("Path::getFillType", 1, path::get_fill_type),
    fl_dart_ffi::symbol!("Path::setFillType", 2, path::set_fill_type),
    fl_dart_ffi::symbol!("Path::moveTo", 3, path::move_to),
    fl_dart_ffi::symbol!("Path::relativeMoveTo", 3, path::relative_move_to),
    fl_dart_ffi::symbol!("Path::lineTo", 3, path::line_to),
    fl_dart_ffi::symbol!("Path::relativeLineTo", 3, path::relative_line_to),
    fl_dart_ffi::symbol!("Path::quadraticBezierTo", 5, path::quad_to),
    fl_dart_ffi::symbol!("Path::relativeQuadraticBezierTo", 5, path::relative_quad_to),
    fl_dart_ffi::symbol!("Path::cubicTo", 7, path::cubic_to),
    fl_dart_ffi::symbol!("Path::relativeCubicTo", 7, path::relative_cubic_to),
    fl_dart_ffi::symbol!("Path::conicTo", 6, path::conic_to),
    fl_dart_ffi::symbol!("Path::relativeConicTo", 6, path::relative_conic_to),
    fl_dart_ffi::symbol!("Path::arcTo", 8, path::arc_to),
    fl_dart_ffi::symbol!("Path::arcToPoint", 8, path::arc_to_point),
    fl_dart_ffi::symbol!("Path::relativeArcToPoint", 8, path::relative_arc_to_point),
    fl_dart_ffi::symbol!("Path::addRect", 5, path::add_rect),
    fl_dart_ffi::symbol!("Path::addOval", 5, path::add_oval),
    fl_dart_ffi::symbol!("Path::addArc", 7, path::add_arc),
    fl_dart_ffi::symbol!("Path::addPolygon", 3, path::add_polygon),
    fl_dart_ffi::symbol!("Path::addRRect", 2, path::add_rrect),
    fl_dart_ffi::symbol!("Path::addPath", 4, path::add_path),
    fl_dart_ffi::symbol!("Path::addPathWithMatrix", 5, path::add_path_with_matrix),
    fl_dart_ffi::symbol!("Path::close", 1, path::close),
    fl_dart_ffi::symbol!("Path::reset", 1, path::reset),
    fl_dart_ffi::symbol!("Path::shift", 4, path::shift),
    fl_dart_ffi::symbol!("Path::transform", 3, path::transform),
    fl_dart_ffi::symbol!("Path::contains", 3, path::contains),
    fl_dart_ffi::symbol!("Path::getBounds", 1, path::get_bounds),
    fl_dart_ffi::symbol!("Path::op", 4, path_op::op),
    // compositing.dart
    fl_dart_ffi::symbol!("SceneBuilder::Create", 1, compositing::builder_create),
    fl_dart_ffi::symbol!(
        "SceneBuilder::pushTransformHandle",
        4,
        compositing::push_transform
    ),
    fl_dart_ffi::symbol!("SceneBuilder::pushOffset", 5, compositing::push_offset),
    fl_dart_ffi::symbol!("SceneBuilder::pushClipRect", 8, compositing::push_clip_rect),
    fl_dart_ffi::symbol!(
        "SceneBuilder::pushClipRRect",
        5,
        compositing::push_clip_rrect
    ),
    fl_dart_ffi::symbol!("SceneBuilder::pushClipPath", 5, compositing::push_clip_path),
    fl_dart_ffi::symbol!("SceneBuilder::pushOpacity", 6, compositing::push_opacity),
    fl_dart_ffi::symbol!("SceneBuilder::addPicture", 5, compositing::add_picture),
    fl_dart_ffi::symbol!("SceneBuilder::addTexture", 8, compositing::add_texture),
    fl_dart_ffi::symbol!("SceneBuilder::pop", 1, compositing::pop),
    fl_dart_ffi::symbol!("SceneBuilder::addRetained", 2, compositing::add_retained),
    fl_dart_ffi::symbol!("SceneBuilder::build", 2, compositing::build),
    fl_dart_ffi::symbol!("Scene::dispose", 1, compositing::scene_dispose),
    fl_dart_ffi::symbol!("Scene::toImage", 4, snapshot::scene_to_image),
    fl_dart_ffi::symbol!("Scene::toImageSync", 4, snapshot::scene_to_image_sync),
    fl_dart_ffi::symbol!("EngineLayer::dispose", 1, compositing::layer_dispose),
    // text.dart, on fl-text
    fl_dart_ffi::symbol!("ParagraphBuilder::Create", 9, text::builder_create),
    fl_dart_ffi::symbol!("ParagraphBuilder::pushStyle", 16, text::push_style),
    fl_dart_ffi::symbol!("ParagraphBuilder::pop", 1, text::builder_pop),
    fl_dart_ffi::symbol!("ParagraphBuilder::addText", 2, text::add_text),
    fl_dart_ffi::symbol!("ParagraphBuilder::addPlaceholder", 6, text::add_placeholder),
    fl_dart_ffi::symbol!("ParagraphBuilder::build", 2, text::build),
    fl_dart_ffi::symbol!("Paragraph::width", 1, text::width),
    fl_dart_ffi::symbol!("Paragraph::height", 1, text::height),
    fl_dart_ffi::symbol!("Paragraph::longestLine", 1, text::longest_line),
    fl_dart_ffi::symbol!("Paragraph::minIntrinsicWidth", 1, text::min_intrinsic_width),
    fl_dart_ffi::symbol!("Paragraph::maxIntrinsicWidth", 1, text::max_intrinsic_width),
    fl_dart_ffi::symbol!(
        "Paragraph::alphabeticBaseline",
        1,
        text::alphabetic_baseline
    ),
    fl_dart_ffi::symbol!(
        "Paragraph::ideographicBaseline",
        1,
        text::ideographic_baseline
    ),
    fl_dart_ffi::symbol!(
        "Paragraph::didExceedMaxLines",
        1,
        text::did_exceed_max_lines
    ),
    fl_dart_ffi::symbol!("Paragraph::layout", 2, text::layout),
    fl_dart_ffi::symbol!("Paragraph::getRectsForRange", 5, text::rects_for_range),
    fl_dart_ffi::symbol!(
        "Paragraph::getRectsForPlaceholders",
        1,
        text::rects_for_placeholders
    ),
    fl_dart_ffi::symbol!(
        "Paragraph::getPositionForOffset",
        3,
        text::position_for_offset
    ),
    fl_dart_ffi::symbol!("Paragraph::getGlyphInfoAt", 3, text::glyph_info_at),
    fl_dart_ffi::symbol!(
        "Paragraph::getClosestGlyphInfo",
        4,
        text::closest_glyph_info
    ),
    fl_dart_ffi::symbol!("Paragraph::getWordBoundary", 2, text::word_boundary),
    fl_dart_ffi::symbol!("Paragraph::getLineBoundary", 2, text::line_boundary),
    fl_dart_ffi::symbol!("Paragraph::paint", 4, text::paint_paragraph),
    fl_dart_ffi::symbol!(
        "Paragraph::computeLineMetrics",
        1,
        text::compute_line_metrics
    ),
    fl_dart_ffi::symbol!("Paragraph::getLineMetricsAt", 3, text::line_metrics_at),
    fl_dart_ffi::symbol!("Paragraph::getNumberOfLines", 1, text::number_of_lines),
    fl_dart_ffi::symbol!("Paragraph::getLineNumberAt", 2, text::line_number_at),
    fl_dart_ffi::symbol!("Paragraph::dispose", 1, text::paragraph_dispose),
    fl_dart_ffi::symbol!(
        "FontCollection::LoadFontFromList",
        3,
        text::load_font_from_list
    ),
    fl_dart_ffi::symbol!("Canvas::drawShadow", 5, painting::draw_shadow),
    // semantics.dart
    fl_dart_ffi::symbol!(
        "NativeSemanticsFlags::initSemanticsFlags",
        25,
        semantics::init_semantics_flags
    ),
];

/// The natives that do nothing yet, and what each returns. The brief's exit
/// criterion 5: every stub is listed with its result.
pub static STUBS: &[(&str, &str)] = &[
    (
        "PlatformConfigurationNativeApi::GetRootIsolateToken",
        "a non-zero token, unique per call (0 selects the background-isolate path)",
    ),
    (
        "PlatformConfigurationNativeApi::SendChannelUpdate",
        "nothing",
    ),
    (
        "PlatformConfigurationNativeApi::SendPlatformMessage",
        "null (success); flutter/assets answered from the bundle, flutter/restoration `get` with a null result, the Linux embedder's flutter/platform, flutter/keyboard, flutter/textinput and flutter/mousecursor methods, url_launcher_linux's two calls by the platform's launcher, every other message with an empty reply"
    ),
    (
        "PlatformConfigurationNativeApi::SetSemanticsTreeEnabled",
        "nothing",
    ),
    (
        "PlatformConfigurationNativeApi::SetNeedsReportTimings",
        "nothing",
    ),
    (
        "PlatformConfigurationNativeApi::ResetInternalState",
        "nothing: no cache is dropped for a test harness between its tests",
    ),
    ("PlatformConfigurationNativeApi::EndWarmUpFrame", "nothing"),
    (
        "NativeSemanticsFlags::initSemanticsFlags",
        "an empty peer; the flags are not kept (semantics are out of M2)",
    ),
    (
        "PlatformConfigurationNativeApi::SetApplicationLocale",
        "nothing: no platform here wants the resolved locale",
    ),
    (
        "PlatformConfigurationNativeApi::RequestViewFocusChange",
        "nothing: one view, no platform focus to move",
    ),
    (
        "Codec::frameCount",
        "1: an animation's first frame only (M3 stage 7)",
    ),
    ("Codec::repetitionCount", "0: a still (M3 stage 7)"),
    ("Image::colorSpace", "0, sRGB: every image decodes to sRGB"),
];

/// A resolver for dart:ui, for fl-dart-vm's `IsolateConfig::natives`.
/// Each native it finds is recorded for [`resolved`]; each it does not, for
/// [`unresolved`], and said once on stderr as the app calls it.
pub fn resolve(name: &str, args: usize) -> Option<*mut c_void> {
    let Some(found) = lookup(NATIVES, name, args) else {
        let first = UNRESOLVED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(name.to_owned());
        if first {
            eprintln!("fl-ui: dart:ui native '{name}' ({args} arguments) is not in fl-engine");
        }
        return None;
    };
    if let Some(s) = NATIVES.iter().find(|s| s.name == name) {
        RESOLVED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(s.name);
    }
    Some(found)
}

static RESOLVED: Mutex<BTreeSet<&'static str>> = Mutex::new(BTreeSet::new());
static UNRESOLVED: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

/// Every dart:ui native asked for in this process that fl-engine does not
/// have, sorted: the VM asks the first time Dart calls one, and the call
/// throws. An app that reaches one is drawing something fl-engine cannot
/// draw yet, which the framework reports and then carries on past.
pub fn unresolved() -> Vec<String> {
    UNRESOLVED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .cloned()
        .collect()
}

/// Every native resolved in this process so far, sorted. The VM resolves an
/// `@Native` the first time Dart calls it, so this is the set of natives
/// the programs run have called: what a test of the table's coverage reads.
pub fn resolved() -> Vec<&'static str> {
    RESOLVED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .copied()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_symbol_is_listed_once() {
        let mut names: Vec<_> = NATIVES.iter().map(|s| s.name).collect();
        names.sort_unstable();
        let n = names.len();
        names.dedup();
        assert_eq!(names.len(), n, "a symbol is listed twice");
    }

    #[test]
    fn a_native_fl_engine_lacks_is_recorded_once() {
        assert!(resolve("Nowhere::nothing", 3).is_none());
        assert!(resolve("Nowhere::nothing", 3).is_none());
        let missed = unresolved();
        assert_eq!(
            missed.iter().filter(|n| *n == "Nowhere::nothing").count(),
            1
        );
        assert!(!resolved().contains(&"Nowhere::nothing"));
    }

    #[test]
    fn every_stub_is_a_native() {
        for (name, _) in STUBS {
            assert!(NATIVES.iter().any(|s| s.name == *name), "{name}");
        }
    }
}
