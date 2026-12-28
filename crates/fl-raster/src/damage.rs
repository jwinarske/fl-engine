//! What of the target a scene changes, against the one drawn before it
//! (#335).
//!
//! Each scene is read as the list of what it paints, in order, each thing
//! with the transform, the clip and the layers it is painted under. The two
//! lists are matched, and what is in one and not at the same place in the
//! other is changed: the rectangle holds all of it, as it was and as it is.
//! No layer has to be known again from one frame to the next, a picture
//! kept being the same object in both.
//!
//! Too large a rectangle is work done for nothing; too small a one leaves
//! old pixels on the screen. So whatever cannot be bounded is as large as
//! its clip: a fill, a blend mode that changes what it does not cover, a
//! picture under an image filter or in perspective. A scene with a backdrop
//! filter, which reads what is behind it, changes everything.
//!
//! What is drawn again is drawn in the rectangle alone, cut off at its edge.
//! A filter or a blur near there would have nothing past it to read, so a
//! rectangle that touches what one draws is grown to hold all of that and
//! what it reads. A layer that paints where nothing is drawn in it, as some
//! color filters make one, or that is given bounds, which mean nothing to
//! emblema where they lie off the rectangle, would paint over all of it: a
//! scene with one is drawn whole.
//! `FL_RASTER_CHECK_DAMAGE=1` holds each frame drawn off screen to it.

use std::collections::HashSet;
use std::rc::Rc;
use std::sync::Arc;

use emblema::{Affine2, Vec2};
use fl_ui::{
    Clip, ClipOp, ColorFilter, Draw, ImageFilter, Join, LayerOp, Paint, Picture, Scene, Shader,
    Style,
};

/// What of a target is to be drawn again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Damage {
    Nothing,
    /// Left, top, right, bottom, in whole pixels, within the target.
    Rect([u32; 4]),
    All,
}

impl Damage {
    /// Both.
    #[cfg_attr(not(any(feature = "scanout", feature = "window")), allow(dead_code))]
    pub(crate) fn and(self, other: Damage) -> Damage {
        match (self, other) {
            (Damage::All, _) | (_, Damage::All) => Damage::All,
            (Damage::Nothing, d) | (d, Damage::Nothing) => d,
            (Damage::Rect(a), Damage::Rect(b)) => Damage::Rect([
                a[0].min(b[0]),
                a[1].min(b[1]),
                a[2].max(b[2]),
                a[3].max(b[3]),
            ]),
        }
    }
}

/// Left, top, right, bottom, in the target's pixels; nothing where a right
/// is not past its left or a bottom its top.
type Area = [f32; 4];

const NOTHING: Area = [
    f32::INFINITY,
    f32::INFINITY,
    f32::NEG_INFINITY,
    f32::NEG_INFINITY,
];

/// How far past its geometry, in pixels, a shape may reach: its antialiased
/// edge, a stroke thinner than a pixel drawn as one, a glyph put at a whole
/// pixel.
const EDGE: f32 = 2.0;

/// The side, in pixels, of the pattern emblema dithers a gradient with. A part
/// drawn alone need no longer start on it for a gradient to meet what is left
/// of it: emblema dithers by where a pixel is on the frame. Starting there
/// spares the part's gradients the shader that has to work that out.
const DITHER: u32 = 8;

fn is_empty(a: Area) -> bool {
    // Not a number in it is not empty: it is not known.
    a[0] >= a[2] || a[1] >= a[3]
}

fn meet(a: Area, b: Area) -> Area {
    [
        a[0].max(b[0]),
        a[1].max(b[1]),
        a[2].min(b[2]),
        a[3].min(b[3]),
    ]
}

fn join(a: Area, b: Area) -> Area {
    [
        a[0].min(b[0]),
        a[1].min(b[1]),
        a[2].max(b[2]),
        a[3].max(b[3]),
    ]
}

/// Where `ltrb` lands under `at`; `None` where it is not finite.
fn mapped(at: Affine2, ltrb: [f32; 4]) -> Option<Area> {
    let [l, t, r, b] = ltrb;
    let mut out = NOTHING;
    for (x, y) in [(l, t), (r, t), (l, b), (r, b)] {
        let p = at.transform_point2(Vec2::new(x, y));
        if !p.is_finite() {
            return None;
        }
        out = join(out, [p.x, p.y, p.x, p.y]);
    }
    Some(out)
}

/// The 2D part of a column-major 4x4; `None` in perspective.
fn affine_of(m: &[f64; 16]) -> Option<Affine2> {
    if m[3] != 0.0 || m[7] != 0.0 || m[15] == 0.0 {
        return None;
    }
    let of = |i: usize| (m[i] / m[15]) as f32;
    Some(Affine2::from_cols_array(&[
        of(0),
        of(1),
        of(4),
        of(5),
        of(12),
        of(13),
    ]))
}

/// Where something is painted.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Place {
    /// `None` in perspective: what is painted may be anywhere in the clip.
    at: Option<Affine2>,
    clip: Area,
    /// Under a filter that moves or spreads what is painted: anywhere in the
    /// clip there was where the filter began, which no clip under it
    /// narrows.
    spread: bool,
}

impl Place {
    fn moved(&mut self, by: Option<Affine2>) {
        self.at = self.at.zip(by).map(|(at, by)| at * by);
    }

    fn clipped(&mut self, ltrb: [f32; 4]) {
        if self.spread {
            return;
        }
        if let Some(area) = self.at.and_then(|at| mapped(at, ltrb)) {
            let [l, t, r, b] = area;
            let area = [l - EDGE, t - EDGE, r + EDGE, b + EDGE];
            self.clip = meet(self.clip, area);
        }
    }

    /// What painting `ltrb`, `reach` further each way, covers, and `past` it
    /// in pixels.
    fn covers(&self, ltrb: [f32; 4], reach: f32, past: f32) -> Area {
        let [l, t, r, b] = ltrb;
        let grown = [l - reach, t - reach, r + reach, b + reach];
        match self.at.and_then(|at| mapped(at, grown)) {
            Some([l, t, r, b]) if !self.spread => {
                let e = EDGE + past;
                meet(self.clip, [l - e, t - e, r + e, b + e])
            }
            _ => self.clip,
        }
    }
}

/// What something is painted under, a layer operation, and those it is
/// under.
#[derive(Debug, PartialEq)]
struct Under<'a> {
    outer: Option<Rc<Under<'a>>>,
    op: &'a LayerOp,
    /// Which layer it is of the one it is in: two pictures in one layer are
    /// not the same two in a layer each.
    nth: usize,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum What<'a> {
    /// By its operation too, which places it: in perspective nothing else
    /// here says where.
    Picture(&'a LayerOp, &'a Arc<Picture>),
    /// An external texture, or what a layer paints of its own.
    Op(&'a LayerOp),
}

/// What a layer operation is pushed over, for its pop to go back to: the
/// place, what that is under, the outermost layer, and where the operation
/// is a layer itself how many there are with it in the one it is in.
type Before<'a> = (Place, Option<Rc<Under<'a>>>, Option<usize>, Option<usize>);

/// One thing a scene paints.
#[derive(Debug)]
struct Painted<'a> {
    what: What<'a>,
    place: Place,
    under: Option<Rc<Under<'a>>>,
    /// It shows a texture, whose content the scene does not say.
    live: bool,
    /// The outermost layer it is in, by its operation. A layer's edges are
    /// smoothed by what else is in it, so all of it changes with any of it.
    layer: Option<usize>,
}

