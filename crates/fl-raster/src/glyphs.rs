//! Glyphs on the raster thread (brief M3 §6, stage 5): rasterized by swash
//! at the size the device shows them, packed into emblema's atlas, and drawn
//! a run at a time with `draw_glyphs`.
//!
//! A frame's scene is walked for its glyph runs, to find and rasterize
//! every glyph it needs, and then, with the atlas uploaded once, replayed
//! to draw. The atlas may repack or grow while glyphs go in, and a run
//! recorded before that would read the old places.
//!
//! The atlas is the cache, kept from frame to frame. A frame that needs
//! more glyphs than it holds at its limit puts the rest on overflow pages,
//! atlases of that frame only, each drawn from its own image: the frame is
//! drawn in more than one pass, not dropped. Only past the last page is a
//! run drawn as its outline.
//!
//! Glyphs too large for the atlas, and text whose paint has a shader or a
//! stroke, are drawn as their outlines, as Impeller draws them as paths.
//!
//! As Impeller's: hinted as Skia hints for it, `kSlight`, which its FreeType
//! port loads with `FT_LOAD_TARGET_LIGHT`, and so with the auto-hinter
//! whatever instructions the font carries: skrifa's port of that hinter, in
//! its light mode, the outlines snapped up and down only. A font's own
//! TrueType instructions are not run. They were, through swash, until
//! 2026-11-20: further from Impeller's glyphs, and dear for a font with many,
//! Noto Sans's a frame of `text_churn` 28 ms on a VisionFive 2 where Roboto's
//! was 8. On a quarter pixel across, the pen's fraction biased by an eighth
//! (`ComputeFractionalPosition`), each quarter its own glyph in the atlas;
//! down, on a whole pixel. Text under a rotation or a skew is on whole
//! pixels, as Impeller's subpixel axis is the device's x.

use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::marker::PhantomData;

use emblema::{
    Atlas, Context, Coverage, Extent2D, GlyphKey, Image, PathBuilder, PixelFormat, PositionedGlyph,
    Vec2,
};
use fl_text::paint::GlyphRun;
use skrifa::instance::Size;
use skrifa::outline::{
    Engine, GlyphStyles, HintingInstance, HintingOptions, OutlinePen, SmoothMode, Target,
};
use skrifa::MetadataProvider;
use swash::scale::ScaleContext;
use swash::zeno::{Command, Format, Mask, Origin, Scratch, Verb};
use swash::FontRef;

use crate::RasterError;

/// The largest glyph rasterized into the atlas, in device pixels; above
/// it a glyph is its outline (Skia's `kSkSideTooBigForAtlas`).
pub(crate) const MAX_ATLAS_GLYPH: f32 = 256.0;

/// The atlas's first side, and the largest it grows to. With a glyph keyed
/// by its quarter pixel, a frame of full-screen text at DPR 2 no longer fits
/// 512 and the atlas doubled partway through a run; 1024 holds it. Impeller
/// starts larger still, 4096 by 1024 (`ComputeNextAtlasSize`); every texel
/// here is resident from the start (emblema#243), so a larger start would
/// cost its memory from the first frame for text that rarely needs it.
const ATLAS_START: u32 = 1024;
const ATLAS_LIMIT: u32 = 4096;

/// Overflow pages a frame may use beside the cache: with it, four 4096
/// atlases, 64 MiB of coverage at their largest, freed with the frame
/// that needed them.
const MAX_OVERFLOW: usize = 3;

/// An atlas and its device image.
struct Page {
    atlas: Atlas,
    image: Option<(Image, u32)>,
    /// Whether the image has been written whole since it was made: until
    /// then a rectangle of it cannot be written alone, the rest being
    /// whatever the device had there.
    whole: bool,
}

impl Page {
    fn new() -> Page {
        Page {
            atlas: Atlas::with_limit(ATLAS_START, ATLAS_LIMIT),
            image: None,
            whole: false,
        }
    }

    /// An empty atlas in place of this one, the device's image kept for
    /// it. The image holds the old atlas's glyphs, so it is written whole
    /// before any rectangle of it is: a rectangle alone would leave them
    /// around the new ones, in the padding a filter reads.
    fn restart(&mut self) {
        self.atlas = Atlas::with_limit(ATLAS_START, ATLAS_LIMIT);
        self.whole = false;
    }

    /// Whether [`Page::upload`] would destroy the device's image for one of
    /// another size.
    fn outgrown(&self) -> bool {
        let size = self.atlas.size();
        self.image.as_ref().is_some_and(|(_, s)| *s != size)
    }

    /// Puts the atlas on the device if anything went in; the texels it
    /// wrote, 0 for none. A new image, or one of another size, is written
    /// whole, and so is a page the atlas compacted, all of which is then
    /// dirty; after that only the rectangle around what went in since
    /// (`Atlas::dirty_texels`), which for a few new glyphs is a few hundred
    /// bytes where the page is a megabyte or sixteen. A rectangle of more
    /// than half the page goes as the page: its texels are copied out to be
    /// packed, where the page's are lent, so past half it costs more.
    ///
    /// The write goes with the frame's submission. A frame that fails is
    /// the last one drawn, so no later rectangle meets an image whose whole
    /// write was lost with it.
    fn upload(&mut self, ctx: &mut Context) -> Result<usize, RasterError> {
        let size = self.atlas.size();
        let stale = self.image.as_ref().is_none_or(|(_, s)| *s != size);
        if stale {
            if let Some((old, _)) = self.image.take() {
                ctx.destroy_image(old);
            }
            self.whole = false;
            let image = ctx.create_image(Extent2D::new(size, size), PixelFormat::R8Unorm)?;
            self.image = Some((image, size));
        }
        let Some((image, _)) = self.image.as_mut() else {
            return Ok(0);
        };
        let large = self.atlas.dirty_rect().is_some_and(|rect| {
            u64::from(rect.width) * u64::from(rect.height) > u64::from(size) * u64::from(size) / 2
        });
        let wrote = if !self.whole || large {
            crate::images::write(ctx, image, self.atlas.texels())?;
            self.whole = true;
            self.atlas.texels().len()
        } else if let Some((rect, texels)) = self.atlas.dirty_texels() {
            crate::images::write_region(
                ctx,
                image,
                [rect.x, rect.y],
                Extent2D::new(rect.width, rect.height),
                &texels,
            )?;
            texels.len()
        } else {
            0
        };
        self.atlas.mark_clean();
        Ok(wrote)
    }

    fn clear(&mut self, ctx: &mut Context) {
        if let Some((image, _)) = self.image.take() {
            ctx.destroy_image(image);
        }
        self.whole = false;
    }
}

/// Where a rasterized glyph's coverage sits relative to its origin, in
/// device pixels: left, top (up positive) and its size.
#[derive(Debug, Clone, Copy)]
struct Placement {
    left: i32,
    top: i32,
    width: u32,
    height: u32,
}

/// Impeller's `ComputeFractionalPosition`: the quarter pixel a device x
/// is drawn at, biased by an eighth, 0 to 3.
fn quarter(x: f32) -> u8 {
    let f = (x + 0.125) - (x + 0.125).floor();
    ((f * 4.0) as u8).min(3)
}

