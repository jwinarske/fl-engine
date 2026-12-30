//! The GPU image cache (brief M3 §4, §6): each dart:ui image uploaded once,
//! kept while its [`ImageData`] lives, and destroyed once the last
//! reference has gone and the frames that may draw it have finished.
//!
//! Keyed by the `Arc`'s address and held by a `Weak`, so the cache never
//! keeps an image alive and Dart's lifetimes decide GPU memory. An entry
//! whose `Weak` is dead is stale even if a new image lands at its address.

use std::collections::HashMap;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Weak};

use emblema::{Context, Extent2D, Image, PixelFormat, RuntimeProgram};
use fl_ui::{Effect, FragmentProgram, ImageData, TexelFormat};

use crate::RasterError;

struct Entry {
    data: Weak<ImageData>,
    image: Image,
    size: Extent2D,
    bytes: u64,
    /// A snapshot that could not be drawn, or a Flutter GPU texture with
    /// nothing in it yet, kept as one transparent texel.
    failed: bool,
    /// A Flutter GPU texture's, lent by `crate::gpu::Resources`: the
    /// image is the texture, and destroying it lets go of nothing.
    lent: bool,
    /// Uploaded with no mip chain, and to be given one by the first frame
    /// that samples it through one ([`GpuImages::read_chain`]).
    plain: bool,
    /// What a mip chain is for: the bytes of its first level, for an image
    /// [`GpuImages::upload`] put on the device with a chain or with one to
    /// come, and whether a frame has drawn it, and read its chain.
    chain: Option<ChainUse>,
    /// What its texels are held as: what a readback finds.
    format: PixelFormat,
    /// The frame whose submission, or one before it, takes its upload to
    /// the device; 0 for what was not uploaded. Not destroyed before that
    /// frame has finished, though no frame draws it.
    written: u64,
}

/// What is known of the use of one image's mip chain.
#[derive(Debug, Clone, Copy)]
struct ChainUse {
    level0: u64,
    drawn: bool,
    read: bool,
    /// The device would not make its chain: not asked again.
    refused: bool,
}

/// What an app's images came to at least before its draws say anything of
/// their mip chains ([`GpuImages::chains_learned`]): under it a chain is a
/// third of little.
const CHAINS_SAY_FROM: u64 = 4 << 20;

/// The device's copies of the images frames draw.
///
/// Not `Send`: its images belong to the raster thread's device, as
/// [`crate::Offscreen`] does.
pub struct GpuImages {
    map: HashMap<usize, Entry>,
    /// External textures' images, by texture id, gone when the texture is
    /// unregistered (`fl_ui::texture`): a pixel buffer's newest frame, one
    /// image written in place while the size holds; a dma-buf's buffers,
    /// each imported once.
    textures: HashMap<i64, Texture>,
    /// The fragment programs registered with the device, by asset key, and
    /// the id emblema gave each (plan step 4). Bounded by the bundle's
    /// shader assets: a program is registered once per asset, and again only
    /// when a hot reload loads that asset with different code. emblema keeps
    /// a pipeline per program it is given and gives no way to forget one, so
    /// a replaced program's stays until the device goes. A program used as
    /// `ImageFilter.shader` is registered a second time, its filter build,
    /// under its asset key and [`Use::Filter`].
    programs: HashMap<(String, Use), (Arc<FragmentProgram>, u32)>,
    /// Images out of `map`, nothing referring to them any more or replaced,
    /// that frames submitted before may still be drawing: each with the
    /// newest such frame, and destroyed once that has finished (#203).
    /// Out of `map`, so an image landing at the same address is not
    /// mistaken for one.
    buried: Vec<Buried>,
    /// The newest frame submitted that may draw from these images, as the
    /// target numbers them; 0 where the target waits for each frame.
    submitted: u64,
    /// The least frame an image buried now waits for. 1 after a ring whose
    /// frames could not be waited for: the new ring's first frame, on the
    /// same queue, finishes after the old ring's last. Otherwise 0.
    floor: u64,
    bytes: u64,
    /// Bytes copied for uploads that no frame has taken to the device yet.
    recorded: u64,
    /// Whether sending uploads failed, until asked.
    lost: bool,
    reads: Arc<Reads>,
    /// How many times a mip chain was left to a later frame
    /// ([`GpuImages::chains_put_off`]).
    put_off: u64,
    /// Whether an image is uploaded with no mip chain, and has one from the
    /// first frame that reads it ([`GpuImages::chains_on_demand`]).
    on_demand: bool,
    /// Of the images no longer here that a frame drew, the bytes of the
    /// first level of those whose chain was read, and of those whose chain
    /// was not: two sums, whatever the number of images.
    gone: [u64; 2],
    /// The triangles of filled paths, kept from frame to frame: a canvas
    /// lasts one frame, and without this a path that does not change, an
    /// icon or an outline, is flattened and triangulated again in each.
    /// Not the device's, but it goes where every frame's canvas is made,
    /// as these do, and it is not emptied when the images are: triangles
    /// are of the path alone and hold nothing of the device. Bounded by
    /// emblema's default budget, 4 MiB of triangles and their keys beside
    /// the table they are found through, past which it discards what was
    /// used longest ago.
    fills: emblema::TessellationCache,
    _raster_thread: PhantomData<*const ()>,
}

struct Buried {
    /// The newest frame that may draw it.
    frame: u64,
    image: Image,
    bytes: u64,
}

/// What may be held waiting for frames to finish before they are waited
/// for. A frame finishes within a few of being submitted; this is reached
/// only when the GPU falls far behind, or a target says nothing finished.
const MAX_BURIED: usize = 64;
const MAX_BURIED_BYTES: u64 = 64 << 20;

/// What uploads may hold copied at once before they are sent and waited for:
/// each is held twice, here and on the device, until a frame takes it.
///
/// The host's block ([`crate::HOST_BLOCK`]), so one full-HD image. What is
/// copied is staged in the host's memory, and on a driver with one kind of
/// memory (V3D's on a Pi, lavapipe's) a burst staged at once lies among
/// the blocks the images are made in, and leaves them part empty when it
/// goes (emblema #510). At 64 MiB the AGL `flutter-ics-homescreen`, about
/// 129 images as it starts, reserved 1957 to 1989 MiB on a Raspberry Pi 5
/// for 1726 allocated at the most; at this, 1840 to 1856, in the same 13
/// s, with as many late frames.
const MAX_RECORDED_BYTES: u64 = crate::HOST_BLOCK;

/// Fills `image`, with the next submission: the frame that draws it, most
/// often. `pixels` are copied. Nothing waits, and on a display or a window
/// that is most of what an upload took: what was submitted ahead of it waits
/// for its turn on the screen (a 1 MiB atlas took 17 ms for one).
pub(crate) fn write(
    ctx: &mut Context,
    image: &mut Image,
    pixels: &[u8],
) -> Result<(), RasterError> {
    match (&mut *ctx, &mut *image) {
        (Context::Vulkan(vk), Image::Vulkan(texture)) => {
            vk.record_write_texture(texture, pixels)?
        }
        #[allow(unreachable_patterns)]
        _ => ctx.write_image(image, pixels)?,
    }
    Ok(())
}