impl Painted<'_> {
    fn same(&self, other: &Self) -> bool {
        !self.live
            && !other.live
            && self.place == other.place
            && self.what == other.what
            && self.under == other.under
    }

    fn area(&self) -> Area {
        match self.what {
            What::Picture(_, picture) => {
                let mut covered = Covered::default();
                covered.picture(picture, self.place);
                covered.area
            }
            What::Op(LayerOp::AddTexture {
                dx,
                dy,
                width,
                height,
                ..
            }) => {
                let (l, t) = (*dx as f32, *dy as f32);
                let (w, h) = (*width as f32, *height as f32);
                self.place.covers([l, t, l + w, t + h], 0.0, 0.0)
            }
            What::Op(_) => self.place.clip,
        }
    }

    /// Into `out`, the areas to be drawn whole if any of one is: what each
    /// filter and blur draws, and what it reads. False where all of the scene
    /// is to be drawn whatever is ([`floods`]).
    fn held(&self, out: &mut Vec<Area>) -> bool {
        match self.what {
            What::Op(LayerOp::PushImageFilter { filter, .. }) => {
                out.push(read_by(filter.as_deref(), &self.place));
            }
            What::Op(LayerOp::PushColorFilter(filter)) => return !floods(filter.as_deref()),
            What::Op(_) => {}
            What::Picture(_, picture) if !may_hold(picture) => {}
            What::Picture(_, picture) => {
                let mut covered = Covered::default();
                covered.picture(picture, self.place);
                out.append(&mut covered.held);
                return !covered.floods;
            }
        }
        true
    }
}

/// The most layer operations a thing may be painted under for its scene to
/// be compared.
const DEEPEST: usize = 1024;

/// What `scene` paints on a target of `size`, in order; `None` with a
/// backdrop filter in it, or nested deeper than [`DEEPEST`].
fn painted<'a>(scene: &'a Scene, size: (u32, u32), gpu_textures: bool) -> Option<Vec<Painted<'a>>> {
    let mut out = Vec::new();
    let mut place = Place {
        at: Some(Affine2::IDENTITY),
        clip: [0.0, 0.0, size.0 as f32, size.1 as f32],
        spread: false,
    };
    let mut under: Option<Rc<Under<'a>>> = None;
    // How many layers there are so far in the one that is open, and which of
    // the scene's operations opened the outermost.
    let mut layers = 0;
    let mut layer = None;
    let mut open: Vec<Before<'a>> = Vec::new();
    for (i, op) in scene.ops.iter().enumerate() {
        match op {
            LayerOp::Pop => {
                if let Some((p, u, l, n)) = open.pop() {
                    (place, under, layer) = (p, u, l);
                    // Those under what is no layer count on.
                    layers = n.unwrap_or(layers);
                }
                continue;
            }
            LayerOp::AddPicture { dx, dy, picture } => {
                let mut place = place;
                place.moved(Some(Affine2::from_translation(Vec2::new(
                    *dx as f32, *dy as f32,
                ))));
                out.push(Painted {
                    what: What::Picture(op, picture),
                    place,
                    under: under.clone(),
                    live: gpu_textures && shows_texture(picture),
                    layer,
                });
                continue;
            }
            LayerOp::AddTexture { .. } => {
                out.push(Painted {
                    what: What::Op(op),
                    place,
                    under: under.clone(),
                    live: true,
                    layer,
                });
                continue;
            }
            LayerOp::PushBackdropFilter { .. } => return None,
            _ => {}
        }
        // What is painted under so many is compared, and let go, one within
        // the other: no application nests this deep, and one that did would
        // run out of stack.
        if open.len() == DEEPEST {
            return None;
        }
        let is_layer = match op {
            LayerOp::PushTransform(_) | LayerOp::PushOffset { .. } => false,
            LayerOp::PushClipRect { clip, .. }
            | LayerOp::PushClipRRect { clip, .. }
            | LayerOp::PushClipPath { clip, .. } => *clip == Clip::AntiAliasWithSaveLayer,
            _ => true,
        };
        let nth = layers;
        // Counted before it is opened, so that a pop does not take it back.
        open.push((place, under.clone(), layer, is_layer.then_some(layers + 1)));
        if is_layer {
            layers = 0;
            layer = layer.or(Some(i));
        }
        match op {
            LayerOp::PushTransform(m) => place.moved(affine_of(m)),
            LayerOp::PushOffset { dx, dy }
            | LayerOp::PushOpacity { dx, dy, .. }
            | LayerOp::PushImageFilter { dx, dy, .. } => {
                place.moved(Some(Affine2::from_translation(Vec2::new(
                    *dx as f32, *dy as f32,
                ))));
            }
            LayerOp::PushClipRect { ltrb, .. } => place.clipped(*ltrb),
            LayerOp::PushClipRRect { rrect, .. } => place.clipped(rrect.ltrb),
            LayerOp::PushClipPath { path, .. } => place.clipped(path.bounds()),
            _ => {}
        }
        under = Some(Rc::new(Under {
            outer: under.take(),
            op,
            nth: if is_layer { nth } else { 0 },
        }));
        // What a layer paints beside its children: a mask over its rect, a
        // filter where they leave it clear.
        if matches!(
            op,
            LayerOp::PushColorFilter(_)
                | LayerOp::PushImageFilter { .. }
                | LayerOp::PushShaderMask { .. }
        ) {
            out.push(Painted {
                what: What::Op(op),
                place,
                under: under.clone(),
                live: gpu_textures && matches!(op, LayerOp::PushShaderMask { .. }),
                layer,
            });
        }
        if matches!(op, LayerOp::PushImageFilter { .. }) {
            place.spread = true;
        }
    }
    Some(out)
}

/// Whether `picture` shows a texture of Flutter GPU's.
fn shows_texture(picture: &Picture) -> bool {
    let mut images = Vec::new();
    crate::images_in(picture, &mut images);
    images.iter().any(|i| i.texture().is_some())
}

/// Whether blending with this `BlendMode` leaves what is under it as it is
/// where the source is clear. One that does not changes all of its clip.
fn keeps_outside(blend_mode: i32) -> bool {
    // dst, srcOver, dstOver, dstOut, srcATop, xor, plus, and screen on.
    matches!(blend_mode, 2..=4 | 8 | 9 | 11 | 12 | 14..=28)
}

/// What `filter` reads to draw all that is in the clip at `place`: that, and
/// as far past it as a blur gathers from. Everywhere, for one that may read
/// from anywhere.
fn read_by(filter: Option<&ImageFilter>, place: &Place) -> Area {
    let reach = match filter {
        Some(ImageFilter::Blur {
            sigma_x, sigma_y, ..
        }) => blur_reach(sigma_x.abs().max(sigma_y.abs())),
        Some(
            ImageFilter::Dilate { radius_x, radius_y } | ImageFilter::Erode { radius_x, radius_y },
        ) => radius_x.abs().max(radius_y.abs()) + 2.0,
        Some(ImageFilter::Color(filter)) if !floods(Some(filter)) => 0.0,
        _ => f32::INFINITY,
    };
    let scale = place.at.map_or(f32::INFINITY, |at| {
        let m = at.matrix2;
        m.x_axis.length().max(m.y_axis.length())
    });
    // Not multiplied where it is no number that would come of it.
    let reach = match reach {
        0.0 | f32::INFINITY => reach,
        reach => reach * scale,
    };
    let [l, t, r, b] = place.clip;
    [l - reach, t - reach, r + reach, b + reach]
}

/// Whether a layer under `filter` may be painted where nothing is drawn in
/// it. Blends of a color that keep to what is there are not; a matrix may.
fn floods(filter: Option<&ColorFilter>) -> bool {
    // srcIn, srcATop and modulate.
    !matches!(
        filter,
        Some(ColorFilter::Mode {
            blend: 5 | 9 | 13,
            ..
        })
    )
}

/// Whether `d` is the shadow of an upright rounded rectangle, as a card's:
/// emblema blurs that by a formula, pixel by pixel, and not as a layer. It
/// does the same for some of what a paint blurs, by rules of its own, which
/// are not gone by here.
fn is_plain_shadow(d: &Draw, at: Option<Affine2>) -> bool {
    let Draw::Shadow { path, .. } = d else {
        return false;
    };
    let upright = at.is_some_and(|at| {
        let m = at.matrix2;
        m.x_axis.y == 0.0 && m.y_axis.x == 0.0 && m.x_axis.x == m.y_axis.y && m.x_axis.x > 0.0
    });
    upright && crate::rounded_rect_of(path).is_some()
}