/// Whether `m` keeps the device's x axis, so a glyph can sit on a quarter
/// of it: a scale and a translation, no rotation or skew.
fn subpixel_axis(m: &emblema::Affine2) -> bool {
    m.matrix2.x_axis.y == 0.0 && m.matrix2.y_axis.x == 0.0
}

/// The quarter pen `x` is drawn at under `m`, whole pixels off the axis.
fn quarter_of(m: &emblema::Affine2, x: f32) -> u8 {
    if subpixel_axis(m) {
        quarter(x)
    } else {
        0
    }
}

/// The device x a glyph's raster is placed from: the pen's whole pixel,
/// its quarter in the raster.
fn base_x(m: &emblema::Affine2, x: f32) -> f32 {
    if subpixel_axis(m) {
        (x + 0.125).floor()
    } else {
        x.round()
    }
}

/// The glyph cache: the atlas, its device image, this frame's overflow
/// pages, and each glyph's place. `!Send`: it belongs to the raster thread,
/// as the GPU image cache does.
pub struct Glyphs {
    cache: Page,
    /// This frame's pages past the cache, in the order they filled.
    overflow: Vec<Page>,
    /// How many of `overflow` this frame uses; the rest are freed at upload.
    overflow_used: usize,
    placed: HashMap<GlyphKey, Placement>,
    /// Glyphs no page had room for this frame, drawn as outlines.
    refused: std::collections::HashSet<GlyphKey>,
    scaler: RefCell<ScaleContext>,
    /// What the auto-hinter finds of each face's glyphs, by face: the same
    /// at every size, and the dearest part of a size's hinting to make.
    /// Emptied past [`STYLES_KEPT`]: an app run again loads its fonts again,
    /// each a face of its own.
    styles: HashMap<u64, GlyphStyles>,
    /// Hinting set up for a size, by font and size: a frame's runs at one
    /// size share it, and the frames after. Emptied past [`HINTING_KEPT`].
    hinting: HashMap<(u64, u16), HintingInstance>,
    /// The rasterizer's buffers, kept between glyphs.
    scratch: Scratch,
    /// Atlas writes to the device, for the soak lane.
    uploads: u64,
    /// The texels those writes carried.
    uploaded_bytes: u64,
    _raster_thread: PhantomData<*const ()>,
}

impl Default for Glyphs {
    fn default() -> Self {
        Glyphs {
            cache: Page::new(),
            overflow: Vec::new(),
            overflow_used: 0,
            placed: HashMap::new(),
            refused: std::collections::HashSet::new(),
            scaler: RefCell::new(ScaleContext::new()),
            styles: HashMap::new(),
            hinting: HashMap::new(),
            scratch: Scratch::new(),
            uploads: 0,
            uploaded_bytes: 0,
            _raster_thread: PhantomData,
        }
    }
}

/// The atlas's identity for a face at its variation settings.
fn font_key(run: &GlyphRun) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    run.typeface.face.id.hash(&mut h);
    for (tag, v) in run.typeface.variations.iter() {
        tag.hash(&mut h);
        v.to_bits().hash(&mut h);
    }
    h.finish()
}

/// How many sizes' hinting [`Glyphs`] keeps before it starts again. A
/// screen of text uses a few; text that changes size every frame, as
/// `text_churn`'s does, makes one a frame.
const HINTING_KEPT: usize = 64;

/// How many faces' glyph styles [`Glyphs`] keeps before it starts again:
/// more than a screen uses, few enough that faces no longer drawn, an app's
/// run before, are not kept for long. A face's are the size of its glyph
/// count.
const STYLES_KEPT: usize = 16;

/// A run's face, whatever its variations: what the auto-hinter's glyph
/// styles are kept by.
fn face_key(run: &GlyphRun) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    run.typeface.face.id.hash(&mut h);
    h.finish()
}

/// A glyph's outline as the rasterizer takes it.
#[derive(Default)]
struct Commands(Vec<Command>);

impl OutlinePen for Commands {
    fn move_to(&mut self, x: f32, y: f32) {
        self.0.push(Command::MoveTo([x, y].into()));
    }
    fn line_to(&mut self, x: f32, y: f32) {
        self.0.push(Command::LineTo([x, y].into()));
    }
    fn quad_to(&mut self, cx0: f32, cy0: f32, x: f32, y: f32) {
        self.0
            .push(Command::QuadTo([cx0, cy0].into(), [x, y].into()));
    }
    fn curve_to(&mut self, cx0: f32, cy0: f32, cx1: f32, cy1: f32, x: f32, y: f32) {
        self.0.push(Command::CurveTo(
            [cx0, cy0].into(),
            [cx1, cy1].into(),
            [x, y].into(),
        ));
    }
    fn close(&mut self) {
        self.0.push(Command::Close);
    }
}

/// The device size a run's glyphs show at, under `m`'s scale: the larger
/// axis, as Impeller scales text frames.
fn device_size(run: &GlyphRun, m: &emblema::Affine2) -> f32 {
    run.font_size * m.matrix2.x_axis.length().max(m.matrix2.y_axis.length())
}

/// Whether a run is drawn from the atlas, rather than as outlines.
fn atlas_route(run: &GlyphRun, transform: Option<&emblema::Affine2>) -> bool {
    transform.is_some_and(|m| {
        let px = device_size(run, m);
        px.is_finite() && px > 0.0 && px <= MAX_ATLAS_GLYPH
    })
}

impl Glyphs {
    /// The cache's atlas.
    pub fn atlas(&self) -> &Atlas {
        &self.cache.atlas
    }

    /// Overflow pages the last frame used.
    pub fn overflow_pages(&self) -> usize {
        self.overflow_used
    }

    /// Overflow pages alive, used or not: each holds its texels and a
    /// device image until a frame that needs fewer frees it.
    pub fn overflow_alive(&self) -> usize {
        self.overflow.len()
    }

    /// The page `key` is on this frame: 0 the cache, then the overflow
    /// pages in order.
    fn page_of(&self, key: GlyphKey) -> Option<usize> {
        if self.cache.atlas.get(key).is_some() {
            return Some(0);
        }
        self.overflow[..self.overflow_used]
            .iter()
            .position(|p| p.atlas.get(key).is_some())
            .map(|i| i + 1)
    }

    /// Page `i`'s atlas and device image.
    fn page(&self, i: usize) -> Option<&Page> {
        match i {
            0 => Some(&self.cache),
            _ => self.overflow.get(i - 1).filter(|_| i <= self.overflow_used),
        }
    }

    /// The pages' device images, the cache first: slot `i` is page `i`.
    pub(crate) fn images(&self) -> Vec<&Image> {
        (0..=self.overflow_used)
            .map_while(|i| self.page(i)?.image.as_ref().map(|(img, _)| img))
            .collect()
    }

    /// Page `i`'s atlas, for drawing from.
    pub(crate) fn page_atlas(&self, i: usize) -> Option<&Atlas> {
        self.page(i).map(|p| &p.atlas)
    }

    /// How many times the atlas has been written to the device.
    pub fn uploads(&self) -> u64 {
        self.uploads
    }

    /// The texels those writes carried, in bytes: a page whole when it is
    /// new, has changed size or was compacted, or when most of it is new,
    /// and the rectangle around what went in otherwise.
    pub fn uploaded_bytes(&self) -> u64 {
        self.uploaded_bytes
    }