/// Copies `source` into `target` on the device, and fills `target`'s mip
/// chain from it. Recorded as a [`write`] is, behind the write of
/// `source` where that has not gone yet; `source` is still to outlive the
/// frames that may draw it.
fn copy(ctx: &mut Context, source: &Image, target: &mut Image) -> emblema::Result<()> {
    match (&mut *ctx, source, &mut *target) {
        (Context::Vulkan(vk), Image::Vulkan(from), Image::Vulkan(to)) => {
            vk.record_copy_texture(from, to)
        }
        #[allow(unreachable_patterns)]
        _ => ctx.copy_image(source, target),
    }
}

/// [`write`] for a rectangle of `image`, `extent` texels from `origin`,
/// tightly packed: the rest is left as it was, so the image must have been
/// written whole before.
pub(crate) fn write_region(
    ctx: &mut Context,
    image: &mut Image,
    origin: [u32; 2],
    extent: Extent2D,
    pixels: &[u8],
) -> Result<(), RasterError> {
    match (&mut *ctx, &mut *image) {
        (Context::Vulkan(vk), Image::Vulkan(texture)) => {
            vk.record_write_texture_region(texture, origin, extent, pixels)?
        }
        #[allow(unreachable_patterns)]
        _ => ctx.write_image_region(image, origin, extent, pixels)?,
    }
    Ok(())
}

/// Sends what [`write`] recorded and waits for it.
pub(crate) fn finish(ctx: &mut Context) -> Result<(), RasterError> {
    #[allow(irrefutable_let_patterns)]
    if let Context::Vulkan(vk) = ctx {
        vk.finish_recorded()?;
    }
    Ok(())
}

/// How many reads may be under way for the next picture to be drawn without
/// waiting for them. emblema has up to eight, and bounds what the layers of
/// one submission hold, not of all.
pub(crate) const DRAWN_AHEAD: usize = 2;

/// How many times `ctx` has sent something to the device.
pub(crate) fn submissions(ctx: &Context) -> u64 {
    match ctx {
        Context::Vulkan(vk) => vk.submissions(),
        #[allow(unreachable_patterns)]
        _ => 0,
    }
}

/// An image's texels, read back or on their way ([`GpuImages::read`]).
pub(crate) struct Reading {
    texels: Coming,
    layout: fl_ui::Texels,
    /// How many bytes they are.
    pub(crate) bytes: usize,
}

enum Coming {
    Here(Vec<u8>),
    /// Dropped before its place among those under way.
    Device(emblema::PendingRead, UnderWay),
}

/// The reads begun and not taken, by whichever thread takes them.
#[derive(Default)]
struct Reads {
    under_way: AtomicUsize,
    /// Whether a test has one find the device lost, which no driver does on
    /// demand.
    #[cfg(test)]
    lost: std::sync::atomic::AtomicBool,
    /// The next ones a test has refused, in order, each with (`true`) or
    /// without what is drawn in its image lost.
    #[cfg(test)]
    refused: std::sync::Mutex<std::collections::VecDeque<bool>>,
    /// Snapshots drawn again, and whether a test has the next one fail.
    #[cfg(test)]
    redrawn: AtomicUsize,
    #[cfg(test)]
    refuse_redraw: std::sync::atomic::AtomicBool,
}

/// One of [`Reads`], until it is dropped.
pub(crate) struct UnderWay(Arc<Reads>);

impl UnderWay {
    fn begin(reads: &Arc<Reads>) -> UnderWay {
        reads.under_way.fetch_add(1, Ordering::AcqRel);
        UnderWay(Arc::clone(reads))
    }

    /// As if the device were lost under this read.
    #[cfg(test)]
    pub(crate) fn lost(&self) {
        self.0.lost.store(true, Ordering::Release);
    }
}

