//! `SceneBuilder`, `EngineLayer` and `Scene`.
//!
//! The builder records the framework's layer operations in order, each
//! closed layer's in one place that the layer around it and the framework's
//! `EngineLayer` share; `build` lays them out as an immutable [`Scene`],
//! which `render` hands on.
//! Flattening them into one canvas is the raster side's business.

use std::ffi::c_void;
use std::sync::{Arc, OnceLock};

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
    /// What has been added so far: each closed layer is one node, and one
    /// still open is its push and what came after it.
    nodes: Vec<Node>,
    /// The layers pushed and not yet popped: where each one's nodes start,
    /// and the layer that is to keep them.
    open: Vec<(usize, Retained)>,
}

/// An operation, or a closed layer in the place of all of its own.
enum Node {
    Op(LayerOp),
    Layer(Retained),
}

/// A layer's own operations, its push through its pop, shared by what it is
/// in and the framework's layer, which may be added again unchanged in a
/// later frame (`addRetained`). Empty until the pop, and never changed
/// after it, so no layer comes to be inside itself.
type Retained = Arc<OnceLock<Closed>>;

/// What a closed layer holds.
struct Closed {
    nodes: Vec<Node>,
    /// How many operations that is, those of the layers in it counted.
    len: usize,
}

impl Closed {
    fn new(nodes: Vec<Node>) -> Closed {
        let len = nodes.iter().map(Node::len).fold(0, usize::saturating_add);
        Closed { nodes, len }
    }
}

impl Node {
    fn len(&self) -> usize {
        match self {
            Node::Op(_) => 1,
            Node::Layer(layer) => layer.get().map_or(0, |l| l.len),
        }
    }
}

/// Layers may be nested as deep as an application likes, and dropping one
/// from inside another's drop would take stack for each.
impl Drop for Closed {
    fn drop(&mut self) {
        let mut left = std::mem::take(&mut self.nodes);
        while let Some(node) = left.pop() {
            let Node::Layer(layer) = node else { continue };
            // The last to hold it, and so to drop it.
            if let Some(mut inner) = Arc::into_inner(layer).and_then(OnceLock::into_inner) {
                left.append(&mut inner.nodes);
            }
        }
    }
}

impl Builder {
    /// Records `op`, a push, and gives the layer it opens.
    fn push(&mut self, op: LayerOp) -> Retained {
        let layer = Retained::default();
        self.open.push((self.nodes.len(), Arc::clone(&layer)));
        self.add(op);
        layer
    }

    fn add(&mut self, op: LayerOp) {
        self.nodes.push(Node::Op(op));
    }

    /// Closes the layer pushed last: its operations go to it, and it is put
    /// in their place.
    fn pop(&mut self) {
        self.add(LayerOp::Pop);
        if let Some((start, layer)) = self.open.pop() {
            let closed = Closed::new(self.nodes.split_off(start));
            // It was empty: only this fills it, and once.
            let _ = layer.set(closed);
            self.nodes.push(Node::Layer(layer));
        }
    }

    /// Adds a closed layer again. One still open has nothing to add.
    fn retain(&mut self, layer: Retained) {
        if layer.get().is_some() {
            self.nodes.push(Node::Layer(layer));
        }
    }

    /// Every operation in order, the layers' where they are.
    fn build(self) -> Vec<LayerOp> {
        let len = self.nodes.iter().map(Node::len);
        let mut ops = Vec::with_capacity(len.fold(0, usize::saturating_add));
        // The layers being laid out, each with what is left of it.
        let mut within: Vec<std::slice::Iter<'_, Node>> = Vec::new();
        for node in &self.nodes {
            let mut next = Some(node);
            loop {
                match next {
                    Some(Node::Op(op)) => ops.push(op.clone()),
                    Some(Node::Layer(layer)) => {
                        within.extend(layer.get().map(|l| l.nodes.iter()));
                    }
                    None => {
                        within.pop();
                    }
                }
                let Some(layer) = within.last_mut() else {
                    break;
                };
                next = layer.next();
            }
        }
        ops
    }
}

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
    // SAFETY: per this function's contract.
    unsafe {
        let layer = peer::with::<Builder, _>(builder, |b| b.push(op)).unwrap_or_default();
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
        let m = unsafe { args::f64_array(matrix4) }.unwrap_or(IDENTITY);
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
            crate::path::not_live("SceneBuilder", "pushClipPath");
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
            peer::with::<Builder, _>(builder, |b| b.add(LayerOp::AddPicture { dx, dy, picture }))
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
                b.add(LayerOp::AddTexture {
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
        unsafe { peer::with::<Builder, _>(builder, Builder::pop) };
    });
}

/// `Void Function(Pointer<Void>, Handle retainedLayer)`: a layer from an
/// earlier frame, reused unchanged. It is put here as it is, and `build`
/// lays its operations out.
pub(crate) extern "C" fn add_retained(builder: *mut c_void, layer: sys::Dart_Handle) {
    guard((), || {
        // SAFETY: a Handle-parameter native; layer is a live handle.
        let Some(raw) = (unsafe { peer::field(layer) }) else {
            eprintln!("fl-ui: SceneBuilder::addRetained: not an EngineLayer");
            return;
        };
        // SAFETY: raw is that object's field 0, zero or set by peer::attach.
        let Some(layer) = (unsafe { peer::with::<EngineLayer, _>(raw, |l| Arc::clone(&l.0)) })
        else {
            eprintln!("fl-ui: SceneBuilder::addRetained: not a live EngineLayer");
            return;
        };
        // SAFETY: builder is the receiver's native field.
        unsafe { peer::with::<Builder, _>(builder, |b| b.retain(layer)) };
    });
}