    fn wrote(&mut self, bytes: usize) {
        self.uploads += u64::from(bytes > 0);
        self.uploaded_bytes += bytes as u64;
    }

    /// Placements kept, those of glyphs evicted since included until the
    /// next prune.
    pub fn placements(&self) -> usize {
        self.placed.len()
    }

    /// A frame begins: glyphs it does not use again may be evicted.
    pub(crate) fn begin_frame(&mut self) {
        self.cache.atlas.begin_frame();
        // Last frame's overflow is not kept: the cache is what persists.
        // Their device images are, until upload knows whether this frame
        // needs as many.
        for page in &mut self.overflow {
            page.restart();
        }
        self.overflow_used = 0;
        self.refused.clear();
    }

    /// Puts `coverage` on the first page with room, opening an overflow
    /// page if none has; false past the last. The pages apart from `self`,
    /// as the scaler is borrowed beside them.
    fn insert(
        cache: &mut Page,
        overflow: &mut Vec<Page>,
        used: &mut usize,
        key: GlyphKey,
        coverage: &Coverage,
    ) -> bool {
        if cache.atlas.insert(key, coverage).is_ok() {
            return true;
        }
        for page in &mut overflow[..*used] {
            if page.atlas.insert(key, coverage).is_ok() {
                return true;
            }
        }
        if *used == MAX_OVERFLOW {
            return false;
        }
        if *used == overflow.len() {
            overflow.push(Page::new());
        }
        *used += 1;
        overflow[*used - 1].atlas.insert(key, coverage).is_ok()
    }

    /// Rasterizes and inserts what `run` needs drawn under `transform`.
    pub(crate) fn prepare(
        &mut self,
        transform: emblema::Transform2D,
        run: &GlyphRun,
        origin: [f32; 2],
    ) {
        let m = transform.to_affine();
        if !atlas_route(run, m.as_ref()) {
            return;
        }
        let Some(m) = m else {
            return;
        };
        let px = device_size(run, &m).round().max(1.0);
        let font = font_key(run);
        // What is not on a page yet. A frame's glyphs are nearly all there
        // already, and the scaler, which is the font read and its hinting
        // set up for this size, is made only for a run that has one to
        // rasterize: 1.2 ms of every frame of the counter's on a
        // VisionFive 2 when it was made for each run regardless.
        let mut missing: Vec<(GlyphKey, u16, u8)> = Vec::new();
        for (&glyph, pos) in run.glyphs.iter().zip(&run.positions) {
            let at = m.transform_point2(Vec2::new(origin[0] + pos[0], origin[1] + pos[1]));
            let q = quarter_of(&m, at.x);
            let key = GlyphKey::new(font, glyph, px as u16).at_subpixel(q);
            if self.cache.atlas.get(key).is_some() {
                // Asked for again this frame, which keeps it from eviction.
                let _ = self.cache.atlas.insert(
                    key,
                    &Coverage {
                        width: 0,
                        height: 0,
                        texels: Vec::new(),
                    },
                );
                continue;
            }
            if self.page_of(key).is_some() || self.refused.contains(&key) {
                // On an overflow page already, or refused, this frame.
                continue;
            }
            missing.push((key, glyph, q));
        }
        if missing.is_empty() {
            return;
        }
        if self.hinting.len() >= HINTING_KEPT {
            self.hinting.clear();
        }
        if self.styles.len() >= STYLES_KEPT && !self.styles.contains_key(&face_key(run)) {
            // The kept hinting holds the styles too.
            self.styles.clear();
            self.hinting.clear();
        }
        let (data, index) = run.typeface.face.data();
        let Ok(fref) = skrifa::FontRef::from_index(data.as_slice(), index) else {
            return;
        };
        let outlines = fref.outline_glyphs();
        let location = fref.axes().location(
            run.typeface
                .variations
                .iter()
                .map(|(tag, v)| (skrifa::Tag::new(tag), *v)),
        );
        // Out of the map while the glyphs are drawn, and back after.
        let size_key = (font, px as u16);
        let hinting = match self.hinting.remove(&size_key) {
            Some(kept) => kept,
            None => {
                let styles = self
                    .styles
                    .entry(face_key(run))
                    .or_insert_with(|| GlyphStyles::new(&outlines))
                    .clone();
                let options = HintingOptions {
                    engine: Engine::Auto(Some(styles)),
                    target: Target::Smooth {
                        mode: SmoothMode::Light,
                        symmetric_rendering: true,
                        preserve_linear_metrics: false,
                    },
                };
                let Ok(made) = HintingInstance::new(&outlines, Size::new(px), &location, options)
                else {
                    return;
                };
                made
            }
        };
        let mut path = Commands::default();
        for (key, glyph, q) in missing {
            // Twice in the run: placed, or refused, the first time.
            if self.cache.atlas.get(key).is_some()
                || self.page_of(key).is_some()
                || self.refused.contains(&key)
            {
                continue;
            }
            path.0.clear();
            let drawn = outlines
                .get(skrifa::GlyphId::new(u32::from(glyph)))
                .map(|outline| outline.draw(&hinting, &mut path));
            if !matches!(drawn, Some(Ok(_))) {
                self.refused.insert(key);
                continue;
            }
            // Font space, y up, in pixels; moved by the quarter it is on.
            let offset = swash::zeno::Vector::new(f32::from(q) / 4.0, 0.0);
            let mut texels = Vec::new();
            let p = Mask::with_scratch(&path.0[..], &mut self.scratch)
                .format(Format::Alpha)
                .origin(Origin::BottomLeft)
                .offset(offset)
                .render_offset(offset)
                .inspect(|fmt, w, h| texels.resize(fmt.buffer_size(w, h), 0))
                .render_into(&mut texels[..], None);
            let coverage = Coverage {
                width: p.width,
                height: p.height,
                texels,
            };
            if Self::insert(
                &mut self.cache,
                &mut self.overflow,
                &mut self.overflow_used,
                key,
                &coverage,
            ) {
                self.placed.insert(
                    key,
                    Placement {
                        left: p.left,
                        top: p.top,
                        width: p.width,
                        height: p.height,
                    },
                );
            } else {
                // Past the last page: this glyph's run is drawn as its
                // outline this frame; text never goes missing.
                self.refused.insert(key);
            }
        }
        self.hinting.insert(size_key, hinting);
    }

    /// Whether [`Glyphs::upload`] would free a device image, which a frame
    /// still being drawn may be sampling. One it only writes is written
    /// after those frames, in the device's own order.
    pub(crate) fn frees(&self) -> bool {
        self.cache.outgrown()
            || self.overflow.iter().any(Page::outgrown)
            || self.overflow.len() > self.overflow_used
    }

