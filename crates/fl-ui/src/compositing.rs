//! `SceneBuilder`, `EngineLayer` and `Scene`.
//!
//! The builder records the framework's layer operations in order; `build`
//! freezes them into an immutable [`Scene`], which `render` hands on.
//! Flattening them into one canvas is the raster side's business.

use std::ffi::c_void;
use std::sync::{Arc, Mutex};

use fl_dart_ffi::{args, guard, peer, sys};

use crate::color_filter::{self, ColorFilter};
use crate::image_filter::{self, ImageFilter};
use crate::painting::{self, Picture, Shader};
use crate::path::{self, Path, RRect};

/// One SceneBuilder call.
#[derive(Debug, Clone, PartialEq)]
pub enum LayerOp {
    /// A column-major 4x4, as `Float64List` carries it.
    PushTransform([f64; 16]),
    PushOffset {
        dx: f64,
        dy: f64,
    },
    PushClipRect {
        ltrb: [f32; 4],
        clip: Clip,
    },
    PushClipRRect {
        rrect: RRect,
        clip: Clip,
    },
    PushClipPath {
        path: Arc<Path>,
        clip: Clip,
    },
    /// Children composited at `alpha` (0-255), offset by `dx`, `dy`.
    PushOpacity {
        alpha: u8,
        dx: f64,
        dy: f64,
    },
    /// Children composited through a color filter; `None` for one that did
    /// not decode, which the raster side refuses rather than drawing the
    /// children unfiltered. Pushed either way, so the framework's pop has
    /// its layer.
    PushColorFilter(Option<Arc<ColorFilter>>),
    /// Children drawn into a layer that `filter` filters as it comes back,
    /// offset by `dx`, `dy`; `None` for one that did not decode, refused
    /// as a color filter's is.
    PushImageFilter {
        filter: Option<Arc<ImageFilter>>,
        dx: f64,
        dy: f64,
    },
    /// What is behind the layer, filtered, then the children over it; the
    /// filtered backdrop composited by `blend_mode`, a `BlendMode` index.
    PushBackdropFilter {
        filter: Option<Arc<ImageFilter>>,
        blend_mode: i32,
    },
    /// Children drawn into a layer, then `shader` over `rect` (left, top,
    /// right, bottom) in `blend_mode` before it comes back, the shader's
    /// origin at the rect's corner: `ShaderMaskLayer`. `None` for a shader
    /// fl-ui does not read, refused as a filter that did not decode is.
    /// `quality` is the `FilterQuality` an image shader samples at.
    PushShaderMask {
        shader: Option<Shader>,
        rect: [f32; 4],
        blend_mode: i32,
        quality: i32,
    },
    AddPicture {
        dx: f64,
        dy: f64,
        picture: Arc<Picture>,
    },
    /// An external texture's newest frame over `width` by `height` at `dx`,
    /// `dy`: `TextureLayer`. `freeze` keeps the frame shown when the texture
    /// marks a new one; `quality` is the `FilterQuality` it is sampled at.
    AddTexture {
        dx: f64,
        dy: f64,
        width: f64,
        height: f64,
        id: i64,
        freeze: bool,
        quality: i32,
    },
    Pop,
}

/// `Clip`, the behavior of a clip layer. `none` never reaches a layer: the
/// framework pushes no clip for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Clip {
    HardEdge,
    AntiAlias,
    /// Anti-aliased, and the children drawn into a layer of their own.
    AntiAliasWithSaveLayer,
}

impl Clip {
    fn from_index(i: i32) -> Clip {
        match i {
            2 => Clip::AntiAlias,
            3 => Clip::AntiAliasWithSaveLayer,
            _ => Clip::HardEdge,
        }
    }
}

/// A built scene: the layer operations, balanced. Two are equal where they
/// draw the same, but for what a texture they show holds by then.
#[derive(Debug, Default, PartialEq)]
pub struct Scene {
    pub ops: Vec<LayerOp>,
}