/// `Void Function(Pointer<Void>, Handle outScene)`.
pub(crate) extern "C" fn build(builder: *mut c_void, out_scene: sys::Dart_Handle) {
    guard((), || {
        // SAFETY: builder is the receiver's native field.
        let built = unsafe { peer::with::<Builder, _>(builder, std::mem::take) };
        let ops = built.unwrap_or_default().build();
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

#[cfg(test)]
mod tests {
    use super::*;

    fn offset(dx: usize) -> LayerOp {
        LayerOp::PushOffset {
            dx: dx as f64,
            dy: 0.0,
        }
    }

    /// Scenes of layers in layers, some added again from scenes before and
    /// some never closed, hold the operations they would if each layer had
    /// a copy of its own.
    #[test]
    fn a_scene_is_as_if_each_layer_were_copied() {
        // xorshift: the same scenes each time.
        let mut seed = 0x9E37_79B9_7F4A_7C15_u64;
        let mut random = move |below: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % below as u64) as usize
        };
        let mut kept: Vec<(Retained, Vec<LayerOp>)> = Vec::new();
        let (mut reused, mut deepest) = (0, 0);
        for scene in 0..300 {
            let mut builder = Builder::default();
            let mut want: Vec<LayerOp> = Vec::new();
            let mut open: Vec<(usize, Retained)> = Vec::new();
            for step in 0..random(120) {
                match random(7) {
                    0..=2 => {
                        let op = offset(scene * 1000 + step);
                        open.push((want.len(), builder.push(op.clone())));
                        want.push(op);
                        deepest = deepest.max(open.len());
                    }
                    3 | 4 => {
                        builder.pop();
                        want.push(LayerOp::Pop);
                        if let Some((start, layer)) = open.pop() {
                            kept.push((layer, want[start..].to_vec()));
                        }
                    }
                    // One of the last few closed, of this scene or another.
                    5 if !kept.is_empty() => {
                        let (layer, ops) = &kept[kept.len() - 1 - random(kept.len().min(9))];
                        if want.len() + ops.len() < 5000 {
                            builder.retain(Arc::clone(layer));
                            want.extend_from_slice(ops);
                            reused += 1;
                        }
                    }
                    _ => {
                        // Still open: it has nothing yet.
                        if let Some((_, layer)) = open.last() {
                            builder.retain(Arc::clone(layer));
                        }
                    }
                }
            }
            let len: usize = builder.nodes.iter().map(Node::len).sum();
            assert_eq!(len, want.len(), "scene {scene}");
            assert_eq!(builder.build(), want, "scene {scene}");
            // The framework lets go of some, in no order.
            while kept.len() > 40 {
                kept.swap_remove(random(kept.len()));
            }
        }
        assert!(reused > 100 && deepest > 10, "{reused} reused, {deepest}");
    }

    /// However deep the layers, they are laid out and dropped on a small
    /// stack.
    #[test]
    fn deep_layers_take_no_stack() {
        const DEEP: usize = 200_000;
        let run = || {
            let mut builder = Builder::default();
            let outer = builder.push(offset(0));
            for i in 1..DEEP {
                builder.push(offset(i));
            }
            for _ in 0..DEEP {
                builder.pop();
            }
            let mut again = Builder::default();
            again.retain(Arc::clone(&outer));
            assert_eq!(builder.build().len(), 2 * DEEP);
            drop(outer);
            let ops = again.build();
            assert_eq!(ops.len(), 2 * DEEP);
            assert_eq!(ops[DEEP - 1..=DEEP], [offset(DEEP - 1), LayerOp::Pop]);
        };
        std::thread::Builder::new()
            .stack_size(64 << 10)
            .spawn(run)
            .unwrap()
            .join()
            .unwrap();
    }

    /// A builder that has been built, a layer still open, starts anew, as
    /// `build` leaves the framework's.
    #[test]
    fn a_built_builder_is_empty() {
        let mut builder = Builder::default();
        builder.push(offset(0));
        builder.push(offset(1));
        let ops = std::mem::take(&mut builder).build();
        assert_eq!(ops, [offset(0), offset(1)]);
        builder.pop();
        let layer = builder.push(offset(2));
        builder.pop();
        assert_eq!(layer.get().map(|l| l.len), Some(2));
        assert_eq!(builder.build(), [LayerOp::Pop, offset(2), LayerOp::Pop]);
    }

    /// A layer the framework has let go of is dropped with the scene it is
    /// in, not kept by a layer beside it that is still in use.
    #[test]
    fn a_layer_kept_keeps_nothing_beside_it() {
        let mut builder = Builder::default();
        builder.push(offset(0));
        let beside = builder.push(offset(1));
        builder.pop();
        let kept = builder.push(offset(2));
        builder.pop();
        builder.pop();
        let beside = {
            let weak = Arc::downgrade(&beside);
            drop(beside);
            weak
        };
        builder.build();
        assert!(beside.upgrade().is_none());
        assert_eq!(kept.get().map(|l| l.len), Some(2));
    }
}