    /// Puts the cache and this frame's overflow pages on the device, each
    /// written if anything went in: once a frame. Overflow pages this frame
    /// did not need are freed.
    pub(crate) fn upload(&mut self, ctx: &mut Context) -> Result<(), RasterError> {
        let wrote = self.cache.upload(ctx)?;
        self.wrote(wrote);
        for i in 0..self.overflow_used {
            let wrote = self.overflow[i].upload(ctx)?;
            self.wrote(wrote);
        }
        for mut page in self.overflow.drain(self.overflow_used..) {
            page.clear(ctx);
        }
        // The atlas evicts; the placements of what it evicted go too, once
        // they outnumber the glyphs on the pages, so text that keeps
        // changing keeps this bounded by them.
        let on_pages: usize =
            self.cache.atlas.len() + self.overflow.iter().map(|p| p.atlas.len()).sum::<usize>();
        if self.placed.len() > 2 * on_pages + 1024 {
            let (cache, overflow) = (&self.cache, &self.overflow);
            self.placed.retain(|k, _| {
                cache.atlas.get(*k).is_some() || overflow.iter().any(|p| p.atlas.get(*k).is_some())
            });
        }
        Ok(())
    }

    /// Memory is short: the cache keeps only the glyphs the last
    /// recording drew, a snapshot's if that was the last, in the smallest
    /// atlas they half fill (`Atlas::trim`), and the overflow pages, the
    /// hinting set up and the placements of glyphs no longer on a page go.
    /// Whether the cache changed. Between frames only: every glyph kept
    /// moves, so nothing recorded before this may be drawn after it. What
    /// went is rasterized again when next drawn.
    ///
    /// `settled` says no frame is still being drawn, so the device's
    /// images go now. Without it one may be sampling them: they are left
    /// for the next [`Glyphs::upload`], which the caller settles before
    /// ([`Glyphs::frees`]), and only what is held here goes now.
    pub(crate) fn trim(&mut self, ctx: &mut Context, settled: bool) -> bool {
        let changed = self.cache.atlas.trim();
        if changed {
            // Every glyph moved: no rectangle of the image is as it was.
            self.cache.whole = false;
        }
        if settled {
            if self.cache.outgrown() {
                // Now, not when the next frame with text writes the smaller.
                self.cache.clear(ctx);
            }
            for mut page in self.overflow.drain(..) {
                page.clear(ctx);
            }
            self.overflow.shrink_to_fit();
        } else {
            // Their texels go; their images when the next frame's are up.
            for page in &mut self.overflow {
                page.restart();
            }
        }
        self.overflow_used = 0;
        self.refused = std::collections::HashSet::new();
        self.hinting = HashMap::new();
        self.styles = HashMap::new();
        let cache = &self.cache;
        self.placed.retain(|k, _| cache.atlas.get(*k).is_some());
        self.placed.shrink_to_fit();
        changed
    }

    /// Makes the cache's device image and writes it, empty, ahead of the
    /// first frame with text in it. A device's first image write is not as
    /// the ones after: 40 ms for this megabyte on a VisionFive 2 and 2.4 ms
    /// each time after, where it was most of the first frame's recording.
    /// The thread has nothing to draw while the app starts, and does it
    /// then. A failure is left for the frame's own upload to report.
    pub(crate) fn warm(&mut self, ctx: &mut Context) {
        if self.cache.image.is_none() {
            let warmed = self
                .cache
                .upload(ctx)
                .and_then(|_| crate::images::finish(ctx));
            if warmed.is_err() {
                self.cache.clear(ctx);
            }
        }
    }

    /// Frees the device images; before the context goes.
    pub(crate) fn clear(&mut self, ctx: &mut Context) {
        self.cache.clear(ctx);
        for mut page in self.overflow.drain(..) {
            page.clear(ctx);
        }
        self.overflow_used = 0;
    }

    /// The run's glyphs as atlas quads, in the canvas's space, each on a
    /// whole device pixel, by the page each is on; `None` if the run is
    /// drawn as outlines.
    pub(crate) fn positioned(
        &self,
        transform: emblema::Transform2D,
        run: &GlyphRun,
        origin: [f32; 2],
    ) -> Option<Vec<(usize, Vec<PositionedGlyph>)>> {
        let m = transform.to_affine();
        if !atlas_route(run, m.as_ref()) {
            return None;
        }
        let m = m?;
        let inv = m.inverse();
        let px = device_size(run, &m).round().max(1.0);
        let font = font_key(run);
        let (sx, sy) = (m.matrix2.x_axis.length(), m.matrix2.y_axis.length());
        let mut out: Vec<(usize, Vec<PositionedGlyph>)> = Vec::new();
        for (glyph, pos) in run.glyphs.iter().zip(&run.positions) {
            let at = m.transform_point2(Vec2::new(origin[0] + pos[0], origin[1] + pos[1]));
            let q = quarter_of(&m, at.x);
            let key = GlyphKey::new(font, *glyph, px as u16).at_subpixel(q);
            if self.refused.contains(&key) {
                return None;
            }
            let pl = self.placed.get(&key)?;
            let page = self.page_of(key)?;
            if pl.width == 0 || pl.height == 0 {
                continue;
            }
            let tl = Vec2::new(
                base_x(&m, at.x) + pl.left as f32,
                at.y.round() - pl.top as f32,
            );
            let user = inv.transform_point2(tl);
            let quad = PositionedGlyph {
                key,
                position: [user.x, user.y],
                size: [pl.width as f32 / sx, pl.height as f32 / sy],
            };
            match out.iter_mut().find(|(p, _)| *p == page) {
                Some((_, quads)) => quads.push(quad),
                None => out.push((page, vec![quad])),
            }
        }
        // The cache's glyphs first; most runs are on it alone.
        out.sort_by_key(|(p, _)| *p);
        Some(out)
    }