/// The `SceneBuilder` peer.
#[derive(Default)]
struct Builder {
    ops: Vec<LayerOp>,
    /// The layers pushed and not yet popped: where each one's operations
    /// start, and the layer that keeps them.
    open: Vec<(usize, Retained)>,
}

/// A layer's own operations, its push through its pop, kept for when the
/// framework reuses the layer unchanged in a later frame (`addRetained`).
/// Empty until the pop.
type Retained = Arc<Mutex<Vec<LayerOp>>>;

/// The `EngineLayer` peer.
struct EngineLayer(Retained);

/// `Void Function(Handle)`.
pub(crate) extern "C" fn builder_create(wrapper: sys::Dart_Handle) {
    guard((), || {
        // SAFETY: a Handle-parameter native: isolate current, scope open.
        if let Err(e) = unsafe { peer::attach(wrapper, Builder::default(), 0) } {
            eprintln!("fl-ui: SceneBuilder::Create: {e}");
        }
    });
}

/// Records `op`, a push, and attaches the layer it opens to `out_layer`.
///
/// # Safety
/// `builder` is the receiver's native field; a Handle-parameter native.
unsafe fn push_layer(builder: *mut c_void, out_layer: sys::Dart_Handle, op: LayerOp, what: &str) {
    let layer = Retained::default();
    // SAFETY: per this function's contract.
    unsafe {
        peer::with::<Builder, _>(builder, |b| {
            b.open.push((b.ops.len(), Arc::clone(&layer)));
            b.ops.push(op);
        });
        if let Err(e) = peer::attach(out_layer, EngineLayer(layer), 0) {
            eprintln!("fl-ui: {what}: {e}");
        }
    }
}

/// `Void Function(Pointer<Void>, Handle outLayer, Handle Float64List matrix4, Handle oldLayer)`.
pub(crate) extern "C" fn push_transform(
    builder: *mut c_void,
    out_layer: sys::Dart_Handle,
    matrix4: sys::Dart_Handle,
    _old_layer: sys::Dart_Handle,
) {
    guard((), || {
        // SAFETY: a Handle-parameter native, matrix4 a live handle.
        let m = unsafe { float64x16(matrix4) }.unwrap_or(IDENTITY);
        // SAFETY: builder is the receiver's native field; Handle parameters.
        unsafe {
            push_layer(
                builder,
                out_layer,
                LayerOp::PushTransform(m),
                "SceneBuilder::pushTransform",
            )
        };
    });
}

/// `Void Function(Pointer<Void>, Handle outLayer, Double dx, Double dy, Handle oldLayer)`.
pub(crate) extern "C" fn push_offset(
    builder: *mut c_void,
    out_layer: sys::Dart_Handle,
    dx: f64,
    dy: f64,
    _old_layer: sys::Dart_Handle,
) {
    guard((), || {
        // SAFETY: builder is the receiver's native field; Handle parameters.
        unsafe {
            push_layer(
                builder,
                out_layer,
                LayerOp::PushOffset { dx, dy },
                "SceneBuilder::pushOffset",
            )
        };
    });
}

/// `Void Function(Pointer<Void>, Handle outLayer, Double left, Double right,
/// Double top, Double bottom, Int32 clipBehavior, Handle oldLayer)`: note
/// the order, left and right first.
#[allow(clippy::too_many_arguments)]
pub(crate) extern "C" fn push_clip_rect(
    builder: *mut c_void,
    out_layer: sys::Dart_Handle,
    left: f64,
    right: f64,
    top: f64,
    bottom: f64,
    clip: i32,
    _old_layer: sys::Dart_Handle,
) {
    guard((), || {
        let op = LayerOp::PushClipRect {
            ltrb: [left as f32, top as f32, right as f32, bottom as f32],
            clip: Clip::from_index(clip),
        };
        // SAFETY: builder is the receiver's native field; Handle parameters.
        unsafe { push_layer(builder, out_layer, op, "SceneBuilder::pushClipRect") };
    });
}