impl Drop for UnderWay {
    fn drop(&mut self) {
        self.0.under_way.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Reading {
    /// Texels read already.
    pub(crate) fn here(texels: Vec<u8>, layout: fl_ui::Texels) -> Reading {
        Reading {
            bytes: texels.len(),
            texels: Coming::Here(texels),
            layout,
        }
    }

    /// The texels and how they are laid out, waited for: from any thread, so
    /// that the raster thread's frames are not held up.
    pub(crate) fn finish(self) -> Result<(Vec<u8>, fl_ui::Texels), RasterError> {
        let texels = match self.texels {
            Coming::Here(texels) => texels,
            // Counted as under way until it is done with.
            Coming::Device(read, _under_way) => {
                // For as long as the device takes, which with an application's
                // own work ahead can be tens of seconds: `finish` alone gives
                // up after ten. A device that is lost ends it, and the
                // context knows from here (emblema #638).
                read.wait(std::time::Duration::MAX)?;
                read.finish()?
            }
        };
        Ok((texels, self.layout))
    }
}

enum Texture {
    Written {
        image: Image,
        size: Extent2D,
        bytes: u64,
    },
    /// The buffers a dma-buf producer has handed over, the newest -- what is
    /// drawn -- last; at most [`MAX_IMPORTS`]. Not counted in
    /// [`GpuImages::bytes`]: the memory is the producer's.
    ///
    /// A frame holds owned fds, so this variant and its machinery stand
    /// wherever `std::os::fd` does -- every Unix, macOS included, where the
    /// import is refused -- and are gone off Unix.
    #[cfg(unix)]
    Imported {
        imports: Vec<Import>,
        /// What is drawn of the newest, from its top left corner.
        visible: Extent2D,
    },
}

#[cfg(unix)]
struct Import {
    key: fl_ui::texture::BufferKey,
    image: Image,
    size: Extent2D,
}

/// The buffers of one dma-buf texture kept imported: what a producer
/// cycles through, a swapchain's three and one spare. Past that the least
/// recently shown goes.
#[cfg(unix)]
const MAX_IMPORTS: usize = 4;

impl Texture {
    /// The image drawn, its size, and what is drawn of it.
    fn shown(&self) -> Option<(&Image, Extent2D, Extent2D)> {
        match self {
            Texture::Written { image, size, .. } => Some((image, *size, *size)),
            #[cfg(unix)]
            Texture::Imported { imports, visible } => {
                imports.last().map(|i| (&i.image, i.size, *visible))
            }
        }
    }
}

fn key(data: &Arc<ImageData>) -> usize {
    Arc::as_ptr(data) as usize
}

impl Default for GpuImages {
    fn default() -> Self {
        GpuImages {
            map: HashMap::new(),
            textures: HashMap::new(),
            programs: HashMap::new(),
            buried: Vec::new(),
            submitted: 0,
            floor: 0,
            bytes: 0,
            recorded: 0,
            lost: false,
            reads: Arc::default(),
            put_off: 0,
            on_demand: false,
            gone: [0; 2],
            fills: emblema::TessellationCache::new(),
            _raster_thread: PhantomData,
        }
    }
}

impl GpuImages {
    /// Images on the device.
    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// Their device memory, mip levels included, and that of images taken
    /// out of the cache and held until the frames that may draw them finish:
    /// those are not in [`GpuImages::len`].
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Uploads `data` if it is not on the device yet. The CPU copy is taken
    /// and released once written, so a decoded image is not held twice.
    pub(crate) fn upload(
        &mut self,
        ctx: &mut Context,
        data: &Arc<ImageData>,
    ) -> Result<(), RasterError> {
        let k = key(data);
        if let Some(e) = self.map.get(&k) {
            if e.data.strong_count() > 0 {
                return Ok(());
            }
            // A stale entry at a reused address.
            self.bury(k);
        }
        // A snapshot is drawn, not uploaded: by `crate::draw_snapshots`, in
        // the frame that first draws it. And a Flutter GPU texture is on
        // the device already: lent, by `crate::lend_textures`.
        if data.is_snapshot() || data.texture().is_some() {
            return Ok(());
        }
        let size = Extent2D::new(data.width, data.height);
        if size.width == 0 || size.height == 0 {
            return Err(RasterError::Unsupported("an image with no pixels".into()));
        }
        // Mipmapped, for FilterQuality.medium, the framework's default for
        // images: a third again in memory. Unless this app's images were
        // found not to be read through their chains
        // ([`GpuImages::chains_on_demand`]): then with none, and the first
        // frame that reads one's chain gives it one
        // ([`GpuImages::read_chain`]). A float image is data, read texel by
        // texel, and never has one (emblema refuses it).
        let (format, chained) = match data.format {
            TexelFormat::Rgba8 => (PixelFormat::Rgba8Unorm, true),
            TexelFormat::Rgba32Float => (PixelFormat::Rgba32Float, false),
            TexelFormat::R32Float => (PixelFormat::R32Float, false),
        };
        let plain = chained && self.on_demand;
        let made = if chained && !plain {
            ctx.create_mipmapped_image(size, format)
        } else {
            ctx.create_image(size, format)
        };
        let mut image = match made {
            Ok(image) => image,
            // A float image on a device that cannot hold one draws as
            // nothing, as a snapshot it cannot draw does, rather than
            // failing every frame that draws it.
            Err(e) if !chained => {
                eprintln!("fl-raster: a {format:?} image draws as nothing: {e}");
                let _ = data.take_pixels();
                return self.insert_failed(ctx, data);
            }
            Err(e) => return Err(e.into()),
        };
        let Some(pixels) = data.take_pixels() else {
            ctx.destroy_image(image);
            return Err(RasterError::Unsupported(
                "an image whose pixels were released without an upload".into(),
            ));
        };
        if let Err(e) = self.write(ctx, &mut image, &pixels) {
            ctx.destroy_image(image);
            return Err(e);
        }
        let level0 = pixels.len() as u64;
        let bytes = if chained && !plain {
            level0 * 4 / 3
        } else {
            level0
        };
        let chain = chained.then_some(ChainUse {
            level0,
            drawn: false,
            read: false,
            refused: false,
        });
        self.bytes += bytes;
        let written = self.next();
        self.map.insert(
            k,
            Entry {
                data: Arc::downgrade(data),
                image,
                size,
                bytes,
                failed: false,
                lent: false,
                plain,
                chain,
                format,
                written,
            },
        );
        Ok(())
    }

    /// Whether images are uploaded with no mip chain from now on, each to
    /// have one from the first frame that reads it: for an app whose
    /// images were found not to be read through theirs
    /// ([`GpuImages::chains_learned`], in a run before). Otherwise each is
    /// uploaded with its chain, which for an image that is read through it
    /// costs nothing more, where one given a chain afterward is on the
    /// device twice for the frames in between.
    pub(crate) fn chains_on_demand(&mut self, yes: bool) {
        self.on_demand = yes;
    }

    /// How many times an image was drawn without the mip chain it was to
    /// have, for too much being held: drawn again, it may be given one.
    pub(crate) fn chains_put_off(&self) -> u64 {
        self.put_off
    }

    /// Notes that a frame draws `data`'s image.
    pub(crate) fn drawn(&mut self, data: &Arc<ImageData>) {
        if let Some(use_) = self.live(data).and_then(|e| e.chain.as_mut()) {
            use_.drawn = true;
        }
    }

    /// `data`'s entry, unless it is another image's at a reused address.
    fn live(&mut self, data: &Arc<ImageData>) -> Option<&mut Entry> {
        self.map
            .get_mut(&key(data))
            .filter(|e| e.data.strong_count() > 0)
    }

    /// Notes that a frame samples `data`'s image through its mip chain, at
    /// FilterQuality.medium or high, and gives it one before the frame
    /// draws where it was uploaded with none. Nothing for an image that
    /// was never uploaded, or is not this cache's to replace.
    ///
    /// The chain is made on the device, from a copy of the image there: its
    /// pixels on the host went when it was uploaded. The image with no
    /// chain is held for the frames that may still draw it, as one taken
    /// out of the cache is, so for those few frames the image is held
    /// twice.
    pub(crate) fn read_chain(
        &mut self,
        ctx: &mut Context,
        data: &Arc<ImageData>,
    ) -> Result<(), RasterError> {
        let next = self.next();
        // What is held already for frames to finish, the images with no
        // chain of this frame's among it.
        let held: u64 = self.buried.iter().map(|b| b.bytes).sum();
        let Some(e) = self.live(data) else {
            return Ok(());
        };
        let e_size = e.size;
        let Some(use_) = &mut e.chain else {
            return Ok(());
        };
        use_.read = true;
        if !e.plain || use_.refused {
            return Ok(());
        }
        // Each is on the device twice until this frame is done, so a frame
        // that first reads many gives chains to some, and the frames after
        // to the rest: meanwhile one is sampled without, as emblema samples
        // an image that has no chain, which is its first level filtered.
        if held > 0 && held.saturating_add(e.bytes) > MAX_BURIED_BYTES {
            self.put_off += 1;
            return Ok(());
        }
        let made = ctx
            .create_mipmapped_image(e.size, e.format)
            .and_then(|mut chained| match copy(ctx, &e.image, &mut chained) {
                Ok(()) => Ok(chained),
                Err(e) => {
                    ctx.destroy_image(chained);
                    Err(e)
                }
            });
        let chained = match made {
            Ok(chained) => chained,
            Err(e @ emblema::Error::DeviceLost) => return Err(e.into()),
            // No room for it, most likely: the image draws without, and is
            // not asked for one every frame.
            Err(e) => {
                eprintln!(
                    "fl-raster: an image of {}x{} is drawn with no mip chain: {e}",
                    e_size.width, e_size.height
                );
                use_.refused = true;
                return Ok(());
            }
        };
        let without = std::mem::replace(&mut e.image, chained);
        // The copy goes with the frame that takes what is recorded, as a
        // write does, and what it reads is held until that frame is done:
        // `next`, which nothing this entry was written with is after.
        let held = Buried {
            frame: next,
            image: without,
            bytes: e.bytes,
        };
        e.bytes = e.bytes * 4 / 3;
        e.plain = false;
        e.written = next;
        self.bytes += e.bytes;
        self.buried.push(held);
        // Something is recorded, for whoever sends what no frame has taken.
        self.recorded += 1;
        Ok(())
    }

    /// Whether this app's images are better uploaded with no mip chain, by
    /// what its frames have drawn: `Some(true)` where three quarters of
    /// them, by size, were drawn and never read through a chain, as an app
    /// that draws at FilterQuality.low is; `Some(false)` where under half
    /// were. `None` between the two, which leaves whatever a run before
    /// found, and while the images drawn come to under
    /// [`CHAINS_SAY_FROM`].
    pub(crate) fn chains_learned(&self) -> Option<bool> {
        let [mut read, mut unread] = self.gone;
        for use_ in self.map.values().filter_map(|e| e.chain.as_ref()) {
            match (use_.drawn, use_.read) {
                (_, true) => read += use_.level0,
                (true, false) => unread += use_.level0,
                (false, false) => {}
            }
        }
        let drawn = read.saturating_add(unread);
        if drawn < CHAINS_SAY_FROM {
            None
        } else if unread >= drawn / 4 * 3 {
            Some(true)
        } else if unread < drawn / 2 {
            Some(false)
        } else {
            None
        }
    }

    /// [`write`], counted.
    fn write(
        &mut self,
        ctx: &mut Context,
        image: &mut Image,
        pixels: &[u8],
    ) -> Result<(), RasterError> {
        self.make_room(ctx, pixels.len() as u64)?;
        write(ctx, image, pixels)?;
        self.recorded += pixels.len() as u64;
        Ok(())
    }

    /// Finishes what is recorded where `bytes` more would be too much.
    fn make_room(&mut self, ctx: &mut Context, bytes: u64) -> Result<(), RasterError> {
        if !self.has_room(bytes) {
            self.finish(ctx)?;
        }
        Ok(())
    }

    /// Whether an entry for `data` is here already, so that uploading it
    /// does nothing.
    pub(crate) fn has(&self, data: &Arc<ImageData>) -> bool {
        self.map
            .get(&key(data))
            .is_some_and(|e| e.data.strong_count() > 0)
    }

    /// Whether `bytes` more can be recorded without first waiting for what
    /// is recorded, and so for every frame ahead of it ([`Self::finish`]).
    pub(crate) fn has_room(&self, bytes: u64) -> bool {
        self.recorded == 0 || self.recorded.saturating_add(bytes) <= MAX_RECORDED_BYTES
    }

    /// Sends the uploads no frame has taken yet, and waits for them.
    pub(crate) fn finish(&mut self, ctx: &mut Context) -> Result<(), RasterError> {
        let sent = finish(ctx);
        self.sent(sent.is_ok());
        sent
    }

    /// Everything recorded has been sent and waited for, or with `done`
    /// false lost. Every upload has finished then: a frame's are before this
    /// on the queue, and emblema sends what is recorded on its own, and waits
    /// for it, before anything of Flutter GPU's. So no image waits for a
    /// frame to come on its upload's account: none may for long, as of a
    /// minimized window.
    pub(crate) fn sent(&mut self, done: bool) {
        self.recorded = 0;
        self.lost |= !done;
        let newest = self.submitted.max(self.floor);
        for e in self.map.values_mut() {
            e.written = e.written.min(newest);
        }
        for b in &mut self.buried {
            b.frame = b.frame.min(newest);
        }
    }

    /// Whether a picture's texels are on their way from the device, or here
    /// and not taken yet.
    pub(crate) fn reading(&self) -> bool {
        self.reads.under_way.load(Ordering::Acquire) > 0
    }

    /// Whether a test had a read find the device lost.
    #[cfg(test)]
    pub(crate) fn read_lost(&self) -> bool {
        self.reads.lost.load(Ordering::Acquire)
    }

    /// Has the next read refused before it sends anything, or with `lost`
    /// after, and other texels in its image. Asked again, the one after too.
    #[cfg(test)]
    pub(crate) fn refuse_next_read(&self, lost: bool) {
        self.reads.refused.lock().unwrap().push_back(lost);
    }

    /// Has the next snapshot to be drawn again refused.
    #[cfg(test)]
    pub(crate) fn refuse_redraw(&self) {
        self.reads.refuse_redraw.store(true, Ordering::Release);
    }

    /// How many snapshots were to be drawn again.
    #[cfg(test)]
    pub(crate) fn redrawn(&self) -> usize {
        self.reads.redrawn.load(Ordering::Acquire)
    }

    /// Counts one, or refuses it.
    #[cfg(test)]
    pub(crate) fn redrawing(&self) -> Result<(), RasterError> {
        self.reads.redrawn.fetch_add(1, Ordering::AcqRel);
        if self.reads.refuse_redraw.swap(false, Ordering::AcqRel) {
            return Err(RasterError::Unsupported("refused by a test".into()));
        }
        Ok(())
    }

    /// Counts as a read under way until it is dropped.
    #[cfg(test)]
    pub(crate) fn read_under_way(&self) -> UnderWay {
        UnderWay::begin(&self.reads)
    }

    /// Whether uploads were lost, and it has not been said.
    pub(crate) fn lost(&self) -> bool {
        self.lost
    }

    /// Whether uploads were lost, said once: what they were of is on the
    /// device with nothing in it, its pixels gone.
    pub(crate) fn take_lost(&mut self) -> bool {
        std::mem::take(&mut self.lost)
    }

    /// A handle on the fills kept across frames, for a frame's canvas.
    pub(crate) fn fills(&self) -> emblema::TessellationCache {
        self.fills.clone()
    }

    /// Forgets the fills kept across frames, for when memory is short: a
    /// path drawn again is triangulated again, and kept once drawn twice.
    pub(crate) fn trim_fills(&self) {
        self.fills.clear();
    }

    /// What the fills kept across frames hold and how they have served.
    pub fn fill_stats(&self) -> emblema::CacheStats {
        self.fills.stats()
    }

    /// Whether uploads are waiting for a frame to take them.
    pub(crate) fn recorded(&self) -> bool {
        self.recorded > 0
    }

    /// The frame that takes what is recorded now.
    fn next(&self) -> u64 {
        self.submitted.max(self.floor) + 1
    }

    /// Whether `data` is a snapshot not drawn yet.
    pub(crate) fn needs_drawing(&self, data: &Arc<ImageData>) -> bool {
        data.is_snapshot()
            && self
                .map
                .get(&key(data))
                .is_none_or(|e| e.data.strong_count() == 0)
    }

    /// Keeps `image`, drawn for the snapshot `data`, as `data`'s: sampled as
    /// `data`'s size, which it is drawn at unless the device's largest
    /// texture is smaller; `bytes` is its device memory.
    pub(crate) fn insert_drawn(
        &mut self,
        data: &Arc<ImageData>,
        image: Image,
        format: PixelFormat,
        bytes: u64,
    ) {
        let k = key(data);
        // A stale entry at a reused address.
        self.bury(k);
        self.bytes += bytes;
        self.map.insert(
            k,
            Entry {
                data: Arc::downgrade(data),
                image,
                size: Extent2D::new(data.width, data.height),
                bytes,
                failed: false,
                lent: false,
                plain: false,
                chain: None,
                format,
                written: 0,
            },
        );
    }

    /// Whether `data`, a Flutter GPU texture's image, is held as nothing:
    /// what it is drawn as until the texture has something in it.
    pub(crate) fn lent_nothing(&self, data: &Arc<ImageData>) -> bool {
        self.map
            .get(&key(data))
            .is_some_and(|e| e.failed && e.data.strong_count() > 0)
    }

    /// Keeps `image`, a Flutter GPU texture as the renderer samples it, as
    /// `data`'s for the frame about to be drawn, or one transparent texel
    /// where the texture has nothing in it yet, as a snapshot that could
    /// not be drawn is kept. Each frame that draws `data` says again: the
    /// texture is the application's to draw into between them.
    pub(crate) fn lend(
        &mut self,
        ctx: &mut Context,
        data: &Arc<ImageData>,
        image: Option<Image>,
    ) -> Result<(), RasterError> {
        let k = key(data);
        let Some(image) = image else {
            // Nothing still, and held as that already.
            if !self.lent_nothing(data) {
                self.insert_failed(ctx, data)?;
            }
            return Ok(());
        };
        let format = match &image {
            #[allow(unreachable_patterns)]
            Image::Vulkan(texture) => texture.format(),
            #[allow(unreachable_patterns)]
            _ => PixelFormat::Rgba8Unorm,
        };
        // What was lent before goes now: destroying a lent texture's wrapper
        // releases nothing, its owner's image included. Anything else here
        // waits for the frames that may draw it.
        if self.map.get(&k).is_some_and(|e| e.lent) {
            if let Some(e) = self.map.remove(&k) {
                self.bytes -= e.bytes;
                ctx.destroy_image(e.image);
            }
        } else {
            self.bury(k);
        }
        self.map.insert(
            k,
            Entry {
                data: Arc::downgrade(data),
                image,
                size: Extent2D::new(data.width, data.height),
                // The texture's, and counted as Flutter GPU's.
                bytes: 0,
                failed: false,
                lent: true,
                plain: false,
                chain: None,
                format,
                written: 0,
            },
        );
        Ok(())
    }

    /// Begins to read `data`'s texels back from the device: for
    /// `Image.toByteData`. Its first level, at the size it was
    /// drawn or uploaded at, which is `data`'s unless a snapshot was larger
    /// than the device's largest texture.
    pub(crate) fn read(
        &mut self,
        ctx: &mut Context,
        data: &Arc<ImageData>,
    ) -> Result<Reading, RasterError> {
        let e = self
            .map
            .get_mut(&key(data))
            .filter(|e| e.data.strong_count() > 0)
            .ok_or_else(|| RasterError::Unsupported("an image not on the device".into()))?;
        if e.failed {
            return Err(RasterError::Unsupported(
                "a snapshot that could not be drawn".into(),
            ));
        }
        if e.lent {
            // Read as the texture it is, by `crate::gpu::Resources::read`.
            return Err(RasterError::Unsupported(
                "a Flutter GPU texture read back as an image of the renderer's".into(),
            ));
        }
        let extent = e.image.extent();
        if extent != Extent2D::new(data.width, data.height) {
            return Err(RasterError::Unsupported(format!(
                "a {}x{} snapshot drawn at {}x{}, the device's largest texture",
                data.width, data.height, extent.width, extent.height
            )));
        }
        let layout = match e.format {
            PixelFormat::Rgba8Unorm => fl_ui::Texels::Rgba8,
            PixelFormat::Bgra8Unorm => fl_ui::Texels::Bgra8,
            PixelFormat::Rgba32Float => fl_ui::Texels::Rgba32Float,
            PixelFormat::R32Float => fl_ui::Texels::R32Float,
            other => {
                return Err(RasterError::Unsupported(format!(
                    "reading back an image held as {other:?}"
                )))
            }
        };
        let bytes =
            extent.width as usize * extent.height as usize * e.format.bytes_per_pixel() as usize;
        #[cfg(test)]
        if let Some(lost) = self.reads.refused.lock().unwrap().pop_front() {
            if lost {
                ctx.write_image(&mut e.image, &vec![9; bytes])?;
            }
            return Err(RasterError::Unsupported("refused by a test".into()));
        }
        let texels = match ctx.read_image_deferred(&mut e.image) {
            Ok(coming) => Coming::Device(coming, UnderWay::begin(&self.reads)),
            // As many as the device may have under way are, their bytes in
            // line to be taken: this one is waited for here.
            Err(emblema::Error::LimitExceeded { .. }) => {
                Coming::Here(ctx.read_image(&mut e.image)?)
            }
            Err(e) => return Err(e.into()),
        };
        Ok(Reading {
            texels,
            layout,
            bytes,
        })
    }

    /// Keeps a snapshot that could not be drawn as one transparent texel,
    /// sampled as `data`'s size: every draw of it draws nothing, as upstream's
    /// deferred image that failed does, and no frame fails for it.
    pub(crate) fn insert_failed(
        &mut self,
        ctx: &mut Context,
        data: &Arc<ImageData>,
    ) -> Result<(), RasterError> {
        let mut image = ctx.create_image(Extent2D::new(1, 1), PixelFormat::Rgba8Unorm)?;
        if let Err(e) = self.write(ctx, &mut image, &[0, 0, 0, 0]) {
            ctx.destroy_image(image);
            return Err(e);
        }
        let written = self.next();
        self.insert_drawn(data, image, PixelFormat::Rgba8Unorm, 4);
        if let Some(e) = self.map.get_mut(&key(data)) {
            e.failed = true;
            e.written = written;
        }
        Ok(())
    }

    /// What was drawn for the snapshot `data` is lost: its image is out of
    /// the cache, so that none is ever taken for a picture, and goes at the
    /// latest once the next frame has finished.
    pub(crate) fn discard(&mut self, data: &Arc<ImageData>) {
        let (k, next) = (key(data), self.next());
        if let Some(e) = self.map.get_mut(&k) {
            e.written = next;
        }
        self.bury(k);
    }

    /// The device image for `data`, and its size, if uploaded.
    pub(crate) fn get(&self, data: &Arc<ImageData>) -> Option<(&Image, Extent2D)> {
        self.map
            .get(&key(data))
            .filter(|e| e.data.strong_count() > 0)
            .map(|e| (&e.image, e.size))
    }

    /// Says that frames up to `frame`, as the target numbers them, have
    /// been submitted, and may draw from the images held now. Only a target
    /// that does not wait for each frame numbers them.
    #[cfg_attr(not(any(feature = "scanout", feature = "window")), allow(dead_code))]
    pub(crate) fn submitted(&mut self, frame: u64) {
        self.submitted = frame;
        self.recorded = 0;
    }

    /// Takes the images nothing refers to any more out of the cache, to be
    /// destroyed once the frames that may draw them have finished; and
    /// destroys those held for frames up to `finished`, which have.
    pub(crate) fn retire(&mut self, ctx: &mut Context, finished: u64) {
        self.bury_dead();
        self.free_finished(ctx, finished);
    }

    /// [`GpuImages::retire`] as a frame begins: with uploads waiting for it,
    /// nothing is destroyed, as emblema would first send them and wait where
    /// it holds as many destroyed textures as it keeps. The target calls
    /// [`GpuImages::free_finished`] once the frame is submitted.
    pub(crate) fn retire_before(&mut self, ctx: &mut Context, finished: u64) {
        if self.recorded() {
            self.bury_dead();
        } else {
            self.retire(ctx, finished);
        }
    }

    /// Takes the images nothing refers to any more out of the cache.
    fn bury_dead(&mut self) {
        let dead: Vec<usize> = self
            .map
            .iter()
            .filter(|(_, e)| e.data.strong_count() == 0)
            .map(|(k, _)| *k)
            .collect();
        for k in dead {
            self.bury(k);
        }
    }

    /// Destroys the images held for frames up to `finished`, which have.
    pub(crate) fn free_finished(&mut self, ctx: &mut Context, finished: u64) {
        let done: Vec<Buried> = self
            .buried
            .extract_if(.., |b| b.frame <= finished)
            .collect();
        self.destroy(ctx, done);
    }

    /// Destroys what is held for frames submitted so far, once the caller
    /// has waited for all of them. What waits for a ring that could not be
    /// waited for stays, until the new ring's first frame finishes.
    pub(crate) fn settled(&mut self, ctx: &mut Context) {
        self.retire(ctx, self.submitted);
    }

    /// The frames up to which a wait for everything submitted covers what is
    /// held; for a caller that waited, to pass as `finished`.
    pub(crate) fn settled_through(&self) -> u64 {
        self.submitted
    }

    /// A new ring numbers its frames from 1. What was held for the old
    /// ring's goes now if those were waited for; otherwise it waits for the
    /// new ring's first frame, which finishes after them.
    #[cfg_attr(not(any(feature = "scanout", feature = "window")), allow(dead_code))]
    pub(crate) fn new_ring(&mut self, ctx: &mut Context, old_finished: bool) {
        let old = std::mem::take(&mut self.submitted);
        if old_finished {
            self.floor = 0;
            self.free_finished(ctx, old);
        } else {
            self.floor = 1;
        }
        // An upload no frame of the old ring took, or that one of those not
        // waited for did, has finished once the new ring's first frame has.
        for b in &mut self.buried {
            b.frame = 1;
        }
        for e in self.map.values_mut() {
            e.written = if old_finished && e.written <= old {
                0
            } else {
                e.written.min(1)
            };
        }
    }

    /// Whether more is held for frames still drawing, those past `finished`,
    /// than is let wait: the caller waits for them and calls
    /// [`GpuImages::settled`].
    pub(crate) fn holds_too_much(&self, finished: u64) -> bool {
        let held = || self.buried.iter().filter(|b| b.frame > finished);
        held().count() > MAX_BURIED || held().map(|b| b.bytes).sum::<u64>() > MAX_BURIED_BYTES
    }

    /// Destroys every image held for frames to finish: for once they all
    /// have, on every ring.
    pub(crate) fn free_buried(&mut self, ctx: &mut Context) {
        self.recorded = 0;
        let all = std::mem::take(&mut self.buried);
        self.destroy(ctx, all);
    }

    /// Destroys the images nothing refers to any more, and those held for
    /// frames to finish, without asking whether they have.
    #[cfg(test)]
    pub(crate) fn sweep(&mut self, ctx: &mut Context) {
        self.retire(ctx, u64::MAX);
    }

    fn destroy(&mut self, ctx: &mut Context, buried: Vec<Buried>) {
        for b in buried {
            self.bytes -= b.bytes;
            ctx.destroy_image(b.image);
        }
    }

    /// Takes the entry at `k` out of the cache, to be destroyed once the
    /// frames submitted so far have finished.
    fn bury(&mut self, k: usize) {
        if let Some(e) = self.map.remove(&k) {
            match e.chain {
                Some(use_) if use_.read => {
                    self.gone[0] = self.gone[0].saturating_add(use_.level0);
                }
                Some(use_) if use_.drawn => {
                    self.gone[1] = self.gone[1].saturating_add(use_.level0);
                }
                _ => {}
            }
            self.buried.push(Buried {
                frame: self.submitted.max(self.floor).max(e.written),
                image: e.image,
                bytes: e.bytes,
            });
        }
    }

    /// Registers `program`'s effect for `use_` with the device, unless its
    /// asset's is already. A program with no effect for that use is left: it
    /// is refused where it is drawn.
    pub(crate) fn register_program(
        &mut self,
        ctx: &mut Context,
        program: &Arc<FragmentProgram>,
        use_: Use,
    ) -> Result<(), RasterError> {
        let Ok(effect) = use_.effect(program) else {
            return Ok(());
        };
        if self.program_id(program, use_).is_some() {
            return Ok(());
        }
        let id = ctx.register_program(&RuntimeProgram {
            spirv: effect.spirv.clone(),
            glsl_es: effect.glsl_es.clone(),
        })?;
        self.programs
            .insert((program.asset.clone(), use_), (Arc::clone(program), id));
        Ok(())
    }

    /// The id `program` is drawn with for `use_`, if its asset's effect is
    /// registered: the same program, or one a hot reload loaded with the
    /// same code.
    pub(crate) fn program_id(&self, program: &Arc<FragmentProgram>, use_: Use) -> Option<u32> {
        let (had, id) = self.programs.get(&(program.asset.clone(), use_))?;
        (Arc::ptr_eq(had, program) || use_.effect(had) == use_.effect(program)).then_some(*id)
    }

    /// Destroys every image, for when the device goes.
    pub(crate) fn clear(&mut self, ctx: &mut Context) {
        let keys: Vec<usize> = self.map.keys().copied().collect();
        for k in keys {
            self.bury(k);
        }
        self.free_buried(ctx);
        let ids: Vec<i64> = self.textures.keys().copied().collect();
        for id in ids {
            self.remove_texture(ctx, id);
        }
    }

    /// External textures on the device.
    pub fn textures(&self) -> usize {
        self.textures.len()
    }

    /// Writes texture `id`'s frame, premultiplied RGBA8: into its image
    /// where the size is the one it has, else into a new one. Written after
    /// the frames before have drawn from it, in the device's own order;
    /// `settle` waits for them before an image of another size is destroyed.
    pub(crate) fn write_texture(
        &mut self,
        ctx: &mut Context,
        id: i64,
        size: Extent2D,
        rgba: &[u8],
        settle: &mut crate::Settle<'_>,
    ) -> Result<(), RasterError> {
        if self
            .textures
            .get(&id)
            .is_some_and(|t| !matches!(t, Texture::Written { size: s, .. } if *s == size))
        {
            settle(ctx)?;
            self.remove_texture(ctx, id);
        }
        if self.textures.contains_key(&id) {
            self.make_room(ctx, rgba.len() as u64)?;
        }
        if let Some(Texture::Written { image, .. }) = self.textures.get_mut(&id) {
            write(ctx, image, rgba)?;
            self.recorded += rgba.len() as u64;
            return Ok(());
        }
        let mut image = ctx.create_image(size, PixelFormat::Rgba8Unorm)?;
        if let Err(e) = self.write(ctx, &mut image, rgba) {
            ctx.destroy_image(image);
            return Err(e);
        }
        let bytes = rgba.len() as u64;
        self.bytes += bytes;
        self.textures
            .insert(id, Texture::Written { image, size, bytes });
        Ok(())
    }

    /// Shows texture `id`'s dma-buf frame: the buffer's image if it was
    /// imported before, else a new import, the least recently shown going
    /// past [`MAX_IMPORTS`]. `settle` runs before an image frames may still
    /// be drawing from is destroyed, and its failure is this one's. A buffer
    /// the device will not import is the inner error: the texture keeps
    /// what it showed.
    #[cfg(unix)]
    pub(crate) fn show_dma_buf(
        &mut self,
        ctx: &mut Context,
        id: i64,
        frame: fl_ui::texture::DmaBufFrame,
        settle: &mut crate::Settle<'_>,
    ) -> Result<Result<(), RasterError>, RasterError> {
        if matches!(self.textures.get(&id), Some(Texture::Written { .. })) {
            settle(ctx)?;
            self.remove_texture(ctx, id);
        }
        let visible = Extent2D::new(frame.visible_width, frame.visible_height);
        if let Some(Texture::Imported {
            imports,
            visible: v,
        }) = self.textures.get_mut(&id)
        {
            if let Some(i) = imports.iter().position(|i| i.key == frame.key) {
                let again = imports.remove(i);
                imports.push(again);
                *v = visible;
                return Ok(Ok(()));
            }
        }

        let format = match emblema::Fourcc(frame.fourcc) {
            emblema::Fourcc::ARGB8888 => PixelFormat::Bgra8Unorm,
            emblema::Fourcc::ABGR8888 => PixelFormat::Rgba8Unorm,
            other => {
                return Ok(Err(RasterError::Unsupported(format!(
                    "a dma-buf texture in {other}; AR24 and AB24 are drawn"
                ))))
            }
        };
        let size = Extent2D::new(frame.width, frame.height);
        let key = frame.key.clone();
        let image = match import_dma_buf(ctx, frame, size, format) {
            Ok(image) => image,
            Err(e) => return Ok(Err(e)),
        };
        let t = self.textures.entry(id).or_insert(Texture::Imported {
            imports: Vec::new(),
            visible,
        });
        let Texture::Imported {
            imports,
            visible: v,
        } = t
        else {
            unreachable!("a written texture was removed above");
        };
        imports.push(Import { key, image, size });
        *v = visible;
        if imports.len() > MAX_IMPORTS {
            settle(ctx)?;
            let oldest = imports.remove(0);
            ctx.destroy_image(oldest.image);
        }
        Ok(Ok(()))
    }

    /// Destroys texture `id`'s images, if it has any.
    pub(crate) fn remove_texture(&mut self, ctx: &mut Context, id: i64) {
        match self.textures.remove(&id) {
            Some(Texture::Written { image, bytes, .. }) => {
                self.bytes -= bytes;
                ctx.destroy_image(image);
            }
            #[cfg(unix)]
            Some(Texture::Imported { imports, .. }) => {
                for i in imports {
                    ctx.destroy_image(i.image);
                }
            }
            None => {}
        }
    }

    /// Whether texture `id` has a frame on the device.
    pub(crate) fn has_texture(&self, id: i64) -> bool {
        self.textures.contains_key(&id)
    }
}

/// One frame's image table: the images its paints name, by slot, in the
/// order `draw_with_images` takes them.
pub(crate) struct Slots<'a> {
    gpu: &'a GpuImages,
    pub(crate) table: Vec<&'a Image>,
    index: HashMap<usize, u32>,
    textures: HashMap<i64, u32>,
    /// What glyph draws do this replay.
    pub(crate) glyphs: GlyphPass<'a>,
}

/// A replay's glyphs: none (a frame with no text draws nothing for them),
/// or drawn from the atlas's pages, page `i` in slot `first + i`. They are
/// rasterized into the atlas before the replay, by a walk of the scene
/// that reads them alone.
pub(crate) enum GlyphPass<'a> {
    None,
    /// For a test: where the replay would draw each run, and nothing drawn.
    #[cfg(test)]
    Seen(Vec<(emblema::Transform2D, [f32; 2])>),
    Draw {
        glyphs: &'a crate::glyphs::Glyphs,
        first: u32,
    },
}