    /// The run's glyph outlines as one path in the canvas's space.
    pub(crate) fn outlines(&self, run: &GlyphRun, origin: [f32; 2]) -> Option<emblema::Path> {
        let (data, index) = run.typeface.face.data();
        let fref = FontRef::from_index(data.as_slice(), index as usize)?;
        let mut ctx = self.scaler.borrow_mut();
        let vars: Vec<([u8; 4], f32)> = run.typeface.variations.iter().copied().collect();
        let mut scaler = ctx
            .builder(fref)
            .size(run.font_size)
            .hint(false)
            .variations(vars.iter())
            .build();
        let mut b = PathBuilder::new();
        for (glyph, pos) in run.glyphs.iter().zip(&run.positions) {
            let Some(outline) = scaler.scale_outline(*glyph) else {
                continue;
            };
            let (ox, oy) = (origin[0] + pos[0], origin[1] + pos[1]);
            // Font space is y up; the canvas is y down.
            let pt = |i: usize| {
                let p = outline.points()[i];
                Vec2::new(ox + p.x, oy - p.y)
            };
            let mut i = 0;
            for verb in outline.verbs() {
                match verb {
                    Verb::MoveTo => {
                        b.move_to(pt(i));
                        i += 1;
                    }
                    Verb::LineTo => {
                        b.line_to(pt(i));
                        i += 1;
                    }
                    Verb::QuadTo => {
                        b.quad_to(pt(i), pt(i + 1));
                        i += 2;
                    }
                    Verb::CurveTo => {
                        b.cubic_to(pt(i), pt(i + 1), pt(i + 2));
                        i += 3;
                    }
                    Verb::Close => {
                        b.close();
                    }
                }
            }
        }
        Some(b.build())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    #![allow(clippy::unwrap_used, clippy::panic)]
    use super::*;
    use emblema::Transform2D;
    use fl_text::font::FontCollection;
    use fl_text::paint::PaintOp;
    use fl_text::style::ParagraphStyle;
    use fl_text::ParagraphBuilder;
    use std::sync::Arc;

    /// The glyph run of `text` in Roboto at `size`.
    pub(crate) fn run(text: &str, size: f32) -> Arc<GlyphRun> {
        let root = std::env::var("FLUTTER_ROOT")
            .expect("FLUTTER_ROOT must name the pinned Flutter release");
        let data = std::fs::read(format!(
            "{root}/bin/cache/artifacts/material_fonts/Roboto-Regular.ttf"
        ))
        .unwrap();
        let fonts = FontCollection::without_system_fonts();
        assert!(fonts.add_font(data, "Roboto"));
        let mut ps = ParagraphStyle::default();
        ps.text_style.font_families = vec!["Roboto".into()];
        let mut b = ParagraphBuilder::new(ps, Arc::new(fonts));
        let mut ts = b.peek_style();
        ts.font_size = size;
        b.push_style(ts);
        b.add_text(text);
        let mut p = b.build();
        p.layout(10_000.0);
        p.paint_ops(0.0, 0.0)
            .into_iter()
            .find_map(|op| match op {
                PaintOp::Glyphs { run, .. } => Some(run),
                _ => None,
            })
            .unwrap()
    }

    fn scale(s: f32) -> Transform2D {
        Transform2D::from(emblema::Affine2::from_scale(Vec2::splat(s)))
    }

    #[test]
    #[ignore = "app lane: needs FLUTTER_ROOT"]
    fn glyphs_are_rasterized_at_the_device_size_on_quarter_pixels() {
        let r = run("Hi", 14.0);
        let mut g = Glyphs::default();
        g.begin_frame();
        g.prepare(scale(2.0), &r, [10.3, 20.7]);
        let pages = g.positioned(scale(2.0), &r, [10.3, 20.7]).unwrap();
        assert_eq!(pages.len(), 1, "two glyphs, on the cache alone");
        let (page, q) = &pages[0];
        assert_eq!(*page, 0);
        assert_eq!(q.len(), 2);
        for (p, pos) in q.iter().zip(&r.positions) {
            assert_eq!(p.key.size, 28);
            // Keyed by the quarter its pen is at, the quarter in the raster.
            assert_eq!(p.key.subpixel, quarter((10.3 + pos[0]) * 2.0));
            // The quad on whole device pixels: the canvas position times the
            // scale.
            for v in p.position {
                assert!(
                    (v * 2.0 - (v * 2.0).round()).abs() < 1e-3,
                    "{:?}",
                    p.position
                );
            }
        }
        assert!(g.atlas().is_dirty());
    }

    /// Impeller's quarters: the pen's fraction plus an eighth, so a pen an
    /// eighth short of a pixel is on the next one, at quarter zero.
    #[test]
    fn a_pen_is_drawn_at_its_quarter_biased_by_an_eighth() {
        for (x, q, base) in [
            (10.0, 0, 10.0),
            (10.124, 0, 10.0),
            (10.125, 1, 10.0),
            (10.374, 1, 10.0),
            (10.375, 2, 10.0),
            (10.625, 3, 10.0),
            (10.874, 3, 10.0),
            (10.875, 0, 11.0),
            (-0.5, 2, -1.0),
        ] {
            let m = emblema::Affine2::IDENTITY;
            assert_eq!(quarter_of(&m, x), q, "{x}");
            assert_eq!(base_x(&m, x), base, "{x}");
        }
        // Rotated, the device's x is not the text's: whole pixels.
        let turned = emblema::Affine2::from_angle(0.5);
        assert_eq!(quarter_of(&turned, 10.4), 0);
        assert_eq!(base_x(&turned, 10.4), 10.0);
    }

    #[test]
    #[ignore = "app lane: needs FLUTTER_ROOT"]
    fn a_glyph_past_the_atlas_is_its_outline() {
        let r = run("A", 200.0);
        let mut g = Glyphs::default();
        g.begin_frame();
        // 400 device pixels: past MAX_ATLAS_GLYPH.
        g.prepare(scale(2.0), &r, [0.0, 0.0]);
        assert!(g.positioned(scale(2.0), &r, [0.0, 0.0]).is_none());
        assert!(g.atlas().is_empty());
        let path = g.outlines(&r, [0.0, 0.0]).unwrap();
        assert!(!path.verbs().is_empty());
    }

    /// `n` distinct glyphs of Roboto at 250 device pixels, one run.
    pub(crate) fn large_glyphs(n: u16) -> Arc<GlyphRun> {
        let mut r = (*run("A", 250.0)).clone();
        r.glyphs = (1..=n).collect();
        r.positions = (0..n).map(|i| [f32::from(i) * 300.0, 0.0]).collect();
        Arc::new(r)
    }

    /// The atlas's side limit, crossed (brief M3 §15, atlas full): one
    /// frame of 1,000 distinct glyphs at 250 device pixels, more than a
    /// 4096 atlas holds. The cache grows to its limit and no further; the rest
    /// go on an overflow page, and the run is drawn from both, every
    /// glyph from an atlas. The next frame keeps the cache alone.
    #[test]
    #[ignore = "app lane: needs FLUTTER_ROOT"]
    fn a_frame_past_the_atlas_limit_is_drawn_from_overflow_pages() {
        let r = large_glyphs(1000);
        let mut g = Glyphs::default();
        g.begin_frame();
        g.prepare(scale(1.0), &r, [0.0, 0.0]);
        assert_eq!(g.atlas().size(), ATLAS_LIMIT);
        assert!(g.refused.is_empty(), "{} refused", g.refused.len());
        assert!(g.overflow_pages() >= 1);
        let pages = g.positioned(scale(1.0), &r, [0.0, 0.0]).unwrap();
        assert!(
            pages.len() >= 2 && pages[0].0 == 0,
            "{:?}",
            pages.iter().map(|p| p.0).collect::<Vec<_>>()
        );
        let drawn: usize = pages.iter().map(|(_, q)| q.len()).sum();
        let blank = r
            .glyphs
            .iter()
            .filter(|gl| {
                g.placed
                    .iter()
                    .any(|(k, p)| k.glyph == **gl && (p.width == 0 || p.height == 0))
            })
            .count();
        assert_eq!(drawn + blank, r.glyphs.len(), "a glyph went missing");
        assert!(
            g.placements()
                <= g.atlas().len()
                    + g.overflow.iter().map(|p| p.atlas.len()).sum::<usize>()
                    + blank
        );

        g.begin_frame();
        assert_eq!(g.overflow_pages(), 0, "the overflow outlived its frame");
        let small = run("Hi", 14.0);
        g.prepare(scale(1.0), &small, [0.0, 0.0]);
        assert_eq!(g.overflow_pages(), 0);
    }

    /// A snapshot with more glyphs than the atlas holds, lost with its read,
    /// is not drawn again: the rest would be uploaded again, and an upload
    /// lost ends the run, where this is one picture that draws nothing.
    #[test]
    #[ignore = "app lane: needs a Vulkan driver and FLUTTER_ROOT"]
    fn a_lost_snapshot_that_would_upload_again_is_not_drawn_again() {
        use crate::tests::{is_both, picture, scene_of, snapshot_with_both};
        use fl_ui::{Draw, ImageData, Paint, Snapshot, TexelFormat};
        let mut target = crate::Offscreen::new(16, 16).unwrap();
        let device = &mut target.device;
        let format = PixelFormat::Rgba8Unorm;
        let snapshot = Arc::new(ImageData::snapshot(
            16,
            16,
            TexelFormat::Rgba8,
            Snapshot::Scene(scene_of(picture(vec![Draw::Glyphs {
                run: large_glyphs(1000),
                origin: [0.0, 0.0],
                paint: Paint::default(),
            }]))),
        ));
        device.images.refuse_next_read(true);
        assert!(device.read_back(&snapshot, format, true).is_err());
        assert!(device.glyphs.overflow_pages() > 0, "or this tests nothing");
        assert_eq!(device.images.redrawn(), 0);
        assert!(!device.images.lost());
        // The next is drawn, and drawn again.
        let image = Arc::new(ImageData::new(4, 4, vec![200; 4 * 4 * 4]));
        let other = snapshot_with_both(&image);
        device.images.refuse_next_read(true);
        is_both(&device.read_back(&other, format, true).unwrap().0);
        assert_eq!(device.images.redrawn(), 1);
    }

    /// Past the last overflow page, a run with a glyph no page could take
    /// is drawn whole as outlines: text never goes missing. The same 1,250
    /// glyphs at three sizes, three keys each, more than four pages hold.
    #[test]
    #[ignore = "app lane: needs FLUTTER_ROOT"]
    fn a_frame_past_every_page_draws_the_rest_as_outlines() {
        let r = large_glyphs(1250);
        let mut g = Glyphs::default();
        g.begin_frame();
        let scales = [1.0, 0.98, 0.96];
        for s in scales {
            g.prepare(scale(s), &r, [0.0, 0.0]);
        }
        assert_eq!(g.overflow_pages(), MAX_OVERFLOW);
        assert!(!g.refused.is_empty());
        let last = scale(scales[2]);
        assert!(g.positioned(last, &r, [0.0, 0.0]).is_none());
        assert!(g.outlines(&r, [0.0, 0.0]).is_some());
        // The first size went in whole, and is drawn from the pages.
        assert!(g.positioned(scale(scales[0]), &r, [0.0, 0.0]).is_some());
    }

    /// The walk that rasterizes a frame's glyphs reads each run where the
    /// replay draws it: the same runs, in the same order, under the same
    /// transform to the last bit, through every kind of layer and every
    /// transform a picture can make, restores with no save of the picture's
    /// own included, which take a layer's entries off the stack one by
    /// one. A glyph is kept by its place within a pixel, so a walk that
    /// differed would rasterize one the draw does not ask for (#328).
    ///
    /// Not here: color, image and backdrop filter layers and a shader
    /// mask, which the walk gives the same two entries.
    #[test]
    #[ignore = "app lane: needs FLUTTER_ROOT"]
    fn the_walk_for_glyphs_reads_them_where_the_replay_draws_them() {
        use crate::images::{GlyphPass, GpuImages, Slots};
        use emblema::{Canvas, Extent2D};
        use fl_ui::{Clip, Draw, FillType, LayerOp, Paint, Path, Picture, RRect, Scene, Seg};
        let r = run("Hi", 14.0);
        let glyphs = |x: f32| Draw::Glyphs {
            run: r.clone(),
            origin: [x, 3.25],
            paint: Paint::default(),
        };
        let nested = Arc::new(Picture::new(vec![
            Draw::Translate(0.3, 0.6),
            Draw::Save,
            glyphs(4.0),
        ]));
        // One with no glyphs, which is not walked, that moves the canvas.
        let moves = Arc::new(Picture::new(vec![
            Draw::Scale(2.0, 3.0),
            Draw::Translate(0.4, 0.0),
        ]));
        #[rustfmt::skip]
        let sheared = [
            1.1, 0.2, 0.0, 0.0,
            -0.2, 0.9, 0.0, 0.0,
            0.0, 0.0, 1.0, 0.0,
            7.5, -2.25, 0.0, 1.0,
        ];
        let picture = Arc::new(Picture::new(vec![
            glyphs(1.0),
            Draw::Save,
            Draw::Translate(10.3, 20.7),
            Draw::Scale(1.5, 0.75),
            glyphs(2.0),
            Draw::SaveLayer {
                bounds: Some([0.0, 0.0, 50.0, 50.0]),
                paint: Paint::default(),
            },
            Draw::Rotate(0.4),
            Draw::Skew(0.2, 0.1),
            glyphs(3.0),
            Draw::Picture(nested),
            Draw::Picture(moves),
            glyphs(4.5),
            Draw::Restore,
            glyphs(5.0),
            Draw::Restore,
            Draw::Transform(sheared),
            glyphs(6.0),
            // No save of the picture's is left: the scene's own is taken.
            Draw::Restore,
            glyphs(7.0),
            Draw::Rect {
                ltrb: [0.0, 0.0, 5.0, 5.0],
                paint: Paint::default(),
            },
            // Left open, for the end of the picture to close.
            Draw::Save,
            Draw::Translate(100.0, 0.0),
        ]));
        let add = |dx: f64, dy: f64| LayerOp::AddPicture {
            dx,
            dy,
            picture: picture.clone(),
        };
        // Three restores with nothing saved: the picture's own save, and
        // then what the layer it is in has on the stack.
        let unbalanced = Arc::new(Picture::new(vec![
            Draw::Restore,
            glyphs(8.0),
            Draw::Restore,
            glyphs(9.0),
            Draw::Restore,
            glyphs(10.0),
        ]));
        let add_unbalanced = || LayerOp::AddPicture {
            dx: 0.75,
            dy: 0.5,
            picture: unbalanced.clone(),
        };
        let rrect = RRect::from_f32s(&[
            0.0, 0.0, 200.0, 200.0, 8.0, 8.0, 8.0, 8.0, 8.0, 8.0, 8.0, 8.0,
        ])
        .unwrap();
        let triangle = Arc::new(Path {
            fill: FillType::NonZero,
            segs: vec![
                Seg::Move([0.0, 0.0]),
                Seg::Line([250.0, 0.0]),
                Seg::Line([0.0, 250.0]),
                Seg::Close,
            ],
        });
        #[rustfmt::skip]
        let turned = [
            0.8, 0.6, 0.0, 0.0,
            -0.6, 0.8, 0.0, 0.0,
            0.0, 0.0, 1.0, 0.0,
            12.5, 3.125, 0.0, 1.0,
        ];
        let scene = Scene {
            ops: vec![
                add(0.0, 0.0),
                LayerOp::PushOffset { dx: 5.5, dy: 7.25 },
                add(1.0, 2.0),
                LayerOp::PushTransform(turned),
                LayerOp::PushClipRect {
                    ltrb: [0.0, 0.0, 200.0, 200.0],
                    clip: Clip::AntiAliasWithSaveLayer,
                },
                add(0.5, 0.25),
                LayerOp::PushOpacity {
                    alpha: 128,
                    dx: 3.0,
                    dy: 4.0,
                },
                add(0.0, 0.0),
                LayerOp::Pop,
                add(2.0, 0.0),
                LayerOp::Pop,
                LayerOp::PushClipRect {
                    ltrb: [0.0, 0.0, 200.0, 200.0],
                    clip: Clip::HardEdge,
                },
                add(0.0, 9.0),
                LayerOp::Pop,
                LayerOp::Pop,
                add(0.0, 0.0),
                LayerOp::Pop,
                add(3.0, 3.0),
                // A pop with nothing open.
                LayerOp::Pop,
                LayerOp::PushOffset { dx: 2.5, dy: 1.5 },
                LayerOp::PushOpacity {
                    alpha: 200,
                    dx: 3.0,
                    dy: 4.0,
                },
                add_unbalanced(),
                LayerOp::Pop,
                LayerOp::PushClipRRect {
                    rrect,
                    clip: Clip::AntiAliasWithSaveLayer,
                },
                add_unbalanced(),
                LayerOp::Pop,
                LayerOp::PushClipPath {
                    path: triangle.clone(),
                    clip: Clip::AntiAliasWithSaveLayer,
                },
                add_unbalanced(),
                LayerOp::Pop,
                LayerOp::PushClipPath {
                    path: triangle,
                    clip: Clip::AntiAlias,
                },
                add_unbalanced(),
                LayerOp::Pop,
                LayerOp::AddTexture {
                    dx: 0.0,
                    dy: 0.0,
                    width: 10.0,
                    height: 10.0,
                    id: 1,
                    freeze: false,
                    quality: 1,
                },
                add(0.0, 0.0),
                LayerOp::Pop,
                // One layer never popped.
                LayerOp::PushOffset { dx: 1.0, dy: 1.0 },
                add(0.0, 0.0),
            ],
        };
        let extent = Extent2D::new(300, 300);
        let mut walked = Vec::new();
        crate::glyph_runs(&scene, extent, |transform, _, origin| {
            walked.push((transform, origin));
        });
        let images = GpuImages::default();
        let mut slots = Slots::new(&images);
        slots.glyphs = GlyphPass::Seen(Vec::new());
        crate::replay(&mut Canvas::new(extent), &scene, &mut slots).unwrap();
        let GlyphPass::Seen(drawn) = slots.glyphs else {
            unreachable!()
        };
        // Eight runs a picture, one of them in a picture within it, and the
        // picture ten times; three runs of the unbalanced one, four times.
        assert_eq!(drawn.len(), 92);
        assert_eq!(format!("{walked:?}"), format!("{drawn:?}"));
        // And not all under one transform: the layers and the picture's own
        // moved them.
        let first = format!("{:?}", drawn[0].0);
        assert!(drawn.iter().any(|d| format!("{:?}", d.0) != first));
    }

    /// A frame of `run` from the origin in opaque black on transparent, as
    /// the raster thread draws it; with the glyph cache it ended with.
    fn frame(run: Arc<GlyphRun>) -> (Vec<u8>, crate::Offscreen) {
        use fl_ui::{Draw, LayerOp, Paint, Picture, Scene};
        let picture = Picture::new(vec![Draw::Glyphs {
            run,
            origin: [0.0, 0.0],
            paint: Paint::default(),
        }]);
        let scene = Scene {
            ops: vec![LayerOp::AddPicture {
                dx: 0.0,
                dy: 0.0,
                picture: Arc::new(picture),
            }],
        };
        let mut target = crate::Offscreen::new(300, 300).unwrap();
        let pixels = target.render(&scene).unwrap();
        (pixels, target)
    }

    /// Memory short, after a frame of a thousand large glyphs and one of
    /// two small: the cache keeps the two, in an atlas back at the size it
    /// started at, its device image and the overflow pages gone and the
    /// hinting with them. The frame after draws the two as the one before
    /// did, from a page written whole.
    #[test]
    #[ignore = "app lane: needs FLUTTER_ROOT and a Vulkan driver"]
    fn a_trimmed_cache_keeps_the_last_frame_and_draws_it_the_same() {
        use fl_ui::{Draw, LayerOp, Paint, Picture, Scene};
        let scene = |run: Arc<GlyphRun>| Scene {
            ops: vec![LayerOp::AddPicture {
                dx: 20.0,
                dy: 60.0,
                picture: Arc::new(Picture::new(vec![Draw::Glyphs {
                    run,
                    origin: [0.0, 0.0],
                    paint: Paint::default(),
                }])),
            }],
        };
        let mut target = crate::Offscreen::new(300, 300).unwrap();
        target.render(&scene(large_glyphs(1000))).unwrap();
        assert_eq!(target.device.glyphs.atlas().size(), ATLAS_LIMIT);
        assert!(!target.device.glyphs.overflow.is_empty());
        let small = run("Hi", 40.0);
        let before = target.render(&scene(Arc::clone(&small))).unwrap();
        assert!(
            before.chunks_exact(4).any(|p| p[3] != 0),
            "nothing was drawn"
        );
        let g = &target.device.glyphs;
        assert_eq!(
            g.atlas().size(),
            ATLAS_LIMIT,
            "an atlas halves only when trimmed"
        );
        assert!(g.atlas().len() > 2 && !g.hinting.is_empty());

        target.device.trim(true);
        let g = &target.device.glyphs;
        assert_eq!(g.atlas().size(), ATLAS_START);
        assert_eq!(g.atlas().len(), 2);
        assert_eq!(g.placements(), 2);
        assert!(g.cache.image.is_none() && !g.cache.whole);
        assert!(g.overflow.is_empty() && g.hinting.is_empty() && g.styles.is_empty());

        let uploads = target.device.glyphs.uploads();
        let after = target.render(&scene(small)).unwrap();
        assert!(before == after, "the frame after a trim differs");
        let g = &target.device.glyphs;
        assert!(g.cache.whole && g.cache.image.is_some());
        assert_eq!(g.uploads(), uploads + 1);
        // With nothing stale and nothing to halve, a second changes nothing.
        assert!(!target.device.glyphs.trim(&mut target.device.ctx, true));
    }

    /// Trimmed while a frame may still be drawing, no device image is
    /// destroyed: the cache's outgrown one and the overflow pages' wait
    /// for the next upload, which says it frees so that its caller waits
    /// for the frames first. What is held here goes at once.
    #[test]
    #[ignore = "app lane: needs FLUTTER_ROOT and a Vulkan driver"]
    fn a_cache_trimmed_with_frames_unfinished_keeps_its_images() {
        use fl_ui::{Draw, LayerOp, Paint, Picture, Scene};
        let scene = |run: Arc<GlyphRun>| Scene {
            ops: vec![LayerOp::AddPicture {
                dx: 20.0,
                dy: 60.0,
                picture: Arc::new(Picture::new(vec![Draw::Glyphs {
                    run,
                    origin: [0.0, 0.0],
                    paint: Paint::default(),
                }])),
            }],
        };
        let mut target = crate::Offscreen::new(300, 300).unwrap();
        target.render(&scene(large_glyphs(1000))).unwrap();
        let pages = target.device.glyphs.overflow.len();
        assert!(pages > 0);
        let small = run("Hi", 40.0);
        target.render(&scene(Arc::clone(&small))).unwrap();
        // The frame of two glyphs needed no overflow, and freed it.
        target.render(&scene(large_glyphs(1000))).unwrap();
        let before = target.render(&scene(Arc::clone(&small))).unwrap();
        // Overflow pages again, as a frame that used them leaves them.
        target.device.glyphs.overflow.push(Page::new());

        target.device.trim(false);
        let g = &target.device.glyphs;
        assert_eq!(g.atlas().size(), ATLAS_START);
        assert!(
            matches!(g.cache.image, Some((_, ATLAS_LIMIT))),
            "the image a frame may sample went"
        );
        assert_eq!(g.overflow.len(), 1);
        assert!(g.frees(), "the next upload is not waited for");

        let after = target.render(&scene(small)).unwrap();
        assert!(before == after, "the frame after a trim differs");
        let g = &target.device.glyphs;
        assert!(matches!(g.cache.image, Some((_, ATLAS_START))) && g.cache.whole);
        assert!(g.overflow.is_empty() && !g.frees());
    }

    /// An overflow page's image outlives its atlas: the next frame's atlas
    /// is a new one, so the image is written whole again, not a rectangle
    /// of it around last frame's glyphs.
    #[test]
    fn an_overflow_page_kept_for_the_next_frame_is_written_whole_again() {
        let mut g = Glyphs::default();
        let mut page = Page::new();
        page.whole = true;
        g.overflow.push(page);
        g.cache.whole = true;
        g.begin_frame();
        assert!(!g.overflow[0].whole);
        assert!(g.cache.whole, "the cache keeps its atlas, and its image");
    }

    /// The second pass on the device: a glyph the cache had no room for is
    /// drawn from its overflow page, its own image in its own slot, exactly
    /// as the same glyph drawn alone from the cache. The other 999 are
    /// placed far outside the target; they only fill the cache.
    #[test]
    #[ignore = "app lane: needs FLUTTER_ROOT and a Vulkan driver"]
    fn a_glyph_on_an_overflow_page_draws_as_it_does_from_the_cache() {
        let mut crowd = (*large_glyphs(1000)).clone();
        let last = crowd.glyphs.len() - 1;
        for p in &mut crowd.positions[..last] {
            *p = [-100_000.0, 0.0];
        }
        crowd.positions[last] = [20.0, 260.0];
        let mut alone = crowd.clone();
        alone.glyphs = vec![crowd.glyphs[last]];
        alone.positions = vec![[20.0, 260.0]];

        let (crowded, target) = frame(Arc::new(crowd.clone()));
        // At x 20, a whole pixel: quarter zero.
        let key = GlyphKey::new(font_key(&crowd), crowd.glyphs[last], 250);
        assert!(
            target.device.glyphs.page_of(key).is_some_and(|p| p > 0),
            "the glyph is not on an overflow page"
        );
        let (reference, target) = frame(Arc::new(alone));
        assert_eq!(target.device.glyphs.page_of(key), Some(0));
        assert!(reference.chunks(4).any(|p| p[3] > 0), "nothing drawn");
        assert!(crowded == reference, "the overflow page drew differently");
    }

    /// A run on two pages under an advanced blend mode is blended with what
    /// is under it once, as a run on one page is: two glyphs that overlap,
    /// the one on the cache and the other on an overflow page, in gray under
    /// multiply over white, are the picture of the same two alone in a run,
    /// both on the cache, which emblema blends once. Drawn a page at a time
    /// by the mode, where they overlap the gray was multiplied twice (#359).
    #[test]
    #[ignore = "app lane: needs FLUTTER_ROOT and a Vulkan driver"]
    fn a_run_on_two_pages_is_blended_once_in_an_advanced_mode() {
        use fl_ui::{Draw, LayerOp, Paint, Picture, Scene};
        const SRC_OVER: i32 = 3;
        const MULTIPLY: i32 = 24;
        let mut crowd = (*large_glyphs(1000)).clone();
        let last = crowd.glyphs.len() - 1;
        // One with ink, early enough to be on the cache.
        let early = 40;
        for p in &mut crowd.positions {
            *p = [-100_000.0, 0.0];
        }
        // Over each other but for 40 pixels.
        crowd.positions[early] = [20.0, 260.0];
        crowd.positions[last] = [60.0, 260.0];
        let only = |which: &[usize]| {
            let mut run = crowd.clone();
            run.glyphs = which.iter().map(|i| crowd.glyphs[*i]).collect();
            run.positions = which.iter().map(|i| crowd.positions[*i]).collect();
            Arc::new(run)
        };
        // Gray over white, by `blend_mode`.
        let frame = |run: Arc<GlyphRun>, blend_mode: i32| {
            let draws = vec![
                Draw::Color {
                    color: [1.0, 1.0, 1.0, 1.0],
                    blend_mode: SRC_OVER,
                },
                Draw::Glyphs {
                    run,
                    origin: [0.0, 0.0],
                    paint: Paint {
                        color: [0.5, 0.5, 0.5, 1.0],
                        blend_mode,
                        ..Paint::default()
                    },
                },
            ];
            let scene = Scene {
                ops: vec![LayerOp::AddPicture {
                    dx: 0.0,
                    dy: 0.0,
                    picture: Arc::new(Picture::new(draws)),
                }],
            };
            let mut target = crate::Offscreen::new(300, 300).unwrap();
            let pixels = target.render(&scene).unwrap();
            (pixels, target)
        };
        let key = |i: usize| GlyphKey::new(font_key(&crowd), crowd.glyphs[i], 250);

        let (two_pages, target) = frame(Arc::new(crowd.clone()), MULTIPLY);
        let pages = &target.device.glyphs;
        assert_eq!(pages.page_of(key(early)), Some(0));
        assert!(
            pages.page_of(key(last)).is_some_and(|p| p > 0),
            "the last glyph is not on an overflow page"
        );
        let (one_page, target) = frame(only(&[early, last]), MULTIPLY);
        let pages = &target.device.glyphs;
        assert_eq!(pages.page_of(key(early)), Some(0));
        assert_eq!(pages.page_of(key(last)), Some(0));

        // The two have ink on the same pixels, or once a page is once.
        let (first, _) = frame(only(&[early]), SRC_OVER);
        let (second, _) = frame(only(&[last]), SRC_OVER);
        let both = first
            .chunks(4)
            .zip(second.chunks(4))
            .filter(|(a, b)| a[0] < 136 && b[0] < 136)
            .count();
        assert!(both > 1000, "the glyphs share {both} pixels of ink");
        // Gray there, not gray times gray.
        let darkest = two_pages.chunks(4).map(|p| p[0]).min().unwrap();
        assert!((120..=136).contains(&darkest), "{darkest}");
        let most = two_pages
            .iter()
            .zip(&one_page)
            .map(|(a, b)| a.abs_diff(*b))
            .max()
            .unwrap();
        assert!(most <= 1, "blended a page at a time: {most} levels off");
    }

    #[test]
    #[ignore = "app lane: needs FLUTTER_ROOT"]
    fn an_unprepared_run_is_drawn_as_outlines() {
        // A run the walk for glyphs did not see never reads a missing atlas
        // place; it goes to outlines instead of disappearing.
        let r = run("Hi", 14.0);
        let g = Glyphs::default();
        assert!(g.positioned(scale(1.0), &r, [0.0, 0.0]).is_none());
    }
}