/// `Void Function(Pointer<Void>, Handle outLayer, Handle Float32List rrect, Int32 clipBehavior, Handle oldLayer)`.
pub(crate) extern "C" fn push_clip_rrect(
    builder: *mut c_void,
    out_layer: sys::Dart_Handle,
    rrect: sys::Dart_Handle,
    clip: i32,
    _old_layer: sys::Dart_Handle,
) {
    guard((), || {
        // SAFETY: a Handle-parameter native; rrect is a live handle.
        let Some(rrect) = unsafe { args::f32s(rrect) }
            .as_deref()
            .and_then(RRect::from_f32s)
        else {
            eprintln!("fl-ui: SceneBuilder::pushClipRRect: not an RRect");
            return;
        };
        let op = LayerOp::PushClipRRect {
            rrect,
            clip: Clip::from_index(clip),
        };
        // SAFETY: as push_clip_rect.
        unsafe { push_layer(builder, out_layer, op, "SceneBuilder::pushClipRRect") };
    });
}

/// `Void Function(Pointer<Void>, Handle outLayer, Pointer<Void> path, Int32 clipBehavior, Handle oldLayer)`.
pub(crate) extern "C" fn push_clip_path(
    builder: *mut c_void,
    out_layer: sys::Dart_Handle,
    p: *mut c_void,
    clip: i32,
    _old_layer: sys::Dart_Handle,
) {
    guard((), || {
        // SAFETY: p is the path argument's native field.
        let Some(path) = (unsafe { path::snapshot(p) }) else {
            eprintln!("fl-ui: SceneBuilder::pushClipPath: not a live Path");
            return;
        };
        let op = LayerOp::PushClipPath {
            path,
            clip: Clip::from_index(clip),
        };
        // SAFETY: as push_clip_rect.
        unsafe { push_layer(builder, out_layer, op, "SceneBuilder::pushClipPath") };
    });
}

/// `Void Function(Pointer<Void>, Handle outLayer, Int32 alpha, Double dx, Double dy, Handle oldLayer)`.
pub(crate) extern "C" fn push_opacity(
    builder: *mut c_void,
    out_layer: sys::Dart_Handle,
    alpha: i32,
    dx: f64,
    dy: f64,
    _old_layer: sys::Dart_Handle,
) {
    guard((), || {
        let op = LayerOp::PushOpacity {
            alpha: alpha.clamp(0, 255) as u8,
            dx,
            dy,
        };
        // SAFETY: as push_clip_rect.
        unsafe { push_layer(builder, out_layer, op, "SceneBuilder::pushOpacity") };
    });
}

/// `Void Function(Pointer<Void>, Handle outLayer, Pointer<Void> filter, Handle oldLayer)`.
pub(crate) extern "C" fn push_color_filter(
    builder: *mut c_void,
    out_layer: sys::Dart_Handle,
    filter: *mut c_void,
    _old_layer: sys::Dart_Handle,
) {
    guard((), || {
        // SAFETY: filter is the argument's native field.
        let filter = unsafe { color_filter::of_field(filter) };
        // SAFETY: as push_clip_rect.
        unsafe {
            push_layer(
                builder,
                out_layer,
                LayerOp::PushColorFilter(filter),
                "SceneBuilder::pushColorFilter",
            )
        };
    });
}

/// `Void Function(Pointer<Void>, Handle outLayer, Pointer<Void> filter, Double dx, Double dy, Handle oldLayer)`.
pub(crate) extern "C" fn push_image_filter(
    builder: *mut c_void,
    out_layer: sys::Dart_Handle,
    filter: *mut c_void,
    dx: f64,
    dy: f64,
    _old_layer: sys::Dart_Handle,
) {
    guard((), || {
        // SAFETY: filter is the argument's native field.
        let filter = unsafe { image_filter::of_field(filter) };
        let op = LayerOp::PushImageFilter { filter, dx, dy };
        // SAFETY: as push_clip_rect.
        unsafe { push_layer(builder, out_layer, op, "SceneBuilder::pushImageFilter") };
    });
}