impl<'a> Slots<'a> {
    pub(crate) fn new(gpu: &'a GpuImages) -> Slots<'a> {
        Slots {
            gpu,
            table: Vec::new(),
            index: HashMap::new(),
            textures: HashMap::new(),
            glyphs: GlyphPass::None,
        }
    }

    /// For the replay that draws: the atlas's pages, if uploaded, from slot
    /// 0, the cache first.
    pub(crate) fn drawing(gpu: &'a GpuImages, glyphs: &'a crate::glyphs::Glyphs) -> Slots<'a> {
        let mut s = Slots::new(gpu);
        let pages = glyphs.images();
        if !pages.is_empty() {
            s.table.extend(pages);
            s.glyphs = GlyphPass::Draw { glyphs, first: 0 };
        }
        s
    }

    /// Whether anything uploaded is still to be sent: an image's texels, or
    /// glyphs', where the atlas had been written `wrote` times before.
    pub(crate) fn uploads(&self, wrote: u64) -> bool {
        let glyphs = match &self.glyphs {
            GlyphPass::Draw { glyphs, .. } => glyphs.uploads() > wrote,
            _ => false,
        };
        self.gpu.recorded() || glyphs
    }

    /// Whether [`DRAWN_AHEAD`] reads are under way or more.
    pub(crate) fn many_reads(&self) -> bool {
        self.gpu.reads.under_way.load(Ordering::Acquire) >= DRAWN_AHEAD
    }