/// Whether what `paint` draws goes through a layer of its own that may paint
/// over more than the shape: one that clears what it does not cover, or
/// whose filter colors where nothing is drawn. How much that is goes by
/// where emblema ends the layer, which is all of the target for one wholly
/// off it.
fn floods_its_layer(paint: &Paint) -> bool {
    let clears = !keeps_outside(paint.blend_mode);
    let blurred = paint.mask_blur.is_some() || paint.image_filter.is_some();
    // A shader of the application's is filtered in a layer; any other paint
    // is filtered as it is drawn.
    let filtered =
        matches!(paint.shader, Some(Shader::Fragment(_))) && paint.color_filter.is_some();
    clears && (blurred || filtered) || filtered && floods(paint.color_filter.as_deref())
}

/// Whether [`Covered::picture`] may find anything to hold, or a layer that
/// floods, in `picture`. Most have neither, and where they paint is then not
/// worked out.
fn may_hold(picture: &Picture) -> bool {
    picture.contents().layers
        && picture.draws().iter().any(|d| match d {
            Draw::SaveLayer { .. } | Draw::Shadow { .. } => true,
            Draw::Picture(inner) => may_hold(inner),
            d => d.paint().is_some_and(|p| {
                p.mask_blur.is_some() || p.image_filter.is_some() || floods_its_layer(p)
            }),
        })
}

/// The furthest a blur of `sigma` reaches, with room to spare: emblema's
/// kernel is 1.73 of its deviation wide.
fn blur_reach(sigma: f32) -> f32 {
    3.0 * sigma.abs() + 2.0
}

/// How far past its geometry `paint` draws, in the canvas's units; `None`
/// for anywhere in the clip.
fn reach_of(paint: &Paint, stroked: bool) -> Option<f32> {
    if paint.image_filter.is_some() || paint.objects || !keeps_outside(paint.blend_mode) {
        return None;
    }
    let stroke = if stroked || paint.style == Style::Stroke {
        // A square cap's corner, or a miter's point: emblema takes a limit
        // under two for two.
        let point = match paint.stroke_join {
            Join::Miter => paint.stroke_miter_limit.abs().max(2.0),
            _ => 1.5,
        };
        paint.stroke_width.abs() / 2.0 * point
    } else {
        0.0
    };
    let blur = paint.mask_blur.map_or(0.0, |(_, sigma)| blur_reach(sigma));
    Some(stroke + blur).filter(|r| r.is_finite())
}

/// The box around `points`; `None` with one not finite, nothing with none.
fn around(points: impl IntoIterator<Item = [f32; 2]>) -> Option<[f32; 4]> {
    points.into_iter().try_fold(NOTHING, |b, [x, y]| {
        (x.is_finite() && y.is_finite()).then(|| join(b, [x, y, x, y]))
    })
}

/// What a picture may cover.
struct Covered {
    area: Area,
    /// What each filter and blur in it draws and reads.
    held: Vec<Area>,
    /// A layer in it may paint over more than it does in a whole frame.
    floods: bool,
}

impl Default for Covered {
    fn default() -> Covered {
        Covered {
            area: NOTHING,
            held: Vec::new(),
            floods: false,
        }
    }
}

impl Covered {
    /// Adds what `picture`, painted at `place`, may cover.
    fn picture(&mut self, picture: &Picture, mut place: Place) {
        let mut saved = Vec::new();
        for d in picture.draws() {
            // How far past the shape in pixels, whatever way it is turned.
            let mut past = 0.0;
            // The box of what is drawn, how far past it the paint goes.
            let (shape, reach) = match d {
                Draw::Save => {
                    saved.push(place);
                    continue;
                }
                Draw::Restore => {
                    // One too many does nothing, as on the canvas.
                    if let Some(before) = saved.pop() {
                        place = before;
                    }
                    continue;
                }
                Draw::SaveLayer { paint, bounds } => {
                    saved.push(place);
                    self.floods |= bounds.is_some()
                        || !keeps_outside(paint.blend_mode)
                        || paint.color_filter.is_some() && floods(paint.color_filter.as_deref());
                    if paint.color_filter.is_some() || reach_of(paint, false).is_none() {
                        self.area = join(self.area, place.clip);
                        if paint.image_filter.is_some() {
                            self.held
                                .push(read_by(paint.image_filter.as_deref(), &place));
                        }
                        place.spread = true;
                    }
                    continue;
                }
                Draw::Translate(x, y) => {
                    place.moved(Some(Affine2::from_translation(Vec2::new(*x, *y))));
                    continue;
                }
                Draw::Scale(x, y) => {
                    place.moved(Some(Affine2::from_scale(Vec2::new(*x, *y))));
                    continue;
                }
                Draw::Rotate(radians) => {
                    place.moved(Some(Affine2::from_angle(*radians)));
                    continue;
                }
                Draw::Skew(x, y) => {
                    let skew = Affine2::from_cols_array(&[1.0, *y, *x, 1.0, 0.0, 0.0]);
                    place.moved(Some(skew));
                    continue;
                }
                Draw::Transform(m) => {
                    place.moved(affine_of(m));
                    continue;
                }
                Draw::ClipRect { ltrb, op, .. } => {
                    if *op == ClipOp::Intersect {
                        place.clipped(*ltrb);
                    }
                    continue;
                }
                Draw::ClipRRect { rrect, .. } => {
                    place.clipped(rrect.ltrb);
                    continue;
                }
                Draw::ClipPath { path, .. } => {
                    place.clipped(path.bounds());
                    continue;
                }
                Draw::Picture(inner) => {
                    self.picture(inner, place);
                    continue;
                }
                Draw::Paint(_) | Draw::Color { .. } => (None, None),
                Draw::Line { from, to, paint } => (around([*from, *to]), reach_of(paint, true)),
                Draw::Points { points, paint, .. } => {
                    (around(points.iter().copied()), reach_of(paint, true))
                }
                Draw::Rect { ltrb, paint } | Draw::Oval { ltrb, paint } => {
                    (Some(*ltrb), reach_of(paint, false))
                }
                Draw::RRect { rrect, paint } => (Some(rrect.ltrb), reach_of(paint, false)),
                Draw::DRRect {
                    outer,
                    inner,
                    paint,
                } => (Some(join(outer.ltrb, inner.ltrb)), reach_of(paint, false)),
                Draw::Circle {
                    center: [x, y],
                    radius: r,
                    paint,
                } => (Some([x - r, y - r, x + r, y + r]), reach_of(paint, false)),
                Draw::Path { path, paint } => (Some(path.bounds()), reach_of(paint, false)),
                Draw::Glyphs {
                    run,
                    origin: [x, y],
                    paint,
                } => {
                    // Drawn at the size of the larger stretch, both ways.
                    let m = place.at.map_or(1.0, |at| {
                        let m = at.matrix2;
                        m.x_axis.length().max(m.y_axis.length())
                    });
                    past = run.font_size.abs() * run.typeface.face.reach() * m;
                    let at = run.positions.iter().map(|[px, py]| [x + px, y + py]);
                    (
                        around(at),
                        reach_of(paint, false).filter(|_| past.is_finite()),
                    )
                }
                Draw::Shadow {
                    path,
                    elevation,
                    dpr,
                    ..
                } => {
                    // As far down as the caster is high, in pixels, and blurred
                    // by as much again: both the canvas's units through its
                    // smallest stretch.
                    let least = place.at.map_or(0.0, |at| {
                        let m = at.matrix2;
                        m.x_axis.length().min(m.y_axis.length())
                    });
                    let high = (dpr * elevation).abs() / least;
                    let reach = high + blur_reach(high + 1.0);
                    (Some(path.bounds()), Some(reach).filter(|r| r.is_finite()))
                }
                Draw::Image { dst, paint, .. } | Draw::ImageNine { dst, paint, .. } => {
                    (Some(*dst), reach_of(paint, false))
                }
                Draw::Atlas {
                    transforms,
                    rects,
                    paint,
                    ..
                } => {
                    let corners = transforms.iter().zip(rects).flat_map(|(t, r)| {
                        let [cos, sin, tx, ty] = *t;
                        let (w, h) = (r[2] - r[0], r[3] - r[1]);
                        [(0.0, 0.0), (w, 0.0), (0.0, h), (w, h)]
                            .map(|(u, v)| [cos * u - sin * v + tx, sin * u + cos * v + ty])
                    });
                    (around(corners), reach_of(paint, false))
                }
                Draw::Vertices {
                    vertices, paint, ..
                } => (
                    around(vertices.positions.iter().copied()),
                    reach_of(paint, false),
                ),
            };
            let area = match (shape, reach) {
                // Nothing drawn, and not a box turned inside out, which a rect
                // may be: a list with nothing in it.
                (Some(shape), Some(_)) if shape == NOTHING => continue,
                // Not a number is lost in a comparison: asked for first.
                (Some([l, t, r, b]), Some(reach)) if (l + t + r + b).is_finite() => {
                    place.covers([l.min(r), t.min(b), l.max(r), t.max(b)], reach, past)
                }
                _ => place.clip,
            };
            // A layer of its own, that clears what it does not cover: how much
            // that is goes by where the layer ends.
            self.floods |= d.paint().is_some_and(floods_its_layer);
            match d.paint() {
                Some(p) if p.image_filter.is_some() => {
                    self.held.push(read_by(p.image_filter.as_deref(), &place));
                }
                // Drawn as a layer of its own, but for the simplest shapes.
                Some(p) if p.mask_blur.is_some() => self.held.push(area),
                None if matches!(d, Draw::Shadow { .. }) && !is_plain_shadow(d, place.at) => {
                    self.held.push(area)
                }
                _ => {}
            }
            if !is_empty(area) {
                self.area = join(self.area, area);
            }
        }
    }
}