/// `Void Function(Pointer<Void>, Handle outLayer, Pointer<Void> filter, Int32 blendMode, Handle backdropId, Handle oldLayer)`.
/// The backdrop id, which lets the engine share one backdrop among layers
/// that ask for the same one, changes nothing drawn and is not kept.
pub(crate) extern "C" fn push_backdrop_filter(
    builder: *mut c_void,
    out_layer: sys::Dart_Handle,
    filter: *mut c_void,
    blend_mode: i32,
    _backdrop_id: sys::Dart_Handle,
    _old_layer: sys::Dart_Handle,
) {
    guard((), || {
        // SAFETY: filter is the argument's native field.
        let filter = unsafe { image_filter::of_field(filter) };
        let op = LayerOp::PushBackdropFilter { filter, blend_mode };
        // SAFETY: as push_clip_rect.
        unsafe { push_layer(builder, out_layer, op, "SceneBuilder::pushBackdropFilter") };
    });
}

/// `Void Function(Pointer<Void>, Handle outLayer, Pointer<Void> shader, Double left, Double right, Double top, Double bottom, Int32 blendMode, Int32 filterQuality, Handle oldLayer)`.
#[allow(clippy::too_many_arguments)]
pub(crate) extern "C" fn push_shader_mask(
    builder: *mut c_void,
    out_layer: sys::Dart_Handle,
    shader: *mut c_void,
    left: f64,
    right: f64,
    top: f64,
    bottom: f64,
    blend_mode: i32,
    quality: i32,
    _old_layer: sys::Dart_Handle,
) {
    guard((), || {
        // SAFETY: shader is the argument's native field.
        let shader = unsafe { painting::shader_of_field(shader) };
        let op = LayerOp::PushShaderMask {
            shader,
            rect: [left as f32, top as f32, right as f32, bottom as f32],
            blend_mode,
            quality,
        };
        // SAFETY: as push_clip_rect.
        unsafe { push_layer(builder, out_layer, op, "SceneBuilder::pushShaderMask") };
    });
}

/// `Void Function(Pointer<Void>, Double dx, Double dy, Pointer<Void> picture, Int32 hints)`.
pub(crate) extern "C" fn add_picture(
    builder: *mut c_void,
    dx: f64,
    dy: f64,
    picture: *mut c_void,
    _hints: i32,
) {
    guard((), || {
        // SAFETY: picture is the Picture argument's native field.
        let Some(picture) = (unsafe { peer::with::<Arc<Picture>, _>(picture, |p| Arc::clone(p)) })
        else {
            eprintln!("fl-ui: SceneBuilder::addPicture: not a live Picture");
            return;
        };
        // SAFETY: builder is the receiver's native field.
        unsafe {
            peer::with::<Builder, _>(builder, |b| {
                b.ops.push(LayerOp::AddPicture { dx, dy, picture })
            })
        };
    });
}

/// `Void Function(Pointer<Void>, Double, Double, Double, Double, Int64,
/// Bool, Int32)`, a leaf call: `addTexture`'s offset, size, texture id,
/// `freeze` and `FilterQuality` index.
#[allow(clippy::too_many_arguments)]
pub(crate) extern "C" fn add_texture(
    builder: *mut c_void,
    dx: f64,
    dy: f64,
    width: f64,
    height: f64,
    id: i64,
    freeze: bool,
    quality: i32,
) {
    guard((), || {
        // SAFETY: builder is the receiver's native field.
        unsafe {
            peer::with::<Builder, _>(builder, |b| {
                b.ops.push(LayerOp::AddTexture {
                    dx,
                    dy,
                    width,
                    height,
                    id,
                    freeze,
                    quality,
                })
            })
        };
    });
}