    /// The id `program` is drawn with for `use_` this frame, if it was
    /// registered.
    pub(crate) fn program(&self, program: &Arc<FragmentProgram>, use_: Use) -> Option<u32> {
        self.gpu.program_id(program, use_)
    }

    /// The slot `data` is drawn from this frame, and its size in texels.
    pub(crate) fn slot(&mut self, data: &Arc<ImageData>) -> Result<(u32, Extent2D), RasterError> {
        let (image, size) = self
            .gpu
            .get(data)
            .ok_or_else(|| RasterError::Unsupported("an image not uploaded".into()))?;
        let k = key(data);
        if let Some(s) = self.index.get(&k) {
            return Ok((*s, size));
        }
        let s = u32::try_from(self.table.len())
            .map_err(|_| RasterError::Unsupported("too many images in one frame".into()))?;
        self.table.push(image);
        self.index.insert(k, s);
        Ok((s, size))
    }

    /// The slot texture `id`'s frame is drawn from this frame, the image's
    /// size, and what is drawn of it from its top left corner; or `None` if
    /// it has none on the device.
    pub(crate) fn texture_slot(
        &mut self,
        id: i64,
    ) -> Result<Option<(u32, Extent2D, Extent2D)>, RasterError> {
        let Some((image, size, visible)) = self.gpu.textures.get(&id).and_then(Texture::shown)
        else {
            return Ok(None);
        };
        if let Some(s) = self.textures.get(&id) {
            return Ok(Some((*s, size, visible)));
        }
        let s = u32::try_from(self.table.len())
            .map_err(|_| RasterError::Unsupported("too many images in one frame".into()))?;
        self.table.push(image);
        self.textures.insert(id, s);
        Ok(Some((s, size, visible)))
    }
}