/// What `scene` changes of a target of `size` that shows `shown`.
/// `gpu_textures` says whether Flutter GPU has any texture for a scene to
/// show.
pub(crate) fn damage(shown: &Scene, scene: &Scene, size: (u32, u32), gpu_textures: bool) -> Damage {
    let (Some(all_was), Some(all_is)) = (
        painted(shown, size, gpu_textures),
        painted(scene, size, gpu_textures),
    ) else {
        return Damage::All;
    };
    let head = all_was
        .iter()
        .zip(&all_is)
        .take_while(|(a, b)| a.same(b))
        .count();
    let (was, is) = (&all_was[head..], &all_is[head..]);
    let tail = was
        .iter()
        .rev()
        .zip(is.iter().rev())
        .take_while(|(a, b)| a.same(b))
        .count();
    let (was, is) = (&was[..was.len() - tail], &is[..is.len() - tail]);
    // As many as before: the ones between, each in its place, may be too.
    let paired = was.len() == is.len();
    let mut covered = NOTHING;
    let mut add = |p: &Painted<'_>| {
        let area = p.area();
        if !is_empty(area) {
            covered = join(covered, area);
        }
    };
    // The layers something changed in, of each scene.
    let (mut layers_was, mut layers_is) = (HashSet::new(), HashSet::new());
    for i in 0..was.len().max(is.len()) {
        let (a, b) = (was.get(i), is.get(i));
        if paired && a.zip(b).is_some_and(|(a, b)| a.same(b)) {
            continue;
        }
        if let Some(p) = a {
            add(p);
            layers_was.extend(p.layer);
        }
        if let Some(p) = b {
            add(p);
            layers_is.extend(p.layer);
        }
    }
    for (all, layers) in [(&all_was, &layers_was), (&all_is, &layers_is)] {
        all.iter()
            .filter(|p| p.layer.is_some_and(|l| layers.contains(&l)))
            .for_each(&mut add);
    }
    whole_pixels(covered, size)
}

/// `area` out to whole pixels, within a target of `size`.
fn whole_pixels(area: Area, size: (u32, u32)) -> Damage {
    if area == NOTHING {
        return Damage::Nothing;
    }
    let within = |v: f32, most: u32| v.clamp(0.0, most as f32) as u32;
    let rect = [
        within(area[0].floor(), size.0),
        within(area[1].floor(), size.1),
        within(area[2].ceil(), size.0),
        within(area[3].ceil(), size.1),
    ];
    match rect {
        [0, 0, r, b] if (r, b) == size => Damage::All,
        [l, t, r, b] if l >= r || t >= b => Damage::Nothing,
        rect => Damage::Rect(rect),
    }
}

/// The rectangle to draw `scene` again in, for `changed` to be right: grown
/// to hold what the scene filters where it touches it, and to begin where
/// the pattern a gradient is dithered with does.
pub(crate) fn repaint(changed: Damage, scene: &Scene, size: (u32, u32)) -> Damage {
    match (changed, held_in(scene, size)) {
        (Damage::Rect(rect), Some(held)) => grown(rect, held, size),
        (Damage::Rect(_), None) => Damage::All,
        (changed, _) => changed,
    }
}

/// The areas of `scene` to be drawn whole if any of one is; `None` where all
/// of the scene is to be drawn whatever is.
fn held_in(scene: &Scene, size: (u32, u32)) -> Option<Vec<Area>> {
    let mut held = Vec::new();
    painted(scene, size, false)?
        .iter()
        .all(|p| p.held(&mut held))
        .then_some(held)
}

/// `rect`, with each of `held` it touches.
fn grown([l, t, r, b]: [u32; 4], mut held: Vec<Area>, size: (u32, u32)) -> Damage {
    let mut covered = [l as f32, t as f32, r as f32, b as f32];
    // Until it touches no more: each time over takes one in at the least.
    loop {
        let touched = |a: &mut Area| !is_empty(meet(*a, covered));
        let more: Vec<Area> = held.extract_if(.., touched).collect();
        if more.is_empty() {
            break;
        }
        covered = more.into_iter().fold(covered, join);
    }
    match whole_pixels(covered, size) {
        Damage::Rect([l, t, r, b]) => {
            Damage::Rect([l / DITHER * DITHER, t / DITHER * DITHER, r, b])
        }
        d => d,
    }
}

/// The size of what is drawn again, the same from frame to frame where it
/// can be. It is drawn in a layer of that size, and emblema keeps the
/// multisample and stencil buffers of the two sizes last drawn: a size new
/// in each frame would have each make its own, and the whole frame after
/// them its own again, which are the largest.
#[cfg(any(feature = "scanout", feature = "window", test))]
#[derive(Default)]
pub(crate) struct Steady {
    kept: Option<(u32, u32)>,
    /// The frames in a row that needed far less than what is kept.
    small: u32,
}

#[cfg(any(feature = "scanout", feature = "window", test))]
impl Steady {
    /// What a side is a multiple of. One of [`DITHER`]'s too.
    const STEP: u32 = 64;
    /// So many frames that need under a quarter of the size kept, and it is
    /// given up.
    const PATIENCE: u32 = 30;

    /// [`repaint`], of a size kept from the frames before where `fits` says
    /// that is little enough.
    pub(crate) fn repaint(
        &mut self,
        changed: Damage,
        scene: &Scene,
        size: (u32, u32),
        fits: impl Fn(Damage) -> bool,
    ) -> Damage {
        let Damage::Rect(rect) = changed else {
            return changed;
        };
        let Some(held) = held_in(scene, size) else {
            return Damage::All;
        };
        let least = grown(rect, held.clone(), size);
        let Damage::Rect(mut rect) = least else {
            return least;
        };
        if !fits(least) {
            return least;
        }
        // Moving or growing it may have it touch more, and that grow it
        // again: not for ever.
        for _ in 0..4 {
            let sides = self.sides([rect[2] - rect[0], rect[3] - rect[1]], size, &fits);
            let Some(at) = placed(rect, sides, size).filter(|at| fits(Damage::Rect(*at))) else {
                return least;
            };
            match grown(at, held.clone(), size) {
                Damage::Rect(again) if again == at => {
                    self.kept = Some(sides);
                    return Damage::Rect(at);
                }
                Damage::Rect(again) if fits(Damage::Rect(again)) => rect = again,
                _ => return least,
            }
        }
        least
    }