/// `Void Function(Pointer<Void>)`, a leaf call.
/// The layer it closes keeps its operations from here on.
pub(crate) extern "C" fn pop(builder: *mut c_void) {
    guard((), || {
        // SAFETY: builder is the receiver's native field.
        unsafe {
            peer::with::<Builder, _>(builder, |b| {
                b.ops.push(LayerOp::Pop);
                if let Some((start, layer)) = b.open.pop() {
                    *layer.lock().unwrap_or_else(|e| e.into_inner()) = b.ops[start..].to_vec();
                }
            })
        };
    });
}

/// `Void Function(Pointer<Void>, Handle retainedLayer)`: a layer from an
/// earlier frame, reused unchanged, its operations replayed here. Pictures
/// are shared, not copied.
pub(crate) extern "C" fn add_retained(builder: *mut c_void, layer: sys::Dart_Handle) {
    guard((), || {
        // SAFETY: a Handle-parameter native; layer is a live handle.
        let Some(raw) = (unsafe { peer::field(layer) }) else {
            eprintln!("fl-ui: SceneBuilder::addRetained: not an EngineLayer");
            return;
        };
        // SAFETY: raw is that object's field 0, zero or set by peer::attach.
        let Some(ops) = (unsafe {
            peer::with::<EngineLayer, _>(raw, |l| {
                l.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
            })
        }) else {
            eprintln!("fl-ui: SceneBuilder::addRetained: not a live EngineLayer");
            return;
        };
        // SAFETY: builder is the receiver's native field.
        unsafe { peer::with::<Builder, _>(builder, |b| b.ops.extend(ops)) };
    });
}

/// `Void Function(Pointer<Void>, Handle outScene)`.
pub(crate) extern "C" fn build(builder: *mut c_void, out_scene: sys::Dart_Handle) {
    guard((), || {
        // SAFETY: builder is the receiver's native field.
        let ops = unsafe { peer::with::<Builder, _>(builder, |b| std::mem::take(&mut b.ops)) }
            .unwrap_or_default();
        // SAFETY: a Handle-parameter native.
        if let Err(e) = unsafe { peer::attach(out_scene, Arc::new(Scene { ops }), 0) } {
            eprintln!("fl-ui: SceneBuilder::build: {e}");
        }
    });
}

/// `Void Function(Pointer<Void>)`.
pub(crate) extern "C" fn scene_dispose(scene: *mut c_void) {
    guard((), || {
        // SAFETY: scene is the receiver's native field.
        drop(unsafe { peer::take::<Arc<Scene>>(scene) });
    });
}

/// `Void Function(Pointer<Void>)`.
pub(crate) extern "C" fn layer_dispose(layer: *mut c_void) {
    guard((), || {
        // SAFETY: layer is the receiver's native field.
        let _ = unsafe { peer::take::<EngineLayer>(layer) };
    });
}

const IDENTITY: [f64; 16] = [
    1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
];

/// The 16 doubles of a `Float64List` of length 16.
///
/// # Safety
/// The isolate is current with a scope open; `h` is a live handle.
unsafe fn float64x16(h: sys::Dart_Handle) -> Option<[f64; 16]> {
    let mut ty = sys::Dart_TypedData_Type::Dart_TypedData_kFloat64;
    let mut data: *mut c_void = std::ptr::null_mut();
    let mut len: isize = 0;
    // SAFETY: per this function's contract; between acquire and release no
    // other API call is made.
    unsafe {
        if sys::Dart_IsError(sys::Dart_TypedDataAcquireData(
            h, &mut ty, &mut data, &mut len,
        )) {
            return None;
        }
        let m = (ty == sys::Dart_TypedData_Type::Dart_TypedData_kFloat64
            && len == 16
            && !data.is_null())
        .then(|| {
            let mut m = [0.0; 16];
            std::ptr::copy_nonoverlapping(data as *const f64, m.as_mut_ptr(), 16);
            m
        });
        let _ = sys::Dart_TypedDataReleaseData(h);
        m
    }
}