/// `frame`'s buffer imported as an image of `size` in `format`.
///
/// Where emblema imports dma-bufs: Linux and Android, the targets its facade
/// turns `emblema-hal/dma-buf` on for. `unix` would be wrong -- it holds on
/// macOS, where there is no dma-buf.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn import_dma_buf(
    ctx: &mut Context,
    frame: fl_ui::texture::DmaBufFrame,
    size: Extent2D,
    format: PixelFormat,
) -> Result<Image, RasterError> {
    let desc = emblema::ExternalImageDesc {
        planes: frame
            .planes
            .into_iter()
            .map(|p| emblema::DmaBufPlane {
                fd: p.fd,
                offset: p.offset,
                stride: p.pitch,
            })
            .collect(),
        fourcc: emblema::Fourcc(frame.fourcc),
        modifier: emblema::Modifier(frame.modifier),
    };
    ctx.import_image(desc, size, format).map_err(Into::into)
}

/// Elsewhere a dma-buf frame is refused, its planes closed as it drops: the
/// texture keeps what it showed, as for a buffer the device will not import.
/// macOS reaches this; off Unix the whole dma-buf path is gone, so `frame`'s
/// type -- which holds owned fds -- is not even named there.
#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
fn import_dma_buf(
    _ctx: &mut Context,
    _frame: fl_ui::texture::DmaBufFrame,
    _size: Extent2D,
    _format: PixelFormat,
) -> Result<Image, RasterError> {
    Err(RasterError::Unsupported(
        "a dma-buf texture off Linux and Android".into(),
    ))
}