    /// The size to draw `needed` at.
    fn sides(
        &mut self,
        needed: [u32; 2],
        size: (u32, u32),
        fits: &impl Fn(Damage) -> bool,
    ) -> (u32, u32) {
        let up = |v: u32, most: u32| v.next_multiple_of(Self::STEP).min(most);
        let own = (up(needed[0], size.0), up(needed[1], size.1));
        let area = |(w, h): (u32, u32)| u64::from(w) * u64::from(h);
        let Some(kept) = self.kept else {
            return own;
        };
        let small = area(own) * 4 < area(kept);
        self.small = if small { self.small + 1 } else { 0 };
        if self.small > Self::PATIENCE {
            self.small = 0;
            return own;
        }
        let both = (own.0.max(kept.0), own.1.max(kept.1));
        if fits(Damage::Rect([0, 0, both.0, both.1])) {
            both
        } else {
            own
        }
    }
}

/// A rectangle of `sides` that holds `rect`, within a target of `size`, and
/// begins where [`DITHER`] has it; `None` where there is none.
#[cfg(any(feature = "scanout", feature = "window", test))]
fn placed(rect: [u32; 4], sides: (u32, u32), size: (u32, u32)) -> Option<[u32; 4]> {
    let along = |from: u32, to: u32, side: u32, most: u32| {
        let at = from.min(most.checked_sub(side)?) / DITHER * DITHER;
        (at + side >= to).then_some((at, at + side))
    };
    let (l, r) = along(rect[0], rect[2], sides.0, size.0)?;
    let (t, b) = along(rect[1], rect[3], sides.1, size.1)?;
    Some([l, t, r, b])
}

/// Holds the frames of a run off screen to what [`damage`] says of them:
/// where it says nothing changed, no pixel has.
#[derive(Default)]
pub(crate) struct Check {
    last: Option<(Arc<Scene>, Vec<u8>)>,
    frames: u64,
    whole: u64,
    wrong: u64,
    /// The share of the target the rectangles covered, summed.
    share: f64,
}

impl Check {
    /// One if `FL_RASTER_CHECK_DAMAGE` asks for it: set, and not `0`.
    pub(crate) fn asked() -> Option<Check> {
        std::env::var("FL_RASTER_CHECK_DAMAGE")
            .is_ok_and(|v| !matches!(v.trim(), "" | "0"))
            .then(Check::default)
    }

    /// The frame of `scene`, its pixels four bytes each. Says the first few
    /// that are not as [`damage`] says.
    pub(crate) fn frame(
        &mut self,
        scene: &Arc<Scene>,
        pixels: &[u8],
        size: (u32, u32),
        gpu_textures: bool,
    ) {
        if let Some((shown, before)) = &self.last {
            let damage = repaint(damage(shown, scene, size, gpu_textures), scene, size);
            self.frames += 1;
            let [l, t, r, b] = match damage {
                Damage::Nothing => [0; 4],
                Damage::Rect(rect) => rect,
                Damage::All => {
                    self.whole += 1;
                    [0, 0, size.0, size.1]
                }
            };
            self.share += f64::from((r - l) * (b - t)) / f64::from((size.0 * size.1).max(1));
            let outside = |i: usize| {
                let (x, y) = (i as u32 % size.0, i as u32 / size.0);
                !((l..r).contains(&x) && (t..b).contains(&y))
            };
            let mut stale = before
                .chunks_exact(4)
                .zip(pixels.chunks_exact(4))
                .enumerate()
                .filter(|(i, (a, b))| a != b && outside(*i))
                .map(|(i, _)| i);
            if let Some(first) = stale.next() {
                self.wrong += 1;
                if self.wrong <= 5 {
                    eprintln!(
                        "fl-raster: damage: frame {} changes {} pixels outside {damage:?}, the first at {},{}",
                        self.frames + 1,
                        stale.count() + 1,
                        first as u32 % size.0,
                        first as u32 / size.0,
                    );
                }
            }
        }
        self.last = Some((Arc::clone(scene), pixels.to_vec()));
    }
}

impl Drop for Check {
    fn drop(&mut self) {
        eprintln!(
            "fl-raster: damage: frames={} wrong={} whole={} mean_percent={:.1}",
            self.frames,
            self.wrong,
            self.whole,
            100.0 * self.share / self.frames.max(1) as f64,
        );
    }
}

#[cfg(test)]
mod tests {
    use fl_ui::{ImageData, RRect};

    use super::*;

    const SIZE: (u32, u32) = (200, 100);

    fn rect(ltrb: [f32; 4]) -> Draw {
        Draw::Rect {
            ltrb,
            paint: Paint::default(),
        }
    }

    fn with(ltrb: [f32; 4], change: impl FnOnce(&mut Paint)) -> Draw {
        let mut paint = Paint::default();
        change(&mut paint);
        Draw::Rect { ltrb, paint }
    }

    fn add(draws: Vec<Draw>) -> LayerOp {
        LayerOp::AddPicture {
            dx: 0.0,
            dy: 0.0,
            picture: Arc::new(Picture::new(draws)),
        }
    }

    fn of(was: Vec<LayerOp>, is: Vec<LayerOp>) -> Damage {
        let is = Scene { ops: is };
        repaint(damage(&Scene { ops: was }, &is, SIZE, false), &is, SIZE)
    }

    /// `draws` alone in place of nothing.
    fn drawn(draws: Vec<Draw>) -> Damage {
        of(vec![], vec![add(draws)])
    }

    /// Two pixels further than `ltrb` each way, from a multiple of eight.
    fn area(ltrb: [u32; 4]) -> Damage {
        let [l, t, r, b] = ltrb;
        Damage::Rect([(l - 2) / 8 * 8, (t - 2) / 8 * 8, r + 2, b + 2])
    }

    fn blur() -> Arc<ImageFilter> {
        Arc::new(ImageFilter::Blur {
            sigma_x: 2.0,
            sigma_y: 2.0,
            tile: None,
            bounds: None,
        })
    }

    #[test]
    fn what_differs_is_changed_as_it_was_and_as_it_is() {
        let back = || add(vec![rect([0.0, 0.0, 200.0, 100.0])]);
        let at = |x| add(vec![rect([x, 20.0, x + 10.0, 30.0])]);
        let last = || add(vec![rect([150.0, 80.0, 160.0, 90.0])]);
        let scene = |x| vec![back(), at(x), last()];
        assert_eq!(of(scene(50.0), scene(50.0)), Damage::Nothing);
        assert_eq!(of(scene(50.0), scene(70.0)), area([50, 20, 80, 30]));
        // One more, one less, and two that change places.
        let without = || vec![back(), last()];
        assert_eq!(of(without(), scene(50.0)), area([50, 20, 60, 30]));
        assert_eq!(of(scene(50.0), without()), area([50, 20, 60, 30]));
        let swapped = vec![back(), last(), at(50.0)];
        assert_eq!(of(scene(50.0), swapped), area([50, 20, 160, 90]));
        // The first, which covers all of it.
        let recolored = with([0.0, 0.0, 200.0, 100.0], |p| p.color[0] = 0.5);
        let changed = vec![add(vec![recolored]), at(50.0), last()];
        assert_eq!(of(scene(50.0), changed), Damage::All);
        // Off the target.
        assert_eq!(drawn(vec![rect([300.0, 0.0, 310.0, 9.0])]), Damage::Nothing);
    }