// The one test here imports dma-bufs a Vulkan producer exported. The two
// conditions are separate attributes: clippy takes a module for tests, and
// allows them `unwrap`, only by a `#[cfg(test)]` of its own.
#[cfg(test)]
#[cfg(any(target_os = "linux", target_os = "android"))]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    use emblema::vulkan::{DevicePreference, VulkanContext, VulkanTexture};

    const SIZE: u32 = 16;

    /// A producer's buffer: exported once, its planes kept open, and handed
    /// over as a frame again and again, as a pool's buffers are.
    struct Buffer {
        texture: VulkanTexture,
        planes: Vec<emblema::DmaBufPlane>,
        modifier: u64,
    }

    impl Buffer {
        /// A frame in this buffer, as `fl_ui::texture` takes one: the
        /// planes duplicated, the buffer known by its first plane's inode.
        fn frame(&self) -> fl_ui::texture::DmaBufFrame {
            let planes: Vec<_> = self
                .planes
                .iter()
                .map(|p| fl_ui::texture::DmaBufPlane {
                    fd: p.fd.try_clone().unwrap(),
                    offset: p.offset,
                    pitch: p.stride,
                })
                .collect();
            let stat = std::fs::File::from(planes[0].fd.try_clone().unwrap())
                .metadata()
                .unwrap();
            fl_ui::texture::DmaBufFrame {
                width: SIZE,
                height: SIZE,
                visible_width: SIZE,
                visible_height: SIZE,
                fourcc: emblema::Fourcc::ARGB8888.0,
                modifier: self.modifier,
                key: fl_ui::texture::BufferKey {
                    dev: stat.dev(),
                    ino: stat.ino(),
                    fourcc: emblema::Fourcc::ARGB8888.0,
                    modifier: self.modifier,
                    size: (SIZE, SIZE),
                    layout: planes.iter().map(|p| (p.offset, p.pitch)).collect(),
                },
                planes,
            }
        }

        fn ino(&self) -> u64 {
            std::fs::File::from(self.planes[0].fd.try_clone().unwrap())
                .metadata()
                .unwrap()
                .ino()
        }
    }

    /// The buffers texture `id` keeps imported, least recently shown first.
    fn imported(images: &GpuImages, id: i64) -> Vec<u64> {
        match images.textures.get(&id) {
            Some(Texture::Imported { imports, .. }) => imports.iter().map(|i| i.key.ino).collect(),
            _ => Vec::new(),
        }
    }

    /// A producer cycling through more buffers than a texture keeps: each
    /// new one imported, the least recently shown going past four once the
    /// frames are settled, a buffer shown again kept and made the newest,
    /// and one evicted imported again when it comes back. Unregistering
    /// destroys what is left.
    #[test]
    #[ignore = "app lane: needs a Vulkan driver that exports dma-bufs"]
    fn a_dma_buf_texture_keeps_the_four_buffers_shown_last() {
        let mut producer = match VulkanContext::new(DevicePreference::Auto) {
            Ok(p) if p.capabilities().dma_buf.can_allocate_scanout() => p,
            Ok(_) => {
                eprintln!("skipping: this device exports no dma-buf");
                return;
            }
            Err(e) => {
                eprintln!("skipping: no Vulkan device to produce with ({e})");
                return;
            }
        };
        let mut ctx = Context::new(emblema::BackendPreference::Vulkan).unwrap();
        let buffers: Vec<Buffer> = (0..6)
            .map(|_| {
                let texture = producer
                    .create_exportable_texture(
                        Extent2D::new(SIZE, SIZE),
                        PixelFormat::Bgra8Unorm,
                        &[emblema::Modifier::LINEAR],
                    )
                    .unwrap();
                let desc = producer.export_texture(&texture).unwrap();
                Buffer {
                    texture,
                    planes: desc.planes,
                    modifier: desc.modifier.0,
                }
            })
            .collect();
        let ino: Vec<u64> = buffers.iter().map(Buffer::ino).collect();

        let mut images = GpuImages::default();
        let mut settled = 0;
        let mut show = |images: &mut GpuImages, ctx: &mut Context, b: &Buffer| {
            images
                .show_dma_buf(ctx, 7, b.frame(), &mut |_| {
                    settled += 1;
                    Ok(())
                })
                .unwrap()
                .unwrap();
        };

        for b in &buffers[..4] {
            show(&mut images, &mut ctx, b);
        }
        assert_eq!(imported(&images, 7), ino[..4]);

        // Shown again: no new import, and it is the newest.
        show(&mut images, &mut ctx, &buffers[0]);
        assert_eq!(imported(&images, 7), [ino[1], ino[2], ino[3], ino[0]]);

        // A fifth buffer: the least recently shown, 1, goes, not 0.
        show(&mut images, &mut ctx, &buffers[4]);
        assert_eq!(imported(&images, 7), [ino[2], ino[3], ino[0], ino[4]]);
        show(&mut images, &mut ctx, &buffers[5]);
        assert_eq!(imported(&images, 7), [ino[3], ino[0], ino[4], ino[5]]);

        // Back again after its eviction: imported anew, 3 going.
        show(&mut images, &mut ctx, &buffers[1]);
        assert_eq!(imported(&images, 7), [ino[0], ino[4], ino[5], ino[1]]);
        assert_eq!(settled, 3, "once before each eviction, and only then");

        // What is drawn is the newest.
        let mut slots = Slots::new(&images);
        let (slot, size, visible) = slots.texture_slot(7).unwrap().unwrap();
        assert_eq!(
            (slot, size, visible),
            (0, Extent2D::new(SIZE, SIZE), Extent2D::new(SIZE, SIZE))
        );
        drop(slots);

        images.remove_texture(&mut ctx, 7);
        assert!(imported(&images, 7).is_empty());
        assert!(!images.has_texture(7));
        for b in buffers {
            producer.destroy_texture(b.texture);
        }
    }
}

/// What a fragment program is drawn as: a paint's shader, or
/// `ImageFilter.shader`, which is built apart ([`FragmentProgram::filter`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Use {
    Paint,
    Filter,
}

impl Use {
    fn effect(self, program: &FragmentProgram) -> &Result<Effect, String> {
        match self {
            Use::Paint => &program.effect,
            Use::Filter => &program.filter,
        }
    }
}