    #[test]
    fn a_layer_that_changes_changes_what_is_under_it() {
        let kept = Arc::new(Picture::new(vec![rect([50.0, 20.0, 60.0, 30.0])]));
        let picture = || LayerOp::AddPicture {
            dx: 0.0,
            dy: 0.0,
            picture: Arc::clone(&kept),
        };
        let faded = |alpha| LayerOp::PushOpacity {
            alpha,
            dx: 0.0,
            dy: 0.0,
        };
        let under = |op| vec![op, picture(), LayerOp::Pop];
        assert_eq!(of(under(faded(9)), under(faded(9))), Damage::Nothing);
        assert_eq!(of(under(faded(9)), under(faded(8))), area([50, 20, 60, 30]));
        let moved = |dx| LayerOp::PushOffset { dx, dy: 0.0 };
        assert_eq!(
            of(under(moved(0.0)), under(moved(40.0))),
            area([50, 20, 100, 30])
        );
        // The same two pictures in one layer, and in a layer each.
        let one = vec![faded(9), picture(), picture(), LayerOp::Pop];
        let each = [under(faded(9)), under(faded(9))].concat();
        assert_eq!(of(one, each), area([50, 20, 60, 30]));
        // A clip's corners, its box the same.
        let clip = |r: f32| LayerOp::PushClipRRect {
            rrect: RRect {
                ltrb: [40.0, 10.0, 90.0, 60.0],
                radii: [[r; 2]; 4],
            },
            clip: Clip::AntiAlias,
        };
        assert_eq!(
            of(under(clip(3.0)), under(clip(5.0))),
            area([50, 20, 60, 30])
        );
    }

    #[test]
    fn a_draw_covers_what_its_paint_and_its_transform_make_of_it() {
        let shape = [50.0, 40.0, 60.0, 50.0];
        assert_eq!(drawn(vec![rect(shape)]), area([50, 40, 60, 50]));
        // Turned inside out it covers the same.
        assert_eq!(
            drawn(vec![rect([60.0, 50.0, 50.0, 40.0])]),
            area([50, 40, 60, 50])
        );
        let twice = vec![Draw::Scale(2.0, 1.0), rect(shape)];
        assert_eq!(drawn(twice), area([100, 40, 120, 50]));
        let stroked = with(shape, |p| {
            p.style = Style::Stroke;
            p.stroke_width = 4.0;
            p.stroke_join = Join::Miter;
            p.stroke_miter_limit = 4.0;
        });
        assert_eq!(drawn(vec![stroked]), area([42, 32, 68, 58]));
        let blurred = with(shape, |p| p.mask_blur = Some((0, 2.0)));
        assert_eq!(drawn(vec![blurred]), area([42, 32, 68, 58]));
        // Clipped, but by what is saved around it alone.
        let clip = |ltrb| Draw::ClipRect {
            ltrb,
            op: ClipOp::Intersect,
            anti_alias: true,
        };
        let inside = [100.0, 40.0, 120.0, 60.0];
        let fill = || Draw::Color {
            color: [1.0; 4],
            blend_mode: 3,
        };
        assert_eq!(drawn(vec![clip(inside), fill()]), area([100, 40, 120, 60]));
        let after = vec![Draw::Save, clip(inside), Draw::Restore, fill()];
        assert_eq!(drawn(after), Damage::All);
        // `src`, and a layer composited by `srcIn`, clear what they miss.
        let source = with(shape, |p| p.blend_mode = 1);
        assert_eq!(drawn(vec![source]), Damage::All);
        let layer = Draw::SaveLayer {
            bounds: None,
            paint: Paint {
                blend_mode: 5,
                ..Paint::default()
            },
        };
        assert_eq!(drawn(vec![layer]), Damage::All);
        // Anywhere, in perspective or not finite.
        let mut deep = [0.0; 16];
        for i in [0, 5, 10, 15] {
            deep[i] = 1.0;
        }
        deep[3] = 0.01;
        assert_eq!(drawn(vec![Draw::Transform(deep), rect(shape)]), Damage::All);
        assert_eq!(drawn(vec![rect([f32::NAN, 0.0, 4.0, 4.0])]), Damage::All);
    }

    #[test]
    fn a_filter_the_rectangle_touches_is_drawn_whole() {
        let clip = |ltrb| LayerOp::PushClipRect {
            ltrb,
            clip: Clip::HardEdge,
        };
        let filtered = |ltrb: [f32; 4]| {
            vec![
                clip(ltrb),
                LayerOp::PushImageFilter {
                    filter: Some(blur()),
                    dx: 0.0,
                    dy: 0.0,
                },
                add(vec![rect(ltrb)]),
                LayerOp::Pop,
                LayerOp::Pop,
            ]
        };
        // Two that touch, and one apart.
        let scene = |x: f32| {
            let mut ops = filtered([60.0, 40.0, 90.0, 60.0]);
            ops.extend(filtered([88.0, 40.0, 120.0, 70.0]));
            ops.extend(filtered([160.0, 40.0, 180.0, 60.0]));
            ops.push(add(vec![rect([x, 45.0, x + 10.0, 50.0])]));
            ops
        };
        // Beside them all, and then over the first's edge.
        assert_eq!(of(scene(10.0), scene(20.0)), area([10, 45, 30, 50]));
        assert_eq!(
            of(scene(50.0), scene(52.0)),
            Damage::Rect([48, 24, 130, 80])
        );
        // One within a picture.
        let own = with([100.0, 40.0, 120.0, 60.0], |p| {
            p.image_filter = Some(blur())
        });
        let clipped = Draw::ClipRect {
            ltrb: [90.0, 30.0, 130.0, 70.0],
            op: ClipOp::Intersect,
            anti_alias: false,
        };
        let kept = Arc::new(Picture::new(vec![clipped, own]));
        let scene = |x: f32| {
            vec![
                LayerOp::AddPicture {
                    dx: 0.0,
                    dy: 0.0,
                    picture: Arc::clone(&kept),
                },
                add(vec![rect([x, 45.0, x + 10.0, 50.0])]),
            ]
        };
        assert_eq!(
            of(scene(84.0), scene(85.0)),
            Damage::Rect([80, 16, 140, 80])
        );
        // A backdrop filter reads the rest of the scene.
        let backdrop = |x| {
            let filter = LayerOp::PushBackdropFilter {
                filter: Some(blur()),
                blend_mode: 3,
            };
            [scene(x), vec![filter, LayerOp::Pop]].concat()
        };
        assert_eq!(of(backdrop(10.0), backdrop(20.0)), Damage::All);
    }

    #[test]
    fn what_frames_before_changed_is_grown_by_what_this_one_filters() {
        let over = Damage::Rect([40, 40, 50, 50]).and(Damage::Rect([60, 20, 70, 30]));
        assert_eq!(over, Damage::Rect([40, 20, 70, 50]));
        assert_eq!(Damage::Nothing.and(over), over);
        assert_eq!(over.and(Damage::All), Damage::All);
        let blurred = with([90.0, 44.0, 120.0, 60.0], |p| p.image_filter = Some(blur()));
        let clip = Draw::ClipRect {
            ltrb: [66.0, 40.0, 140.0, 80.0],
            op: ClipOp::Intersect,
            anti_alias: false,
        };
        let scene = Scene {
            ops: vec![add(vec![clip, blurred])],
        };
        assert_eq!(repaint(over, &scene, SIZE), Damage::Rect([40, 16, 150, 90]));
        assert_eq!(repaint(Damage::Nothing, &scene, SIZE), Damage::Nothing);
    }

    #[test]
    fn a_texture_is_changed_in_every_frame() {
        let texture = || LayerOp::AddTexture {
            dx: 50.0,
            dy: 20.0,
            width: 10.0,
            height: 10.0,
            id: 1,
            freeze: false,
            quality: 0,
        };
        assert_eq!(of(vec![texture()], vec![texture()]), area([50, 20, 60, 30]));
        let image = Draw::Image {
            image: Arc::new(ImageData::new(1, 1, vec![0; 4])),
            src: [0.0, 0.0, 1.0, 1.0],
            dst: [50.0, 20.0, 60.0, 30.0],
            paint: Paint::default(),
            quality: 0,
        };
        // Not an image of the app's own, whatever textures there are.
        let scene = Scene {
            ops: vec![add(vec![image])],
        };
        assert_eq!(damage(&scene, &scene, SIZE, true), Damage::Nothing);
    }

    /// A `FragmentShader` as a paint's, over all of the target.
    fn time_shader() -> Shader {
        static PROGRAM: std::sync::OnceLock<Arc<fl_ui::FragmentProgram>> =
            std::sync::OnceLock::new();
        let program = PROGRAM.get_or_init(|| {
            let tests = concat!(env!("CARGO_MANIFEST_DIR"), "/../fl-ui/tests");
            let bundle = fl_assets::Bundle::open(std::path::Path::new(tests)).unwrap();
            fl_ui::set_asset_bundle(Some(Arc::new(bundle)));
            let program = fl_ui::load_fragment_program("shaders/time.iplr").unwrap();
            fl_ui::set_asset_bundle(None);
            program
        });
        Shader::Fragment(Arc::new(fl_ui::FragmentDraw {
            program: Arc::clone(program),
            uniforms: vec![SIZE.0 as f32, SIZE.1 as f32, 0.3, 0.0],
            images: Vec::new(),
        }))
    }

    #[test]
    fn a_picture_with_a_fragment_shader_says_so() {
        let of = |filter: Option<Arc<ColorFilter>>| {
            Picture::new(vec![with([0.0, 0.0, 9.0, 9.0], |p| {
                p.shader = Some(time_shader());
                p.color_filter = filter;
            })])
            .contents()
        };
        let shaded = of(None);
        assert!(shaded.images && shaded.programs && !shaded.layers && !shaded.glyphs);
        let filter = ColorFilter::Mode {
            color: [1.0; 4],
            blend: 5,
        };
        assert!(of(Some(Arc::new(filter))).layers);
    }

    /// Emblema filters what such a shader draws in a layer, which one wholly
    /// off the rectangle has the size of all of it.
    #[test]
    fn a_filtered_shader_that_floods_its_layer_has_all_drawn() {
        let of_a_dot = |blend: i32, filter: Option<i32>| {
            let shaded = with([120.0, 20.0, 180.0, 60.0], |p| {
                p.shader = Some(time_shader());
                p.blend_mode = blend;
                p.color_filter = filter.map(|blend| {
                    Arc::new(ColorFilter::Mode {
                        color: [1.0, 0.0, 0.0, 0.5],
                        blend,
                    })
                });
            });
            let shaded = add(vec![shaded]);
            let dot = |x| add(vec![rect([x, 20.0, x + 6.0, 26.0])]);
            of(vec![shaded.clone(), dot(10.0)], vec![shaded, dot(20.0)])
        };
        let dots = area([10, 20, 26, 26]);
        assert_eq!(of_a_dot(3, None), dots);
        // srcIn over srcOver keeps to the shape; srcOver does not, nor
        // anything drawn by src.
        assert_eq!(of_a_dot(3, Some(5)), dots);
        assert_eq!(of_a_dot(3, Some(3)), Damage::All);
        assert_eq!(of_a_dot(1, Some(5)), Damage::All);
    }

    #[test]
    fn a_miter_reaches_as_far_as_one_of_two_at_the_least() {
        for limit in [0.0, 1.0, 1.5, 2.0] {
            let stroked = with([80.0, 40.0, 90.0, 50.0], |p| {
                p.style = Style::Stroke;
                p.stroke_width = 20.0;
                p.stroke_miter_limit = limit;
            });
            assert_eq!(drawn(vec![stroked]), area([60, 20, 110, 70]), "{limit}");
        }
    }

    /// On a stack of a thread's own, as the raster thread has.
    #[test]
    fn a_scene_nested_past_any_use_is_drawn_whole() {
        let nested = |deep: usize| {
            let mut ops = vec![LayerOp::PushOffset { dx: 0.0, dy: 0.0 }; deep];
            ops.push(add(vec![rect([50.0, 20.0, 60.0, 30.0])]));
            ops
        };
        let done = std::thread::spawn(move || {
            assert_eq!(of(nested(200_000), nested(200_000)), Damage::All);
            assert_eq!(of(nested(DEEPEST), nested(DEEPEST)), Damage::Nothing);
        });
        done.join().unwrap();
    }

    #[test]
    fn what_is_drawn_again_keeps_its_size() {
        let size = (1280, 1440);
        let none = Scene { ops: vec![] };
        let fits = |d| match d {
            Damage::Rect([l, t, r, b]) => (r - l) * (b - t) * 4 <= size.0 * size.1,
            _ => false,
        };
        let mut steady = Steady::default();
        let mut of = |rect| steady.repaint(Damage::Rect(rect), &none, size, fits);
        assert_eq!(of([100, 100, 200, 150]), Damage::Rect([96, 96, 224, 160]));
        // Smaller, and elsewhere; at the target's edge, moved to be in it.
        assert_eq!(of([310, 100, 320, 150]), Damage::Rect([304, 96, 432, 160]));
        assert_eq!(
            of([1270, 1430, 1280, 1440]),
            Damage::Rect([1152, 1376, 1280, 1440])
        );
        // Larger one way, larger from then on.
        assert_eq!(of([0, 0, 10, 300]), Damage::Rect([0, 0, 128, 320]));
        assert_eq!(of([0, 0, 200, 10]), Damage::Rect([0, 0, 256, 320]));
        // Not where the two together are too much.
        assert_eq!(of([0, 0, 1280, 300]), Damage::Rect([0, 0, 1280, 320]));
        assert_eq!(of([0, 0, 200, 900]), Damage::Rect([0, 0, 256, 960]));
        // Given up once it has long been far too much.
        for _ in 0..Steady::PATIENCE {
            assert_eq!(of([0, 0, 10, 10]), Damage::Rect([0, 0, 256, 960]));
        }
        assert_eq!(of([0, 0, 10, 10]), Damage::Rect([0, 0, 64, 64]));
        // Too much whatever its size, as it is.
        assert_eq!(of([0, 0, 1280, 800]), Damage::Rect([0, 0, 1280, 800]));
        assert_eq!(steady.repaint(Damage::All, &none, size, fits), Damage::All);
    }

    /// Numbers that look random and are the same in every run.
    struct Dice(u64);

    impl Dice {
        fn below(&mut self, n: u64) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963);
            (self.0 >> 33) % n
        }

        fn at(&mut self, least: f32, most: f32) -> f32 {
            least + (most - least) * self.below(1000) as f32 / 1000.0
        }

        fn one_in(&mut self, n: u64) -> bool {
            self.below(n) == 0
        }

        /// A box, small beside the target.
        fn ltrb(&mut self) -> [f32; 4] {
            let (l, t) = (self.at(0.0, 180.0), self.at(0.0, 130.0));
            [l, t, l + self.at(4.0, 50.0), t + self.at(4.0, 40.0)]
        }

        fn paint(&mut self) -> Paint {
            let mut paint = Paint::default();
            for c in &mut paint.color {
                *c = self.at(0.2, 1.0);
            }
            if self.one_in(3) {
                paint.style = Style::Stroke;
                paint.stroke_width = self.at(0.0, 9.0);
                if self.one_in(2) {
                    paint.stroke_miter_limit = self.at(0.0, 6.0);
                }
            }
            if self.one_in(8) {
                paint.shader = Some(time_shader());
            }
            if self.one_in(8) {
                paint.color_filter = Some(Arc::new(ColorFilter::Mode {
                    color: [1.0, 0.1, 0.1, 0.5],
                    blend: [3, 5, 9, 13, 24][self.below(5) as usize],
                }));
            }
            if self.one_in(6) {
                paint.mask_blur = Some((0, self.at(0.5, 5.0)));
            }
            if self.one_in(6) {
                paint.blend_mode = [1, 5, 7, 8, 9, 12, 13, 15, 24][self.below(9) as usize];
            }
            if self.one_in(14) {
                paint.image_filter = Some(blur());
            }
            paint
        }

        /// A shape with corners, some of them rounded.
        fn path(&mut self) -> Arc<fl_ui::Path> {
            let at = self.ltrb();
            let mut path = fl_ui::Path::default();
            path.segs.push(fl_ui::Seg::Move([at[0], at[1]]));
            for _ in 0..3 {
                let to = [self.at(at[0], at[2]), self.at(at[1], at[3])];
                path.segs.push(fl_ui::Seg::Line(to));
            }
            path.segs.push(fl_ui::Seg::Close);
            Arc::new(path)
        }

        fn draws(&mut self, text: &Arc<fl_text::paint::GlyphRun>) -> Vec<Draw> {
            let mut out = Vec::new();
            for _ in 0..1 + self.below(3) {
                out.push(Draw::Save);
                match self.below(9) {
                    0 => out.push(Draw::Scale(self.at(0.1, 1.6), self.at(0.1, 1.6))),
                    1 => out.push(Draw::Rotate(self.at(-0.4, 0.4))),
                    2 => out.push(Draw::ClipRect {
                        ltrb: self.ltrb(),
                        op: ClipOp::Intersect,
                        anti_alias: true,
                    }),
                    3 => out.push(Draw::ClipPath {
                        path: self.path(),
                        anti_alias: true,
                    }),
                    4 => out.push(Draw::SaveLayer {
                        bounds: self.one_in(3).then(|| self.ltrb()),
                        paint: self.paint(),
                    }),
                    _ => {}
                }
                let (ltrb, paint) = (self.ltrb(), self.paint());
                out.push(match self.below(9) {
                    0 | 1 => Draw::Rect { ltrb, paint },
                    2 => Draw::Oval { ltrb, paint },
                    3 => Draw::RRect {
                        rrect: RRect {
                            ltrb,
                            radii: [[self.at(0.0, 9.0); 2]; 4],
                        },
                        paint,
                    },
                    4 | 5 => Draw::Path {
                        path: self.path(),
                        paint,
                    },
                    6 => Draw::Shadow {
                        path: if self.one_in(2) {
                            let mut plain = fl_ui::Path::default();
                            let [l, t, r, b] = ltrb;
                            plain.segs = vec![
                                fl_ui::Seg::Move([l, t]),
                                fl_ui::Seg::Line([r, t]),
                                fl_ui::Seg::Line([r, b]),
                                fl_ui::Seg::Line([l, b]),
                                fl_ui::Seg::Close,
                            ];
                            Arc::new(plain)
                        } else {
                            self.path()
                        },
                        color: [0.0, 0.0, 0.0, 1.0],
                        elevation: self.at(1.0, 12.0),
                        transparent_occluder: false,
                        dpr: 1.0,
                    },
                    7 => Draw::DRRect {
                        outer: RRect {
                            ltrb,
                            radii: [[3.0; 2]; 4],
                        },
                        inner: RRect {
                            ltrb: self.ltrb(),
                            radii: [[2.0; 2]; 4],
                        },
                        paint,
                    },
                    _ => Draw::Glyphs {
                        run: Arc::clone(text),
                        origin: [ltrb[0], ltrb[3]],
                        paint,
                    },
                });
                out.push(Draw::Restore);
            }
            out
        }

        /// Something painted, under up to three layers.
        fn item(&mut self, text: &Arc<fl_text::paint::GlyphRun>) -> Vec<LayerOp> {
            let mut ops = Vec::new();
            let deep = self.below(4);
            for _ in 0..deep {
                ops.push(match self.below(9) {
                    0 | 1 => LayerOp::PushOffset {
                        dx: f64::from(self.at(-20.0, 20.0)),
                        dy: f64::from(self.at(-20.0, 20.0)),
                    },
                    2 | 3 => LayerOp::PushOpacity {
                        alpha: 60 + self.below(190) as u8,
                        dx: 0.0,
                        dy: 0.0,
                    },
                    4 => {
                        // Turned in depth about its middle.
                        let mut m = [0.0; 16];
                        for i in [0, 5, 10, 15] {
                            m[i] = 1.0;
                        }
                        m[3] = f64::from(self.at(-0.002, 0.002));
                        LayerOp::PushTransform(m)
                    }
                    5 => LayerOp::PushClipRRect {
                        rrect: RRect {
                            ltrb: self.ltrb(),
                            radii: [[self.at(0.0, 12.0); 2]; 4],
                        },
                        clip: [Clip::AntiAlias, Clip::AntiAliasWithSaveLayer]
                            [self.below(2) as usize],
                    },
                    6 => LayerOp::PushClipRect {
                        ltrb: self.ltrb(),
                        clip: Clip::HardEdge,
                    },
                    7 => LayerOp::PushImageFilter {
                        filter: Some(blur()),
                        dx: 0.0,
                        dy: 0.0,
                    },
                    _ => LayerOp::PushColorFilter(Some(Arc::new(ColorFilter::Mode {
                        color: [0.2, 0.4, 0.6, 0.5],
                        blend: [3, 5, 9, 13][self.below(4) as usize],
                    }))),
                });
            }
            for _ in 0..1 + self.below(2) {
                ops.push(add(self.draws(text)));
            }
            ops.extend((0..deep).map(|_| LayerOp::Pop));
            ops
        }
    }

    /// Scenes of no meaning, each changed a little: what [`repaint`] says is
    /// drawn over the frame before, and is the frame drawn whole.
    ///
    /// Not to the last level: drawn in a layer and not in place, an edge is
    /// smoothed otherwise, by up to a few levels, and more of them where the
    /// rectangle leaves out what had the whole frame drawn at more samples.
    #[test]
    #[ignore = "needs a Vulkan driver"]
    fn what_is_drawn_again_makes_the_whole_frame_of_any_scene() {
        let scenes = std::env::var("FL_RASTER_FUZZ")
            .ok()
            .and_then(|n| n.parse().ok())
            .unwrap_or(400);
        let text = crate::glyphs::tests::run("Rg", 24.0);
        let mut over = crate::Offscreen::new(SIZE.0, SIZE.1).unwrap();
        let mut whole = crate::Offscreen::new(SIZE.0, SIZE.1).unwrap();
        let ground = add(vec![with([0.0, 0.0, 200.0, 100.0], |p| {
            p.color = [0.9, 0.85, 0.8, 1.0];
        })]);
        let (mut some, mut bad) = (0, Vec::new());
        let mut steady = Steady::default();
        for seed in 0..scenes {
            let mut dice = Dice(seed * 7919 + 17);
            let mut items: Vec<Vec<LayerOp>> =
                (0..2 + dice.below(5)).map(|_| dice.item(&text)).collect();
            let scene = |items: &[Vec<LayerOp>]| Scene {
                ops: std::iter::once(ground.clone())
                    .chain(items.iter().flatten().cloned())
                    .collect(),
            };
            let was = scene(&items);
            let at = dice.below(items.len() as u64) as usize;
            match dice.below(4) {
                0 => {
                    items.remove(at);
                }
                1 => items.insert(at, dice.item(&text)),
                2 => items[at] = dice.item(&text),
                _ => {
                    let last = items.len() - 1;
                    items.swap(at, last);
                }
            }
            let is = scene(&items);
            let changed = damage(&was, &is, SIZE, false);
            // By turns the least there is, and of a size kept.
            let changed = if seed % 2 == 0 {
                repaint(changed, &is, SIZE)
            } else {
                steady.repaint(changed, &is, SIZE, |_| true)
            };
            let only = match changed {
                Damage::Rect(rect) => rect,
                // Held to it as well: a pixel is enough to load the target.
                Damage::Nothing => [0, 0, 1, 1],
                Damage::All => continue,
            };
            // What emblema refuses to draw is not this test's to say.
            if over.render(&was).is_err() {
                continue;
            }
            let (Ok(got), Ok(want)) = (over.render_in(&is, Some(only)), whole.render(&is)) else {
                continue;
            };
            some += 1;
            let far = got
                .chunks_exact(4)
                .zip(want.chunks_exact(4))
                .filter(|(a, b)| a.iter().zip(*b).any(|(a, b)| a.abs_diff(*b) > 12))
                .count();
            if far > 24 {
                bad.push((seed, far, changed));
            }
        }
        println!("{some} drawn over, {} wrong: {bad:?}", bad.len());
        assert!(some > scenes / 8, "{some} of {scenes} drawn over");
        assert!(bad.is_empty(), "{bad:?}");
    }
}
