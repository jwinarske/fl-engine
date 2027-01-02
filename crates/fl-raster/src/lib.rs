//! The raster side (brief M2 §4, §5): a dart:ui [`Scene`] replayed into one
//! emblema `Canvas` and drawn.
//!
//! The layer tree is flattened as it is walked: a transform or offset layer
//! is `save` plus `concat`/`translate`, a clip layer `save` plus a clip, an
//! opacity layer a `save_layer`, a picture is replayed in place under its
//! offset, and `pop` is `restore`.
//!
//! What emblema cannot yet be asked to draw faithfully is an error, not an
//! approximation: a paint with a color space, shader or filter not mapped
//! here fails the frame and names what it was. Pixels that are quietly wrong
//! are the failure goldens exist to catch, and they would catch it late.

use std::cell::OnceCell;
use std::collections::{HashSet, VecDeque};
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use emblema::{
    Affine2, BackendPreference, BlendMode, Canvas, Color, ColorFilter, Context, Extent2D, FillRule,
    HeldBlocks, Layer, LineCap, LineJoin, MaskBlurStyle, MaterialVariant, MemoryBlocks,
    Paint as EPaint, PathBuilder, PixelFormat, Rect, RoundingRadii, Sampling, ShaderVariant,
    SourceRect, Sprite, StrokeStyle, Style as EStyle, Surface, TileMode, Vec2,
};
use emblema::{ImageFilter, Transform2D, VertexMode, Vertices};
use fl_ui::{
    Cap, Clip, ClipOp, Draw, FillType, ImageData, ImageShader, Join, LayerOp, Paint, Picture,
    RRect, Scene, Seg, Shader, Snapshot, Style, TexelFormat,
};

mod builds;
pub mod compiled;
mod damage;
mod glyphs;
mod gpu;
mod gradients;
mod images;
pub mod memory;
#[cfg(any(feature = "scanout", feature = "window"))]
mod repaint;
#[cfg(feature = "scanout")]
pub mod scanout;
#[cfg(feature = "window")]
pub mod window;

pub use glyphs::Glyphs;
pub use gpu::note_pipelines as note_gpu_pipelines;
pub use images::GpuImages;
use images::{GlyphPass, Slots, Use};

/// Why a frame was not drawn.
#[derive(Debug)]
pub enum RasterError {
    Emblema(emblema::Error),
    /// Something the scene asks for that is not mapped to emblema yet.
    Unsupported(String),
    Png(String),
}

impl std::fmt::Display for RasterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RasterError::Emblema(e) => write!(f, "emblema: {e}"),
            RasterError::Unsupported(what) => write!(f, "not drawn yet: {what}"),
            RasterError::Png(e) => write!(f, "png: {e}"),
        }
    }
}

impl std::error::Error for RasterError {}

impl From<emblema::Error> for RasterError {
    fn from(e: emblema::Error) -> Self {
        RasterError::Emblema(e)
    }
}

/// The device and what lives on it across frames: images and the glyph
/// atlas. Shared by both targets; what differs is where a frame goes.
struct Device {
    ctx: Context,
    images: GpuImages,
    glyphs: Glyphs,
    /// What Flutter GPU has made.
    gpu: gpu::Resources,
    width: u32,
    height: u32,
    stages: Stages,
    /// The file its pipelines are kept in between runs, if any.
    compiled: Option<compiled::Compiled>,
    /// This app's line in the file of what apps have needed, if one is kept.
    memory: Option<memory::Record>,
    /// The size of the block its own memory is taken in, and whether a run
    /// before kept what this app needed.
    block: u64,
    memory_remembered: bool,
    /// The memory blocks held for what a run before needed, how long
    /// making them took, and how many are to be ([`Device::hold_blocks`]).
    held: (HeldBlocks, Duration),
    to_hold: HeldBlocks,
    /// Whether a frame of this run has clipped to more than a rectangle:
    /// what the stencil buffer is made for.
    clipped: bool,
}

/// The blocks a device takes its memory in: [`DEVICE_BLOCK`] for what only
/// the device reads and [`HOST_BLOCK`] for what the host writes through,
/// whatever the target's size and whatever the app.
///
/// emblema makes every block of a kind the one size, so what a device holds
/// from the driver is what is in use and, of each kind, up to a block more:
/// a large block is memory held for nothing, and a second one doubles it.
/// The block was sized by the target, twelve of its RGBA frames, and from
/// an app's second run by what it had needed (#341). On a Fire Max 11 at
/// 2000x1200, whose driver has one kind of memory, that held 224 MiB for
/// the gallery's 101 in use, 768 for Wonderous's 334 and 488 for
/// flutter_scene's Car's 250; in blocks of 16 MiB, 103, 323 to 348 and 262.
/// On a Pi 4 at 800x480, 144 for Car's 83, and 89.
///
/// A small block costs a block made in more frames, which on a driver that
/// backs a block with pages as it is made is time in that frame: on the
/// Pi 4, Wonderous's longest draw was 15 ms with a block that held the app
/// and is 37 to 40 with these, a few times as it loads, and 57 to 59 in
/// blocks of 32, a larger block taking longer to make. Medians and frame
/// counts were the same at every size on both boards. An image of more
/// than half a block has an allocation of its own (emblema), at 16 MiB a
/// 2000x1200 RGBA image and, from about 1024x600 at four samples, the
/// pass's multisample and stencil buffers: made as the image is, so the
/// first frame that clips pays for the stencil buffer where the driver
/// backs it at once. Not measured above 800x480 on such a driver.
///
/// A driver with one kind of memory, all of it mapped by the host (V3D's,
/// on a Pi; Mali's on that tablet), has no block of the first kind, and
/// emblema makes every block there the larger of the two.
fn memory_blocks() -> MemoryBlocks {
    MemoryBlocks {
        device: DEVICE_BLOCK,
        host: HOST_BLOCK,
    }
}

/// Whether an app that needed `remembered` at the most in a run before,
/// and `clipped` in one or did not, has the pass's buffers made ahead of a
/// frame.
fn pass_buffers_ahead_for(remembered: Option<u64>, clipped: bool) -> bool {
    clipped || remembered.is_some_and(|need| need > PASS_BUFFERS_NEED)
}

/// The device's block: what only the device reads, textures and the pass's
/// buffers among it ([`memory_blocks`]).
const DEVICE_BLOCK: u64 = 16 << 20;

/// The host's block: a frame's vertices and an upload's staging; an image
/// larger than that is staged in a block of its own.
const HOST_BLOCK: u64 = 8 << 20;

/// What an app allocated at the most in a run before, above which the
/// pass's buffers are made once it is first idle
/// ([`Device::make_pass_buffers`]): the largest block there was, which a
/// 3840x2160 target's two buffers of 127 MiB did not fit with what else
/// an app allocates.
const PASS_BUFFERS_NEED: u64 = 256 << 20;

/// A device's context being made on a thread of its own, for a target that
/// is not known of yet: a display's connector takes about as long to find
/// as the context to make, 105 ms and 74 to 100 on a Raspberry Pi 5, and
/// neither needs the other (#331). Given to
/// [`RasterThread::spawn_scanout`], which waits for it.
///
/// Begun only once the seat holds the cards
/// (`fl_platform_kms::Display::open_then`): a Vulkan driver that opens a
/// card nobody holds could become its master, and the seat then could
/// not. One that is dropped unused waits for its thread, so that no
/// driver is at work in a process that is leaving: an error that ends the
/// run meanwhile is told once the device is made.
#[cfg(feature = "scanout")]
pub struct DeviceAhead(Option<std::thread::JoinHandle<Result<Context, RasterError>>>);

#[cfg(feature = "scanout")]
impl DeviceAhead {
    /// Begins making the context. `None` if no thread could be started:
    /// the raster thread then makes it, as without this.
    pub fn begin() -> Option<DeviceAhead> {
        std::thread::Builder::new()
            .name("fl-device".into())
            .spawn(Device::context)
            .ok()
            .map(|thread| DeviceAhead(Some(thread)))
    }

    /// The context, waited for if it is not made yet.
    fn take(mut self) -> Result<Context, RasterError> {
        match self.0.take().map(std::thread::JoinHandle::join) {
            Some(Ok(made)) => made,
            _ => Err(RasterError::Unsupported(
                "the thread making the device ended early".into(),
            )),
        }
    }
}

#[cfg(feature = "scanout")]
impl Drop for DeviceAhead {
    fn drop(&mut self) {
        if let Some(thread) = self.0.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(feature = "scanout")]
impl std::fmt::Debug for DeviceAhead {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeviceAhead").finish_non_exhaustive()
    }
}

impl Device {
    /// The context every device draws with: Vulkan, with this crate's
    /// memory blocks.
    fn context() -> Result<Context, RasterError> {
        Ok(Context::with_memory(
            BackendPreference::Vulkan,
            memory_blocks(),
        )?)
    }

    /// A device for a target of `width` by `height`. The size is what its
    /// line in the file of what apps have needed is found by ([`memory`]);
    /// the target's own is set by whoever makes it.
    fn new(width: u32, height: u32, memory: Option<memory::Kept>) -> Result<Device, RasterError> {
        Device::with_context(Device::context()?, width, height, memory)
    }

    /// [`Device::new`] with a context made already ([`DeviceAhead`]).
    fn with_context(
        ctx: Context,
        width: u32,
        height: u32,
        memory: Option<memory::Kept>,
    ) -> Result<Device, RasterError> {
        let memory = memory.map(|kept| {
            // Before there is a device to ask: a run that names no count
            // has the default's line, whatever its driver takes for the
            // default ([`default_samples`]). On Mesa's pvr that is the
            // line of a run at one sample, and a run asked for four there
            // shares it.
            let samples = requested_samples().unwrap_or(CANVAS_SAMPLES);
            let key = memory::key_at_samples(kept.key, samples);
            memory::Record::load(memory::Kept { key, ..kept }, width, height)
        });
        let blocks = memory_blocks();
        // As a run before found this app's images drawn (#344).
        let mut images = GpuImages::default();
        images.chains_on_demand(memory.as_ref().is_some_and(memory::Record::plain_images));
        Ok(Device {
            compiled: None,
            block: blocks.device,
            memory_remembered: memory.as_ref().is_some_and(|m| m.remembered().is_some()),
            to_hold: memory
                .as_ref()
                .map_or_else(HeldBlocks::default, memory::Record::blocks_to_hold),
            held: Default::default(),
            memory,
            ctx,
            images,
            glyphs: Glyphs::default(),
            gpu: gpu::Resources::default(),
            width: 0,
            height: 0,
            stages: Stages::default(),
            clipped: false,
        })
    }

    /// Whether a run of this app before used more memory blocks at once than
    /// there are sure to be yet.
    fn blocks_due(&self) -> bool {
        self.held.0.device < self.to_hold.device || self.held.0.host < self.to_hold.host
    }

    /// Has one more of the memory blocks a run of this app before used at
    /// once made now and kept, so that no later frame is the one that takes
    /// it from the driver: 5 ms a block on a Raspberry Pi 5 and about 17 on
    /// a Pi 4. Those in use are among them and not made again. One after
    /// each of the first frames, and once nothing is asked for a while
    /// ([`PASS_BUFFERS_IDLE`]) the rest, one a turn of the loop, so that a
    /// scene waits for no more than one. All of them before the first frame
    /// showed it 50 ms later on the Pi 5 and 80 on the Pi 4.
    ///
    /// Not put off where a scene is waiting already: an app the device is
    /// slow for always has one, and would never have them.
    ///
    /// Where the driver has no memory for one no more are asked for, which
    /// is no error: a frame makes the block it needs, as without this, and
    /// a lost device is told of by what is drawn next.
    fn hold_blocks(&mut self) {
        let before = self.ctx.memory_blocks();
        while self.blocks_due() {
            let (held, took) = self.held;
            // One more than was asked for, not than there are: where the
            // device has one kind of memory a block in use counts for both,
            // and one more of a kind than there are can be several to make.
            let mut wanted = held;
            if held.device < self.to_hold.device {
                wanted.device += 1;
            } else {
                wanted.host += 1;
            }
            let begun = Instant::now();
            let now = self.ctx.hold_memory_blocks(wanted).ok().flatten();
            let now = now.unwrap_or(held);
            self.held = (now, took + begun.elapsed());
            if now != wanted {
                self.to_hold = now;
            }
            // That one was there already, and took no time, or it was made.
            if self.ctx.memory_blocks() != before {
                break;
            }
        }
    }

    fn upload(&mut self, image: &Arc<ImageData>) -> Result<(), RasterError> {
        self.images.upload(&mut self.ctx, image)
    }

    /// Gives back the upload buffers emblema keeps between submissions and
    /// the one it keeps for the next picture read back, and says how many
    /// bytes they were. The pass's multisample and
    /// stencil buffers stay, which are made ahead on purpose. What the
    /// device has finished is let go of first: a buffer is kept only once
    /// its submission is, and nothing else asks while nothing is drawn.
    /// Not while Flutter GPU is waited on: that would wait for it too. Nor
    /// for a picture still being read back ([`GpuImages::reading`]): nothing
    /// is given back until it is taken.
    fn release_upload_buffers(&mut self) -> u64 {
        self.release_kept(|vk| vk.release_upload_buffers()).0
    }

    /// [`Self::release_upload_buffers`], but for the one kept for the next
    /// picture read back, which emblema keeps for ten seconds after the
    /// last: an app that shows a still picture may export one every few
    /// seconds, and each would make it again. And how long until this can
    /// give that one back too, if it is still kept.
    fn release_idle_buffers(&mut self) -> (u64, Option<Duration>) {
        let (given, left) = self.release_kept(|vk| vk.release_idle_buffers());
        (given, left.flatten())
    }

    /// Has `release` give back what it does of the kept buffers: their bytes,
    /// and what it answered. Not asked while a picture is read back, or
    /// where none are kept.
    fn release_kept<R>(
        &mut self,
        release: impl FnOnce(&mut emblema::vulkan::VulkanContext) -> R,
    ) -> (u64, Option<R>) {
        if self.images.reading() || !matches!(self.ctx, Context::Vulkan(_)) {
            return (0, None);
        }
        // Through the images' own count of what is recorded, which is none
        // by now, so that one lost is known of.
        let _ = self.images.finish(&mut self.ctx);
        #[allow(unreachable_patterns)]
        match &mut self.ctx {
            Context::Vulkan(vk) => {
                let kept = |vk: &emblema::vulkan::VulkanContext| {
                    vk.kept_upload_bytes() + vk.kept_readback_bytes()
                };
                let before = kept(vk);
                let answer = release(vk);
                (before.saturating_sub(kept(vk)), Some(answer))
            }
            _ => (0, None),
        }
    }

    /// Memory is short: what can be made again is let go of. The glyph
    /// cache keeps what the last frame drew ([`Glyphs::trim`]), the fills
    /// kept across frames are forgotten, and the buffers emblema keeps for
    /// the next upload and readback are given back, their bytes returned, and
    /// those a frame is multisampled and clipped in, which the next whole
    /// frame makes again. The memory blocks held for what a run before
    /// needed ([`Device::hold_blocks`]) are held no longer. The
    /// images an application holds stay, being its own to let go of, as do
    /// the pipelines, which cost a stall to make again. Between frames.
    ///
    /// `settled` says no frame is still being drawn: without it no image
    /// one may sample is destroyed ([`Glyphs::trim`]). The upload buffers
    /// stay while Flutter GPU is waited on, an upload is recorded or a
    /// picture is read back, as giving them back would wait for those; the
    /// thread gives them back when it is next idle.
    fn trim(&mut self, settled: bool) -> u64 {
        self.glyphs.trim(&mut self.ctx, settled);
        self.images.trim_fills();
        // Each goes once nothing is in it, and no more are made.
        self.to_hold = HeldBlocks::default();
        self.held.0 = HeldBlocks::default();
        let _ = self.ctx.hold_memory_blocks(HeldBlocks::default());
        let given = if self.gpu.pending() || self.images.recorded() {
            0
        } else {
            self.release_upload_buffers()
        };
        given + self.release_pass_buffers()
    }

    /// Gives back what emblema keeps to multisample and clip frames in, held
    /// for a target or not. It waits for nothing: what a frame is still drawn
    /// through goes when that is done. The upload and readback buffers
    /// nothing uses go with them: their bytes.
    fn release_pass_buffers(&mut self) -> u64 {
        match &mut self.ctx {
            Context::Vulkan(vk) => {
                let before = vk.kept_upload_bytes() + vk.kept_readback_bytes();
                vk.release_pass_buffers();
                before.saturating_sub(vk.kept_upload_bytes() + vk.kept_readback_bytes())
            }
            #[allow(unreachable_patterns)]
            _ => 0,
        }
    }

    /// Sends the uploads no frame has taken. What is lost is asked after by
    /// the raster loop ([`GpuImages::take_lost`]).
    fn finish_uploads(&mut self) {
        let _ = self.images.finish(&mut self.ctx);
    }

    /// Begins to read `image`'s texels back from the device: drawn first if
    /// it is a snapshot not drawn yet, uploaded if it is a decoded image not
    /// yet up. The copy is not waited for here, except a Flutter GPU
    /// texture's ([`images::Reading::finish`]). The caller waits for the target's frames first, so nothing here
    /// waits for one, and says whether that wait finished (`settled`): if it
    /// did not, nothing held for those frames is freed here.
    ///
    /// Nor is `image` waited for where it is a snapshot to be drawn, of
    /// nothing but this device's own images ([`only_images`]): it goes to the
    /// device with the read, which is waited for elsewhere. The snapshots it
    /// draws, and uploads, are waited for, and with uploads the reads before.
    /// Where the device refuses the read and the drawing with it, it is drawn
    /// once more, waited for here, and read once more; not where that would
    /// upload anything, or the device is lost.
    fn begin_reading(
        &mut self,
        image: &Arc<ImageData>,
        format: PixelFormat,
        settled: bool,
    ) -> Result<images::Reading, RasterError> {
        let Device {
            ctx,
            images,
            glyphs,
            gpu,
            ..
        } = self;
        // A Flutter GPU texture is read as that: it is no image of the
        // renderer's to read.
        if let Some(texture) = image.texture() {
            return gpu
                .read(ctx, texture.id(), texture.format())
                .map(|(texels, layout)| images::Reading::here(texels, layout))
                .map_err(RasterError::Unsupported);
        }
        let finished = if settled { images.settled_through() } else { 0 };
        let settle: &mut Settle<'_> = &mut |_| {
            if settled {
                Ok(())
            } else {
                Err(RasterError::Unsupported(
                    "frames still drawing hold too many images to read one back".into(),
                ))
            }
        };
        let found = [Arc::clone(image)];
        let put_off = images.chains_put_off();
        let unsent = draw_snapshots(
            ctx, images, glyphs, gpu, format, &found, finished, false, settle,
        )?;
        images.upload(ctx, image)?;
        let before = images::submissions(ctx);
        let why = match (images.read(ctx, image), &unsent) {
            (Err(why), Some(_))
                if !matches!(why, RasterError::Emblema(emblema::Error::DeviceLost)) =>
            {
                why
            }
            (read, _) => return read,
        };
        // The drawing goes now, before a frame can take it along that
        // nothing here waits for, or was lost with the read's own
        // submission. emblema does not say which: a submission that the read
        // made is one that took it.
        let took = images::submissions(ctx) > before;
        let sent = images::finish(ctx);
        // Whichever wait found it.
        if ctx.is_lost() {
            return Err(emblema::Error::DeviceLost.into());
        }
        let lost = took || sent.is_err() || images::submissions(ctx) == before;
        let Some(scene) = unsent.filter(|_| lost) else {
            return Err(why);
        };
        images.discard(image);
        // Drawn again as it was: what it draws is as it was before the
        // drawing that was lost, and no upload went with that (emblema #650).
        // Waited for, so that no other read can lose it. Not where it would
        // upload again, the glyphs past the atlas or a mip chain that was put
        // off: an upload lost ends the run, and this device has just refused
        // one submission.
        let drawn = if glyphs.overflow_pages() > 0 || images.chains_put_off() > put_off {
            Err(RasterError::Unsupported(
                "it would have to upload again".into(),
            ))
        } else {
            draw_again(
                ctx, images, glyphs, gpu, format, image, &scene, finished, settle,
            )
        };
        match drawn {
            Ok((again, format, bytes)) => {
                eprintln!(
                    "fl-raster: a {}x{} snapshot was lost with its read and is drawn again: {why}",
                    image.width, image.height
                );
                images.insert_drawn(image, again, format, bytes);
            }
            Err(e) => {
                eprintln!(
                    "fl-raster: a {}x{} snapshot was lost with its read and draws as nothing: \
                     {why}; not drawn again: {e}",
                    image.width, image.height
                );
                images.insert_failed(ctx, image)?;
                return Err(why);
            }
        }
        images.read(ctx, image)
    }

    /// [`Self::begin_reading`], waited for.
    #[cfg(test)]
    fn read_back(
        &mut self,
        image: &Arc<ImageData>,
        format: PixelFormat,
        settled: bool,
    ) -> Result<(Vec<u8>, fl_ui::Texels), RasterError> {
        self.begin_reading(image, format, settled)?.finish()
    }

    /// Whether the device is lost, a loss that another thread met in a read
    /// ([`images::Reading::finish`]) among them.
    fn is_lost(&mut self) -> bool {
        #[cfg(test)]
        if self.images.read_lost() && !self.ctx.is_lost() {
            self.ctx.mark_lost();
        }
        self.ctx.is_lost()
    }

    /// Destroys the images of external textures unregistered since the last
    /// frame and tells their producers; the frames drawing from them must be
    /// done first.
    fn release_textures(&mut self) {
        for g in fl_ui::texture::take_unregistered() {
            self.images.remove_texture(&mut self.ctx, g.id);
            g.complete();
        }
    }

    /// Takes the pipelines kept in `path` by a run before, and keeps this
    /// run's there.
    fn keep_pipelines(&mut self, path: PathBuf) {
        self.compiled = Some(compiled::Compiled::load(&mut self.ctx, path));
    }

    /// Whether a pipeline has been built that the file has not got.
    fn pipelines_stale(&self) -> bool {
        self.compiled.as_ref().is_some_and(|c| c.stale(&self.ctx))
    }

    fn save_pipelines(&mut self) {
        if let Some(compiled) = &mut self.compiled {
            compiled.save(&self.ctx);
        }
    }

    /// Whether more memory has been allocated at once than the file says
    /// this app needs.
    fn memory_stale(&self) -> bool {
        self.memory.as_ref().is_some_and(|m| {
            m.more_blocks(memory::blocks(&self.ctx))
                || m.stale(
                    memory::need(&self.ctx, HOST_BLOCK),
                    self.clipped,
                    self.images.chains_learned(),
                )
        })
    }

    /// Writes what this run has needed; `done` says it is over, and the
    /// blocks it had may then be fewer than the file says.
    fn save_memory(&mut self, done: bool) {
        if let Some(memory) = &mut self.memory {
            memory.note_blocks(memory::blocks(&self.ctx), done);
            memory.save(
                memory::need(&self.ctx, HOST_BLOCK),
                self.clipped,
                self.images.chains_learned(),
            );
        }
    }

    /// Whether a frame of this app clipped in a run before, or what it
    /// needed then is more than [`PASS_BUFFERS_NEED`], so that the pass's
    /// buffers are made once the app is first idle
    /// ([`Device::make_pass_buffers`]).
    fn needs_pass_buffers_ahead(&self) -> bool {
        let memory = self.memory.as_ref();
        pass_buffers_ahead_for(
            memory.and_then(memory::Record::remembered),
            memory.is_some_and(memory::Record::clipped),
        )
    }

    /// Notes whether `recording`, a frame's, needs the stencil buffer
    /// [`Device::make_pass_buffers`] makes: one of the target's size at
    /// `samples`, the canvas's ([`canvas_samples`]). A pass of the frame's
    /// size that clips to more than a rectangle and is multisampled does,
    /// the one that draws into the target or one a backdrop filter or a
    /// layer of the whole frame cut from it. A clip in a pass at one
    /// sample, text and images under a rounded clip, has a buffer of its
    /// own kind, and a smaller layer's is its own size: neither is made
    /// ahead.
    fn note_clip(clipped: &mut bool, recording: &emblema::Recording, samples: u32) {
        *clipped |= recording.passes.iter().any(|pass| {
            pass.extent == recording.extent
                && pass.descriptor.samples == samples
                && pass.batch.uses_stencil()
        });
    }

    /// [`Device::make_pass_buffers`] where it has something to make: not
    /// where a frame of this run has clipped already, and so has made the
    /// stencil buffer, unless the app needed more than
    /// [`PASS_BUFFERS_NEED`], whose multisample buffer may not be made yet.
    fn make_pass_buffers_due(&mut self, format: PixelFormat) -> Option<Duration> {
        let much = pass_buffers_ahead_for(
            self.memory.as_ref().and_then(memory::Record::remembered),
            false,
        );
        if self.clipped && !much {
            return None;
        }
        self.make_pass_buffers(format)
    }

    /// Makes the pass's multisample and stencil buffers, for a target of
    /// `format` at the device's size, before a frame needs them; at one
    /// sample ([`canvas_samples`]) the stencil buffer alone. Each is the
    /// target's size at the canvas's samples, at four 127 MiB apiece at
    /// 3840x2160, each an allocation of its own, and emblema makes them in
    /// the first frame that draws, the stencil buffer in the first that
    /// clips. The frame that makes one pays for it: on a Pi 5 at that size,
    /// 78 ms for the `counter`'s first hover, two blanks at 30 Hz, and at
    /// 1280x1440 8.8 ms to hand to the GPU where it takes under 3. So for an app whose frames
    /// clipped in a run before, or that needed much in one
    /// ([`PASS_BUFFERS_NEED`]), made
    /// here, once the app's first frame is drawn and nothing is asked for a
    /// while ([`PASS_BUFFERS_IDLE`]), and emblema keeps them for the frames
    /// after. Not before the first frame: the app's first scene is waiting
    /// by then, and would wait for this.
    ///
    /// They are made by drawing a clip and an antialiased path, which is
    /// what multisamples a pass, into a surface of the target's size and
    /// format, which emblema keeps them by, and the surface is given back.
    /// The surface counts toward the most allocated at once, so the figure
    /// kept for the app rises by a frame. A scene sent while this is done
    /// waits for it, once. An app with no clip at all has the stencil
    /// buffer for nothing only where it needed more than
    /// [`PASS_BUFFERS_NEED`], a display 4K or larger or that much in
    /// images; any other comes here because a frame of a run before
    /// clipped ([`Device::note_clip`]), and a run that then does not clip
    /// holds the buffer unused. Where frames may be drawn in part the target
    /// holds them ([`repaint::Repaint::on`]). Elsewhere emblema keeps two such
    /// buffers that nothing is using, the least lately used freed for a
    /// third, so clipped layers of two other sizes drawn first take this
    /// one's place, and the frame that clips makes it again. On a window the
    /// pipelines built ahead come first ([`BuildAhead`]), so it is made
    /// later there than on a display. How long it took, or
    /// `None` where it failed, which is not an error: the frame that needs
    /// them makes them.
    fn make_pass_buffers(&mut self, format: PixelFormat) -> Option<Duration> {
        let begun = Instant::now();
        let extent = Extent2D::new(self.width, self.height);
        let mut canvas = Canvas::new(extent).with_samples(canvas_samples(&self.ctx));
        canvas.clear(Color::TRANSPARENT);
        // An empty rectangle taken out: no scissor can say that, so it is
        // written to the stencil, and it leaves everything drawn. Then a
        // path antialiased, which is what multisamples a pass: a pass of
        // solid rectangles and nothing else is drawn at one sample, and its
        // buffers are not the frame's.
        canvas.clip_out_rect(Rect::new(0.0, 0.0, 0.0, 0.0)).ok()?;
        let mut triangle = PathBuilder::new();
        triangle
            .move_to(Vec2::new(0.0, 0.0))
            .line_to(Vec2::new(2.0, 0.0))
            .line_to(Vec2::new(0.0, 2.0))
            .close();
        canvas
            .draw_path(&triangle.build(), &EPaint::fill(Color::WHITE))
            .ok()?;
        let recording = canvas.finish();
        let mut surface = self.ctx.create_surface(extent, format).ok()?;
        builds::missing(&mut self.ctx, format, &recording);
        let drawn = self.ctx.draw(&mut surface, &recording);
        self.ctx.destroy_surface(surface);
        drawn.ok().map(|()| begun.elapsed())
    }

    /// Builds one of the pipelines most apps' first pages draw with, or for
    /// gradients the two, for a target of `format`: step `at` of
    /// [`ahead_steps`]. How long it took, or
    /// `None` where there is no such step or it failed, which is not an
    /// error: a frame builds what it needs.
    fn build_ahead(&mut self, format: PixelFormat, at: usize) -> Option<Duration> {
        let begun = Instant::now();
        let samples = canvas_samples(&self.ctx);
        let (format, step) = ahead_steps(format, samples).nth(at)?;
        let built = match step {
            Ahead::One(shader, samples, clipped) => self
                .ctx
                .prepare_variant_at(format, samples, clipped, shader),
            Ahead::Masks => self.ctx.prepare_pipelines(format, samples),
        };
        built.ok().map(|()| begun.elapsed())
    }

    /// emblema frees nothing on drop; images go before their context.
    fn clear(&mut self) {
        self.images.clear(&mut self.ctx);
        self.glyphs.clear(&mut self.ctx);
        self.gpu.clear(&mut self.ctx);
    }
}

/// How long the raster thread has nothing to draw before it writes the
/// pipelines built since the file was.
const PIPELINES_SETTLE: Duration = Duration::from_secs(1);

/// How long uploads wait for a frame to take them to the device before they
/// are sent on their own, which frees the copies they are sent from.
const UPLOADS_IDLE: Duration = Duration::from_millis(100);

/// How long uploads may take between two frames where the next one waits,
/// what they took before it came included. The rest wait for that frame
/// ([`UploadTurns`]).
const UPLOADS_A_FRAME: Duration = Duration::from_millis(2);

/// What images may hold in host memory waiting for frames to go first. Past
/// it they are uploaded at once, which holds up the frames and so what
/// decodes more of them.
const MAX_PUT_OFF_BYTES: u64 = 64 << 20;

/// How long the picture on the screen stands for scenes the same as it
/// before one is drawn all the same. Some things come only with a frame: a
/// display that was not back when its session was is tried again, a window
/// takes what its system said of it, images let go of are destroyed, and the
/// frame clock hears when a blank was. Each frame did them while every frame
/// was drawn; one a second still does, for a sixtieth of what is saved.
const SAME_FOR: Duration = Duration::from_secs(1);

/// How long the raster thread has nothing to do before it gives back the
/// upload buffers emblema keeps for the next upload, up to 32 MiB of host
/// memory, or 96 where frames draw with that much; the one kept for the next
/// picture read back goes later, by a time of emblema's
/// ([`Device::release_idle_buffers`]). emblema lets go of an
/// upload buffer that 16 submissions have finished without, which an app
/// that loads a large image and then stays still never reaches (#352). Long
/// enough that a page still loading its images
/// keeps them, and no shorter than [`PIPELINES_SETTLE`], which comes first.
const UPLOAD_BUFFERS_IDLE: Duration = Duration::from_secs(1);

/// How many times in one idle spell the kept upload buffers are given
/// back: again while a frame the device had not finished may still hold
/// one. A frame is finished in milliseconds, so the second is the last in
/// practice; the bound is for a device that has stopped.
const UPLOAD_BUFFERS_TRIES: u32 = 4;

/// How long the end of a run waits for the device to finish what Flutter
/// GPU gave it, so that what was held behind it is carried out and what
/// the application let go of is seen to be gone.
const GPU_SETTLE: Duration = Duration::from_secs(10);

/// How long the raster thread has nothing to draw, after the first frame,
/// before it makes the pass's buffers ([`Device::make_pass_buffers`]). Long
/// enough for an app's opening frames to have stopped, short enough to be
/// done before anyone points at it.
const PASS_BUFFERS_IDLE: Duration = Duration::from_millis(100);

/// A step of what is built before a frame needs it ([`Device::build_ahead`]).
#[derive(Debug, Clone, Copy)]
enum Ahead {
    /// A shader's pipeline at a sample count, with a clip or without.
    One(ShaderVariant, u32, bool),
    /// The four that draw a clip's mask, which emblema builds together.
    Masks,
}

/// What [`Offscreen::prepare`] builds for draws the shader blends, each a kind
/// of fill and the one mode a pipeline has. Of 18 Rive files four draw so, by
/// the first five modes, all with one color or a gradient. Wonderous' source
/// has layers in `ColorBurn` and `Luminosity` and a gradient in the first.
/// `Multiply` was in none of them and is there for being common in design
/// tools. Where the blend unit gets factors that mix wrong (`mixed`,
/// [`emblema::Capabilities::mixed_blend_factors`]) the shader blends by a few
/// plain modes too, `SrcATop` among them, and those are built as well.
///
/// Every mode for each of six materials took a Raspberry Pi 5 8.1 s with
/// nothing kept, and this list about 0.9.
fn blends_ahead(mixed: bool) -> Vec<(MaterialVariant, BlendMode)> {
    const FILLS: &[BlendMode] = &[
        BlendMode::Screen,
        BlendMode::Overlay,
        BlendMode::Lighten,
        BlendMode::HardLight,
        BlendMode::SoftLight,
        BlendMode::ColorBurn,
        BlendMode::Multiply,
    ];
    const LAYERS: &[BlendMode] = &[
        BlendMode::ColorBurn,
        BlendMode::Luminosity,
        BlendMode::Multiply,
    ];
    let plain = BlendMode::PORTER_DUFF
        .iter()
        .filter(|mode| !mixed && mode.mixes_factors());
    [
        (MaterialVariant::OneColor, FILLS),
        (MaterialVariant::Gradient, FILLS),
        (MaterialVariant::PlainImage, LAYERS),
    ]
    .into_iter()
    .flat_map(|(material, modes)| {
        modes
            .iter()
            .chain(plain.clone())
            .map(move |m| (material, *m))
    })
    .collect()
}

/// What is built ahead for a target of `format`, in order, each with the
/// format it is built for.
///
/// First what a frame draws with: rounded rectangles and shadows, layers and
/// images read plainly, those under a color filter, images read from their
/// mip chains, those under a color filter, gradients, then what the first
/// frame has most likely built, solid colors and text, and the four that
/// draw a clip's mask. emblema's `prepare_pipelines`, which builds those,
/// builds solid colors, text and gradients too, which are there by then.
///
/// Then what layers are drawn with, the application's and the one a frame
/// drawn in part is ([`repaint`]). They are of the frame's format, but for a
/// frame of ten bits ([`PixelFormat::intermediate`]), and there it is most of
/// the same again. And the gradients in them, which are dithered by where
/// they are on the frame wherever the layer starts. Last, as a frame has
/// layers less often, and a second slow step ends it all.
///
/// Each at the sample count of a frame and, for layers, at one.
fn ahead_steps(format: PixelFormat, samples: u32) -> impl Iterator<Item = (PixelFormat, Ahead)> {
    let shader = |material, filters| ShaderVariant {
        material,
        filters,
        ..ShaderVariant::CORE
    };
    let in_a_layer = |material| ShaderVariant {
        places_dither: true,
        ..shader(material, false)
    };
    let each = move |shaders: Vec<ShaderVariant>| {
        shaders.into_iter().flat_map(move |shader| {
            [samples, 1]
                .into_iter()
                .take(if samples > 1 { 2 } else { 1 })
                .flat_map(move |samples| {
                    [false, true].map(|clipped| Ahead::One(shader, samples, clipped))
                })
        })
    };
    let frames = each(vec![
        shader(MaterialVariant::Shape, false),
        shader(MaterialVariant::PlainImage, false),
        shader(MaterialVariant::PlainImage, true),
        shader(MaterialVariant::Image, false),
        shader(MaterialVariant::Image, true),
        shader(MaterialVariant::Gradient, false),
        ShaderVariant::ONE_COLOR,
        ShaderVariant::CORE,
    ])
    .chain([Ahead::Masks]);
    let layers = format.intermediate();
    let as_frames = (layers != format).then(|| {
        each(vec![
            ShaderVariant::ONE_COLOR,
            ShaderVariant::CORE,
            shader(MaterialVariant::Shape, false),
            shader(MaterialVariant::PlainImage, false),
            shader(MaterialVariant::Image, false),
            shader(MaterialVariant::Gradient, false),
        ])
        .chain([Ahead::Masks])
    });
    let gradients = each(vec![
        in_a_layer(MaterialVariant::Gradient),
        in_a_layer(MaterialVariant::Core),
    ]);
    frames.map(move |step| (format, step)).chain(
        as_frames
            .into_iter()
            .flatten()
            .chain(gradients)
            .map(move |step| (layers, step)),
    )
}

/// How long the raster thread has nothing to draw, after the first frame,
/// before it builds ahead: longer than between the frames of a film at 24 a
/// second, so not while something moves. It then goes on, a step at a time,
/// until there is work.
///
/// An app shows its first frame well before its first page, which then pays
/// for what it draws with. The first time Wonderous is run on a Snapdragon X
/// laptop, half a second with little to draw was followed by a frame of 80 ms,
/// nearly all of it spent on 6 pipelines, or of 140 with Microsoft's driver.
/// Run again, the driver has them, and a step takes no time.
const AHEAD_IDLE: Duration = Duration::from_millis(50);

/// A step that takes longer than this is a slow one, and the second is the
/// last: a frame asked for meanwhile waits for it, on a driver this slow for
/// what the app may never draw with. One alone says little of the driver: on
/// a Raspberry Pi 5 with nothing in its cache the slowest step, the 17th, takes
/// 250 ms, and the others 16 ms on average.
const AHEAD_SLOW: Duration = Duration::from_millis(250);

/// How far the raster thread has come with what it builds ahead.
#[derive(Debug, Default)]
struct BuildAhead {
    /// What the target draws into, which a pipeline is built for. A window
    /// that opens minimized learns it later, and then all is built for it.
    format: Option<PixelFormat>,
    /// The next of [`ahead_steps`], unless all are built, two were slow or
    /// one could not be built.
    next: Option<usize>,
    /// Whether one was slow ([`AHEAD_SLOW`]).
    slow: bool,
    /// Whether nothing has come since the last step.
    going: bool,
}

impl BuildAhead {
    /// The step to build for `format`, if nothing comes for the time given.
    fn due(&mut self, format: PixelFormat) -> Option<(usize, Duration)> {
        if self.format != Some(format) {
            *self = Self {
                format: Some(format),
                next: Some(0),
                slow: false,
                going: false,
            };
        }
        let idle = if self.going {
            Duration::ZERO
        } else {
            AHEAD_IDLE
        };
        self.next.map(|at| (at, idle))
    }

    /// Step `at` took this long, or could not be built. After a slow one it
    /// waits to be idle again, as after work.
    fn built(&mut self, at: usize, took: Option<Duration>) {
        let slow = took.is_some_and(|took| took > AHEAD_SLOW);
        self.going = !slow;
        self.next = took.filter(|_| !(slow && self.slow)).map(|_| at + 1);
        self.slow |= slow;
    }

    /// There is work, after which it waits again.
    fn interrupted(&mut self) {
        self.going = false;
    }
}

/// How many of the last frames a [`Stage`] remembers.
const STAGE_FRAMES: usize = 256;

/// How long the raster thread waits on a display's flip at a time, while it
/// waits for one before a frame ([`await_flip`]): between waits it carries
/// out Flutter GPU's commands sent meanwhile, so this is the longest one
/// waits for its turn.
const FLIP_SLICE: Duration = Duration::from_millis(1);

/// The same once the wait has been a second, the device being that far
/// behind.
const LONG_FLIP_SLICE: Duration = Duration::from_millis(10);

/// One part of a frame's time on the raster thread, over the last
/// 256 frames: a run's first frames, where the driver compiles
/// its shaders, are out of a long run's figures.
#[derive(Debug, Clone, Copy)]
pub struct Stage {
    us: [u32; STAGE_FRAMES],
    n: u64,
}

impl Default for Stage {
    fn default() -> Stage {
        Stage {
            us: [0; STAGE_FRAMES],
            n: 0,
        }
    }
}

impl Stage {
    fn add(&mut self, from: Instant) {
        self.put(u32::try_from(from.elapsed().as_micros()).unwrap_or(u32::MAX));
    }

    fn put(&mut self, us: u32) {
        // Bounded by the remainder, and `usize` holds it.
        let at = usize::try_from(self.n % STAGE_FRAMES as u64).unwrap_or(0);
        self.us[at] = us;
        self.n += 1;
    }

    fn kept(&self) -> &[u32] {
        let n = usize::try_from(self.n).map_or(STAGE_FRAMES, |n| n.min(STAGE_FRAMES));
        &self.us[..n]
    }

    /// The median of the frames remembered, in microseconds; 0 with none.
    pub fn median_us(&self) -> u32 {
        let mut us = self.kept().to_vec();
        us.sort_unstable();
        us.get(us.len() / 2).copied().unwrap_or(0)
    }

    /// The longest of the frames remembered, in microseconds.
    pub fn max_us(&self) -> u32 {
        self.kept().iter().copied().max().unwrap_or(0)
    }
}

/// Where the raster thread's frames spent their time.
#[derive(Debug, Default, Clone, Copy)]
pub struct Stages {
    /// From a scene's being submitted to the thread's taking it to draw:
    /// what it waited behind the one before. A frame begun only once the
    /// one before is taken waits for little (#327).
    pub queue: Stage,
    /// The scene walked into a recording: its glyphs found and rasterized,
    /// the atlas uploaded, its draws recorded.
    pub record: Stage,
    /// Waiting for a buffer to draw into: with a display, for the frame
    /// before to be shown. None offscreen.
    pub wait: Stage,
    /// The pipelines the frame lacks built, and the recording handed to the
    /// GPU. Offscreen its drawing is waited for here; a display's frame is
    /// drawn while the thread goes on.
    pub draw: Stage,
    /// With a display, waiting for the frame before to reach the screen,
    /// between this one's drawing and its commit (#202): Flutter GPU's
    /// commands are carried out meanwhile. None offscreen.
    pub flip: Stage,
    /// The frame handed on: committed to the display, or read back. A
    /// display that takes no fence with its commit has the drawing waited
    /// for here.
    pub show: Stage,
}

/// External textures (`fl_ui::texture`) before a scene is recorded: the
/// images of those unregistered are destroyed and their producers told; each
/// texture the scene shows, unless frozen, takes the frame its producer has
/// marked since the last: a pixel buffer written over its image after the
/// frames drawing from that, a dma-buf imported unless it was
/// before.
fn textures(
    ctx: &mut Context,
    images: &mut GpuImages,
    scene: &Scene,
    settle: &mut Settle<'_>,
) -> Result<(), RasterError> {
    if fl_ui::texture::any_unregistered() {
        // Before they are taken: they are still to be told if this fails.
        settle(ctx)?;
        for g in fl_ui::texture::take_unregistered() {
            images.remove_texture(ctx, g.id);
            g.complete();
        }
    }
    for op in &scene.ops {
        let LayerOp::AddTexture {
            width,
            height,
            id,
            freeze,
            ..
        } = op
        else {
            continue;
        };
        if *freeze && images.has_texture(*id) {
            continue;
        }
        let size = |v: f64| v.max(0.0).round() as usize;
        match fl_ui::texture::frame(*id, size(*width), size(*height)) {
            fl_ui::texture::Frame::Pixels {
                width,
                height,
                rgba,
            } => {
                let size = Extent2D::new(width, height);
                images.write_texture(ctx, *id, size, &rgba, settle)?;
            }
            // A dma-buf frame carries owned fds, so the variant stands on Unix
            // (fl-ui gates it); the import past Linux and Android refuses it.
            #[cfg(unix)]
            fl_ui::texture::Frame::DmaBuf(frame) => {
                // A buffer this device will not import is the producer's to
                // hear about, not the frame's: the texture keeps what it had.
                if let Err(e) = images.show_dma_buf(ctx, *id, frame, settle)? {
                    eprintln!("fl-raster: texture {id}: {e}");
                }
            }
            fl_ui::texture::Frame::Refused(why) => {
                eprintln!("fl-raster: texture {id}: {why}");
            }
            fl_ui::texture::Frame::Unknown | fl_ui::texture::Frame::Unchanged => {}
        }
    }
    Ok(())
}

/// Waits for the frames a target is still drawing, given the context they
/// are drawn with, which [`record`] holds meanwhile.
type Settle<'a> = dyn FnMut(&Context) -> Result<(), RasterError> + 'a;

/// `scene` as one recording over transparent black, and the images its
/// paints name, by slot. Over a device's fields, not the device: the target
/// draws with the context while the slots still borrow the images.
///
/// Images nothing refers to any more are destroyed first; images the scene
/// draws and an upload has not seen are uploaded.
///
/// An image nothing refers to now is destroyed once the frames that may
/// draw it have finished: `finished` is the newest frame known to have, as
/// the target numbers them ([`GpuImages::submitted`]), and `u64::MAX` for a
/// target that waits for each frame.
///
/// `format` is the frame's, from which the format of each snapshot the scene
/// draws is chosen ([`snapshot_format`]).
/// `float` says that this recording goes into a float snapshot instead.
///
/// `settle` is called before an image a frame before may be drawn from is
/// destroyed: the glyph atlas when this frame outgrows it, and the images
/// held for frames to finish once there are too many. A target
/// that waits for each frame has nothing to settle; one that does not waits
/// for its frames there.
#[allow(clippy::too_many_arguments)]
fn record<'a>(
    ctx: &mut Context,
    images: &'a mut GpuImages,
    glyphs: &'a mut Glyphs,
    gpu: &mut gpu::Resources,
    size: (u32, u32),
    format: PixelFormat,
    float: bool,
    scene: &Scene,
    finished: u64,
    only: Option<[u32; 4]>,
    settle: &mut Settle<'_>,
) -> Result<(emblema::Recording, Slots<'a>), RasterError> {
    let (canvas, slots) = canvas_of(
        ctx, images, glyphs, gpu, size, format, float, scene, finished, only, settle,
    )?;
    Ok((canvas.finish(), slots))
}

/// [`record`]'s canvas, for a target with something to draw after the scene.
/// With `only`, a rectangle of the target's pixels, that much of the scene
/// alone, in place of what the target has there; the rest stays as it is.
#[allow(clippy::too_many_arguments)]
fn canvas_of<'a>(
    ctx: &mut Context,
    images: &'a mut GpuImages,
    glyphs: &'a mut Glyphs,
    gpu: &mut gpu::Resources,
    (width, height): (u32, u32),
    format: PixelFormat,
    float: bool,
    scene: &Scene,
    finished: u64,
    only: Option<[u32; 4]>,
    settle: &mut Settle<'_>,
) -> Result<(Canvas, Slots<'a>), RasterError> {
    images.retire_before(ctx, finished);
    if images.holds_too_much(finished) {
        settle(ctx)?;
        images.finish(ctx)?;
        images.settled(ctx);
    }
    let mut found = Vec::new();
    let mut chained = Vec::new();
    let mut programs = Vec::new();
    for op in &scene.ops {
        match op {
            LayerOp::AddPicture { picture, .. } => {
                images_in(picture, &mut found);
                chains_in(picture, &mut chained);
                programs_in(picture, &mut programs);
            }
            LayerOp::PushShaderMask {
                shader: Some(shader),
                quality,
                ..
            } => {
                images_of_shader(shader, &mut found);
                chain_of_shader(shader, *quality, &mut chained);
            }
            LayerOp::PushImageFilter {
                filter: Some(f), ..
            }
            | LayerOp::PushBackdropFilter {
                filter: Some(f), ..
            } => filter_programs_in(f, &mut programs),
            _ => {}
        }
    }
    draw_snapshots(
        ctx, images, glyphs, gpu, format, &found, finished, true, settle,
    )?;
    lend_textures(ctx, images, gpu, &found)?;
    for image in &found {
        images.upload(ctx, image)?;
        images.drawn(image);
    }
    // After the uploads, so that one first seen by this frame has its chain
    // by the time the frame draws it.
    for image in &chained {
        images.read_chain(ctx, image)?;
    }
    for (program, use_) in &programs {
        images.register_program(ctx, program, *use_)?;
    }
    textures(ctx, images, scene, settle)?;
    // A walk of the scene finds and rasterizes the frame's glyphs; the
    // atlas goes up once; the replay draws.
    glyphs.begin_frame();
    glyph_runs(
        scene,
        Extent2D::new(width, height),
        |transform, run, origin| {
            glyphs.prepare(transform, run, origin);
        },
    );
    if glyphs.frees() {
        settle(ctx)?;
    }
    glyphs.upload(ctx)?;
    let (images, glyphs): (&'a GpuImages, &'a Glyphs) = (images, glyphs);
    // Where the device's blend unit has no advanced modes, which is every
    // board's Vulkan driver here (v3dv, panvk, PowerVR), emblema blends them
    // in the shader against a copy of what is under each such draw. Without
    // it the first `colorBurn` or `luminosity` is refused and nothing after it
    // is drawn. So too in a float snapshot whatever the device has: its
    // colors can be outside zero to one, which the shader holds them to and
    // the blend unit does not, and some devices cannot blend such a target.
    let in_shader = float || !ctx.capabilities().advanced_blend;
    // PanVK on a Mali-G52 draws `srcATop`, `dstATop`, `xor` and `multiply`
    // wrong in a multisampled pass: false there, and the shader blends them,
    // but for a fragment program in `dstATop`.
    let mixed = ctx.capabilities().mixed_blend_factors;
    let mut canvas = Canvas::new(Extent2D::new(width, height))
        .with_advanced_blends_in_shader(in_shader)
        .with_mixed_blend_factors(mixed)
        .with_advanced_blend_factors(!float)
        .with_samples(canvas_samples(ctx))
        .with_tessellation_cache(images.fills());
    match only {
        None => {
            canvas.clear(Color::TRANSPARENT);
        }
        // Not cleared, the target's picture is loaded. The layer takes the
        // place of what is there, so it may be drawn at as many samples as
        // a whole frame is.
        Some([l, t, r, b]) => {
            let layer = Layer::opacity(1.0).with_blend(BlendMode::Src);
            canvas.save_layer_bounds(layer, rect([l, t, r, b].map(|v| v as f32)));
        }
    }
    let mut slots = Slots::drawing(images, glyphs);
    replay(&mut canvas, scene, &mut slots)?;
    if only.is_some() {
        canvas.restore();
    }
    Ok((canvas, slots))
}

/// Does `wait` again for as long as it runs out of time and the device may
/// only be slow: emblema's own waits are for five seconds, and a pass of an
/// application's can keep the device longer (#243). What is waited for may
/// be behind each of the application's `behind` submissions, which are not
/// asked after meanwhile, so each has as long as one that has stopped. Not
/// done again once the run is to end.
#[cfg(any(feature = "scanout", feature = "window"))]
fn patiently(behind: usize, mut wait: impl FnMut() -> emblema::Result<()>) -> emblema::Result<()> {
    let begun = Instant::now();
    let behind = u32::try_from(behind).unwrap_or(u32::MAX);
    let limit = fl_ui::gpu::STOPPED_AFTER.saturating_mul(behind.saturating_add(1));
    loop {
        match wait() {
            Err(emblema::Error::Timeout { .. })
                if begun.elapsed() < limit && !fl_ui::gpu::ending() => {}
            done => return done,
        }
    }
}

/// Where the raster thread's frames go: a target it draws `scene` into.
trait Target {
    /// Draws `scene`; the frame's pixels if the target keeps them.
    fn draw(&mut self, scene: &Scene) -> Result<Option<Vec<u8>>, RasterError>;
    fn device(&mut self) -> &mut Device;
    /// The format of what it draws into.
    fn format(&self) -> PixelFormat;
    /// Whether what it shows can be lost under it, so that the last scene
    /// is kept to be drawn again ([`RasterThread::redrawer`]). A display
    /// can: its session is switched away from and back.
    fn loses_its_frame(&self) -> bool {
        false
    }
    /// Whether a frame is for someone watching, so that one is drawn while
    /// a Flutter GPU pipeline is being built, with the last finished picture
    /// in place of what waits for it ([`gpu::Resources::stand_in`]). Not
    /// where each frame is kept, and is to be what the application drew.
    fn is_watched(&self) -> bool {
        false
    }
    /// Whether the last frame drawn is on the screen, as far as the target
    /// knows, and stays there with nothing drawn after it, so that a scene
    /// the same as its need not be drawn ([`same_picture`]). A display may
    /// have dropped it, having no card then, which [`SAME_FOR`] is for. Not
    /// where each frame's pixels are kept.
    fn still_shows(&self) -> bool {
        false
    }
    /// Whether it draws only what of a scene has changed, where it can, and
    /// so is to be told of it ([`Target::changed`]).
    fn repaints(&self) -> bool {
        false
    }
    /// What the scene about to be drawn changes of the one drawn before it:
    /// everything, where it was not compared with that one.
    fn changed(&mut self, _damage: damage::Damage) {}
    /// Whether it is to be compared with it, which takes time and finds
    /// nothing where all of a scene moves. Asked once a frame, where there
    /// is one to compare with.
    fn compares(&mut self) -> bool {
        true
    }
    /// It was compared, and changes this.
    fn compared(&mut self, damage: damage::Damage) {
        self.changed(damage);
    }
    /// [`Rastered::repainted`] and [`Rastered::repainted_wrong`].
    fn repainted(&self) -> (u64, u64) {
        (0, 0)
    }
    /// Waits for the frames it is still drawing, before an image one of
    /// them may be drawn from is destroyed. Nothing, for a target that waits
    /// for each frame. False if they could not be waited for, and may be
    /// drawing still.
    fn settle(&mut self) -> bool {
        true
    }
    /// Lets go of what the frames the device has finished still hold,
    /// without waiting for any and without acquiring one, and says how
    /// many are not finished yet. A window and a display retire a frame
    /// only on the way to another, so the last drawn before an app goes
    /// still keep what their submissions used, an upload's buffer
    /// among it (#352). None for a target that holds nothing of a frame
    /// once it is drawn.
    fn retire_finished(&mut self) -> usize {
        0
    }
    /// [`Rastered::fence_waits`].
    fn fence_waits(&self) -> u64 {
        0
    }
    /// [`Rastered::unshown`].
    fn unshown(&self) -> u64 {
        0
    }
    /// How many frames it has shown, if it says: a window's, presented. A
    /// scene's [`RasterThread::submit_then`] is called only if one more has
    /// been once it is drawn. One that does not say has its scene's called
    /// once it is drawn.
    fn presented(&self) -> Option<u64> {
        None
    }
    /// Draws `scene` as [`Target::draw`] does, and leaves it to
    /// [`Target::show`] to show, where showing waits on the frame before: a
    /// display's commit, which waits for the flip before it. The raster
    /// thread waits for that itself in between ([`draw_frame`]).
    fn draw_unshown(&mut self, scene: &Scene) -> Result<Option<Vec<u8>>, RasterError> {
        self.draw(scene)
    }
    /// Shows the frame [`Target::draw_unshown`] drew of `scene`, which it
    /// draws again if it has to.
    fn show(&mut self, _scene: &Scene) -> Result<(), RasterError> {
        Ok(())
    }
    /// Whether the last frame it showed is still on its way to the screen:
    /// a display's flip, committed and not yet done. Asked without waiting.
    fn flip_pending(&mut self) -> bool {
        false
    }
    /// Waits up to `timeout` for that flip.
    fn wait_flip(&mut self, _timeout: Duration) {}
    /// Whether the device has finished the frame [`Target::draw_unshown`]
    /// drew last. Asked without waiting; one that cannot say says it has.
    fn frame_drawn(&mut self) -> bool {
        true
    }
    /// The frame drawn last was finished at `at` and waits for the flip
    /// before it, or with `None` waits no longer: what a display's frame
    /// loop is told ([`FrameWait`]).
    fn drawn_and_waiting(&mut self, _at: Option<Instant>) {}
}

/// When the frame a display's raster thread has drawn, and holds until the
/// flip before it is done, was finished by the device; nothing while none
/// waits. Read at a flip, it says how long a finished frame sat idle: a run
/// whose frames are finished long before the flip they wait for has one
/// more of them in flight than it needs, and each is shown a refresh later
/// for it (#339). Shared between the thread that draws
/// (`RasterThread::spawn_scanout_paced`) and whoever hears the flips.
#[derive(Debug, Clone, Default)]
pub struct FrameWait(Arc<Mutex<Option<Instant>>>);

impl FrameWait {
    /// When the frame that waits now was finished, if one waits.
    pub fn since(&self) -> Option<Instant> {
        *self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[cfg_attr(not(feature = "scanout"), allow(dead_code))]
    pub(crate) fn set(&self, at: Option<Instant>) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = at;
    }
}

/// An offscreen target of one size, on Vulkan (decision D4).
///
/// Not `Send`: it holds the device, and the device belongs to the raster
/// thread (brief M2 §5). [`RasterThread`] makes one there; only scenes
/// cross. emblema's own types would allow the move, so this is where the
/// placement is decided.
pub struct Offscreen {
    device: Device,
    surface: Option<Surface>,
    _raster_thread: PhantomData<*const ()>,
}

impl Offscreen {
    /// `width` by `height` physical pixels, RGBA8.
    pub fn new(width: u32, height: u32) -> Result<Offscreen, RasterError> {
        let mut device = Device::new(width, height, None)?;
        device.width = width;
        device.height = height;
        let surface = device
            .ctx
            .create_surface(Extent2D::new(width, height), PixelFormat::Rgba8Unorm)?;
        Ok(Offscreen {
            device,
            surface: Some(surface),
            _raster_thread: PhantomData,
        })
    }

    pub fn size(&self) -> (u32, u32) {
        (self.device.width, self.device.height)
    }

    /// Builds the pipelines an app's first frames need, ahead of them:
    /// source-over at one sample and at the canvas's (four, one on Mesa's
    /// `pvr`, or what `FL_CANVAS_SAMPLES` sets), with and without a clip,
    /// for solid colors, gradients and glyphs, for rounded rectangles and
    /// shadows, and for images and layers; and a clip's mask.
    /// On a device without advanced blending, those that blend in the shader
    /// by the modes and with the fills of `blends_ahead`; another is built at
    /// its first draw. A fill in screen, or in multiply over what is known to be opaque,
    /// can be left to the blend unit there (not multiply with PanVK on a
    /// Mali-G52), and the first such draw builds its pipeline. Otherwise the
    /// first frame builds them: on a Pi 5 with Mesa's shader
    /// cache empty 57 ms a sample count since emblema#247, which compiled
    /// the core variant of its shader alone, 1.8 s before (m3-status.md,
    /// first-use compiles); a solid color now has a smaller one, and text the
    /// core one. For `fl-dart prepare`, which
    /// fills the driver's cache ahead of any app; not called at the raster
    /// thread's start, where it only delayed the first frames. Drawing
    /// without it is correct.
    pub fn prepare(&mut self) -> Result<(), RasterError> {
        let ctx = &mut self.device.ctx;
        // Where the blend unit has no advanced modes, a `colorBurn` or a
        // `luminosity` draws with a pipeline of its mode alone, which reads
        // its destination (see `record`): those apps most draw with
        // ([`blends_ahead`]). Where it has them, nothing draws with one.
        let in_shader = !ctx.capabilities().advanced_blend;
        let samples = canvas_samples(ctx);
        let counts = if samples > 1 { 2 } else { 1 };
        // A pipeline is built for its target's format, and a driver's cache
        // may keep it by that: this target's and a display's.
        for format in [
            PixelFormat::Rgba8Unorm,
            PixelFormat::Bgra8Unorm,
            PixelFormat::Rgb10A2Unorm,
        ] {
            ctx.prepare_pipelines(format, samples)?;
            // What a Material app's first frames draw with besides: rounded
            // rectangles and shadows, a layer composited or an image, and an
            // image read from its mip chain.
            for material in [
                MaterialVariant::Shape,
                MaterialVariant::PlainImage,
                MaterialVariant::Image,
            ] {
                let variant = ShaderVariant {
                    material,
                    ..ShaderVariant::CORE
                };
                ctx.prepare_variant(format, samples, variant)?;
            }
            if in_shader {
                for (material, mode) in blends_ahead(ctx.capabilities().mixed_blend_factors) {
                    let shader = ShaderVariant {
                        material,
                        ..ShaderVariant::CORE
                    };
                    for samples in [1, samples].into_iter().take(counts) {
                        for clipped in [false, true] {
                            ctx.prepare_blend(format, samples, clipped, shader, mode)?;
                        }
                    }
                }
            }
        }
        // A gradient in a layer, which is dithered by where it is on the frame
        // wherever the layer starts. A layer is of its frame's format, or of
        // the first of these for a frame of ten bits.
        for format in [PixelFormat::Rgba8Unorm, PixelFormat::Bgra8Unorm] {
            for material in [MaterialVariant::Core, MaterialVariant::Gradient] {
                let variant = ShaderVariant {
                    material,
                    places_dither: true,
                    ..ShaderVariant::CORE
                };
                let layers = format.intermediate();
                self.device.ctx.prepare_variant(layers, samples, variant)?;
            }
        }
        self.device.save_pipelines();
        Ok(())
    }

    /// Builds the pipelines `programs` draw with, ahead of the frames that
    /// draw them, and keeps them as [`Offscreen::prepare`] does. emblema
    /// builds a runtime effect's pipeline at the first draw that names it
    /// and offers no other way, so each is drawn once offscreen in each
    /// format a frame goes to: alone, which is a pass at one sample; beside
    /// an antialiased path, which multisamples it where the canvas's samples
    /// are more than one; and under a clip written
    /// to the stencil. One that samples images is drawn with none, so it
    /// reads emblema's placeholder: the pipeline is the same. A program that
    /// can be `ImageFilter.shader` is also run over a layer, as its filter
    /// build. A program that cannot be drawn either way is skipped. How many
    /// were drawn.
    pub fn prepare_programs(
        &mut self,
        programs: &[Arc<fl_ui::FragmentProgram>],
    ) -> Result<usize, RasterError> {
        let mut drawn = 0;
        for program in programs {
            let device = &mut self.device;
            let mut ids = [None; 2];
            for (i, use_) in [Use::Paint, Use::Filter].into_iter().enumerate() {
                device
                    .images
                    .register_program(&mut device.ctx, program, use_)?;
                ids[i] = device.images.program_id(program, use_);
            }
            if ids == [None, None] {
                continue;
            }
            let floats = vec![0.0; fl_ui::RUNTIME_FLOATS];
            let paint = ids[0].map(|id| EPaint::runtime_effect(id, floats.clone()));
            // As ImageFilter.shader: a layer, and the program run over it.
            let filter = ids[1].map(|program| ImageFilter::Runtime {
                program,
                uniforms: floats.clone(),
                sampling: Sampling::Nearest,
            });
            let extent = Extent2D::new(4, 4);
            let square = Rect::new(0.0, 0.0, 4.0, 4.0);
            let samples = canvas_samples(&device.ctx);
            for format in [
                PixelFormat::Rgba8Unorm,
                PixelFormat::Bgra8Unorm,
                PixelFormat::Rgb10A2Unorm,
            ] {
                // A format the device will not render to is one no frame
                // here goes to either.
                let Ok(mut surface) = device.ctx.create_surface(extent, format) else {
                    continue;
                };
                for setting in 0..3 {
                    let Some(paint) = &paint else {
                        break;
                    };
                    let mut canvas = Canvas::new(extent).with_samples(samples);
                    canvas.clear(Color::TRANSPARENT);
                    if setting == 2 {
                        canvas.clip_out_rect(Rect::new(0.0, 0.0, 0.0, 0.0))?;
                    }
                    if setting >= 1 {
                        let mut triangle = PathBuilder::new();
                        triangle
                            .move_to(Vec2::new(0.0, 0.0))
                            .line_to(Vec2::new(2.0, 0.0))
                            .line_to(Vec2::new(0.0, 2.0))
                            .close();
                        canvas.draw_path(&triangle.build(), &EPaint::fill(Color::WHITE))?;
                    }
                    canvas.draw_rect(square, paint)?;
                    device.ctx.draw(&mut surface, &canvas.finish())?;
                }
                if let Some(filter) = &filter {
                    let mut canvas = Canvas::new(extent).with_samples(samples);
                    canvas.clear(Color::TRANSPARENT);
                    canvas.save_layer_filtered(Layer::opacity(1.0), Some(square), filter)?;
                    canvas.draw_rect(square, &EPaint::fill(Color::WHITE))?;
                    canvas.restore();
                    device.ctx.draw(&mut surface, &canvas.finish())?;
                }
                device.ctx.destroy_surface(surface);
            }
            drawn += 1;
        }
        self.device.save_pipelines();
        Ok(drawn)
    }

    /// Has the driver build the Flutter GPU pipelines of `recipes`, of the
    /// shaders in `shaders`, for `fl-dart prepare`: how many were built.
    /// What stopped each of the others is given to `said`. Only a driver
    /// that keeps what it compiles itself is helped by it: emblema does not
    /// build these through the cache of [`Offscreen::keep_pipelines`].
    pub fn prepare_gpu(
        &mut self,
        recipes: &[fl_ui::gpu::recipe::Recipe],
        shaders: &fl_ui::gpu::recipe::Shaders,
        said: &mut dyn FnMut(String),
    ) -> usize {
        let Device { ctx, gpu, .. } = &mut self.device;
        match ctx {
            Context::Vulkan(vulkan) => gpu.prepare(vulkan, recipes, shaders, said),
            #[allow(unreachable_patterns)]
            _ => {
                said("Flutter GPU needs a Vulkan device".to_owned());
                0
            }
        }
    }

    /// Takes the pipelines a run before kept in `path`
    /// ([`compiled::default_path`]) and keeps there what this one builds,
    /// written by [`Offscreen::prepare`]: for a driver that keeps nothing it
    /// compiled itself. Whether the file's were taken.
    pub fn keep_pipelines(&mut self, path: PathBuf) -> bool {
        self.device.keep_pipelines(path);
        self.device.compiled.as_ref().is_some_and(|c| c.loaded)
    }

    /// Draws `scene` over transparent black and reads the pixels back:
    /// `width * height` RGBA8 pixels, top row first, as the target holds them.
    ///
    /// Images nothing refers to any more are destroyed first; images the
    /// scene draws and [`Offscreen::upload`] has not seen are uploaded.
    pub fn render(&mut self, scene: &Scene) -> Result<Vec<u8>, RasterError> {
        self.render_in(scene, None)
    }

    /// [`Offscreen::render`], or with `only` what [`canvas_of`] draws of the
    /// scene in it, over the frame before.
    fn render_in(&mut self, scene: &Scene, only: Option<[u32; 4]>) -> Result<Vec<u8>, RasterError> {
        let Device {
            ctx,
            images,
            glyphs,
            gpu,
            width,
            height,
            stages,
            clipped,
            compiled: _,
            ..
        } = &mut self.device;
        let begun = Instant::now();
        let (recording, slots) = record(
            ctx,
            images,
            glyphs,
            gpu,
            (*width, *height),
            PixelFormat::Rgba8Unorm,
            false,
            scene,
            // Each frame is read back, and so finished, before the next.
            u64::MAX,
            only,
            &mut |_| Ok(()),
        )?;
        Device::note_clip(clipped, &recording, canvas_samples(ctx));
        stages.record.add(begun);
        let surface = self
            .surface
            .as_mut()
            .ok_or_else(|| RasterError::Unsupported("a destroyed target".into()))?;
        let begun = Instant::now();
        builds::missing(ctx, PixelFormat::Rgba8Unorm, &recording);
        ctx.draw_with_images(surface, &recording, &slots.table)?;
        stages.draw.add(begun);
        let begun = Instant::now();
        let pixels = ctx.read(surface)?;
        stages.show.add(begun);
        // Read back, so finished: what this frame buried is drawn by nothing.
        images.free_buried(ctx);
        Ok(pixels)
    }

    /// Puts `image` on the device ahead of the frame that draws it.
    pub fn upload(&mut self, image: &Arc<ImageData>) -> Result<(), RasterError> {
        self.device.upload(image)
    }

    /// The images on the device.
    pub fn images(&self) -> &GpuImages {
        &self.device.images
    }
}

impl Target for Offscreen {
    fn draw(&mut self, scene: &Scene) -> Result<Option<Vec<u8>>, RasterError> {
        self.render(scene).map(Some)
    }

    fn device(&mut self) -> &mut Device {
        &mut self.device
    }

    fn format(&self) -> PixelFormat {
        PixelFormat::Rgba8Unorm
    }
}

impl Drop for Offscreen {
    /// emblema frees nothing on drop; images and the surface go before
    /// their context.
    fn drop(&mut self) {
        self.device.clear();
        if let Some(surface) = self.surface.take() {
            self.device.ctx.destroy_surface(surface);
        }
    }
}

/// Gives the 2D renderer the Flutter GPU textures among `found`, the
/// images `Texture.asImage` and a `GpuImageSurface` made: each is drawn as
/// what its texture holds now, and one with nothing in it yet as nothing.
/// Said for every frame that draws one, since the application draws into
/// the texture between them.
fn lend_textures(
    ctx: &mut Context,
    images: &mut GpuImages,
    gpu: &mut gpu::Resources,
    found: &[Arc<ImageData>],
) -> Result<(), RasterError> {
    for data in found {
        let Some(texture) = data.texture() else {
            continue;
        };
        // The texel it was drawn as while it held nothing is replaced, and
        // destroyed once the frames that may draw it have finished.
        let image = gpu.lend(ctx, texture.id());
        images.lend(ctx, data, image)?;
    }
    Ok(())
}

/// Draws each snapshot in `found` not drawn yet, and the snapshots its scene
/// draws before it (the toImage plan's step 2), each into a surface its own
/// size that becomes its image without a copy.
///
/// From a work list rather than by recursion: a snapshot is drawn after
/// every snapshot its scene draws, in the order a depth-first walk finishes
/// them, and a scene can only hold images made before it, so there is no
/// cycle. A snapshot the device cannot draw is kept as nothing, and the
/// frame goes on.
///
/// Each is waited for, but with `wait` false the last, which is the one found
/// where that is one: it is left to go to the device with the read that has
/// to follow. What that one draws, where one was.
#[allow(clippy::too_many_arguments)]
fn draw_snapshots(
    ctx: &mut Context,
    images: &mut GpuImages,
    glyphs: &mut Glyphs,
    gpu: &mut gpu::Resources,
    format: PixelFormat,
    found: &[Arc<ImageData>],
    finished: u64,
    wait: bool,
    settle: &mut Settle<'_>,
) -> Result<Option<Arc<Scene>>, RasterError> {
    let mut stack: Vec<(Arc<ImageData>, Option<Snapshot>)> = found
        .iter()
        .filter(|d| images.needs_drawing(d))
        .map(|d| (Arc::clone(d), None))
        .collect();
    let mut order = Vec::new();
    while let Some((data, taken)) = stack.pop() {
        match taken {
            Some(what) => order.push((data, what)),
            None => {
                // Taken once: a snapshot two scenes draw is drawn once.
                let Some(what) = data.take_snapshot() else {
                    continue;
                };
                let mut inner = Vec::new();
                if let Snapshot::Scene(scene) = &what {
                    images_in_scene(scene, &mut inner);
                }
                stack.push((data, Some(what)));
                stack.extend(
                    inner
                        .into_iter()
                        .filter(|d| images.needs_drawing(d))
                        .map(|d| (d, None)),
                );
            }
        }
    }
    let max = ctx.capabilities().max_texture_size;
    let last = order.len().saturating_sub(1);
    let mut unsent = None;
    for (i, (data, what)) in order.into_iter().enumerate() {
        let mut left = None;
        let drawn = match what {
            Snapshot::Scene(scene) => {
                // One drawn smaller than it is is refused by the read.
                let wait =
                    wait || i < last || data.width.max(data.height) > max || !only_images(&scene);
                let drawn = draw_snapshot(
                    ctx, images, glyphs, gpu, format, &data, &scene, finished, wait, settle,
                );
                left = (!wait).then_some(scene);
                drawn
            }
            Snapshot::Failed(why) => Err(RasterError::Unsupported(why)),
        };
        match drawn {
            Ok((image, format, bytes)) => {
                images.insert_drawn(&data, image, format, bytes);
                unsent = left;
            }
            // Not this snapshot's alone: the frame draws what was lost.
            Err(e) if images.lost() => return Err(e),
            Err(e) => {
                eprintln!(
                    "fl-raster: a {}x{} snapshot draws as nothing: {e}",
                    data.width, data.height
                );
                images.insert_failed(ctx, &data)?;
            }
        }
    }
    Ok(unsent)
}

/// [`draw_snapshot`], waited for, of one drawn before and lost.
#[allow(clippy::too_many_arguments)]
fn draw_again(
    ctx: &mut Context,
    images: &mut GpuImages,
    glyphs: &mut Glyphs,
    gpu: &mut gpu::Resources,
    target: PixelFormat,
    data: &Arc<ImageData>,
    scene: &Arc<Scene>,
    finished: u64,
    settle: &mut Settle<'_>,
) -> Result<(emblema::Image, PixelFormat, u64), RasterError> {
    #[cfg(test)]
    images.redrawing()?;
    draw_snapshot(
        ctx, images, glyphs, gpu, target, data, scene, finished, true, settle,
    )
}

/// Whether `scene` draws only images of the renderer's own, which emblema
/// keeps for the read that takes the drawing, whatever is done to them after
/// it. A Flutter GPU texture is the application's to destroy, and an external
/// texture's buffer goes back to its producer, both once the target's frames
/// have finished; no frame, a snapshot that draws one is waited for.
fn only_images(scene: &Scene) -> bool {
    !scene
        .ops
        .iter()
        .any(|op| matches!(op, LayerOp::AddTexture { .. }))
        && textures_drawn(scene).is_empty()
}

/// The emblema format a snapshot of `format` is drawn in: the target's for
/// color, which the frame's pipelines are built for, and the float formats
/// as themselves. A ten-bit target has two bits of alpha, so color is drawn
/// in eight bits there, with pipelines of its own, which `fl-dart prepare`
/// builds.
fn snapshot_format(format: TexelFormat, target: PixelFormat) -> PixelFormat {
    match format {
        TexelFormat::Rgba8 if target == PixelFormat::Rgb10A2Unorm => PixelFormat::Rgba8Unorm,
        TexelFormat::Rgba8 => target,
        TexelFormat::Rgba32Float => PixelFormat::Rgba32Float,
        TexelFormat::R32Float => PixelFormat::R32Float,
    }
}

/// `scene` drawn into a surface `data`'s size, scaled down to the device's
/// largest texture where it is larger, as Impeller's snapshot controller
/// does: the image and its device memory. With `wait` false the device has
/// not drawn it yet: it does with what is sent to it next.
#[allow(clippy::too_many_arguments)]
fn draw_snapshot(
    ctx: &mut Context,
    images: &mut GpuImages,
    glyphs: &mut Glyphs,
    gpu: &mut gpu::Resources,
    target: PixelFormat,
    data: &Arc<ImageData>,
    scene: &Arc<Scene>,
    finished: u64,
    wait: bool,
    settle: &mut Settle<'_>,
) -> Result<(emblema::Image, PixelFormat, u64), RasterError> {
    let format = snapshot_format(data.format, target);
    if let Some(support) = ctx.capabilities().float32(format) {
        if !support.render {
            return Err(RasterError::Unsupported(format!(
                "this device cannot draw into {format:?}"
            )));
        }
    }
    let max = f64::from(ctx.capabilities().max_texture_size.max(1));
    let (w, h) = (f64::from(data.width), f64::from(data.height));
    let scale = (max / w).min(max / h).min(1.0);
    let size = (
        ((w * scale).floor() as u32).max(1),
        ((h * scale).floor() as u32).max(1),
    );
    let scaled;
    let scene: &Scene = if scale < 1.0 {
        let mut ops = Vec::with_capacity(scene.ops.len() + 2);
        let mut m = [0.0; 16];
        m[0] = scale;
        m[5] = scale;
        m[10] = 1.0;
        m[15] = 1.0;
        ops.push(LayerOp::PushTransform(m));
        ops.extend(scene.ops.iter().cloned());
        ops.push(LayerOp::Pop);
        scaled = Scene { ops };
        &scaled
    } else {
        scene
    };
    let float = data.format != TexelFormat::Rgba8;
    let mut surface = ctx.create_surface(Extent2D::new(size.0, size.1), format)?;
    let wrote = glyphs.uploads();
    let drawn = (|| {
        let (recording, slots) = record(
            ctx, images, glyphs, gpu, size, target, float, scene, finished, None, settle,
        )?;
        // Uploads on their own first: a snapshot that cannot be drawn is
        // drawn as nothing and the run goes on, which must not lose them.
        // Not where there are none and the drawing is not waited for: every
        // read under way would be. Past [`images::DRAWN_AHEAD`] of those they
        // are, as each holds the layers its picture was drawn with.
        let sent = if wait || slots.uploads(wrote) || slots.many_reads() {
            images::finish(ctx)
        } else {
            Ok(())
        };
        if sent.is_ok() {
            builds::missing(ctx, format, &recording);
        }
        let drawn = match &sent {
            Ok(()) if wait => ctx.draw_with_images(&mut surface, &recording, &slots.table),
            Ok(()) => ctx.draw_deferred(&mut surface, &recording, &slots.table),
            Err(_) => Ok(()),
        };
        drop(slots);
        images.sent(sent.is_ok());
        sent?;
        Ok::<_, RasterError>(drawn?)
    })();
    if let Err(e) = drawn {
        // Layers drawn before it failed go now: a frame would take them along,
        // and what they draw is not held for that one.
        let _ = images.finish(ctx);
        ctx.destroy_surface(surface);
        return Err(e);
    }
    let bytes = u64::from(size.0) * u64::from(size.1) * u64::from(format.bytes_per_pixel());
    Ok((surface.into_image(), format, bytes))
}

/// Every image `scene`'s pictures and shader masks draw, into `out`.
fn images_in_scene(scene: &Scene, out: &mut Vec<Arc<ImageData>>) {
    for op in &scene.ops {
        match op {
            LayerOp::AddPicture { picture, .. } => images_in(picture, out),
            LayerOp::PushShaderMask {
                shader: Some(shader),
                ..
            } => images_of_shader(shader, out),
            _ => {}
        }
    }
}

/// The Flutter GPU textures `scene` draws itself, each once, in order.
fn textures_drawn(scene: &Scene) -> Vec<u64> {
    let mut found = Vec::new();
    images_in_scene(scene, &mut found);
    let mut textures = Vec::new();
    for id in found.iter().filter_map(|i| i.texture()).map(|t| t.id()) {
        if !textures.contains(&id) {
            textures.push(id);
        }
    }
    textures
}

/// The Flutter GPU textures `scene` shows, those of the snapshots it is to
/// draw among them.
fn textures_in_scene(scene: &Scene) -> Vec<u64> {
    let mut found = Vec::new();
    images_in_scene(scene, &mut found);
    textures_among(found)
}

/// The Flutter GPU textures in the snapshots `scene` is to draw, whether or
/// not it draws them itself as well.
fn textures_in_snapshots(scene: &Scene) -> Vec<u64> {
    let mut found = Vec::new();
    images_in_scene(scene, &mut found);
    found.retain(|image| image.texture().is_none());
    textures_among(found)
}

/// The Flutter GPU textures among `found` and in the snapshots there.
fn textures_among(mut found: Vec<Arc<ImageData>>) -> Vec<u64> {
    let mut seen = HashSet::new();
    let mut textures = Vec::new();
    while let Some(image) = found.pop() {
        if !seen.insert(Arc::as_ptr(&image)) {
            continue;
        }
        if let Some(texture) = image.texture() {
            textures.push(texture.id());
        }
        if let Some(scene) = image.snapshot_scene() {
            images_in_scene(&scene, &mut found);
        }
    }
    textures
}

/// The images `shader` samples, into `out`: a shader mask's, which is on
/// no draw of a picture's. A decoded one is on the device by the time it
/// is drawn whoever names it; a snapshot and a Flutter GPU texture are put
/// there by the frame that finds them.
fn images_of_shader(shader: &Shader, out: &mut Vec<Arc<ImageData>>) {
    match shader {
        Shader::Image(shader) => out.push(Arc::clone(&shader.image)),
        Shader::Fragment(f) => out.extend(f.images.iter().flatten().cloned()),
        _ => {}
    }
}

/// Every image `picture` draws, its nested pictures' and its shaders'
/// included, into `out`.
fn images_in(picture: &Picture, out: &mut Vec<Arc<ImageData>>) {
    if !picture.contents().images {
        return;
    }
    for d in picture.draws() {
        match d {
            Draw::Image { image, .. }
            | Draw::ImageNine { image, .. }
            | Draw::Atlas { image, .. } => out.push(Arc::clone(image)),
            Draw::Picture(p) => images_in(p, out),
            _ => {}
        }
        // A shader's images, from every paint one can be on.
        match d.paint().and_then(|p| p.shader.as_ref()) {
            Some(Shader::Image(shader)) => out.push(Arc::clone(&shader.image)),
            Some(Shader::Fragment(f)) => out.extend(f.images.iter().flatten().cloned()),
            _ => {}
        }
    }
}

/// Every image `picture` samples through its mip chain, its nested
/// pictures' included, into `out`: what [`sampling_of`] its draw's or its
/// shader's quality reads the chain for. The draws [`images_in`] finds
/// images on, and the shaders [`paint_of`] draws.
fn chains_in(picture: &Picture, out: &mut Vec<Arc<ImageData>>) {
    if !picture.contents().images {
        return;
    }
    for d in picture.draws() {
        match d {
            Draw::Image { image, quality, .. }
            | Draw::ImageNine { image, quality, .. }
            | Draw::Atlas { image, quality, .. }
                if reads_chain(*quality) =>
            {
                out.push(Arc::clone(image));
            }
            Draw::Picture(p) => chains_in(p, out),
            _ => {}
        }
        if let Some((paint, shader)) = d.paint().and_then(|p| Some((p, p.shader.as_ref()?))) {
            chain_of_shader(shader, paint.filter_quality, out);
        }
    }
}

/// `shader`'s images into `out`, where they are sampled through their mip
/// chains: an image shader's at its own quality, or `filter_quality`, its
/// paint's, where it has none; a fragment shader's always, whose samplers
/// filter between an image's levels where it has them (emblema's
/// `Material::Runtime`).
fn chain_of_shader(shader: &Shader, filter_quality: i32, out: &mut Vec<Arc<ImageData>>) {
    match shader {
        Shader::Image(s) if reads_chain(s.quality.unwrap_or(filter_quality)) => {
            out.push(Arc::clone(&s.image));
        }
        Shader::Fragment(f) => out.extend(f.images.iter().flatten().cloned()),
        _ => {}
    }
}

/// Whether a draw at this `FilterQuality` reads an image's mip chain.
fn reads_chain(quality: i32) -> bool {
    matches!(sampling_of(quality), Sampling::Mipmap)
}

/// A fragment program and what it is drawn as.
type ProgramUse = (Arc<fl_ui::FragmentProgram>, Use);

/// Every fragment program `picture`'s paints draw with, as a shader or an
/// image filter, its nested pictures' included, into `out`.
fn programs_in(picture: &Picture, out: &mut Vec<ProgramUse>) {
    if !picture.contents().programs {
        return;
    }
    for d in picture.draws() {
        if let Draw::Picture(p) = d {
            programs_in(p, out);
        }
        let Some(paint) = d.paint() else {
            continue;
        };
        if let Some(Shader::Fragment(f)) = &paint.shader {
            add_program(out, &f.program, Use::Paint);
        }
        if let Some(filter) = &paint.image_filter {
            filter_programs_in(filter, out);
        }
    }
}

/// Every fragment program `filter` runs, its compositions' included.
fn filter_programs_in(filter: &fl_ui::ImageFilter, out: &mut Vec<ProgramUse>) {
    match filter {
        fl_ui::ImageFilter::Shader { draw: Some(d), .. } => {
            add_program(out, &d.program, Use::Filter)
        }
        fl_ui::ImageFilter::Compose { outer, inner, .. } => {
            filter_programs_in(outer, out);
            filter_programs_in(inner, out);
        }
        _ => {}
    }
}

fn add_program(out: &mut Vec<ProgramUse>, program: &Arc<fl_ui::FragmentProgram>, use_: Use) {
    if !out
        .iter()
        .any(|(p, u)| Arc::ptr_eq(p, program) && *u == use_)
    {
        out.push((Arc::clone(program), use_));
    }
}

/// The raster thread: an [`Offscreen`] made and used on a thread of its
/// own, drawing the scenes the UI thread submits, in order, and uploading
/// images as they are decoded ([`RasterThread::uploader`]).
///
/// One scene may wait beyond the one being drawn, Flutter's pipeline depth
/// of two: a UI thread that gets further ahead waits in
/// [`RasterThread::submit`] rather than piling up frames. Uploads do not
/// wait.
pub struct RasterThread {
    tx: Option<Sender<Work>>,
    scenes: Arc<InFlight>,
    thread: Option<JoinHandle<Rastered>>,
    size: (u32, u32),
    gpu: Option<fl_ui::gpu::GpuDevice>,
}

/// What the thread says of its target once it is made.
struct Ready {
    size: (u32, u32),
    gpu: Option<fl_ui::gpu::GpuDevice>,
}

/// A scene on its way to be drawn.
struct Queued {
    scene: Arc<Scene>,
    /// When it was made, which is when it was submitted.
    at: Instant,
    /// The Flutter GPU textures it shows, found the first time it is asked.
    shows: OnceCell<Vec<u64>>,
    /// What to call once it has been drawn ([`RasterThread::submit_then`]).
    then: Option<Then>,
    /// What to tell when it was drawn ([`RasterThread::submit_timed`]).
    timed: Option<Timed>,
}

/// What [`RasterThread::submit_then`] calls once its scene is drawn.
pub type Then = Box<dyn FnOnce() + Send>;

/// What [`RasterThread::submit_timed`] tells when the thread took its scene
/// up, and when it was done with it.
pub type Timed = Box<dyn FnOnce(Instant, Instant) + Send>;

impl Queued {
    fn new(scene: Arc<Scene>) -> Queued {
        Queued {
            scene,
            at: Instant::now(),
            shows: OnceCell::new(),
            then: None,
            timed: None,
        }
    }

    /// Whether it shows Flutter GPU texture `id`, in a snapshot it draws
    /// for one.
    fn shows(&self, id: u64) -> bool {
        self.shows
            .get_or_init(|| textures_in_scene(&self.scene))
            .contains(&id)
    }
}

enum Work {
    Scene(Queued),
    Upload(Arc<ImageData>),
    /// `Image.toByteData`: the image put on the device if it is not, and
    /// read back.
    Readback(fl_ui::Readback),
    /// Something Flutter GPU made, wrote or let go of, in the order the
    /// application did.
    Gpu(fl_ui::gpu::Command),
    /// The last scene once more: what the target showed is gone.
    Again,
    /// Memory is short: what the device holds that can be made again is
    /// let go of ([`RasterThread::trimmer`]).
    Trim,
    /// What to call, once, if the device is lost: the run is to end.
    IfLost(Box<dyn FnOnce() + Send>),
    /// [`RasterThread::wait_settled`]: answered once all sent before it is
    /// carried out, with whether the device finished what Flutter GPU gave
    /// it and nothing is held, and what the device has from the driver then.
    Settled(mpsc::Sender<Settled>),
    /// An external texture marked a frame or was unregistered: the last
    /// scene that showed a texture is drawn again, as the engine draws its
    /// last layer tree again for one, with the frame it now has.
    Textures,
    /// A scene drawn while the drawing of something it shows was held, for
    /// a Flutter GPU pipeline most often, which is carried out now: drawn
    /// again. Never in the channel.
    Built(Arc<Scene>),
    /// Nothing more is coming from the thread's owner: what is queued
    /// before this is drawn, and the thread ends. Said, not left to the
    /// channel's closing, since an uploader or a redrawer handed out may
    /// hold a way in for as long as whoever has it lives.
    Finish,
}

/// Scenes submitted and not yet drawn, and the glyph atlas as the last
/// one left it.
#[derive(Default)]
struct InFlight {
    n: Mutex<usize>,
    changed: Condvar,
    /// Scenes submitted that the thread has not yet taken to draw.
    waiting: AtomicUsize,
    /// What to call when one is taken ([`RasterThread::on_taken`]).
    taken: Mutex<Option<Taken>>,
    atlas: Mutex<AtlasCounts>,
    /// The device memory as of the last frame, and the least and the most
    /// of each kind at any frame since [`RasterThread::take_memory_range`].
    memory: Mutex<MemorySpan>,
}

/// The device memory of the last frame drawn, and the least and most of
/// it over the frames since the span began.
#[derive(Debug, Default, Clone, Copy)]
struct MemorySpan {
    last: MemoryUsed,
    range: Option<(MemoryUsed, MemoryUsed)>,
}

/// The device memory allocated from emblema's blocks as of the last frame
/// drawn, in bytes: `device` what only the device reads, textures and
/// Flutter GPU's private buffers among it, and `host` what the host writes
/// through. Zero where the backend places memory itself.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct MemoryUsed {
    pub device: u64,
    pub host: u64,
}

impl MemoryUsed {
    fn of(ctx: &Context) -> Self {
        #[allow(unreachable_patterns)]
        match ctx {
            Context::Vulkan(vulkan) => {
                let used = vulkan.memory_used();
                Self {
                    device: used.device,
                    host: used.host,
                }
            }
            _ => Self::default(),
        }
    }
}

/// The device memory `ctx` has from the driver now, in bytes: its blocks,
/// whole, and the images given memory of their own. Zero where the backend
/// places memory itself.
fn memory_reserved_now(ctx: &Context) -> u64 {
    #[allow(unreachable_patterns)]
    match ctx {
        Context::Vulkan(vulkan) => vulkan.memory_reserved(),
        _ => 0,
    }
}

/// What [`RasterThread::wait_settled`] found.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Settled {
    /// Whether the device finished what was sent and nothing is held.
    /// False if it did not within ten seconds, or the thread is ending or
    /// has gone.
    pub done: bool,
    /// The device memory taken from the driver then, in bytes: the blocks,
    /// which are more than what is allocated in them, and the images given
    /// memory of their own. A count of blocks, where the pages a driver
    /// backs them with are that driver's alone to say (#355). Zero where
    /// the backend places memory itself, or the thread has gone.
    pub reserved: u64,
}

/// The most device memory `ctx` has had from the driver at once, in bytes:
/// zero where the backend places memory itself.
fn memory_reserved_peak(ctx: &Context) -> u64 {
    #[allow(unreachable_patterns)]
    match ctx {
        Context::Vulkan(vulkan) => vulkan.memory_reserved_peak(),
        _ => 0,
    }
}

/// The glyph atlas's counters as of the last frame drawn: its repacks,
/// which are how it evicts, its growths, and the overflow pages alive.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct AtlasCounts {
    pub compactions: u64,
    pub growths: u64,
    pub overflow_pages: usize,
}

/// What [`RasterThread::on_taken`] is given.
type Taken = Arc<dyn Fn() + Send + Sync>;

impl InFlight {
    /// The thread took a scene to draw: one fewer is waiting, and whoever
    /// asked to be told is, with nothing of this locked.
    fn took(&self) {
        // Not below nothing: a test queues scenes it never submitted.
        let _ = self
            .waiting
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1));
        let taken = self.taken.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(taken) = taken {
            taken();
        }
    }

    /// The thread is gone, by its end or by a panic: nothing waits for it
    /// any more, and whoever asked to be told a scene was taken is, so that
    /// a frame held for it is begun and finds as much.
    fn gone(&self) {
        self.waiting.store(0, Ordering::Release);
        let taken = self.taken.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(taken) = taken {
            taken();
        }
    }

    fn done(&self) {
        let mut n = self.n.lock().unwrap_or_else(|e| e.into_inner());
        *n = n.saturating_sub(1);
        self.changed.notify_all();
    }
}

/// Scenes queued or drawing before [`RasterThread::submit`] waits.
const PIPELINE_DEPTH: usize = 2;

/// The sample count a canvas antialiases at where `FL_CANVAS_SAMPLES` names
/// none and the driver is not one of [`default_samples`]'s: emblema's
/// `Canvas` default.
const CANVAS_SAMPLES: u32 = 4;

/// The sample count `ctx`'s canvases antialias at: `FL_CANVAS_SAMPLES`, or
/// where it names none what [`default_samples`] takes for the driver, and
/// where the device has not that count, the most it has below it.
///
/// `FL_CANVAS_SAMPLES=1` draws every frame without multisampling: a path's
/// edges are whole pixels (rounded rectangles and strokes stay smooth,
/// drawn from their distance), and a frame's pass needs no multisample
/// buffer. For a GPU too small for the frames at four, and for a driver
/// whose multisampled passes go wrong that [`default_samples`] does not
/// know.
fn canvas_samples(ctx: &Context) -> u32 {
    let caps = ctx.capabilities();
    let requested = requested_samples().unwrap_or_else(|| {
        let samples = default_samples(&caps.device_name, caps.gpu.subresource_load);
        if samples != CANVAS_SAMPLES {
            static SAID: std::sync::Once = std::sync::Once::new();
            SAID.call_once(|| {
                eprintln!(
                    "fl-raster: {} with Mesa's pvr driver draws multisampled passes wrong; \
                     drawing at {samples} sample (FL_CANVAS_SAMPLES={CANVAS_SAMPLES} to \
                     multisample all the same)",
                    caps.device_name
                );
            });
        }
        samples
    });
    let counts = caps.sample_counts;
    let samples = supported_samples(requested, |n| counts.supports(n));
    if samples != requested {
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| {
            eprintln!(
                "fl-raster: this device has no {requested}-sample canvas; drawing at {samples}"
            );
        });
    }
    samples
}

/// The sample count a canvas antialiases at on this driver where
/// `FL_CANVAS_SAMPLES` names none: [`CANVAS_SAMPLES`], and 1 on Mesa's
/// `pvr`.
///
/// On `pvr` a multisampled pass whose fragment shader is allocated more
/// than 64 temps resolves to zeros (#150): every 2D frame on Mesa 26.0.8,
/// where emblema's shaders take 67 to 97, and snapshots and images still on
/// Mesa main at 650f0f9. No Mesa is known to have it fixed, so no version
/// is excepted.
///
/// The driver is told by two things, since emblema says no driver's name:
/// a device named PowerVR, and one emblema found to load only an
/// attachment's base level and slice (`subresource_load` false), which it
/// says of Mesa's driver by its Vulkan driver id and not of Imagination's
/// own. Below Vulkan 1.2, where there is no driver id, emblema says it of
/// any PowerVR, and so does this. `EMBLEMA_WORKAROUNDS` changes the second
/// where it names `refuse-subresource-loads`, and so this count too:
/// `FL_CANVAS_SAMPLES` goes before both.
fn default_samples(device_name: &str, subresource_load: bool) -> u32 {
    if device_name.contains("PowerVR") && !subresource_load {
        1
    } else {
        CANVAS_SAMPLES
    }
}

/// `FL_CANVAS_SAMPLES` as read once, at the first canvas: `None` where it
/// names no count.
fn requested_samples() -> Option<u32> {
    static REQUESTED: std::sync::OnceLock<Option<u32>> = std::sync::OnceLock::new();
    *REQUESTED.get_or_init(|| {
        let value = std::env::var("FL_CANVAS_SAMPLES").ok();
        parse_samples(value.as_deref()).unwrap_or_else(|value| {
            eprintln!(
                "fl-raster: FL_CANVAS_SAMPLES={value:?} is not 1, 2, 4, 8 or 16; \
                 taking the driver's default"
            );
            None
        })
    })
}

/// A sample count as `FL_CANVAS_SAMPLES` names it: `None` where it is unset
/// or empty, and the value back where it names no count.
fn parse_samples(value: Option<&str>) -> Result<Option<u32>, &str> {
    match value.map(str::trim) {
        None | Some("") => Ok(None),
        Some(v) => match v.parse() {
            Ok(n @ (1 | 2 | 4 | 8 | 16)) => Ok(Some(n)),
            _ => Err(v),
        },
    }
}

/// `requested`, or the most below it that `supports`; one at least.
fn supported_samples(requested: u32, supports: impl Fn(u32) -> bool) -> u32 {
    let mut n = requested;
    while n > 1 && !supports(n) {
        n /= 2;
    }
    n.max(1)
}

/// What a raster thread did, from [`RasterThread::finish`].
#[derive(Debug, Default)]
pub struct Rastered {
    /// Frames drawn, and those that needed no drawing
    /// ([`Rastered::unchanged`]).
    pub frames: u64,
    /// Frames not drawn, their scene the same as the one still on the
    /// screen (#335). 0 offscreen.
    pub unchanged: u64,
    /// Frames of which only what had changed was drawn, over a picture a
    /// buffer of the display, or an image of the window, still held (#335).
    pub repainted: u64,
    /// Of those, the ones that were not as the whole frame drawn: found
    /// only with `FL_RASTER_CHECK_DAMAGE=1`.
    pub repainted_wrong: u64,
    /// The last frame's pixels, as [`Offscreen::render`] returns them.
    pub last: Option<Vec<u8>>,
    /// The size frames were drawn at, at the end: a window's, which
    /// follows the window, as it was last.
    pub width: u32,
    pub height: u32,
    /// The first failure, naming the frame. Frames after it are not drawn.
    pub error: Option<String>,
    /// Images on the device when the thread finished, those still
    /// referenced, and their bytes.
    pub gpu_images: usize,
    pub gpu_bytes: u64,
    /// Flutter GPU's buffers on the device when the thread finished: those
    /// whose objects the application still holds.
    pub gpu_buffers: usize,
    /// And its textures.
    pub gpu_textures: usize,
    /// And its pipelines.
    pub gpu_pipelines: usize,
    /// Every Flutter GPU pipeline drawn with, each a
    /// [`fl_ui::gpu::recipe::Recipe::line`], after [`note_gpu_pipelines`].
    pub gpu_recipes: Vec<String>,
    /// The glyph atlas at the end: its side, glyphs, the placements kept
    /// for them, and its writes to the device.
    pub atlas_side: u32,
    pub atlas_glyphs: usize,
    pub atlas_placements: usize,
    pub atlas_uploads: u64,
    /// The texels those writes carried, in bytes.
    pub atlas_upload_bytes: u64,
    /// Filled paths answered from the triangles kept across frames. A
    /// path of a few points, or a stroke, is not looked for and is in
    /// neither this nor the misses.
    pub fill_hits: u64,
    /// Filled paths looked for, not found, and tessellated: one seen for
    /// the first time, or changing every frame, among them.
    pub fill_misses: u64,
    /// Fills discarded to stay within what may be kept. Many of them is a
    /// program with more paths than fit, each made again when next drawn.
    pub fill_evictions: u64,
    /// What is kept at the end, in bytes.
    pub fill_kept_bytes: u64,
    /// Where the frames' time went.
    pub stages: Stages,
    /// Frames a display committed after waiting for their drawing itself,
    /// the commit carrying no fence for the kernel to wait on: the first,
    /// which sets the mode, and every one where the card or the driver takes
    /// none. 0 offscreen.
    pub fence_waits: u64,
    /// Frames drawn and not shown, a window having had an area for them:
    /// each one the swapchain could not show, which was then made again.
    /// 0 for any other target.
    pub unshown: u64,
    /// Whether the pipelines a run before kept were taken at the start
    /// (`RasterThread::spawn_scanout`).
    pub pipelines_loaded: bool,
    /// The block the device took its own memory in, in bytes, and whether
    /// a run before kept what this app needed ([`memory`]).
    pub memory_block: u64,
    pub memory_remembered: bool,
    /// The memory blocks there were sure to be from early in the run, as a
    /// run before used them, for what only the device reads and for what the
    /// host writes through, those in use among them; how long making the ones
    /// missing took; and the most this run had something in at once. None
    /// held once memory was short.
    pub blocks_held: (u32, u32),
    pub blocks_held_in: Duration,
    pub blocks_peak: (u32, u32),
    /// The bytes of upload buffers given back while there was nothing to
    /// do, or when memory was short, which emblema had kept for the next
    /// upload, and of the one it had kept for the next picture read back
    /// (`Device::release_upload_buffers`, `Device::release_idle_buffers`).
    pub upload_buffers_released: u64,
    /// The times memory was short and what can be made again was let go
    /// of ([`RasterThread::trimmer`]).
    pub trims: u64,
    /// How long making the pass's buffers took once the app was first idle,
    /// where a frame of a run before clipped or the run needed much, and
    /// this run had not made them by then (`Device::make_pass_buffers`).
    pub pass_buffers_ahead: Option<Duration>,
    /// The steps of pipelines built before a frame needed them, while there
    /// was nothing to draw (`Device::build_ahead`). 0 offscreen.
    pub pipelines_ahead: u64,
    /// The most that was allocated at once from the device's blocks, in
    /// bytes: what only the device reads, and what the host writes through.
    pub memory_peak: (u64, u64),
    /// What is still allocated once the application is done: the 2D
    /// renderer's own, which a leak adds to. Where the frames could not be
    /// waited for, what they may draw from is counted too, as it stays
    /// until the device goes.
    pub memory_end: MemoryUsed,
    /// The most device memory taken from the driver at once, in bytes: the
    /// blocks themselves and the memory of the images given their own, a
    /// block made and given back within a frame included. What this is
    /// above `memory_peak` is memory in blocks and unused. Zero where the
    /// backend places memory itself.
    pub memory_reserved: u64,
}

impl RasterThread {
    /// Starts the thread and makes its target there. A target that cannot be
    /// made is this call's error.
    pub fn spawn(width: u32, height: u32) -> Result<RasterThread, RasterError> {
        RasterThread::spawn_capturing(width, height, None)
    }

    /// As [`RasterThread::spawn`], and with `capture` every frame drawn is
    /// also written there as `frame-NNNN.png`, numbered from 1: a frame
    /// sequence to look at, not only the last. The directory must exist. A
    /// frame that cannot be written is the run's failure, as one that cannot
    /// be drawn is.
    pub fn spawn_capturing(
        width: u32,
        height: u32,
        capture: Option<PathBuf>,
    ) -> Result<RasterThread, RasterError> {
        RasterThread::spawn_with(move || Offscreen::new(width, height), capture)
    }

    /// Starts the thread with a display as its target: each frame is drawn
    /// into one of the buffers `output` scans out and committed to it, and
    /// the thread waits on the display's flips, not on a clock (brief M4
    /// D9). The target is the size of the output's mode
    /// ([`RasterThread::size`]); no frame's pixels are kept.
    ///
    /// With `pipelines` ([`compiled::default_path`]) what the driver compiles
    /// is kept in that file and taken from it by the next run: written once
    /// the thread has had nothing to draw for a second after a pipeline was
    /// built, and when it finishes.
    ///
    /// With `memory` ([`memory::Kept`]) what this run allocates at the most
    /// is kept for that app at this size, when it is more than the file
    /// has, and a run that follows one that needed much makes the pass's
    /// buffers before a frame does.
    ///
    /// With `ahead` ([`DeviceAhead`]) the device's context is the one begun
    /// while the display was being found, waited for here if it is not
    /// made yet.
    #[cfg(feature = "scanout")]
    pub fn spawn_scanout(
        output: scanout::Output,
        pipelines: Option<PathBuf>,
        memory: Option<memory::Kept>,
        ahead: Option<DeviceAhead>,
    ) -> Result<RasterThread, RasterError> {
        RasterThread::spawn_scanout_paced(output, pipelines, memory, ahead, FrameWait::default())
    }

    /// [`RasterThread::spawn_scanout`], saying through `waiting` when a
    /// frame it has drawn waits for the flip before it ([`FrameWait`]).
    #[cfg(feature = "scanout")]
    pub fn spawn_scanout_paced(
        output: scanout::Output,
        pipelines: Option<PathBuf>,
        memory: Option<memory::Kept>,
        ahead: Option<DeviceAhead>,
        waiting: FrameWait,
    ) -> Result<RasterThread, RasterError> {
        let again = scanout::Again::default();
        let its = Arc::clone(&again);
        let raster = RasterThread::spawn_with(
            move || scanout::Scanout::new(output, pipelines, memory, ahead, waiting, its),
            None,
        )?;
        if let Some(tx) = &raster.tx {
            let _ = again.raster.set(tx.clone());
        }
        Ok(raster)
    }

    /// Starts the thread with a window as its target: each frame of a view
    /// of `width` by `height` physical pixels is drawn and shown in the
    /// window `handles` names, at the rate its swapchain gives images, the
    /// display's ([`window`]). No frame's pixels are kept.
    ///
    /// With `pipelines` ([`compiled::default_path`]) what the driver compiles
    /// is kept in that file and taken from it by the next run, and with
    /// `memory` ([`memory::Kept`]) what the app allocates at the most is
    /// kept between runs: as a display's (`RasterThread::spawn_scanout`).
    ///
    /// The run may end with a pipeline still being built, as a display's
    /// may: the process must then leave without the driver's exit handlers
    /// (`fl_ui::gpu::building`).
    #[cfg(feature = "window")]
    pub fn spawn_window(
        handles: window::Handles,
        width: u32,
        height: u32,
        pipelines: Option<PathBuf>,
        memory: Option<memory::Kept>,
    ) -> Result<RasterThread, RasterError> {
        RasterThread::spawn_with(
            move || window::Window::new(handles, width, height, pipelines, memory),
            None,
        )
    }

    fn spawn_with<T: Target>(
        make: impl FnOnce() -> Result<T, RasterError> + Send + 'static,
        capture: Option<PathBuf>,
    ) -> Result<RasterThread, RasterError> {
        let (tx, rx) = mpsc::channel::<Work>();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<Ready, RasterError>>();
        let scenes = Arc::new(InFlight::default());
        let in_flight = Arc::clone(&scenes);
        let thread = std::thread::Builder::new()
            .name("fl-raster".into())
            .spawn(move || raster_main(make, capture.as_deref(), &rx, &ready_tx, &in_flight))
            .map_err(|e| RasterError::Unsupported(format!("raster thread: {e}")))?;
        match ready_rx.recv() {
            Ok(Ok(Ready { size, gpu })) => Ok(RasterThread {
                tx: Some(tx),
                scenes,
                thread: Some(thread),
                size,
                gpu,
            }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => {
                let _ = thread.join();
                Err(RasterError::Unsupported(
                    "raster thread ended before its target was made".into(),
                ))
            }
        }
    }

    /// The target's size in physical pixels.
    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    /// The thread's device as Flutter GPU sees it, for
    /// `fl_ui::gpu::set_device`: described once, when the device was made.
    pub fn gpu_device(&self) -> Option<fl_ui::gpu::GpuDevice> {
        self.gpu.clone()
    }

    /// Queues `scene` to be drawn; waits while one is already queued. False
    /// if the thread has gone, which only a panic in it does.
    pub fn submit(&self, scene: Arc<Scene>) -> bool {
        self.submit_then(scene, None)
    }

    /// [`RasterThread::submit`], and `then` is called on the raster thread
    /// once the scene has been drawn, and presented if the target is a
    /// window: not if it is not drawn, a newer having passed it, the drawing
    /// failed, or a window did not show it, minimized or its present failing.
    /// Also where it was not drawn as the screen shows the same already
    /// ([`Rastered::unchanged`]).
    pub fn submit_then(&self, scene: Arc<Scene>, then: Option<Then>) -> bool {
        self.submit_timed(scene, then, None)
    }

    /// [`RasterThread::submit_then`], and `timed` is told on the raster
    /// thread when it took the scene up and when it was done with it, its
    /// waits for the screen included, whether or not a window could show it. It is not told of a scene that is
    /// not drawn or whose drawing failed; one that needed no drawing, the
    /// screen showing the same already, counts as drawn, in no time.
    pub fn submit_timed(
        &self,
        scene: Arc<Scene>,
        then: Option<Then>,
        timed: Option<Timed>,
    ) -> bool {
        let Some(tx) = self.tx.as_ref() else {
            return false;
        };
        let mut n = self.scenes.n.lock().unwrap_or_else(|e| e.into_inner());
        while *n >= PIPELINE_DEPTH {
            n = self
                .scenes
                .changed
                .wait(n)
                .unwrap_or_else(|e| e.into_inner());
        }
        *n += 1;
        drop(n);
        let mut queued = Queued::new(scene);
        queued.then = then;
        queued.timed = timed;
        self.scenes.waiting.fetch_add(1, Ordering::AcqRel);
        if tx.send(Work::Scene(queued)).is_ok() {
            true
        } else {
            self.scenes.took();
            self.scenes.done();
            false
        }
    }

    /// Whether a scene submitted has yet to be taken by the thread, which
    /// is drawing the one before or carrying out other work: for
    /// `fl_shell::Wake::hold_frames_while`, so that no frame is begun to
    /// wait in a queue behind another (#327). Cheap, and waits for nothing.
    pub fn full(&self) -> impl Fn() -> bool + Send + Sync + 'static {
        let scenes = Arc::clone(&self.scenes);
        move || scenes.waiting.load(Ordering::Acquire) > 0
    }

    /// `taken` is called, on the raster thread, each time it takes a scene
    /// to draw: when [`RasterThread::full`] may have stopped being so. It
    /// must not wait on the thread.
    pub fn on_taken(&self, taken: impl Fn() + Send + Sync + 'static) {
        *self.scenes.taken.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(taken));
    }

    /// What [`RasterThread::on_taken`] was given is let go of, and called
    /// no more: for a frame loop that has ended, which it would keep.
    pub fn forget_taken(&self) {
        *self.scenes.taken.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// Waits until every scene submitted has been drawn: for the leak
    /// harness, which samples memory then, not while a frame's pixels are
    /// held twice.
    pub fn wait_drawn(&self) {
        let mut n = self.scenes.n.lock().unwrap_or_else(|e| e.into_inner());
        while *n > 0 {
            n = self
                .scenes
                .changed
                .wait(n)
                .unwrap_or_else(|e| e.into_inner());
        }
    }

    /// [`RasterThread::wait_drawn`], and then waits until all that was
    /// sent to the thread before this is carried out and the device has
    /// finished what Flutter GPU gave it, so that what an application made
    /// through Flutter GPU and let go of is off the device: for the leak
    /// harness, whose reading of memory otherwise has, or has not, what an
    /// ended application's objects were in (#355). An image of a frame's is
    /// not: those go with the next frame.
    ///
    /// Not done if the device did not finish within ten seconds, or the
    /// thread is ending or has gone: the reading is then as likely as before
    /// to have what was let go of. A pipeline being built is waited for, for
    /// as long, where the target is neither a window nor a display. Done at
    /// once on a device that is lost, with nothing freed. With it, what the
    /// device has from the driver at that moment ([`Settled::reserved`]).
    pub fn wait_settled(&self) -> Settled {
        self.wait_drawn();
        let (answer, settled) = mpsc::channel();
        if self
            .tx
            .as_ref()
            .is_some_and(|tx| tx.send(Work::Settled(answer)).is_ok())
        {
            settled.recv().unwrap_or_default()
        } else {
            Settled::default()
        }
    }

    /// The glyph atlas's counters as of the last frame drawn; after
    /// [`RasterThread::wait_drawn`], as of every frame submitted.
    pub fn atlas_counts(&self) -> AtlasCounts {
        *self.scenes.atlas.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The device memory allocated as of the last frame drawn.
    pub fn memory_used(&self) -> MemoryUsed {
        self.scenes
            .memory
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .last
    }

    /// The least and the most device memory of each kind allocated as any
    /// frame was drawn since this was last asked, `None` if none was, and
    /// starts a new span. Where the most at once ([`Rastered::memory_peak`])
    /// says how high a run went, this says when. A leak raises both, span
    /// after span. Without one, the most moves with what the application
    /// has dropped and the collector has not found, and the least with
    /// whether a frame was drawn while commands were held (#133).
    pub fn take_memory_range(&self) -> Option<(MemoryUsed, MemoryUsed)> {
        self.scenes
            .memory
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .range
            .take()
    }

    /// What uploads a decoded image, ahead of the frame that draws it unless
    /// a frame is waiting (`UploadTurns`): for [`fl_ui::set_image_sink`].
    /// Never waits.
    pub fn uploader(&self) -> impl Fn(Arc<ImageData>) + Send + 'static {
        let tx = self.tx.clone();
        move |image| {
            // Nothing to upload, and what it was made from is not to be held
            // for longer than its frame.
            if image.is_snapshot() || image.texture().is_some() {
                return;
            }
            if let Some(tx) = &tx {
                let _ = tx.send(Work::Upload(image));
            }
        }
    }

    /// What carries out what Flutter GPU makes and writes: for
    /// `fl_ui::gpu::set_sink`. Never waits; false once the thread has gone.
    pub fn gpu_sink(&self) -> impl Fn(fl_ui::gpu::Command) -> bool + Send + Sync + 'static {
        let tx = Mutex::new(self.tx.clone());
        move |command| {
            let tx = tx.lock().unwrap_or_else(|e| e.into_inner());
            tx.as_ref()
                .is_some_and(|tx| tx.send(Work::Gpu(command)).is_ok())
        }
    }

    /// What reads an image back for `Image.toByteData`: for
    /// [`fl_ui::set_readback_sink`]. Never waits; a readback the thread is
    /// gone for answers with why when it is dropped.
    pub fn reader(&self) -> impl Fn(fl_ui::Readback) + Send + 'static {
        let tx = self.tx.clone();
        move |readback| {
            if let Some(tx) = &tx {
                let _ = tx.send(Work::Readback(readback));
            }
        }
    }

    /// What has the last scene drawn again, where the target is one that
    /// can lose what it shows: a display, when its session comes back from
    /// a switch of terminals, and the app has nothing new to draw. Never
    /// waits, and is no frame of the app's: it counts as none.
    /// What wakes the thread for an external texture
    /// (`fl_ui::set_texture_wake`): a frame its producer marked, or its
    /// unregistering. The last scene that showed a texture is drawn again,
    /// and counts as a frame; an unregistered texture's image is destroyed
    /// and its producer told, whatever is drawn. Never waits.
    pub fn texture_waker(&self) -> impl Fn() + Send + Sync + 'static {
        let tx = self.tx.clone();
        move || {
            if let Some(tx) = &tx {
                let _ = tx.send(Work::Textures);
            }
        }
    }

    /// Names what is called, once and from the raster thread, if the GPU
    /// device is lost, as a GPU reset loses it. By then nothing more is
    /// drawn and Flutter GPU is off (`fl_ui::gpu::lost`); what is named
    /// here ends the run, so that whoever started it can start it again,
    /// where the display would otherwise stay as it was (#133).
    pub fn if_device_lost(&self, then: impl FnOnce() + Send + 'static) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(Work::IfLost(Box::new(then)));
        }
    }

    /// The system is short of memory: the thread lets go of what it can
    /// make again, between frames, the glyphs the last frame did not draw,
    /// the fills kept across frames and the upload buffers kept for the
    /// next upload among it. The frame on the screen stays. What to call
    /// from any thread, as often as memory is said to be short: each call
    /// costs the next frames what they draw of what went.
    pub fn trimmer(&self) -> impl Fn() + Send + Sync + 'static {
        let tx = self.tx.clone();
        move || {
            if let Some(tx) = &tx {
                let _ = tx.send(Work::Trim);
            }
        }
    }

    pub fn redrawer(&self) -> impl Fn() + Send + 'static {
        let tx = self.tx.clone();
        move || {
            if let Some(tx) = &tx {
                let _ = tx.send(Work::Again);
            }
        }
    }

    /// Draws what is queued, stops the thread and says what it did.
    pub fn finish(mut self) -> Rastered {
        self.stop()
    }

    fn stop(&mut self) -> Rastered {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(Work::Finish);
        }
        match self.thread.take().map(JoinHandle::join) {
            Some(Ok(r)) => r,
            Some(Err(_)) => Rastered {
                error: Some("the raster thread panicked".into()),
                ..Rastered::default()
            },
            None => Rastered::default(),
        }
    }
}

impl Drop for RasterThread {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

/// Whether `scene` draws just what `shown`, the last scene drawn, does.
/// Pictures kept from frame to frame are one object, and are not walked.
///
/// Never of a scene that shows an external texture or one of Flutter GPU's:
/// the scene names the texture, and what it holds may be new.
fn same_picture(shown: &Scene, scene: &Scene, gpu_textures: bool) -> bool {
    let textured = |op: &LayerOp| matches!(op, LayerOp::AddTexture { .. });
    !scene.ops.iter().any(textured)
        && shown == scene
        && (!gpu_textures || textures_in_scene(scene).is_empty())
}

/// `FL_RASTER_DRAW_ALL` as read once: whether every frame is drawn, one the
/// same as the last among them. Unset, empty or `0`, no.
fn draws_all() -> bool {
    std::env::var("FL_RASTER_DRAW_ALL").is_ok_and(|v| !matches!(v.trim(), "" | "0"))
}

/// `FL_RASTER_LOSE_DEVICE` as read once: the frame after which the device
/// is said to be lost, for a test of what a lost device does where none is
/// lost. Unset, empty or no number above 0, never.
fn lose_device_at() -> Option<u64> {
    let value = std::env::var("FL_RASTER_LOSE_DEVICE").ok()?;
    if value.trim().is_empty() {
        return None;
    }
    let frame = value.trim().parse::<u64>().ok().filter(|frame| *frame > 0);
    if frame.is_none() {
        eprintln!("fl-raster: FL_RASTER_LOSE_DEVICE={value:?} is not a frame above 0; ignored");
    }
    frame
}

/// Answers the readbacks kept back and those in `backlog` with the device's
/// loss, in the order they were asked for, and leaves the rest of it.
fn refuse_readbacks(kept_back: &mut Vec<fl_ui::Readback>, backlog: &mut VecDeque<Work>) {
    let refuse = |readback: fl_ui::Readback| readback.answer(Err("the GPU device is lost".into()));
    kept_back.drain(..).for_each(refuse);
    for work in std::mem::take(backlog) {
        match work {
            Work::Readback(readback) => refuse(readback),
            work => backlog.push_back(work),
        }
    }
}

/// The device is lost: said, Flutter GPU is told, which tells every
/// callback waiting false and takes nothing more; what waits on the device
/// is let go of; the loss is the run's failure unless something failed
/// before it; and `then`, if there is one, ends the run.
fn device_lost<T: Target>(
    target: &mut T,
    r: &mut Rastered,
    then: Option<Box<dyn FnOnce() + Send>>,
) {
    eprintln!(
        "fl-raster: the GPU device is lost; nothing more is drawn, Flutter GPU is off, and the \
         run ends"
    );
    fl_ui::gpu::lost();
    target.device().gpu.abandon();
    r.error
        .get_or_insert_with(|| "the GPU device is lost".to_owned());
    if let Some(then) = then {
        then();
    }
}

/// Has an image read back, for whoever asked (`Image.toByteData`): they are
/// answered on the thread that converts it, which waits for the device.
fn read_back<T: Target>(target: &mut T, readback: fl_ui::Readback) {
    // Settled first: what it draws or uploads can free a dead image a
    // frame is still drawing from, and nothing it reads may still be being
    // written.
    let settled = target.settle();
    let format = target.format();
    let read = target
        .device()
        .begin_reading(&readback.image, format, settled);
    match read {
        Ok(reading) => readback.answer_with(reading.bytes, move || {
            reading.finish().map_err(|e| e.to_string())
        }),
        Err(e) => readback.answer(Err(e.to_string())),
    }
}

/// Carries out one of Flutter GPU's commands, or holds it behind what the
/// device has not finished; after a failure, says it was refused.
fn carry_out_gpu<T: Target>(target: &mut T, r: &Rastered, command: fl_ui::gpu::Command) {
    // After a failure the device is not asked for more; what
    // the application made is let go of all the same.
    let bytes = command.bytes();
    // A texture a frame was given to draw outlasts that frame.
    // Where the frame cannot be waited for, the texture stays
    // on the device until the device goes: kept too long, and
    // not sampled once it is gone.
    let mut kept = false;
    if let fl_ui::gpu::Command::DestroyTexture { id } = &command {
        if target.device().gpu.shown(*id) {
            // Not waited for once the run has failed: the device may have
            // stopped, and each would wait as long again.
            if r.error.is_none() && target.settle() {
                target.device().gpu.settled();
            } else {
                kept = true;
            }
        }
    }
    if kept {
        // Nothing to say it to: its `Texture` is gone.
        fl_ui::gpu::carried_out(bytes);
    } else if r.error.is_none() || command.destroys() {
        // Carried out now, or held behind what the device has
        // not finished: its bytes wait until it is.
        let Device { ctx, gpu, .. } = target.device();
        gpu.apply(ctx, command);
    } else {
        // Not made, not written or not drawn: said, so the
        // application's next use of it is refused and not
        // taken as done, and a submission's callback is told.
        command.refused();
        fl_ui::gpu::carried_out(bytes);
    }
}

/// Takes out of `backlog` Flutter GPU's commands that may be carried out
/// before the work ahead of them: what is made, written or submitted, in
/// the order sent, up to the first destroy, readback, end or loss. The
/// stock engine's are carried out on the UI thread, ahead of the raster
/// thread's frames (#201). A destroy keeps its turn, after the
/// scenes that may draw what it lets go of, and a readback reads what was
/// sent before it. So does one that writes a texture a scene ahead shows,
/// `next`, about to be drawn, or one queued, with all that follow it: an
/// application that draws into two textures in turn would have a later
/// picture shown in place of the scene's own, and then the one between them.
fn passing_commands(
    next: Option<&Queued>,
    backlog: &mut VecDeque<Work>,
) -> Vec<fl_ui::gpu::Command> {
    let mut passing = Vec::new();
    let mut i = 0;
    while i < backlog.len() {
        match &backlog[i] {
            Work::Gpu(command) if !command.destroys() => {
                let ahead = backlog.iter().take(i).filter_map(|w| match w {
                    Work::Scene(queued) => Some(queued),
                    _ => None,
                });
                let ahead: Vec<&Queued> = next.into_iter().chain(ahead).collect();
                if command.writes_texture(|id| ahead.iter().any(|q| q.shows(id))) {
                    break;
                }
                if let Some(Work::Gpu(command)) = backlog.remove(i) {
                    passing.push(command);
                }
            }
            Work::Scene(..)
            | Work::Upload(_)
            | Work::Again
            | Work::Trim
            | Work::Textures
            | Work::Built(_) => i += 1,
            Work::Gpu(_)
            | Work::Readback(_)
            | Work::IfLost(_)
            | Work::Settled(_)
            | Work::Finish => break,
        }
    }
    passing
}

/// Which uploads go ahead of a frame that waits. A frame puts what it shows
/// on the device itself where it is not there yet, so none has to: a few go
/// ahead of each, so that an application that always has a frame waiting
/// still has its images uploaded before they are shown (#340).
#[derive(Default)]
struct UploadTurns {
    /// What uploads have taken since the last frame was begun.
    spent: Duration,
    /// Whether uploads wait for the next frame to make room.
    waiting: bool,
    /// Whether a frame was let by for that since the last upload.
    let_by: bool,
}

impl UploadTurns {
    /// Whether an upload lets a waiting frame go first: once the uploads
    /// since the last frame have had [`UPLOADS_A_FRAME`], or where it would
    /// wait for the device (`room` false), which the frame's taking what is
    /// recorded saves. One frame is let by for that, and no more: a frame
    /// nobody sees takes nothing.
    fn yields(&mut self, room: bool) -> bool {
        self.waiting |= !room && !self.let_by;
        self.waiting || self.spent >= UPLOADS_A_FRAME
    }

    fn uploaded(&mut self, took: Duration) {
        self.spent += took;
        self.waiting = false;
        self.let_by = false;
    }

    fn frame_begun(&mut self) {
        self.spent = Duration::ZERO;
        self.let_by |= std::mem::take(&mut self.waiting);
    }
}

/// What `image` holds in host memory until it is uploaded, if it has not
/// been.
fn upload_bytes(image: &ImageData) -> u64 {
    let texels = u64::from(image.width) * u64::from(image.height);
    texels.saturating_mul(image.format.bytes() as u64)
}

/// Puts `image`, and the uploads at the front of `backlog` that would let
/// the frame go first as it does, in at `at` ([`behind_next_scene`]), in the
/// order they were in.
fn put_off(image: Arc<ImageData>, backlog: &mut VecDeque<Work>, at: usize) {
    let with_it = backlog
        .iter()
        .take_while(|w| matches!(w, Work::Upload(_)))
        .count();
    backlog.push_front(Work::Upload(image));
    backlog.make_contiguous()[..=at].rotate_left(with_it + 1);
}

/// The place in `backlog` of an upload that lets the next frame go first:
/// behind it and the uploads put off before. None where no frame waits, or
/// one waits only behind what is to find every upload sent before it done;
/// or where more waits already than may ([`MAX_PUT_OFF_BYTES`]).
fn behind_next_scene(backlog: &VecDeque<Work>) -> Option<usize> {
    let scene = backlog
        .iter()
        .take_while(|w| {
            !matches!(
                w,
                Work::Readback(_) | Work::Settled(_) | Work::IfLost(_) | Work::Finish
            )
        })
        .position(|w| matches!(w, Work::Scene(_)))?;
    let put_off = backlog
        .iter()
        .skip(scene + 1)
        .take_while(|w| matches!(w, Work::Upload(_)))
        .count();
    let held = backlog.iter().fold(0u64, |held, w| match w {
        Work::Upload(image) => held.saturating_add(upload_bytes(image)),
        _ => held,
    });
    (held < MAX_PUT_OFF_BYTES).then_some(scene + 1 + put_off)
}

/// Draws `scene` and shows it, with the wait for the frame before to reach
/// the screen between the two (#202): the frame is recorded and handed to
/// the GPU while the flip before is still pending, as it always was, and
/// committed once that is done, by when it may well be drawn. Meanwhile
/// Flutter GPU's commands sent since are carried out as they come, and the
/// submissions it waits on asked after, rather than held up behind the flip;
/// other work stays in `backlog`, in its turn. A command carried out here
/// comes after the scene, and the next frame draws what it does.
///
/// A device that is behind is waited for as long as it goes on, the flip
/// being behind all it was given before: the app waits for the raster
/// thread in turn, and so is held to the device's pace. A run that is to end
/// ([`fl_ui::gpu::end_soon`]) does not wait, and leaves the frame unshown.
fn draw_frame<T: Target>(
    target: &mut T,
    r: &Rastered,
    rx: &Receiver<Work>,
    backlog: &mut VecDeque<Work>,
    scene: &Scene,
) -> Result<Option<Vec<u8>>, RasterError> {
    // Nothing stands in yet: one not drawn, or with nothing of Flutter GPU's
    // to show, is not to be drawn again for what the frame before waited for.
    target.device().gpu.stand_in(&[]);
    if fl_ui::gpu::ending() && target.flip_pending() {
        return Ok(None);
    }
    let watched = target.is_watched() && target.device().gpu.textures() > 0;
    let shown = watched.then(|| textures_drawn(scene));
    if let Some(shown) = &shown {
        target.device().gpu.stand_in(shown);
    }
    let drawn = target.draw_unshown(scene);
    target.device().gpu.stood_in();
    let pixels = drawn?;
    if target.flip_pending() {
        let begun = Instant::now();
        await_flip(target, r, rx, backlog);
        target.drawn_and_waiting(None);
        target.device().stages.flip.add(begun);
        if fl_ui::gpu::ending() && target.flip_pending() {
            return Ok(pixels);
        }
    }
    // Drawn over there if the display was set up anew meanwhile, with what
    // stands in now: commands were carried out since.
    if let Some(shown) = &shown {
        target.device().gpu.stand_in_again(shown);
    }
    let done = target.show(scene);
    target.device().gpu.stood_in();
    done?;
    Ok(pixels)
}

/// Waits, before `next` is drawn, for the commands that write a texture it
/// shows and are held, the device being behind: whether the wait ended as
/// it should. All were sent before it, as none sent after passes it
/// ([`passing_commands`]).
/// Drawn before them, it would show the texture as it was: an application
/// that draws into two in turn then had an older picture shown between two
/// newer ones. The device is asked, and not waited for. No longer than it
/// goes on: once it gives up on a submission the scene is drawn as things
/// are; nor longer than the run goes on.
fn await_commands<T: Target>(target: &mut T, next: &Queued) -> bool {
    let begun = Instant::now();
    let given_up = target.device().gpu.given_up();
    let watched = target.is_watched();
    loop {
        let Device { ctx, gpu, .. } = target.device();
        if !gpu.holds_write(|id| next.shows(id)) {
            return true;
        }
        if ctx.is_lost() || fl_ui::gpu::ending() || gpu.given_up() != given_up {
            return false;
        }
        // A pipeline may be minutes in the building: the scene is drawn
        // without what waits for it, and again after ([`Work::Built`]). Not
        // one that takes a snapshot of it, which is drawn once, whether or
        // not it draws it besides.
        if gpu.builds() && watched {
            let kept = textures_in_snapshots(&next.scene);
            if !gpu.holds_write(|id| kept.contains(&id)) {
                return true;
            }
        }
        if begun.elapsed() >= gpu::SAID_SLOW_AFTER {
            gpu.say_slow();
        }
        let long = begun.elapsed() >= Duration::from_secs(1);
        std::thread::sleep(if long { LONG_FLIP_SLICE } else { FLIP_SLICE });
        let Device { ctx, gpu, .. } = target.device();
        gpu.poll(ctx);
    }
}

/// Puts `work` behind the rest, but an external texture's new frame that one
/// already there will draw: a long wait would gather one for each the
/// producer made.
fn queue(backlog: &mut VecDeque<Work>, work: Work) {
    let drawn = matches!(work, Work::Textures)
        && backlog
            .iter()
            .rev()
            .take_while(|w| !matches!(w, Work::Scene(..)))
            .any(|w| matches!(w, Work::Textures));
    if !drawn {
        backlog.push_back(work);
    }
}

/// The wait in [`draw_frame`]. Given up on once the device has finished
/// nothing for as long as one that has stopped, or is lost, which the
/// frame's commit then meets; or once the run is to end. Only what the
/// device had before the wait counts: the flip is behind no more than that,
/// and an application may give it more meanwhile.
fn await_flip<T: Target>(
    target: &mut T,
    r: &Rastered,
    rx: &Receiver<Work>,
    backlog: &mut VecDeque<Work>,
) {
    let begun = Instant::now();
    let given = target.device().gpu.given();
    let mut since = begun;
    // Said before each wait, in which the flip may be heard: to the
    // length of a wait, and never early, so a frame is at worst taken for
    // one finished later than it was.
    let mut drawn = false;
    let mut note_drawn = |target: &mut T| {
        if !drawn && target.frame_drawn() {
            drawn = true;
            target.drawn_and_waiting(Some(Instant::now()));
        }
    };
    note_drawn(target);
    while target.flip_pending() && !target.device().ctx.is_lost() && !fl_ui::gpu::ending() {
        let gpu = &mut target.device().gpu;
        since = gpu.progressed(given).map_or(since, |p| p.max(since));
        if since.elapsed() >= gpu.given_up_after() {
            break;
        }
        if begun.elapsed() >= gpu::SAID_SLOW_AFTER {
            gpu.say_slow();
        }
        while let Ok(next) = rx.try_recv() {
            queue(backlog, next);
        }
        // The flip is looked at again between commands, so the commit is
        // not held up by a batch that arrived as it landed: what is left of
        // it goes back to the front, in order, to pass the next frame.
        let mut passing = passing_commands(None, backlog).into_iter();
        while let Some(command) = passing.next() {
            carry_out_gpu(target, r, command);
            if !target.flip_pending() {
                for command in passing.rev() {
                    backlog.push_front(Work::Gpu(command));
                }
                return;
            }
        }
        if target.device().gpu.pending() {
            let Device { ctx, gpu, .. } = target.device();
            gpu.poll(ctx);
        }
        let long = begun.elapsed() >= Duration::from_secs(1);
        note_drawn(target);
        target.wait_flip(if long { LONG_FLIP_SLICE } else { FLIP_SLICE });
    }
}

/// Makes the thread's target with `make`, says on `ready` whether it was
/// made and at what size, and draws what arrives on `rx` into it.
fn raster_main<T: Target>(
    make: impl FnOnce() -> Result<T, RasterError>,
    capture: Option<&Path>,
    rx: &Receiver<Work>,
    ready: &mpsc::Sender<Result<Ready, RasterError>>,
    in_flight: &InFlight,
) -> Rastered {
    /// Says the thread is gone when it is, a panic's unwinding included.
    struct Gone<'a>(&'a InFlight);
    impl Drop for Gone<'_> {
        fn drop(&mut self) {
            self.0.gone();
        }
    }
    let _gone = Gone(in_flight);
    let masks;
    let mut target = match make() {
        Ok(mut t) => {
            let d = t.device();
            let measure = gpu::measures_stencil_masks();
            let gpu = gpu::describe(&d.ctx, measure);
            masks = gpu
                .as_ref()
                .filter(|_| measure)
                .map(|g| g.stencil_masks.clone());
            let _ = ready.send(Ok(Ready {
                size: (d.width, d.height),
                gpu,
            }));
            t
        }
        Err(e) => {
            let _ = ready.send(Err(e));
            return Rastered::default();
        }
    };
    // After `ready`: whoever spawned the thread goes on to start the app
    // while this is done.
    {
        let Device { ctx, glyphs, .. } = target.device();
        glyphs.warm(ctx);
        if let Some(masks) = &masks {
            gpu::measure_stencil_masks(ctx, masks);
        }
    }
    // Only where someone watches the frames.
    let mut ahead = target.is_watched().then(BuildAhead::default);
    let mut pass_buffers_due = target.device().needs_pass_buffers_ahead();
    let (width, height) = (target.device().width, target.device().height);
    let mut r = Rastered {
        width,
        height,
        ..Rastered::default()
    };
    // Until the UI side hangs up. After a failure the rest are taken and
    // dropped, so the UI thread is never left waiting on a full queue.
    let keeps = target.loses_its_frame();
    let mut last_scene: Option<Arc<Scene>> = None;
    // The scene on the screen, where the target says it stays there, and
    // when it was drawn: one the same as it is not drawn, for [`SAME_FOR`].
    // Not in a run told to lose its device, which
    // counts the frames drawn until then.
    let skips = lose_device_at().is_none() && !draws_all();
    let mut on_screen: Option<(Arc<Scene>, Instant)> = None;
    let mut damage_check = damage::Check::asked();
    // The scene drawn last, for a target that draws what changes of it; and
    // whether Flutter GPU ever had a texture, which one let go of since may
    // have shown.
    let mut drawn_last: Option<Arc<Scene>> = None;
    let mut had_textures = false;
    // The last scene that showed an external texture, while it is the last
    // scene: what a texture's new frame draws again.
    let mut textured: Option<Arc<Scene>> = None;
    // The readbacks asked for while Flutter GPU's commands were held.
    let mut kept_back: Vec<fl_ui::Readback> = Vec::new();
    let mut idle_since = Instant::now();
    // How long after `idle_since` the kept upload buffers are to be given
    // back, if anything was done since they last were, or the one for
    // reading back is still kept. Not once a second of an idle spell, but
    // while a picture is being read back.
    let mut upload_buffers_due: Option<Duration> = None;
    // Times in this idle spell that a frame was not finished when they
    // were: asked again a second later, [`UPLOAD_BUFFERS_TRIES`] at most.
    let mut upload_buffers_tries = 0;
    // What to call if the device is lost, and whether it has been.
    let mut if_lost: Option<Box<dyn FnOnce() + Send>> = None;
    let mut lost = false;
    let lose_at = lose_device_at();
    // Work taken off the channel ahead of its turn, to find the commands
    // that pass it ([`passing_commands`]), and taken in its turn from here.
    let mut backlog: VecDeque<Work> = VecDeque::new();
    let mut upload_turns = UploadTurns::default();
    // The last scene drawn, while the drawing of something it shows is
    // held, for a Flutter GPU pipeline to be built most often.
    let mut waiting: Option<Queued> = None;
    loop {
        // What Flutter GPU waits on the device for is asked after between
        // frames, and never waited for: a submission's callback is told
        // when the device has finished it, with no other work arriving to
        // say so (#133).
        if target.device().gpu.pending() {
            let Device { ctx, gpu, .. } = target.device();
            gpu.poll(ctx);
        }
        // What was kept back while commands were held, now that every
        // command sent before it is carried out: a readback in its turn.
        if !target.device().gpu.holds() {
            for readback in kept_back.drain(..) {
                read_back(&mut target, readback);
            }
        }
        // A device lost, as a GPU reset loses it, is found here whoever met
        // it, a frame or something of Flutter GPU's, the poll just above
        // among them, and before anything is waited for.
        if !lost && target.device().is_lost() {
            lost = true;
            // Those asked for and not carried out are answered first, as
            // the run ends with what is answered by then.
            while let Ok(next) = rx.try_recv() {
                queue(&mut backlog, next);
            }
            refuse_readbacks(&mut kept_back, &mut backlog);
            device_lost(&mut target, &mut r, if_lost.take());
        }
        // Their pixels are gone, so what drew them would draw anything.
        if target.device().images.take_lost() && !lost && r.error.is_none() {
            let error = "images could not be put on the device".to_string();
            eprintln!("fl-raster: {error}; no frame is drawn after it");
            r.error = Some(error);
        }
        let built = {
            let gpu = &target.device().gpu;
            waiting.take_if(|s| !gpu.holds_write(|id| s.shows(id)))
        };
        let work = if let Some(built) = built {
            Work::Built(built.scene)
        } else if let Some(work) = backlog.pop_front() {
            work
        } else if target.device().gpu.pending() {
            let interval = target.device().gpu.poll_interval();
            match rx.recv_timeout(interval) {
                Ok(work) => work,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    // What waits for nothing to be asked for a while still
                    // gets its turn while the device is slow.
                    let idle = idle_since.elapsed();
                    if pass_buffers_due
                        && r.frames > 0
                        && r.error.is_none()
                        && idle >= PASS_BUFFERS_IDLE
                    {
                        pass_buffers_due = false;
                        let format = target.format();
                        r.pass_buffers_ahead = target.device().make_pass_buffers_due(format);
                    } else if idle >= PIPELINES_SETTLE
                        && (target.device().pipelines_stale() || target.device().memory_stale())
                    {
                        target.device().save_pipelines();
                        target.device().save_memory(false);
                    }
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        } else if target.device().images.recorded() && !target.device().images.reading() {
            // Not while a picture is read back: this would wait for that. It
            // took what was recorded before it along, and what is recorded
            // since goes with the next frame, or here once it is taken.
            match rx.recv_timeout(UPLOADS_IDLE) {
                Ok(work) => work,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    // Not while Flutter GPU is waited on, above: this would
                    // wait for it too.
                    target.device().finish_uploads();
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        } else if r.frames > 0 && r.error.is_none() && target.device().blocks_due() {
            // Once it has been idle that long, one a turn with no wait
            // between them but to see that nothing has been asked.
            match rx.recv_timeout(PASS_BUFFERS_IDLE.saturating_sub(idle_since.elapsed())) {
                Ok(work) => work,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    target.device().hold_blocks();
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        } else if let Some((at, idle)) = ahead
            .as_mut()
            .filter(|_| r.frames > 0 && r.error.is_none())
            .and_then(|ahead| ahead.due(target.format()))
        {
            match rx.recv_timeout(idle) {
                Ok(work) => work,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let format = target.format();
                    let took = target.device().build_ahead(format, at);
                    r.pipelines_ahead += u64::from(took.is_some());
                    if let Some(ahead) = &mut ahead {
                        ahead.built(at, took);
                    }
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        } else if pass_buffers_due && r.frames > 0 && r.error.is_none() {
            match rx.recv_timeout(PASS_BUFFERS_IDLE) {
                Ok(work) => work,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    pass_buffers_due = false;
                    let format = target.format();
                    r.pass_buffers_ahead = target.device().make_pass_buffers_due(format);
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        } else if target.device().pipelines_stale() || target.device().memory_stale() {
            match rx.recv_timeout(PIPELINES_SETTLE) {
                Ok(work) => work,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    target.device().save_pipelines();
                    target.device().save_memory(false);
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        } else if let Some(due) = upload_buffers_due {
            match rx.recv_timeout(due.saturating_sub(idle_since.elapsed())) {
                Ok(work) => work,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    // What the last frames hold first, so that it is
                    // among what is given back.
                    let unfinished = target.retire_finished();
                    // Asked again for as long as a picture is read back: it
                    // has a buffer of its own until it is taken, behind those
                    // converted before it, and may find the device lost.
                    let reading = target.device().images.reading();
                    let (given, left) = target.device().release_idle_buffers();
                    r.upload_buffers_released += given;
                    upload_buffers_tries += u32::from(!reading);
                    let again =
                        reading || unfinished > 0 && upload_buffers_tries < UPLOAD_BUFFERS_TRIES;
                    // Else once more, for the one kept for reading back: a
                    // spell late at most, and never in a hurry.
                    upload_buffers_due = if again {
                        Some(UPLOAD_BUFFERS_IDLE)
                    } else {
                        left.map(|left| left.max(UPLOAD_BUFFERS_IDLE))
                    };
                    // The next try is that long from this one. Nothing else
                    // reads the time here: every branch before this one
                    // was not due, and becomes due only with work, which
                    // sets it again.
                    idle_since = Instant::now();
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        } else {
            match rx.recv() {
                Ok(work) => work,
                Err(_) => break,
            }
        };
        idle_since = Instant::now();
        upload_buffers_due = Some(UPLOAD_BUFFERS_IDLE);
        upload_buffers_tries = 0;
        if let Some(ahead) = &mut ahead {
            ahead.interrupted();
        }
        // Before a frame is drawn, which may hold this thread for a vsync
        // or more: Flutter GPU's commands sent since are carried out first,
        // so a submission reaches the device without waiting behind the
        // frames queued ahead of it (#201).
        if matches!(work, Work::Scene(..) | Work::Again | Work::Textures) {
            while let Ok(next) = rx.try_recv() {
                queue(&mut backlog, next);
            }
            let next = match &work {
                Work::Scene(queued) => Some(queued),
                _ => None,
            };
            for command in passing_commands(next, &mut backlog) {
                carry_out_gpu(&mut target, &r, command);
            }
            // The last scene drawn again, with a newer one queued, could
            // show what a command that passed it wrote for a scene after
            // that one: the newer is drawn first, and then again.
            if matches!(work, Work::Again | Work::Textures) {
                if let Some(at) = backlog.iter().position(|w| matches!(w, Work::Scene(_))) {
                    let same =
                        |w: &Work| std::mem::discriminant(w) == std::mem::discriminant(&work);
                    let mut after = backlog
                        .iter()
                        .skip(at + 1)
                        .skip_while(|w| matches!(w, Work::Upload(_)));
                    if !after.next().is_some_and(same) {
                        backlog.insert(at + 1, work);
                    }
                    continue;
                }
            }
        }
        // What the scene drawn below asked to be called once it is.
        let mut drawn_then = None;
        // And what to tell of the time it took.
        let mut timed = None;
        // Whether it is a frame of the app's, and not one drawn again for
        // what a scene shows having changed under it.
        let app_frame = matches!(work, Work::Scene(_));
        let scene = match work {
            Work::Built(scene) => {
                while let Ok(next) = rx.try_recv() {
                    queue(&mut backlog, next);
                }
                // A newer one is on its way, and shows it.
                if r.error.is_some() || backlog.iter().any(|w| matches!(w, Work::Scene(_))) {
                    continue;
                }
                scene
            }
            Work::Scene(queued) => {
                in_flight.took();
                upload_turns.frame_begun();
                let taken = Instant::now();
                target.device().stages.queue.add(queued.at);
                if r.error.is_none()
                    && !await_commands(&mut target, &queued)
                    && fl_ui::gpu::ending()
                {
                    // Not drawn, as it would show an older picture.
                    in_flight.done();
                    continue;
                }
                drawn_then = queued.then;
                timed = queued.timed.map(|timed| (timed, taken));
                let s = queued.scene;
                if keeps {
                    last_scene = Some(Arc::clone(&s));
                }
                textured = s
                    .ops
                    .iter()
                    .any(|op| matches!(op, LayerOp::AddTexture { .. }))
                    .then(|| Arc::clone(&s));
                s
            }
            Work::Textures => {
                if r.error.is_some() {
                    continue;
                }
                match textured.as_ref() {
                    // A frame of its own: drawn, counted and captured as one.
                    Some(s) => Arc::clone(s),
                    None => {
                        // Nothing shows a texture: only the unregistered
                        // are let go of.
                        // A frame that could not be waited for may draw
                        // them still: the next of these tries again.
                        if target.settle() {
                            target.device().release_textures();
                        }
                        continue;
                    }
                }
            }
            Work::Finish => break,
            Work::IfLost(then) => {
                if lost {
                    // Another run on this thread, whose device was lost
                    // before it began: told as the first was.
                    fl_ui::gpu::lost();
                    then();
                } else {
                    if_lost = Some(then);
                }
                continue;
            }
            Work::Trim => {
                if r.error.is_none() {
                    // What the last frames hold first, so that it is among
                    // what is given back.
                    target.retire_finished();
                    // A frame still drawing may sample the glyph pages:
                    // where it cannot be waited for, they stay for now.
                    let settled = target.settle();
                    r.upload_buffers_released += target.device().trim(settled);
                    r.trims += 1;
                    // What stayed is given back when next idle.
                    upload_buffers_due = Some(UPLOAD_BUFFERS_IDLE);
                    upload_buffers_tries = 0;
                    idle_since = Instant::now();
                }
                continue;
            }
            Work::Again => {
                // Not a frame of the app's, and its failing is not the
                // run's: the card may not be back, and the next scene, or
                // the next of these, finds out. That scene is drawn whatever
                // it is: this may not have been.
                on_screen = None;
                drawn_last = None;
                target.changed(damage::Damage::All);
                if let (None, Some(scene)) = (&r.error, &last_scene) {
                    // A loss it meets is the context's, and found above.
                    let _ = draw_frame(&mut target, &r, rx, &mut backlog, scene);
                }
                continue;
            }
            Work::Upload(image) => {
                // A failed upload is retried, and named, by the frame that
                // draws the image.
                if r.error.is_none() && !target.device().images.has(&image) {
                    while let Ok(next) = rx.try_recv() {
                        queue(&mut backlog, next);
                    }
                    if let Some(at) = behind_next_scene(&backlog) {
                        let room = target.device().images.has_room(upload_bytes(&image));
                        if upload_turns.yields(room) {
                            put_off(image, &mut backlog, at);
                            continue;
                        }
                    }
                    let begun = Instant::now();
                    // What it replaces is held for the frames that may draw
                    // it (#203).
                    let _ = target.device().upload(&image);
                    upload_turns.uploaded(begun.elapsed());
                }
                continue;
            }
            Work::Gpu(command) => {
                carry_out_gpu(&mut target, &r, command);
                continue;
            }
            Work::Settled(answer) => {
                // As at the end of a run: what an application let go of
                // is off the device, not held behind a submission or kept
                // for a write the context waits on. A pipeline being built
                // is waited for where no one watches, as there.
                let builds = !target.is_watched();
                let Device { ctx, gpu, .. } = target.device();
                let done = gpu.settle_all(ctx, GPU_SETTLE, builds);
                let _ = answer.send(Settled {
                    done,
                    reserved: memory_reserved_now(ctx),
                });
                continue;
            }
            Work::Readback(readback) => {
                // In its turn: after the commands sent before it, which
                // are held while the device is behind.
                if target.device().gpu.holds() {
                    kept_back.push(readback);
                } else {
                    read_back(&mut target, readback);
                }
                continue;
            }
        };
        // Let go of before the frame is drawn, as `last_scene` is.
        if let Some((shown, drawn_at)) = on_screen.take() {
            let gpu_textures = target.device().gpu.textures() > 0;
            if app_frame
                && r.error.is_none()
                && waiting.is_none()
                && drawn_at.elapsed() < SAME_FOR
                // A frame is what takes them to the device.
                && !target.device().images.recorded()
                && target.still_shows()
                && same_picture(&shown, &scene, gpu_textures)
            {
                if drawn_last.is_some() {
                    drawn_last = Some(Arc::clone(&scene));
                }
                on_screen = Some((scene, drawn_at));
                r.frames += 1;
                r.unchanged += 1;
                // On the screen already.
                if let Some(then) = drawn_then {
                    then();
                }
                if let Some((timed, taken)) = timed {
                    timed(taken, Instant::now());
                }
                in_flight.done();
                continue;
            }
        }
        let presented = target.presented();
        let drawn = if r.error.is_some() {
            None
        } else {
            if target.repaints() {
                let device = target.device();
                had_textures |= device.gpu.textures() > 0;
                let size = (device.width, device.height);
                // Let go of here, before the frame is drawn.
                match drawn_last.take() {
                    Some(last) if target.compares() => {
                        target.compared(damage::damage(&last, &scene, size, had_textures));
                    }
                    _ => target.changed(damage::Damage::All),
                }
            }
            let drawn = draw_frame(&mut target, &r, rx, &mut backlog, &scene);
            waiting = target
                .device()
                .gpu
                .stands_in()
                .then(|| Queued::new(Arc::clone(&scene)));
            Some(drawn)
        };
        if let (Some(check), Some(Ok(Some(pixels)))) = (&mut damage_check, &drawn) {
            let device = target.device();
            let size = (device.width, device.height);
            check.frame(&scene, pixels, size, device.gpu.textures() > 0);
        }
        if target.repaints() && matches!(drawn, Some(Ok(_))) {
            drawn_last = Some(Arc::clone(&scene));
        }
        if skips && matches!(drawn, Some(Ok(_))) && target.still_shows() {
            on_screen = Some((scene, Instant::now()));
        } else {
            drop(scene);
        }
        let Some(drawn) = drawn else {
            in_flight.done();
            continue;
        };
        match drawn {
            Ok(pixels) => {
                // Only once it has been shown, where the target says: a
                // frame drawn and not presented is not one to have shown.
                let shown = match (presented, target.presented()) {
                    (Some(before), Some(now)) => now > before,
                    _ => true,
                };
                if let (Some(then), true) = (drawn_then, shown) {
                    then();
                }
                if let Some((timed, taken)) = timed {
                    timed(taken, Instant::now());
                }
                r.frames += 1;
                if lose_at == Some(r.frames) {
                    target.device().ctx.mark_lost();
                }
                // The frame before goes first: once a scene is done, one
                // frame's pixels are held, what `wait_drawn` measures by.
                r.last = pixels;
                // Before the scene counts as drawn, so a sample after
                // `wait_drawn` sees this frame's.
                let glyphs = &target.device().glyphs;
                *in_flight.atlas.lock().unwrap_or_else(|e| e.into_inner()) = AtlasCounts {
                    compactions: glyphs.atlas().compactions(),
                    growths: glyphs.atlas().growths(),
                    overflow_pages: glyphs.overflow_alive(),
                };
                let now = MemoryUsed::of(&target.device().ctx);
                {
                    let mut span = in_flight.memory.lock().unwrap_or_else(|e| e.into_inner());
                    span.last = now;
                    let (low, high) = span.range.get_or_insert((now, now));
                    low.device = low.device.min(now.device);
                    low.host = low.host.min(now.host);
                    high.device = high.device.max(now.device);
                    high.host = high.host.max(now.host);
                }
                in_flight.done();
                if let (Some(dir), Some(pixels)) = (capture, r.last.as_ref()) {
                    let file = dir.join(format!("frame-{:04}.png", r.frames));
                    if let Err(e) = write_png(&file, width, height, pixels) {
                        r.error = Some(format!("frame {}: {e}", r.frames));
                    }
                }
                // This frame is shown, and does not wait for it.
                target.device().hold_blocks();
            }
            // Interrupted in a wait: the frame is not shown, and the run
            // ends as it would have.
            Err(RasterError::Emblema(emblema::Error::Timeout { .. })) if fl_ui::gpu::ending() => {
                in_flight.done();
            }
            Err(e) => {
                in_flight.done();
                let error = format!("frame {}: {e}", r.frames + 1);
                // Said now, not only when the run ends: no frame is drawn
                // after this one, and on a display the last frame drawn
                // stays up, so the run looks hung until its end says why.
                // With the memory the device had then, for a failure that
                // something running out may explain (#418).
                let ctx = &target.device().ctx;
                let used = MemoryUsed::of(ctx);
                eprintln!(
                    "fl-raster: {error}; no frame is drawn after it (memory in use: device {} kB, host {} kB; reserved {} kB)",
                    used.device / 1024,
                    used.host / 1024,
                    memory_reserved_now(ctx) / 1024
                );
                r.error = Some(error);
            }
        }
    }
    // What is still referenced once the UI side is done: a leak shows here.
    let settled = target.settle();
    // A loss met by the last thing done is the run's failure all the same,
    // and the wait for the last frame may be the first to be told of it.
    if !lost && target.device().is_lost() {
        lost = true;
        device_lost(&mut target, &mut r, if_lost.take());
    }
    // The scenes kept to draw again are the last to name an image, and an
    // image `Texture.asImage` made is the last to name its texture. Let go
    // of here, a texture says so through the way in this thread reads
    // from, with no turn of the loop left to hear it, or to no one at all
    // once the application has ended. What is waiting is heard now, and
    // what was said to no one is found below, so the texture goes with
    // the application and not with the device.
    drop(last_scene);
    drop(drawn_last);
    drop(on_screen);
    drop(textured);
    drop(waiting);
    let rest = backlog
        .into_iter()
        .chain(std::iter::from_fn(|| rx.try_recv().ok()));
    for work in rest {
        let Work::Gpu(command) = work else {
            continue;
        };
        let bytes = command.bytes();
        // A texture goes only once the frames that may draw it are done;
        // otherwise it goes with the device.
        let waits = !settled && matches!(command, fl_ui::gpu::Command::DestroyTexture { .. });
        if waits {
            fl_ui::gpu::carried_out(bytes);
        } else if command.destroys() {
            let Device { ctx, gpu, .. } = target.device();
            gpu.apply(ctx, command);
        } else {
            command.refused();
            fl_ui::gpu::carried_out(bytes);
        }
    }
    // What was held is carried out, the destroys above among them, before
    // what is left is counted; and a readback kept back is answered.
    {
        // A display's run, or a window's, does not end minutes late for a
        // picture no one would see.
        let builds = !target.is_watched();
        let Device { ctx, gpu, .. } = target.device();
        gpu.settle(ctx, GPU_SETTLE, builds);
    }
    for readback in kept_back.drain(..) {
        // Not as what it reads was before what is still held.
        if target.device().gpu.holds() {
            readback.answer(Err("the run ended before it was drawn".into()));
        } else {
            read_back(&mut target, readback);
        }
    }
    let d = target.device();
    if settled {
        d.gpu.sweep(&mut d.ctx);
    }
    // Producers whose textures went in the last frames are told, here or,
    // where a frame may draw from one still, once the target has gone.
    if settled {
        d.release_textures();
    }
    // What frames may still be drawing from goes with the device, after its
    // target, if they could not be waited for.
    let finished = if settled {
        d.images.settled_through()
    } else {
        0
    };
    d.images.retire(&mut d.ctx, finished);
    // And every upload: one no frame took is sent now.
    if settled && d.images.finish(&mut d.ctx).is_ok() {
        d.images.free_buried(&mut d.ctx);
    }
    // Nor is it a success where one of these was the first to be told.
    if !lost && d.is_lost() {
        device_lost(&mut target, &mut r, if_lost.take());
    }
    let d = target.device();
    (r.width, r.height) = (d.width, d.height);
    r.gpu_images = d.images.len();
    r.gpu_bytes = d.images.bytes();
    r.gpu_buffers = d.gpu.buffers();
    r.gpu_textures = d.gpu.textures();
    r.gpu_pipelines = d.gpu.pipelines();
    r.gpu_recipes = d.gpu.take_recipes();
    r.atlas_side = d.glyphs.atlas().size();
    r.atlas_glyphs = d.glyphs.atlas().len();
    r.atlas_placements = d.glyphs.placements();
    r.atlas_uploads = d.glyphs.uploads();
    r.atlas_upload_bytes = d.glyphs.uploaded_bytes();
    let fills = d.images.fill_stats();
    r.fill_hits = fills.hits;
    r.fill_misses = fills.misses;
    r.fill_evictions = fills.evictions;
    r.fill_kept_bytes = fills.bytes as u64;
    r.stages = d.stages;
    d.save_pipelines();
    r.pipelines_loaded = d.compiled.as_ref().is_some_and(|c| c.loaded);
    d.save_memory(true);
    (r.blocks_held, r.blocks_held_in) = ((d.held.0.device, d.held.0.host), d.held.1);
    let blocks = d.ctx.memory_blocks_used_peak().unwrap_or_default();
    r.blocks_peak = (blocks.device, blocks.host);
    r.memory_block = d.block;
    r.memory_remembered = d.memory_remembered;
    if let Some(peak) = d.ctx.memory_peak() {
        r.memory_peak = (peak.device, peak.host);
    }
    r.memory_end = MemoryUsed::of(&d.ctx);
    r.memory_reserved = memory_reserved_peak(&d.ctx);
    r.fence_waits = target.fence_waits();
    (r.repainted, r.repainted_wrong) = target.repainted();
    r.unshown = target.unshown();
    if !settled {
        drop(target);
        for texture in fl_ui::texture::take_unregistered() {
            texture.complete();
        }
    }
    r
}

/// Walks the layer operations into `canvas`. A `pop` with nothing pushed is
/// ignored, as the engine's builder ignores it; layers left open are closed,
/// and so are they when an operation fails.
fn replay(canvas: &mut Canvas, scene: &Scene, slots: &mut Slots) -> Result<(), RasterError> {
    let base = canvas.save_depth();
    // The canvas depth before each open layer, so a pop restores exactly
    // what its push saved, a clip's save layer included; and the shader
    // mask a layer draws over its children before it is restored.
    let mut open: Vec<Open<'_>> = Vec::new();
    let replayed = scene.ops.iter().try_for_each(|op| {
        if !matches!(
            op,
            LayerOp::Pop | LayerOp::AddPicture { .. } | LayerOp::AddTexture { .. }
        ) {
            let mask = matches!(op, LayerOp::PushShaderMask { .. }).then_some(op);
            open.push(Open {
                depth: canvas.save_depth(),
                mask,
            });
            canvas.save();
        }
        replay_op(canvas, op, &mut open, slots)
    });
    restore_to(canvas, base);
    replayed
}

/// A `ShaderMaskLayer`'s mask, drawn over its children in its layer: the
/// shader across the mask rect in the layer's blend mode, the shader's
/// origin at the rect's corner (shader_mask_layer.cc, `Paint`).
fn draw_shader_mask(
    canvas: &mut Canvas,
    op: &LayerOp,
    slots: &mut Slots,
) -> Result<(), RasterError> {
    let LayerOp::PushShaderMask {
        shader: Some(shader),
        rect: [l, t, r, b],
        blend_mode,
        quality,
    } = op
    else {
        return Ok(());
    };
    let paint = Paint {
        shader: Some(shader.clone()),
        blend_mode: *blend_mode,
        filter_quality: *quality,
        ..Paint::default()
    };
    let paint = paint_of(&paint, slots, canvas.transform())?;
    canvas.save();
    canvas.translate(*l, *t);
    let drawn = canvas
        .draw_rect(Rect::new(0.0, 0.0, r - l, b - t), &paint)
        .map(drop);
    canvas.restore();
    Ok(drawn?)
}

/// dart:ui's mesh as emblema's. Texture coordinates are kept only for a
/// paint with a shader, which they say where to read; without one the
/// engine draws the paint's color and they mean nothing, and emblema
/// refuses them. Colors are straight ARGB, sRGB-encoded, as a paint's are.
/// With no indices the positions are drawn in their own order.
fn mesh_of(
    v: &fl_ui::Vertices,
    shaded: bool,
    image_uv: Option<Affine2>,
) -> Result<Vertices, RasterError> {
    let mode = match v.mode {
        0 => VertexMode::Triangles,
        1 => VertexMode::TriangleStrip,
        _ => VertexMode::TriangleFan,
    };
    let positions = v.positions.iter().map(|p| Vec2::new(p[0], p[1])).collect();
    let to_uv = image_uv.unwrap_or(Affine2::IDENTITY);
    let texture_coords = if shaded {
        v.texture_coordinates
            .iter()
            .map(|p| to_uv.transform_point2(Vec2::new(p[0], p[1])))
            .collect()
    } else {
        Vec::new()
    };
    let colors = v
        .colors
        .iter()
        .map(|&c| {
            let byte = |shift: u32| ((c >> shift) & 0xFF) as f32 / 255.0;
            Color::srgb(byte(16), byte(8), byte(0), byte(24))
        })
        .collect();
    let indices = if v.indices.is_empty() {
        (0..v.positions.len() as u32).collect()
    } else {
        v.indices.iter().map(|&i| u32::from(i)).collect()
    };
    Ok(Vertices::full(
        mode,
        positions,
        texture_coords,
        colors,
        indices,
    )?)
}

/// From an image shader's space to its image's unit square: the inverse of
/// its matrix, the 2D part of a column-major 4x4, then the image's size.
fn image_uv_of(matrix: &[f64; 16], size: Extent2D) -> Result<Affine2, RasterError> {
    let m = matrix.map(|v| v as f32);
    let to_canvas = Affine2::from_cols_array(&[m[0], m[1], m[4], m[5], m[12], m[13]]);
    if to_canvas.matrix2.determinant() == 0.0 || size.width == 0 || size.height == 0 {
        return Err(RasterError::Unsupported(
            "a mesh's image shader with a singular matrix or an empty image".into(),
        ));
    }
    let unit = Vec2::new(1.0 / size.width as f32, 1.0 / size.height as f32);
    Ok(Affine2::from_scale(unit) * to_canvas.inverse())
}

/// A filter layer whose filter did not decode, named.
fn undecoded(kind: &str) -> RasterError {
    RasterError::Unsupported(format!("a {kind} filter layer whose filter did not decode"))
}

/// A layer pushed and not yet popped.
struct Open<'a> {
    /// The canvas's depth before its save.
    depth: usize,
    /// A `PushShaderMask`, whose mask is drawn when it is popped.
    mask: Option<&'a LayerOp>,
}

/// One layer operation, its save already made.
fn replay_op(
    canvas: &mut Canvas,
    op: &LayerOp,
    open: &mut Vec<Open<'_>>,
    slots: &mut Slots,
) -> Result<(), RasterError> {
    match op {
        LayerOp::PushTransform(m) => {
            canvas.concat_4x4(&m.map(|v| v as f32));
        }
        LayerOp::PushOffset { dx, dy } => {
            canvas.translate(*dx as f32, *dy as f32);
        }
        LayerOp::PushClipRect { ltrb, clip } => {
            canvas.clip_rect(rect(*ltrb))?;
            clip_layer(canvas, *clip);
        }
        LayerOp::PushClipRRect { rrect, clip } => {
            canvas.clip_path(&rrect_path(rrect))?;
            clip_layer(canvas, *clip);
        }
        LayerOp::PushClipPath { path, clip } => {
            clip_to(canvas, path)?;
            clip_layer(canvas, *clip);
        }
        LayerOp::PushOpacity { alpha, dx, dy } => {
            canvas.translate(*dx as f32, *dy as f32);
            canvas.save_layer(Layer::opacity(f32::from(*alpha) / 255.0));
        }
        LayerOp::PushColorFilter(filter) => {
            let filter = filter.as_deref().ok_or_else(|| undecoded("color"))?;
            canvas.save_layer(Layer::opacity(1.0).with_color_filter(color_filter_of(filter)?));
        }
        LayerOp::PushImageFilter { filter, dx, dy } => {
            let filter = filter.as_deref().ok_or_else(|| undecoded("image"))?;
            canvas.translate(*dx as f32, *dy as f32);
            let filter = image_filter_of(filter, slots, canvas.transform())?;
            save_layer_with(canvas, Layer::opacity(1.0), None, filter)?;
        }
        LayerOp::PushBackdropFilter { filter, blend_mode } => {
            let filter = filter.as_deref().ok_or_else(|| undecoded("backdrop"))?;
            // The region under the current clip, as the engine's backdrop
            // filter layer filters it: unbounded, emblema filters the whole
            // frame and composites it into the layer as such.
            let region = canvas.local_clip_bounds();
            let filter = backdrop_filter_of(filter, slots, canvas.transform(), region)?;
            let layer = Layer::opacity(1.0).with_blend(blend_of(*blend_mode)?);
            canvas.save_layer_backdrop(layer, Some(region), &filter)?;
        }
        LayerOp::AddPicture { dx, dy, picture } => {
            let depth = canvas.save_depth();
            canvas.save();
            canvas.translate(*dx as f32, *dy as f32);
            let drawn = draw_picture(canvas, picture, slots);
            restore_to(canvas, depth);
            drawn?;
        }
        LayerOp::AddTexture {
            dx,
            dy,
            width,
            height,
            id,
            quality,
            ..
        } => {
            // Nothing for a texture with no frame on the device, as the
            // engine draws nothing for a texture it cannot resolve.
            if let Some((slot, size, visible)) = slots.texture_slot(*id)? {
                let dst = Rect::new(
                    *dx as f32,
                    *dy as f32,
                    (*dx + *width) as f32,
                    (*dy + *height) as f32,
                );
                let src = Rect::new(0.0, 0.0, visible.width as f32, visible.height as f32);
                // A texture's image has no mip levels: medium and high
                // sample it linearly.
                let sampling = match quality {
                    0 => emblema::Sampling::Nearest,
                    _ => emblema::Sampling::Linear,
                };
                let p = EPaint::image(slot, dst)
                    .with_source_pixels(src, size)
                    .with_sampling(sampling);
                canvas.draw_rect(dst, &p)?;
            }
        }
        LayerOp::PushShaderMask { shader, .. } => {
            if shader.is_none() {
                return Err(RasterError::Unsupported(
                    "a shader mask whose shader is not an ImageShader or a Gradient".into(),
                ));
            }
            canvas.save_layer(Layer::opacity(1.0));
        }
        LayerOp::Pop => {
            if let Some(o) = open.pop() {
                let masked = o
                    .mask
                    .map_or(Ok(()), |m| draw_shader_mask(canvas, m, slots));
                restore_to(canvas, o.depth);
                masked?;
            }
        }
    }
    Ok(())
}

/// Every glyph run of `scene`, in the order and under the transform
/// [`replay`] draws it with, and nothing else of the scene: no path is
/// built, no paint or filter converted, nothing clipped or recorded (#328).
///
/// The transform is a canvas's own, which is what the replay reads where
/// it draws a run: a glyph is kept by its place within a pixel, so one
/// worked out any other way could ask for a glyph the draw then does not
/// find. So the canvas is given every save, restore and transform the
/// replay gives its own, and nothing to draw: a layer is the save it is
/// to the stack, a layer op's own after the save every op has, so that a
/// picture's restores take the same entries off both.
fn glyph_runs(
    scene: &Scene,
    extent: Extent2D,
    mut found: impl FnMut(emblema::Transform2D, &fl_text::paint::GlyphRun, [f32; 2]),
) {
    let mut canvas = Canvas::new(extent);
    let mut open: Vec<usize> = Vec::new();
    for op in &scene.ops {
        match op {
            LayerOp::Pop => {
                if let Some(depth) = open.pop() {
                    restore_to(&mut canvas, depth);
                }
                continue;
            }
            LayerOp::AddTexture { .. } => continue,
            LayerOp::AddPicture { dx, dy, picture } => {
                let depth = canvas.save_depth();
                canvas.save();
                canvas.translate(*dx as f32, *dy as f32);
                glyph_runs_in(&mut canvas, picture, &mut found);
                restore_to(&mut canvas, depth);
                continue;
            }
            _ => {}
        }
        open.push(canvas.save_depth());
        canvas.save();
        match op {
            LayerOp::PushTransform(m) => {
                canvas.concat_4x4(&m.map(|v| v as f32));
            }
            LayerOp::PushOffset { dx, dy } => {
                canvas.translate(*dx as f32, *dy as f32);
            }
            // A layer under its offset: the save a restore of a picture's
            // with none of its own left would take, the offset kept.
            LayerOp::PushOpacity { dx, dy, .. } | LayerOp::PushImageFilter { dx, dy, .. } => {
                canvas.translate(*dx as f32, *dy as f32);
                canvas.save();
            }
            LayerOp::PushColorFilter(_)
            | LayerOp::PushBackdropFilter { .. }
            | LayerOp::PushShaderMask { .. }
            | LayerOp::PushClipRect {
                clip: Clip::AntiAliasWithSaveLayer,
                ..
            }
            | LayerOp::PushClipRRect {
                clip: Clip::AntiAliasWithSaveLayer,
                ..
            }
            | LayerOp::PushClipPath {
                clip: Clip::AntiAliasWithSaveLayer,
                ..
            } => {
                canvas.save();
            }
            _ => {}
        }
    }
}

/// [`glyph_runs`] for a picture's draws, balanced as [`draw_picture`] is.
fn glyph_runs_in(
    canvas: &mut Canvas,
    picture: &Picture,
    found: &mut impl FnMut(emblema::Transform2D, &fl_text::paint::GlyphRun, [f32; 2]),
) {
    if !picture.contents().glyphs {
        return;
    }
    let depth = canvas.save_depth();
    for draw in picture.draws() {
        match draw {
            Draw::Save | Draw::SaveLayer { .. } => {
                canvas.save();
            }
            Draw::Restore => {
                canvas.restore();
            }
            Draw::Translate(x, y) => {
                canvas.translate(*x, *y);
            }
            Draw::Scale(x, y) => {
                canvas.scale(*x, *y);
            }
            Draw::Rotate(r) => {
                canvas.rotate(*r);
            }
            Draw::Skew(sx, sy) => {
                canvas.concat(Affine2::from_cols_array(&[1.0, *sy, *sx, 1.0, 0.0, 0.0]));
            }
            Draw::Transform(m) => {
                canvas.concat_4x4(&m.map(|v| v as f32));
            }
            // In a save of its own, as the replay draws it.
            Draw::Picture(p) => {
                let depth = canvas.save_depth();
                canvas.save();
                glyph_runs_in(canvas, p, found);
                restore_to(canvas, depth);
            }
            Draw::Glyphs { run, origin, .. } => found(canvas.transform(), run, *origin),
            _ => {}
        }
    }
    restore_to(canvas, depth);
}

/// A clip layer's own save layer, for `Clip.antiAliasWithSaveLayer`.
fn clip_layer(canvas: &mut Canvas, clip: Clip) {
    if clip == Clip::AntiAliasWithSaveLayer {
        canvas.save_layer(Layer::default());
    }
}

fn restore_to(canvas: &mut Canvas, depth: usize) {
    while canvas.save_depth() > depth {
        canvas.restore();
    }
}

/// A picture's draws, balanced: saves it leaves open are restored.
fn draw_picture(
    canvas: &mut Canvas,
    picture: &Picture,
    slots: &mut Slots,
) -> Result<(), RasterError> {
    let depth = canvas.save_depth();
    let drawn = picture
        .draws()
        .iter()
        .try_for_each(|d| draw_one(canvas, d, slots));
    restore_to(canvas, depth);
    drawn
}

fn draw_one(canvas: &mut Canvas, draw: &Draw, slots: &mut Slots) -> Result<(), RasterError> {
    match draw {
        Draw::Save => {
            canvas.save();
        }
        Draw::SaveLayer { bounds, paint } => {
            let layer = layer_of(paint)?;
            match (&paint.image_filter, bounds) {
                (Some(f), b) => {
                    let filter = image_filter_of(f, slots, canvas.transform())?;
                    save_layer_with(canvas, layer, b.map(rect), filter)?;
                }
                (None, Some(b)) => {
                    canvas.save_layer_bounds(layer, rect(*b));
                }
                (None, None) => {
                    canvas.save_layer(layer);
                }
            };
        }
        Draw::Restore => {
            canvas.restore();
        }
        Draw::Translate(x, y) => {
            canvas.translate(*x, *y);
        }
        Draw::Scale(x, y) => {
            canvas.scale(*x, *y);
        }
        Draw::Rotate(r) => {
            canvas.rotate(*r);
        }
        Draw::Skew(sx, sy) => {
            // x' = x + sx y, y' = sy x + y, as SkMatrix::setSkew.
            canvas.concat(Affine2::from_cols_array(&[1.0, *sy, *sx, 1.0, 0.0, 0.0]));
        }
        Draw::Transform(m) => {
            canvas.concat_4x4(&m.map(|v| v as f32));
        }
        Draw::ClipRect { ltrb, op, .. } => {
            match op {
                ClipOp::Intersect => canvas.clip_rect(rect(*ltrb))?,
                ClipOp::Difference => canvas.clip_out_rect(rect(*ltrb))?,
            };
        }
        Draw::ClipRRect { rrect, .. } => match shape_of(rrect) {
            RRectShape::Rect(bounds) => {
                canvas.clip_rect(bounds)?;
            }
            // emblema has no oval clip, and Impeller clips an oval by its
            // path too.
            RRectShape::Oval(_) | RRectShape::RRect => {
                canvas.clip_path(&rrect_path(rrect))?;
            }
        },
        Draw::ClipPath { path, .. } => clip_to(canvas, path)?,
        Draw::Paint(p) => {
            canvas.draw_paint(&paint_of(p, slots, canvas.transform())?)?;
        }
        Draw::Color { color, blend_mode } => {
            let [r, g, b, a] = *color;
            canvas.draw_color(Color::srgb(r, g, b, a), blend_of(*blend_mode)?)?;
        }
        Draw::Line { from, to, paint } => {
            // A line is always stroked, whatever the paint's style, as Skia
            // and Impeller draw it.
            let paint = Paint {
                style: Style::Stroke,
                ..paint.clone()
            };
            canvas.draw_line(
                vec2(*from),
                vec2(*to),
                &paint_of(&paint, slots, canvas.transform())?,
            )?;
        }
        Draw::Points {
            mode,
            points,
            paint,
        } => {
            let mode = match mode {
                fl_ui::PointMode::Points => emblema::PointMode::Points,
                fl_ui::PointMode::Lines => emblema::PointMode::Lines,
                fl_ui::PointMode::Polygon => emblema::PointMode::Polygon,
            };
            let points: Vec<Vec2> = points.iter().copied().map(vec2).collect();
            // Stroked, as a line is: dart:ui reads the paint's stroke width
            // whatever its style.
            let paint = Paint {
                style: Style::Stroke,
                ..paint.clone()
            };
            let paint = paint_of(&paint, slots, canvas.transform())?;
            canvas.draw_points(mode, &points, &paint)?;
        }
        Draw::Rect { ltrb, paint } => {
            canvas.draw_rect(rect(*ltrb), &paint_of(paint, slots, canvas.transform())?)?;
        }
        Draw::RRect { rrect, paint } => {
            let paint = paint_of(paint, slots, canvas.transform())?;
            match shape_of(rrect) {
                RRectShape::Rect(bounds) => canvas.draw_rect(bounds, &paint)?,
                RRectShape::Oval(bounds) => canvas.draw_oval(bounds, &paint)?,
                RRectShape::RRect => {
                    canvas.draw_rrect_with_radii(rect(rrect.ltrb), radii(rrect), &paint)?
                }
            };
        }
        Draw::DRRect {
            outer,
            inner,
            paint,
        } => {
            canvas.draw_drrect_with_radii(
                rect(outer.ltrb),
                radii(outer),
                rect(inner.ltrb),
                radii(inner),
                &paint_of(paint, slots, canvas.transform())?,
            )?;
        }
        Draw::Oval { ltrb, paint } => {
            canvas.draw_oval(rect(*ltrb), &paint_of(paint, slots, canvas.transform())?)?;
        }
        Draw::Circle {
            center,
            radius,
            paint,
        } => {
            canvas.draw_circle(
                vec2(*center),
                *radius,
                &paint_of(paint, slots, canvas.transform())?,
            )?;
        }
        Draw::Path { path, paint } => {
            // A path with a non-finite point draws nothing, as in Skia.
            let path = path_of(path);
            if path.is_finite() {
                canvas.draw_path(&path, &paint_of(paint, slots, canvas.transform())?)?;
            }
        }
        // In a save of its own: what it leaves of its transform and clip is
        // not for what is drawn after it (dl_dispatcher.cc drawDisplayList).
        Draw::Picture(p) => {
            let depth = canvas.save_depth();
            canvas.save();
            let drawn = draw_picture(canvas, p, slots);
            restore_to(canvas, depth);
            drawn?
        }
        Draw::Glyphs { run, origin, paint } => draw_glyphs(canvas, run, *origin, paint, slots)?,
        Draw::Shadow {
            path,
            color,
            elevation,
            transparent_occluder,
            dpr,
        } => {
            // A rect, a rounded rect with one circular radius or a circle
            // goes to emblema as that shape, which takes the analytic blur:
            // Impeller's `drawShadow` simplifies the path the same way
            // (`SimplifyOrDrawPath`) and blurs those analytically too.
            let path = shadow_path_of(path);
            if path.is_finite() {
                // Impeller's occluder height, `dpr * elevation`, in device
                // pixels, as emblema's `draw_shadow` takes it.
                let [r, g, b, a] = *color;
                canvas.draw_shadow(
                    &path,
                    Color::srgb(r, g, b, a),
                    dpr * elevation,
                    *transparent_occluder,
                )?;
            }
        }
        Draw::Image {
            image,
            src,
            dst,
            paint,
            quality,
        } => {
            let (slot, size) = slots.slot(image)?;
            let p = image_paint(
                paint,
                EPaint::image(slot, rect(*dst)),
                *quality,
                slots,
                canvas.transform(),
            )?
            .with_source_pixels(rect(*src), size);
            canvas.draw_rect(rect(*dst), &p)?;
        }
        Draw::ImageNine {
            image,
            center,
            dst,
            paint,
            quality,
        } => {
            // emblema samples the nine linearly, with its own inset; the
            // paint's alpha fades each piece, as upstream's nine image
            // rectangles with the one paint (jwinarske/emblema#231).
            let (slot, size) = slots.slot(image)?;
            let p = image_paint(
                paint,
                EPaint::image(slot, rect(*dst)),
                *quality,
                slots,
                canvas.transform(),
            )?;
            canvas.draw_image_nine(slot, size, rect(*center), rect(*dst), &p)?;
        }
        Draw::Vertices {
            vertices,
            blend_mode,
            paint,
        } => {
            // As Impeller draws them (`Canvas::DrawVertices`): with colors,
            // the paint at full strength blended with them and the result
            // faded by its alpha; with no shader, the colors alone (`Dst`,
            // Skia's legacy `IGNORE_DRAW_VERTICES_BLEND_WITH_NO_SHADER`).
            let colored = !vertices.colors.is_empty();
            let [r, g, b, alpha] = paint.color;
            let full;
            let source = if colored {
                full = Paint {
                    color: [r, g, b, 1.0],
                    ..paint.clone()
                };
                &full
            } else {
                paint
            };
            let mut p = paint_of(source, slots, canvas.transform())?;
            // An image read at texture coordinates is sampled at them, in
            // the image's unit square: through the shader's matrix and the
            // image's size here, not a shader transform, which a mesh refuses.
            let image_uv = match &paint.shader {
                Some(Shader::Image(s)) if !vertices.texture_coordinates.is_empty() => {
                    let (_, size) = slots.slot(&s.image)?;
                    p = p.with_shader_transform(Transform2D::IDENTITY);
                    Some(image_uv_of(&s.matrix, size)?)
                }
                _ => None,
            };
            if colored {
                let blend = match paint.shader {
                    Some(_) => blend_of(*blend_mode)?,
                    None => BlendMode::Dst,
                };
                p = p.with_tint_blend(blend).with_opacity(alpha);
            }
            let mesh = mesh_of(vertices, paint.shader.is_some(), image_uv)?;
            canvas.draw_vertices(&mesh, &p)?;
        }
        Draw::Atlas {
            image,
            transforms,
            rects,
            colors,
            blend_mode,
            paint,
            quality,
        } => {
            // Each sprite blended with its color by the mode, the sprite the
            // source (jwinarske/emblema#238), the result faded by the paint's
            // alpha (#240), as upstream's AtlasContents; without colors the
            // mode is unused, as dart:ui says.
            let tint = match colors {
                Some(_) => blend_of(*blend_mode)?,
                None => emblema::BlendMode::Modulate,
            };
            let (slot, size) = slots.slot(image)?;
            let sprites: Vec<Sprite> = transforms
                .iter()
                .zip(rects)
                .enumerate()
                .map(|(i, ([scos, ssin, tx, ty], [l, t, r, b]))| Sprite {
                    source: SourceRect::new(*l, *t, r - l, b - t),
                    color: colors
                        .as_ref()
                        .and_then(|c| c.get(i))
                        .map_or(Color::WHITE, |c| argb(*c)),
                    // x' = scos x - ssin y + tx, y' = ssin x + scos y + ty.
                    transform: Affine2::from_cols_array(&[*scos, *ssin, -ssin, *scos, *tx, *ty]),
                })
                .collect();
            let p = image_paint(
                paint,
                EPaint::image(slot, Rect::new(0.0, 0.0, 1.0, 1.0)),
                *quality,
                slots,
                canvas.transform(),
            )?
            .with_tint_blend(tint);
            canvas.draw_atlas(&sprites, size, &p)?;
        }
    }
    Ok(())
}

/// A dart:ui color, `0xAARRGGBB`, straight sRGB.
fn argb(c: u32) -> Color {
    let ch = |shift: u32| f32::from(((c >> shift) & 0xFF) as u8) / 255.0;
    Color::srgb(ch(16), ch(8), ch(0), ch(24))
}

/// `FilterQuality` to emblema's sampling, as Impeller samples it
/// (skia_conversions.cc `ToSamplerDescriptor`): none is nearest, low
/// linear, medium and high both linear between mip levels. Impeller has no
/// cubic; it takes `kCubic` as `kMipmapLinear`.
fn sampling_of(quality: i32) -> Sampling {
    match quality {
        0 => Sampling::Nearest,
        2 | 3 => Sampling::Mipmap,
        _ => Sampling::Linear,
    }
}

/// `TileMode`: clamp, repeated, mirror, decal, in dart:ui's order and
/// emblema's.
fn tile_of(i: i32) -> Result<TileMode, RasterError> {
    Ok(match i {
        0 => TileMode::Clamp,
        1 => TileMode::Repeat,
        2 => TileMode::Mirror,
        3 => TileMode::Decal,
        _ => return Err(RasterError::Unsupported(format!("tile mode {i}"))),
    })
}

/// An image draw's paint: `base` sampled at `quality`, with the paint's
/// alpha, blend, edges and mask filter. The paint's color is otherwise
/// unused, as Skia draws an image.
fn image_paint(
    p: &Paint,
    base: EPaint,
    quality: i32,
    slots: &Slots,
    ctm: Transform2D,
) -> Result<EPaint, RasterError> {
    if let Some(what) = unmapped(p) {
        return Err(RasterError::Unsupported(what));
    }
    // The paint's alpha as its opacity, which survives the shader a
    // nine-slice puts in place of this one.
    let paint = with_image_filter(with_color_filter(with_mask(base, p), p)?, p, slots, ctm)?
        .with_sampling(sampling_of(quality))
        .with_opacity(p.color[3]);
    Ok(paint
        .with_blend(blend_of(p.blend_mode)?)
        .with_anti_alias(p.anti_alias))
}

/// An image shader's fill: the image at its own size in its own space,
/// placed by its matrix, emblema's shader transform, each axis tiled by
/// its own mode.
fn shader_paint(
    s: &ImageShader,
    filter_quality: i32,
    slots: &mut Slots,
) -> Result<EPaint, RasterError> {
    let (slot, size) = slots.slot(&s.image)?;
    let covers = Rect::new(0.0, 0.0, size.width as f32, size.height as f32);
    Ok(EPaint::image(slot, covers)
        .with_shader_transform(gradients::shader_transform_of(&s.matrix))
        .with_tile_modes(tile_of(s.tile[0])?, tile_of(s.tile[1])?)
        .with_sampling(sampling_of(s.quality.unwrap_or(filter_quality))))
}

fn rect([l, t, r, b]: [f32; 4]) -> Rect {
    Rect::new(l, t, r, b)
}

fn vec2([x, y]: fl_ui::Point) -> Vec2 {
    Vec2::new(x, y)
}

/// dart:ui's corners are top-left, top-right, bottom-right, bottom-left;
/// emblema's are top-left, top-right, bottom-left, bottom-right.
fn radii(rr: &RRect) -> RoundingRadii {
    let [tl, tr, br, bl] = rr.radii;
    [tl, tr, bl, br]
}

/// What a rounded rectangle is drawn and clipped as, as the engine's
/// `DisplayListBuilder` decides it before Impeller sees it: a rectangle when
/// no corner is rounded, an oval when every corner is half the side, else a
/// rounded rectangle. A full-window background in Material is a rounded
/// rectangle with no radii; drawn as one it was 9.4 ms of a 1080p frame on
/// a Pi 5, as a rectangle 3.8 ms (m3-status.md).
#[derive(Debug, PartialEq)]
enum RRectShape {
    Rect(Rect),
    Oval(Rect),
    RRect,
}

/// `DlRoundRect::MakeRectRadii`'s `IsRect` and `IsOval`, on the radii as
/// `RoundingRadii::Scaled` fits them: bounds made positive, a corner with a
/// side not above zero made zero, and all of them scaled by one factor until
/// each pair fits its side.
fn shape_of(rr: &RRect) -> RRectShape {
    const CLOSE_ENOUGH: f32 = 1e-3; // impeller's kEhCloseEnough
    let [l, t, r, b] = rr.ltrb;
    if ![l, t, r, b].iter().all(|v| v.is_finite()) {
        return RRectShape::RRect;
    }
    let (l, r) = (l.min(r), l.max(r));
    let (t, b) = (t.min(b), t.max(b));
    let (w, h) = (r - l, b - t);
    if !(w > 0.0 && h > 0.0) {
        return RRectShape::RRect;
    }
    let bounds = Rect::new(l, t, r, b);
    // [tl, tr, br, bl], as dart:ui carries them.
    let mut c = rr.radii;
    let finite = c.iter().flatten().all(|v| v.is_finite());
    for corner in &mut c {
        if !(finite && corner[0] > 0.0 && corner[1] > 0.0) {
            *corner = [0.0, 0.0];
        }
    }
    if c.iter().all(|corner| *corner == [0.0, 0.0]) {
        return RRectShape::Rect(bounds);
    }
    let [tl, tr, br, bl] = c;
    let mut scale = 1.0f32;
    for (a, z, side) in [
        (tl[0], tr[0], w),
        (bl[0], br[0], w),
        (tl[1], bl[1], h),
        (tr[1], br[1], h),
    ] {
        if a + z > side {
            scale = scale.min(side / (a + z));
        }
    }
    let c = c.map(|[x, y]| {
        if scale < 1.0 {
            [x * scale, y * scale]
        } else {
            [x, y]
        }
    });
    let near = |a: f32, z: f32| (a - z).abs() <= CLOSE_ENOUGH;
    let same = c
        .iter()
        .all(|[x, y]| near(*x, c[0][0]) && near(*y, c[0][1]));
    if same && near(c[0][0], w * 0.5) && near(c[0][1], h * 0.5) {
        return RRectShape::Oval(bounds);
    }
    RRectShape::RRect
}

fn rrect_path(rr: &RRect) -> emblema::Path {
    rect(rr.ltrb).to_rounded_path_with_radii(radii(rr))
}

/// Clips to `path`; to nothing if it has a non-finite point, as in Skia.
fn clip_to(canvas: &mut Canvas, path: &fl_ui::Path) -> Result<(), RasterError> {
    let path = path_of(path);
    if path.is_finite() {
        canvas.clip_path(&path)?;
    } else {
        canvas.clip_rect(Rect::new(0.0, 0.0, 0.0, 0.0))?;
    }
    Ok(())
}

/// The verbs and points emblema makes of `segs`, so that a path is built in
/// room set aside ahead: a conic becomes four quads for a quarter circle, as
/// those of ovals, arcs and rounded corners are, and may be more or fewer.
fn path_room(segs: &[Seg]) -> (usize, usize) {
    segs.iter().fold((0, 0), |(verbs, points), s| {
        let (v, p) = match s {
            Seg::Move(..) | Seg::Line(..) => (1, 1),
            Seg::Quad(..) => (1, 2),
            Seg::Conic(..) => (4, 8),
            Seg::Cubic(..) => (1, 3),
            Seg::Close => (1, 0),
        };
        (verbs + v, points + p)
    })
}

fn path_of(p: &fl_ui::Path) -> emblema::Path {
    let (verbs, points) = path_room(&p.segs);
    let mut b = PathBuilder::with_capacity(verbs, points).with_fill_rule(match p.fill {
        FillType::NonZero => FillRule::NonZero,
        FillType::EvenOdd => FillRule::EvenOdd,
    });
    for s in &p.segs {
        match *s {
            Seg::Move(p) => b.move_to(vec2(p)),
            Seg::Line(p) => b.line_to(vec2(p)),
            Seg::Quad(c, p) => b.quad_to(vec2(c), vec2(p)),
            Seg::Conic(c, p, w) => b.conic_to(vec2(c), vec2(p), w),
            Seg::Cubic(c0, c1, p) => b.cubic_to(vec2(c0), vec2(c1), vec2(p)),
            Seg::Close => b.close(),
        };
    }
    b.build()
}

/// A paragraph's glyph run, drawn from the atlas, where [`glyph_runs`]
/// had it rasterized before the replay, or as outlines.
fn draw_glyphs(
    canvas: &mut Canvas,
    run: &fl_text::paint::GlyphRun,
    origin: [f32; 2],
    paint: &Paint,
    slots: &mut Slots,
) -> Result<(), RasterError> {
    let transform = canvas.transform();
    let drawing = match &mut slots.glyphs {
        GlyphPass::None => return Ok(()),
        #[cfg(test)]
        GlyphPass::Seen(seen) => {
            seen.push((transform, origin));
            return Ok(());
        }
        GlyphPass::Draw { glyphs, first } => (*glyphs, *first),
    };
    let (glyphs, first) = drawing;
    // A shader or a stroke needs the glyphs' shape, not their coverage,
    // as `ShouldRenderAsPath` sends them to paths on Impeller.
    let as_path = paint.shader.is_some()
        || paint.color_filter.is_some()
        || paint.image_filter.is_some()
        || paint.objects
        || paint.style == Style::Stroke;
    let quads = if as_path {
        None
    } else {
        glyphs.positioned(transform, run, origin)
    };
    let p = paint_of(paint, slots, canvas.transform())?;
    match quads {
        // A pass a page: the glyphs on the cache, then those this frame put
        // on overflow pages. One color over the run, so under srcOver the
        // order between pages changes nothing where glyphs overlap; under a
        // mode that is neither it nor advanced the glyphs of two pages that
        // overlap are blended in the pages' order and not the run's. Only a
        // frame past the cache's limit is drawn so.
        Some(pages) => {
            let drawable = |page: usize| {
                let slot = first + u32::try_from(page).ok()?;
                Some((glyphs.page_atlas(page)?, slot))
            };
            // Under an advanced mode a call is blended with what is under
            // it once, its glyphs together, and a call a page would blend
            // the run once a page, twice where glyphs of two pages overlap.
            // So the pages go into one layer, which the mode composites
            // once, as Impeller blends the run and as emblema does the
            // glyphs of one call (#359). Whether or not any overlap: the
            // layer is narrowed to what is drawn in it. A mask blur is
            // still of each page's glyphs alone, as it is under srcOver.
            let layered = p.blend.is_advanced()
                && pages
                    .iter()
                    .filter(|(page, _)| drawable(*page).is_some())
                    .count()
                    > 1;
            let mut p = p;
            if layered {
                canvas.save_layer(Layer::opacity(1.0).with_blend(p.blend));
                p = p.with_blend(BlendMode::SrcOver);
            }
            let drawn = pages.iter().try_for_each(|(page, quads)| {
                let Some((atlas, slot)) = drawable(*page) else {
                    return Ok(());
                };
                canvas.draw_glyphs(quads, atlas, slot, &p).map(|_| ())
            });
            if layered {
                canvas.restore();
            }
            drawn?;
        }
        None => {
            if let Some(path) = glyphs.outlines(run, origin) {
                canvas.draw_path(&path, &p)?;
            }
        }
    }
    Ok(())
}

/// A shadow's path, its shape recorded when it is one emblema blurs
/// analytically.
fn shadow_path_of(p: &fl_ui::Path) -> emblema::Path {
    match rounded_rect_of(p) {
        // The same outline, built by emblema so that it carries the shape.
        Some((r, radius)) => rect(r).to_rounded_path(radius),
        None => path_of(p),
    }
}

/// The rect, rounded rect or circle `p` is, as its bounds and one corner
/// radius: what Skia's `IsRect`, `IsRRect` with all corners alike, and
/// `IsOval` on a square find, read from the segments fl-ui's `addRect`,
/// `addRRect` and `addOval` write. Anything else is `None`.
fn rounded_rect_of(p: &fl_ui::Path) -> Option<([f32; 4], f32)> {
    let close = |a: f32, b: f32, size: f32| (a - b).abs() <= 1e-4 * size.max(1.0);
    match p.segs.as_slice() {
        // A closed contour of four axis-aligned sides.
        [Seg::Move(a), Seg::Line(b), Seg::Line(c), Seg::Line(d), rest @ ..]
            if matches!(rest, [Seg::Close] | [Seg::Line(_), Seg::Close]) =>
        {
            if let [Seg::Line(e), Seg::Close] = rest {
                if e != a {
                    return None;
                }
            }
            let pts = [*a, *b, *c, *d];
            let (l, r) = (
                pts.iter().map(|q| q[0]).fold(f32::MAX, f32::min),
                pts.iter().map(|q| q[0]).fold(f32::MIN, f32::max),
            );
            let (t, bo) = (
                pts.iter().map(|q| q[1]).fold(f32::MAX, f32::min),
                pts.iter().map(|q| q[1]).fold(f32::MIN, f32::max),
            );
            let size = (r - l).max(bo - t);
            let corner = |q: &[f32; 2]| {
                (close(q[0], l, size) || close(q[0], r, size))
                    && (close(q[1], t, size) || close(q[1], bo, size))
            };
            let sides = pts
                .iter()
                .zip(pts.iter().cycle().skip(1))
                .all(|(u, v)| close(u[0], v[0], size) || close(u[1], v[1], size));
            (r > l && bo > t && pts.iter().all(corner) && sides).then_some(([l, t, r, bo], 0.0))
        }
        // addRRect: four sides, four quarter conics, one circular radius.
        [Seg::Move(m), Seg::Line(_), Seg::Conic(c0, _, w0), Seg::Line(_), Seg::Conic(c1, _, w1), Seg::Line(_), Seg::Conic(c2, _, w2), Seg::Line(_), Seg::Conic(c3, e3, w3), Seg::Close] =>
        {
            let (l, t, r, b) = (c3[0], c0[1], c0[0], c1[1]);
            let size = (r - l).max(b - t);
            let radius = m[0] - l;
            let ok = close(c1[0], r, size)
                && close(c2[0], l, size)
                && close(c2[1], b, size)
                && close(c3[1], t, size)
                && [w0, w1, w2, w3]
                    .iter()
                    .all(|w| close(**w, std::f32::consts::FRAC_1_SQRT_2, 1.0))
                && radius > 0.0
                && close(e3[0], m[0], size)
                && close(e3[1], m[1], size)
                && corners_alike(&p.segs, [l, t, r, b], radius, size);
            ok.then_some(([l, t, r, b], radius))
        }
        // addOval on a square: four quarter conics around a circle.
        [Seg::Move(m), Seg::Conic(..), Seg::Conic(..), Seg::Conic(..), Seg::Conic(_, e, _), Seg::Close] =>
        {
            let mut pts = vec![*m];
            for s in &p.segs {
                if let Seg::Conic(c, q, _) = s {
                    pts.push(*c);
                    pts.push(*q);
                }
            }
            let l = pts.iter().map(|q| q[0]).fold(f32::MAX, f32::min);
            let r = pts.iter().map(|q| q[0]).fold(f32::MIN, f32::max);
            let t = pts.iter().map(|q| q[1]).fold(f32::MAX, f32::min);
            let b = pts.iter().map(|q| q[1]).fold(f32::MIN, f32::max);
            let size = (r - l).max(b - t);
            let (cx, cy, rad) = ((l + r) / 2.0, (t + b) / 2.0, (r - l) / 2.0);
            let on_circle = p.segs.iter().all(|s| match s {
                Seg::Conic(_, q, w) => {
                    close(*w, std::f32::consts::FRAC_1_SQRT_2, 1.0)
                        && close(
                            ((q[0] - cx).powi(2) + (q[1] - cy).powi(2)).sqrt(),
                            rad,
                            size,
                        )
                }
                _ => true,
            });
            let ok = r > l
                && close(r - l, b - t, size)
                && on_circle
                && close(e[0], m[0], size)
                && close(e[1], m[1], size);
            ok.then_some(([l, t, r, b], rad))
        }
        _ => None,
    }
}

/// Whether every corner of an `addRRect` contour has the circular `radius`:
/// each side's ends sit `radius` in from the corners.
fn corners_alike(segs: &[Seg], [l, t, r, b]: [f32; 4], radius: f32, size: f32) -> bool {
    let close = |a: f32, b: f32| (a - b).abs() <= 1e-4 * size.max(1.0);
    let want = [
        [l + radius, t],
        [r - radius, t],
        [r, t + radius],
        [r, b - radius],
        [r - radius, b],
        [l + radius, b],
        [l, b - radius],
        [l, t + radius],
    ];
    let got: Vec<[f32; 2]> = segs
        .iter()
        .filter_map(|s| match s {
            Seg::Move(q) | Seg::Line(q) => Some(*q),
            Seg::Conic(_, q, _) => Some(*q),
            _ => None,
        })
        .collect();
    // Move, line, conic end, line, conic end, ... : the eight points in
    // order, then the conic back to the start.
    got.len() == 9
        && got[..8]
            .iter()
            .zip(want)
            .all(|(g, w)| close(g[0], w[0]) && close(g[1], w[1]))
}

/// dart:ui's `BlendMode`, by index. emblema numbers its modes as upstream
/// does (jwinarske/emblema#225), and `ALL` is in that order.
fn blend_of(i: i32) -> Result<BlendMode, RasterError> {
    usize::try_from(i)
        .ok()
        .and_then(|i| BlendMode::ALL.get(i).copied())
        .ok_or_else(|| RasterError::Unsupported(format!("blend mode {i}")))
}

/// What of a Paint emblema is not given yet, named.
fn unmapped(p: &Paint) -> Option<String> {
    if p.color_space != 0 {
        return Some(format!(
            "color space {} (only sRGB, 0, is mapped)",
            p.color_space
        ));
    }
    if p.objects {
        return Some(
            "a shader other than ImageShader, Gradient or FragmentShader, an image filter, or \
             a color filter that did not decode"
                .into(),
        );
    }
    if p.invert_colors {
        return Some("invertColors".into());
    }
    None
}

/// A `saveLayer` paint: its alpha and blend mode composite the layer.
fn layer_of(p: &Paint) -> Result<Layer, RasterError> {
    if let Some(what) = unmapped(p)
        .or_else(|| p.mask_blur.map(|_| "a layer mask filter".into()))
        .or_else(|| p.shader.as_ref().map(|_| "a layer shader".into()))
    {
        return Err(RasterError::Unsupported(what));
    }
    let layer = Layer::opacity(p.color[3]).with_blend(blend_of(p.blend_mode)?);
    Ok(match &p.color_filter {
        Some(f) => layer.with_color_filter(color_filter_of(f)?),
        None => layer,
    })
}

/// dart:ui's color filter as emblema's: the same four kinds, and a mode's
/// color, sRGB-encoded, kept so, as the engine's `DlColorFilter::MakeBlend`
/// keeps it.
fn color_filter_of(f: &fl_ui::ColorFilter) -> Result<ColorFilter, RasterError> {
    Ok(match *f {
        fl_ui::ColorFilter::Mode { color, blend } => ColorFilter::blend(color, blend_of(blend)?),
        fl_ui::ColorFilter::Matrix(m) => ColorFilter::matrix(m),
        fl_ui::ColorFilter::LinearToSrgbGamma => ColorFilter::linear_to_srgb(),
        fl_ui::ColorFilter::SrgbToLinearGamma => ColorFilter::srgb_to_linear(),
    })
}

/// dart:ui's image filter as emblema's. A blur's deviations and a
/// morphology's radii are in the space it is used in, as emblema takes them.
/// A blur's tile mode is left to emblema, which chooses its edges by what
/// the filter is applied to, as the engine's dynamic tile mode does (decal
/// for a layer, mirror for a backdrop). A matrix is stated in the space it
/// is used in and emblema moves an image in device pixels, so it is
/// conjugated by `ctm`, the transform in force, as Impeller's
/// MatrixFilterContents does (`entity transform * matrix * inverse`). Its
/// filter quality is not read: emblema resamples a moved layer linearly,
/// which is what Impeller's low, medium and high come to over a layer's
/// texture, which has no mip levels; none, nearest, is drawn linear too.
/// Refused by name: a blur's bounds, a matrix under a singular transform,
/// and a fragment shader that samples images besides its input.
fn image_filter_of(
    f: &fl_ui::ImageFilter,
    slots: &Slots,
    ctm: Transform2D,
) -> Result<ImageFilter, RasterError> {
    let unsupported = |what: &str| Err(RasterError::Unsupported(what.into()));
    match f {
        fl_ui::ImageFilter::Blur {
            bounds: Some(_), ..
        } => unsupported("a blur image filter's bounds"),
        fl_ui::ImageFilter::Blur {
            sigma_x, sigma_y, ..
        } => Ok(ImageFilter::Blur {
            sigma_x: *sigma_x,
            sigma_y: *sigma_y,
        }),
        fl_ui::ImageFilter::Dilate { radius_x, radius_y } => Ok(ImageFilter::Dilate {
            radius_x: *radius_x,
            radius_y: *radius_y,
        }),
        fl_ui::ImageFilter::Erode { radius_x, radius_y } => Ok(ImageFilter::Erode {
            radius_x: *radius_x,
            radius_y: *radius_y,
        }),
        fl_ui::ImageFilter::Matrix { matrix, .. } => {
            let Some(inverse) = ctm.inverse() else {
                return unsupported("a matrix image filter under a singular transform");
            };
            let m = Transform2D::from_column_major_4x4(&matrix.map(|v| v as f32));
            Ok(ImageFilter::Matrix {
                transform: ctm * m * inverse,
            })
        }
        fl_ui::ImageFilter::Color(c) => Ok(ImageFilter::Color(color_filter_of(c)?)),
        fl_ui::ImageFilter::Compose { outer, inner, .. } => Ok(ImageFilter::compose(
            image_filter_of(outer, slots, ctm)?,
            image_filter_of(inner, slots, ctm)?,
        )),
        fl_ui::ImageFilter::Shader { draw: None, .. } => {
            unsupported("a disposed shader's image filter")
        }
        fl_ui::ImageFilter::Shader {
            draw: Some(d),
            quality,
        } => {
            if let Err(why) = &d.program.filter {
                return Err(RasterError::Unsupported(format!(
                    "{} as an image filter: {why}",
                    d.program.asset
                )));
            }
            // emblema's filter pass binds the layer alone.
            if d.images.len() > 1 {
                return unsupported("an ImageFilter.shader that samples images besides its input");
            }
            let program = slots.program(&d.program, Use::Filter).ok_or_else(|| {
                RasterError::Unsupported(format!(
                    "a fragment program not registered ({})",
                    d.program.asset
                ))
            })?;
            // The layer is sampled as the filter's quality asks, as
            // Impeller samples it (image_filter.cc, the runtime filter's
            // first sampler: `ToSamplerDescriptor(input_sampling())`).
            Ok(ImageFilter::Runtime {
                program,
                uniforms: d.uniforms.clone(),
                sampling: sampling_of(*quality),
            })
        }
    }
}

/// A layer filtered by `filter`. A matrix moves the finished layer, which
/// emblema states on the layer rather than as a filter.
fn save_layer_with(
    canvas: &mut Canvas,
    layer: Layer,
    bounds: Option<Rect>,
    filter: ImageFilter,
) -> Result<(), RasterError> {
    match (filter, bounds) {
        (ImageFilter::Matrix { transform }, Some(b)) => {
            canvas.save_layer_bounds(layer.with_matrix(transform), b);
        }
        (ImageFilter::Matrix { transform }, None) => {
            canvas.save_layer(layer.with_matrix(transform));
        }
        (filter, bounds) => {
            canvas.save_layer_filtered(layer, bounds, &filter)?;
        }
    }
    Ok(())
}

/// A backdrop's filter, which is `image_filter_of` but for a matrix.
///
/// Impeller moves a backdrop by the matrix conjugated by the transform's
/// basis alone, not its translation (`Canvas::SaveLayer` sets the backdrop
/// filter's effect transform to `transform.Basis()`), and about one of two
/// origins (`CalculateSubpassTransform`): with no translation in the
/// transform the snapshot's own translation is applied after the matrix, so
/// it turns about the parent pass's origin, which this takes to be the
/// frame's; with one, before it, so about the layer's, the top left of the
/// clip in device pixels, rounded out as a subpass's coverage is.
fn backdrop_filter_of(
    f: &fl_ui::ImageFilter,
    slots: &Slots,
    ctm: Transform2D,
    region: Rect,
) -> Result<ImageFilter, RasterError> {
    let fl_ui::ImageFilter::Matrix { matrix, .. } = f else {
        return image_filter_of(f, slots, ctm);
    };
    let Some(affine) = ctm.to_affine() else {
        return Err(RasterError::Unsupported(
            "a matrix backdrop filter under a perspective transform".into(),
        ));
    };
    let basis = Transform2D::from(Affine2::from_mat2(affine.matrix2));
    let Some(inverse) = basis.inverse() else {
        return Err(RasterError::Unsupported(
            "a matrix backdrop filter under a singular transform".into(),
        ));
    };
    let m = Transform2D::from_column_major_4x4(&matrix.map(|v| v as f32));
    let moved = basis * m * inverse;
    let transform = if affine.translation == Vec2::ZERO {
        moved
    } else {
        let corners = [
            Vec2::new(region.left, region.top),
            Vec2::new(region.right, region.top),
            Vec2::new(region.left, region.bottom),
            Vec2::new(region.right, region.bottom),
        ]
        .map(|p| affine.transform_point2(p));
        let origin = corners
            .iter()
            .fold(Vec2::splat(f32::INFINITY), |o, p| o.min(*p))
            .floor();
        Transform2D::from(Affine2::from_translation(origin))
            * moved
            * Transform2D::from(Affine2::from_translation(-origin))
    };
    Ok(ImageFilter::Matrix { transform })
}

/// `paint` with `p`'s image filter, if it has one.
fn with_image_filter(
    paint: EPaint,
    p: &Paint,
    slots: &Slots,
    ctm: Transform2D,
) -> Result<EPaint, RasterError> {
    Ok(match &p.image_filter {
        Some(f) => paint.with_image_filter(image_filter_of(f, slots, ctm)?),
        None => paint,
    })
}

/// `paint` with `p`'s color filter, if it has one.
fn with_color_filter(paint: EPaint, p: &Paint) -> Result<EPaint, RasterError> {
    Ok(match &p.color_filter {
        Some(f) => paint.with_color_filter(color_filter_of(f)?),
        None => paint,
    })
}

/// `p` as emblema's paint, drawn under `ctm`, which its image filter needs.
fn paint_of(p: &Paint, slots: &mut Slots, ctm: Transform2D) -> Result<EPaint, RasterError> {
    if let Some(what) = unmapped(p) {
        return Err(RasterError::Unsupported(what));
    }
    // dart:ui colors are sRGB-encoded components, as emblema's `srgb` takes.
    // A shader replaces the color, but for its alpha.
    let [r, g, b, a] = p.color;
    let base = match &p.shader {
        Some(Shader::Image(s)) => shader_paint(s, p.filter_quality, slots)?.with_opacity(a),
        Some(Shader::Gradient(g)) => gradients::gradient_paint(g, a)?,
        Some(Shader::Fragment(f)) => fragment_paint(f, slots)?,
        None => EPaint::fill(Color::srgb(r, g, b, a)),
    };
    let paint = match p.style {
        Style::Fill => base,
        Style::Stroke => base.with_style(EStyle::Stroke(StrokeStyle {
            width: p.stroke_width,
            cap: match p.stroke_cap {
                Cap::Butt => LineCap::Butt,
                Cap::Round => LineCap::Round,
                Cap::Square => LineCap::Square,
            },
            join: match p.stroke_join {
                Join::Miter => LineJoin::Miter,
                Join::Round => LineJoin::Round,
                Join::Bevel => LineJoin::Bevel,
            },
            miter_limit: p.stroke_miter_limit,
        })),
    };
    Ok(
        with_image_filter(with_color_filter(with_mask(paint, p), p)?, p, slots, ctm)?
            .with_blend(blend_of(p.blend_mode)?)
            .with_anti_alias(p.anti_alias),
    )
}

/// A paint drawing with a fragment shader: the program's effect over the
/// floats the paint captured.
///
/// The paint's alpha is not applied, as the stock engine does not apply it:
/// Impeller's `Paint::CreateContents` sets the opacity factor on a
/// `RuntimeEffectContents`, and `RuntimeEffectContents::Render` never reads
/// it.
fn fragment_paint(f: &fl_ui::FragmentDraw, slots: &mut Slots) -> Result<EPaint, RasterError> {
    if let Err(why) = &f.program.effect {
        return Err(RasterError::Unsupported(why.clone()));
    }
    let id = slots.program(&f.program, Use::Paint).ok_or_else(|| {
        RasterError::Unsupported(format!(
            "a fragment program not registered ({})",
            f.program.asset
        ))
    })?;
    // A sampler never set: the engine draws the shape as transparent black
    // (`SolidColorContents`, from `paint.cc`), where a debug build's assert
    // would have stopped the app first.
    if f.images.iter().any(Option::is_none) {
        return Ok(EPaint::fill(Color::TRANSPARENT));
    }
    let mut images = Vec::with_capacity(f.images.len());
    for image in f.images.iter().flatten() {
        images.push(slots.slot(image)?.0);
    }
    Ok(EPaint::runtime_effect(id, f.uniforms.clone()).with_effect_images(&images))
}

/// `paint` with `p`'s blur mask filter, if it has one.
fn with_mask(paint: EPaint, p: &Paint) -> EPaint {
    match p.mask_blur {
        Some((style, sigma)) => paint
            .with_mask_blur(sigma)
            .with_mask_blur_style(match style {
                1 => MaskBlurStyle::Solid,
                2 => MaskBlurStyle::Outer,
                3 => MaskBlurStyle::Inner,
                _ => MaskBlurStyle::Normal,
            }),
        None => paint,
    }
}

/// Writes `rgba` (`width * height` RGBA8 pixels, top row first) as a PNG.
pub fn write_png(path: &Path, width: u32, height: u32, rgba: &[u8]) -> Result<(), RasterError> {
    let png = |e: &dyn std::fmt::Display| RasterError::Png(format!("{}: {e}", path.display()));
    let file = std::fs::File::create(path).map_err(|e| png(&e))?;
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), width, height);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut w = enc.write_header().map_err(|e| png(&e))?;
    w.write_image_data(rgba).map_err(|e| png(&e))?;
    w.finish().map_err(|e| png(&e))
}

/// Held while a test sets what ends every wait of the process, or waits:
/// the tests run side by side.
#[cfg(test)]
fn waits_alone() -> std::sync::MutexGuard<'static, ()> {
    static ALONE: Mutex<()> = Mutex::new(());
    ALONE.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use fl_ui::gpu::Command;
    use fl_ui::Clip;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    pub(crate) fn picture(draws: Vec<Draw>) -> Arc<Picture> {
        Arc::new(Picture::new(draws))
    }

    #[test]
    fn fl_ui_refuses_a_program_at_emblema_s_limits() {
        // fl-ui checks a FragmentProgram against these when it loads, so an
        // app learns there, not at its first draw, that one cannot run.
        assert_eq!(fl_ui::RUNTIME_FLOATS, emblema::RUNTIME_FLOATS);
        assert_eq!(fl_ui::RUNTIME_IMAGES, emblema_hal::MAX_EFFECT_TEXTURES);
    }

    #[test]
    fn fl_canvas_samples_names_a_count_or_is_refused() {
        assert_eq!(parse_samples(None), Ok(None));
        assert_eq!(parse_samples(Some("")), Ok(None));
        assert_eq!(parse_samples(Some(" ")), Ok(None));
        for n in [1, 2, 4, 8, 16] {
            assert_eq!(parse_samples(Some(&n.to_string())), Ok(Some(n)));
        }
        assert_eq!(parse_samples(Some(" 1\n")), Ok(Some(1)));
        for bad in ["0", "3", "32", "-4", "four", "4x"] {
            assert_eq!(parse_samples(Some(bad)), Err(bad));
        }
    }

    #[test]
    fn mesa_s_pvr_draws_at_one_sample_by_default() {
        // A BeaglePlay's, as emblema names it and finds it.
        assert_eq!(default_samples("PowerVR A-Series AXE-1-16M", false), 1);
        // Imagination's own driver, which emblema finds to load any level.
        assert_eq!(
            default_samples("PowerVR A-Series AXE-1-16M", true),
            CANVAS_SAMPLES
        );
        // Another driver emblema might find the same fault in.
        assert_eq!(default_samples("V3D 7.1.7.0", false), CANVAS_SAMPLES);
        assert_eq!(
            default_samples("llvmpipe (LLVM 21.1.8, 256 bits)", true),
            CANVAS_SAMPLES
        );
    }

    #[test]
    fn a_count_the_device_has_not_falls_to_the_most_below_it() {
        // Mesa's pvr: 1, 2 and 4.
        let pvr = |n: u32| matches!(n, 1 | 2 | 4);
        assert_eq!(supported_samples(4, pvr), 4);
        assert_eq!(supported_samples(1, pvr), 1);
        assert_eq!(supported_samples(16, pvr), 4);
        assert_eq!(supported_samples(8, |n| matches!(n, 1 | 8)), 8);
        assert_eq!(supported_samples(4, |n| matches!(n, 1 | 8)), 1);
        // A device that says it has none still draws, at one.
        assert_eq!(supported_samples(4, |_| false), 1);
    }

    #[test]
    fn a_device_s_memory_blocks_are_small_and_fixed() {
        const MIB: u64 = 1 << 20;
        let blocks = memory_blocks();
        assert_eq!(blocks.device, 16 * MIB);
        assert_eq!(blocks.host, 8 * MIB);
    }

    #[test]
    fn pass_buffers_are_made_ahead_past_the_largest_block_there_was() {
        const MIB: u64 = 1 << 20;
        assert!(!pass_buffers_ahead_for(None, false));
        assert!(!pass_buffers_ahead_for(Some(64 * MIB), false));
        assert!(!pass_buffers_ahead_for(Some(256 * MIB), false));
        assert!(pass_buffers_ahead_for(Some(256 * MIB + 1), false));
        assert!(pass_buffers_ahead_for(Some(u64::MAX), false));
        // Or a frame of it clipped, however little it needed.
        assert!(pass_buffers_ahead_for(Some(MIB), true));
        assert!(pass_buffers_ahead_for(None, true));
    }

    fn rr(ltrb: [f32; 4], radii: [[f32; 2]; 4]) -> RRect {
        RRect { ltrb, radii }
    }

    /// A stage's figures are its last frames': a first frame's compile is
    /// out of them once that many have followed.
    #[test]
    fn a_stage_is_its_last_frames() {
        let mut s = Stage::default();
        assert_eq!((s.median_us(), s.max_us()), (0, 0));
        s.put(2_000_000);
        s.put(10);
        s.put(30);
        assert_eq!((s.median_us(), s.max_us()), (30, 2_000_000));
        for _ in 0..STAGE_FRAMES {
            s.put(20);
        }
        assert_eq!((s.median_us(), s.max_us()), (20, 20));
    }

    /// `DlRoundRect`'s `IsRect` and `IsOval` on the radii `Scaled` fits.
    #[test]
    fn a_rounded_rect_is_drawn_as_the_display_list_builder_reduces_it() {
        let r = |l, t, rr_, b| Rect::new(l, t, rr_, b);
        // No corner rounded: Material's backgrounds.
        assert_eq!(
            shape_of(&rr([0.0, 0.0, 1920.0, 1080.0], [[0.0; 2]; 4])),
            RRectShape::Rect(r(0.0, 0.0, 1920.0, 1080.0))
        );
        // A corner flat in one direction, or negative, is no corner.
        assert_eq!(
            shape_of(&rr(
                [0.0, 0.0, 10.0, 10.0],
                [[5.0, 0.0], [-1.0, 4.0], [0.0, 0.0], [0.0, 3.0]]
            )),
            RRectShape::Rect(r(0.0, 0.0, 10.0, 10.0))
        );
        // Non-finite radii are none, as `Scaled` normalizes them.
        assert_eq!(
            shape_of(&rr([0.0, 0.0, 10.0, 10.0], [[f32::NAN, 1.0]; 4])),
            RRectShape::Rect(r(0.0, 0.0, 10.0, 10.0))
        );
        // Bounds made positive.
        assert_eq!(
            shape_of(&rr([10.0, 20.0, 0.0, 0.0], [[0.0; 2]; 4])),
            RRectShape::Rect(r(0.0, 0.0, 10.0, 20.0))
        );
        // Every corner half the side: an oval, a circle or not.
        assert_eq!(
            shape_of(&rr([0.0, 0.0, 100.0, 50.0], [[50.0, 25.0]; 4])),
            RRectShape::Oval(r(0.0, 0.0, 100.0, 50.0))
        );
        // Radii that overrun are scaled by one factor: proportional ones
        // become the oval, others do not.
        assert_eq!(
            shape_of(&rr([0.0, 0.0, 100.0, 50.0], [[200.0, 100.0]; 4])),
            RRectShape::Oval(r(0.0, 0.0, 100.0, 50.0))
        );
        assert_eq!(
            shape_of(&rr([0.0, 0.0, 100.0, 50.0], [[1000.0, 1000.0]; 4])),
            RRectShape::RRect
        );
        // A rounded rectangle stays one, and so does one with no area,
        // which a stroke may still draw.
        assert_eq!(
            shape_of(&rr([0.0, 0.0, 100.0, 50.0], [[8.0, 8.0]; 4])),
            RRectShape::RRect
        );
        assert_eq!(
            shape_of(&rr([0.0, 0.0, 100.0, 0.0], [[0.0; 2]; 4])),
            RRectShape::RRect
        );
        assert_eq!(
            shape_of(&rr([0.0, f32::INFINITY, 100.0, 50.0], [[0.0; 2]; 4])),
            RRectShape::RRect
        );
    }

    #[test]
    fn unmapped_paints_are_errors() {
        let out_of_range = Paint {
            blend_mode: 40,
            ..Paint::default()
        };
        assert!(matches!(
            paint_of(
                &out_of_range,
                &mut Slots::new(&GpuImages::default()),
                Transform2D::IDENTITY
            ),
            Err(RasterError::Unsupported(_))
        ));
        let p3 = Paint {
            color_space: 2,
            ..Paint::default()
        };
        assert!(matches!(
            paint_of(
                &p3,
                &mut Slots::new(&GpuImages::default()),
                Transform2D::IDENTITY
            ),
            Err(RasterError::Unsupported(_))
        ));
        let shader = Paint {
            objects: true,
            ..Paint::default()
        };
        assert!(matches!(
            paint_of(
                &shader,
                &mut Slots::new(&GpuImages::default()),
                Transform2D::IDENTITY
            ),
            Err(RasterError::Unsupported(_))
        ));
        assert!(paint_of(
            &Paint::default(),
            &mut Slots::new(&GpuImages::default()),
            Transform2D::IDENTITY
        )
        .is_ok());
    }

    #[test]
    fn a_shadow_keeps_the_shapes_impeller_blurs_analytically() {
        let mut rect = fl_ui::Path::default();
        rect.add_rect([20.0, 20.0, 80.0, 70.0]);
        assert_eq!(
            rounded_rect_of(&rect),
            Some(([20.0, 20.0, 80.0, 70.0], 0.0))
        );
        let rr = |radii: [[f32; 2]; 4]| {
            let mut p = fl_ui::Path::default();
            p.add_rrect(&RRect {
                ltrb: [20.0, 120.0, 80.0, 170.0],
                radii,
            });
            p
        };
        assert_eq!(
            rounded_rect_of(&rr([[12.0; 2]; 4])),
            Some(([20.0, 120.0, 80.0, 170.0], 12.0))
        );
        // Corners that differ, or that are not circular: not one radius.
        assert_eq!(
            rounded_rect_of(&rr([[12.0; 2], [12.0; 2], [12.0; 2], [6.0; 2]])),
            None
        );
        assert_eq!(rounded_rect_of(&rr([[12.0, 6.0]; 4])), None);
        let oval = |ltrb| {
            let mut p = fl_ui::Path::default();
            p.add_oval(ltrb);
            p
        };
        let (r, radius) = rounded_rect_of(&oval([10.0, 10.0, 70.0, 70.0])).unwrap();
        assert!(r
            .iter()
            .zip([10.0, 10.0, 70.0, 70.0])
            .all(|(a, b)| (a - b).abs() < 1e-3));
        assert!((radius - 30.0).abs() < 1e-3);
        // An ellipse is not a circle; upstream draws its shadow another way.
        assert_eq!(rounded_rect_of(&oval([10.0, 10.0, 90.0, 60.0])), None);
        // Two contours, or a triangle, are no shape.
        let mut two = rect.clone();
        two.add_rect([100.0, 0.0, 120.0, 20.0]);
        assert_eq!(rounded_rect_of(&two), None);
        let mut tri = fl_ui::Path::default();
        tri.add_polygon(&[0.0, 0.0, 10.0, 0.0, 5.0, 8.0], true);
        assert_eq!(rounded_rect_of(&tri), None);
        // A shape-carrying path reaches emblema's analytic route.
        assert!(shadow_path_of(&rr([[12.0; 2]; 4]))
            .as_rounded_rect()
            .is_some());
        assert!(shadow_path_of(&tri).as_rounded_rect().is_none());
    }

    #[test]
    fn the_room_for_a_path_is_what_it_takes() {
        let mut each = fl_ui::Path::default();
        each.move_to([1.0, 2.0]);
        each.line_to([30.0, 2.0]);
        each.quad_to([40.0, 2.0], [40.0, 12.0]);
        each.cubic_to([40.0, 20.0], [30.0, 30.0], [20.0, 30.0]);
        each.close();
        let mut round = fl_ui::Path::default();
        round.add_oval([10.0, 10.0, 90.0, 60.0]);
        round.add_rrect(&RRect {
            ltrb: [0.0, 0.0, 200.0, 80.0],
            radii: [[12.0, 6.0]; 4],
        });
        for p in [&each, &round, &fl_ui::Path::default()] {
            let built = path_of(p);
            assert_eq!(
                path_room(&p.segs),
                (built.verbs().len(), built.points().len()),
                "{p:?}"
            );
        }
    }

    #[test]
    fn blend_modes_are_dart_ui_indices() {
        // Every index to the mode with that number, as dart:ui and Impeller
        // number them; multiply is the one 0.2.0 had elsewhere.
        for i in 0..29 {
            assert_eq!(blend_of(i).unwrap() as i32, i);
        }
        assert_eq!(blend_of(24).unwrap(), BlendMode::Multiply);
        assert_eq!(blend_of(3).unwrap(), BlendMode::SrcOver);
        assert!(blend_of(29).is_err());
        assert!(blend_of(-1).is_err());
    }

    #[test]
    fn rrect_corners_are_reordered() {
        let rr = RRect {
            ltrb: [0.0, 0.0, 10.0, 10.0],
            radii: [[1.0; 2], [2.0; 2], [3.0; 2], [4.0; 2]],
        };
        // dart:ui TL TR BR BL to emblema TL TR BL BR.
        assert_eq!(radii(&rr), [[1.0; 2], [2.0; 2], [4.0; 2], [3.0; 2]]);
    }

    #[test]
    fn unbalanced_pops_are_ignored() {
        let mut canvas = Canvas::new(Extent2D::new(4, 4));
        let scene = Scene {
            ops: vec![LayerOp::Pop, LayerOp::Pop],
        };
        assert!(replay(&mut canvas, &scene, &mut Slots::new(&GpuImages::default())).is_ok());
        assert_eq!(canvas.save_depth(), 0);
    }

    #[test]
    fn each_pop_undoes_its_push_and_open_layers_close() {
        let mut canvas = Canvas::new(Extent2D::new(8, 8));
        let scene = Scene {
            ops: vec![
                LayerOp::PushClipRect {
                    ltrb: [0.0, 0.0, 4.0, 4.0],
                    clip: Clip::AntiAliasWithSaveLayer,
                },
                LayerOp::PushOpacity {
                    alpha: 128,
                    dx: 1.0,
                    dy: 1.0,
                },
                // A picture that leaves a save open.
                LayerOp::AddPicture {
                    dx: 0.0,
                    dy: 0.0,
                    picture: picture(vec![Draw::Save, Draw::Save, Draw::Restore]),
                },
                LayerOp::Pop,
                // The clip layer left open.
            ],
        };
        assert!(replay(&mut canvas, &scene, &mut Slots::new(&GpuImages::default())).is_ok());
        assert_eq!(canvas.save_depth(), 0);
    }

    #[test]
    fn a_failed_draw_leaves_the_canvas_balanced() {
        let mut canvas = Canvas::new(Extent2D::new(8, 8));
        let bad = Paint {
            objects: true,
            ..Paint::default()
        };
        let scene = Scene {
            ops: vec![LayerOp::AddPicture {
                dx: 0.0,
                dy: 0.0,
                picture: picture(vec![
                    Draw::Save,
                    Draw::Rect {
                        ltrb: [0.0, 0.0, 1.0, 1.0],
                        paint: bad,
                    },
                ]),
            }],
        };
        assert!(matches!(
            replay(&mut canvas, &scene, &mut Slots::new(&GpuImages::default())),
            Err(RasterError::Unsupported(_))
        ));
        assert_eq!(canvas.save_depth(), 0);
    }

    #[test]
    fn non_finite_paths_draw_nothing_and_clip_to_nothing() {
        let mut path = fl_ui::Path::default();
        path.move_to([0.0, 0.0]);
        path.line_to([f32::NAN, 1.0]);
        path.line_to([1.0, 1.0]);
        let path = Arc::new(path);
        let mut canvas = Canvas::new(Extent2D::new(8, 8));
        let scene = Scene {
            ops: vec![LayerOp::AddPicture {
                dx: 0.0,
                dy: 0.0,
                picture: picture(vec![
                    Draw::Path {
                        path: Arc::clone(&path),
                        paint: Paint::default(),
                    },
                    Draw::ClipPath {
                        path,
                        anti_alias: true,
                    },
                ]),
            }],
        };
        assert!(replay(&mut canvas, &scene, &mut Slots::new(&GpuImages::default())).is_ok());
        assert_eq!(canvas.finish().draw_count(), 0);
    }

    /// A command that writes a texture waits for the scenes ahead that show
    /// it, in a snapshot too, and what follows it waits with it; one that
    /// writes another passes them.
    #[test]
    fn a_write_to_a_texture_a_queued_frame_shows_does_not_pass_it() {
        use fl_ui::gpu::{Command, TextureKind, TextureRef, TextureSpec, TextureStorage};
        let spec = TextureSpec {
            storage: TextureStorage::DevicePrivate,
            // r8g8b8a8UNormInt
            format: 4,
            width: 4,
            height: 4,
            samples: 1,
            kind: TextureKind::Texture2D,
            render_target: true,
            shader_read: true,
            mip_levels: 1,
            zeroed: false,
        };
        let whole = [0.0, 0.0, 4.0, 4.0];
        let showing = |id| {
            let image = Arc::new(ImageData::of_texture(
                TextureRef::for_test(id, spec).unwrap(),
            ));
            scene_of(picture(vec![draw_image(&image, whole)]))
        };
        let write = |id| Command::WriteTexture {
            id,
            level: 0,
            slice: 0,
            bytes: vec![1; 64],
        };
        let queued = |scene| Queued::new(scene);

        // The scene about to be drawn shows 1, and one queued shows 2.
        let next = queued(showing(1));
        let mut backlog = VecDeque::from(vec![
            Work::Gpu(write(2)),
            Work::Scene(queued(showing(2))),
            Work::Gpu(write(3)),
            Work::Gpu(write(2)),
            Work::Gpu(write(4)),
        ]);
        assert_eq!(
            passing_commands(Some(&next), &mut backlog),
            [write(2), write(3)]
        );
        backlog.pop_front();
        assert_eq!(passing_commands(None, &mut backlog), [write(2), write(4)]);
        let mut backlog = VecDeque::from(vec![Work::Gpu(write(1)), Work::Gpu(write(4))]);
        assert!(passing_commands(Some(&next), &mut backlog).is_empty());

        let snapshot = Arc::new(ImageData::snapshot(
            4,
            4,
            TexelFormat::Rgba8,
            Snapshot::Scene(showing(5)),
        ));
        let next = queued(scene_of(picture(vec![draw_image(&snapshot, whole)])));
        let mut backlog = VecDeque::from(vec![Work::Gpu(write(5))]);
        assert!(passing_commands(Some(&next), &mut backlog).is_empty());
        assert!(snapshot.take_snapshot().is_some(), "left to be drawn");
    }

    /// The left half of a 16x16 picture red: what the snapshot tests draw.
    fn half_red() -> Arc<Picture> {
        picture(vec![Draw::Rect {
            ltrb: [0.0, 0.0, 8.0, 16.0],
            paint: Paint {
                color: [1.0, 0.0, 0.0, 1.0],
                anti_alias: false,
                ..Paint::default()
            },
        }])
    }

    /// Flutter GPU's commands pass the frames queued ahead of them, in the
    /// order sent, and stop at a destroy, which keeps its turn after the
    /// frames that may draw what it lets go of, and at the thread's end
    /// (#201).
    #[test]
    fn flutter_gpu_s_commands_pass_queued_frames_up_to_a_destroy() {
        use fl_ui::gpu::Command;
        let write = |id| Command::WriteBuffer {
            id,
            offset: 0,
            bytes: vec![1],
        };
        let submit = Command::Submit {
            steps: Vec::new(),
            sent: 1,
            done: None,
            presents: Vec::new(),
        };
        let scene = scene_of(picture(Vec::new()));
        let mut backlog: VecDeque<Work> = VecDeque::from(vec![
            Work::Scene(Queued::new(Arc::clone(&scene))),
            Work::Gpu(write(1)),
            Work::Again,
            Work::Textures,
            Work::Gpu(submit.clone()),
            Work::Gpu(Command::DestroyBuffer { id: 2 }),
            Work::Gpu(write(3)),
            Work::Scene(Queued::new(Arc::clone(&scene))),
        ]);
        assert_eq!(passing_commands(None, &mut backlog), vec![write(1), submit]);
        let left: Vec<&str> = backlog
            .iter()
            .map(|w| match w {
                Work::Scene(..) => "scene",
                Work::Again => "again",
                Work::Textures => "textures",
                Work::Gpu(Command::DestroyBuffer { .. }) => "destroy",
                Work::Gpu(Command::WriteBuffer { .. }) => "write",
                _ => "other",
            })
            .collect();
        assert_eq!(
            left,
            ["scene", "again", "textures", "destroy", "write", "scene"]
        );
        // Nothing passes the destroy now at the front of the commands.
        assert!(passing_commands(None, &mut backlog).is_empty());
        assert_eq!(backlog.len(), 6);

        // Nor the end of the thread.
        let mut backlog =
            VecDeque::from(vec![Work::Gpu(write(4)), Work::Finish, Work::Gpu(write(5))]);
        assert_eq!(passing_commands(None, &mut backlog), vec![write(4)]);
        assert!(matches!(backlog.front(), Some(Work::Finish)));
        assert_eq!(backlog.len(), 2);

        // Nor what waits for all before it: it would be answered with a
        // command sent after it carried out and one before it not.
        let (answer, _settled) = mpsc::channel();
        let mut backlog = VecDeque::from(vec![
            Work::Gpu(write(4)),
            Work::Settled(answer),
            Work::Gpu(write(5)),
        ]);
        assert_eq!(passing_commands(None, &mut backlog), vec![write(4)]);
        assert!(matches!(backlog.front(), Some(Work::Settled(_))));
        assert_eq!(backlog.len(), 2);
    }

    pub(crate) fn scene_of(picture: Arc<Picture>) -> Arc<Scene> {
        Arc::new(Scene {
            ops: vec![LayerOp::AddPicture {
                dx: 0.0,
                dy: 0.0,
                picture,
            }],
        })
    }

    /// `image` drawn over `ltrb`, at its own texels' size.
    fn draw_image(image: &Arc<ImageData>, ltrb: [f32; 4]) -> Draw {
        Draw::Image {
            image: Arc::clone(image),
            src: [0.0, 0.0, image.width as f32, image.height as f32],
            dst: ltrb,
            paint: Paint::default(),
            quality: 0,
        }
    }

    fn pixel(pixels: &[u8], width: u32, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * width + x) * 4) as usize;
        [pixels[i], pixels[i + 1], pixels[i + 2], pixels[i + 3]]
    }

    /// A snapshot is drawn as its scene, and a snapshot of it as that, in
    /// one frame: the inner one first, then the outer one sampling it.
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn a_snapshot_and_a_snapshot_of_it_draw_their_scenes() {
        let inner = Arc::new(ImageData::snapshot(
            16,
            16,
            TexelFormat::Rgba8,
            Snapshot::Scene(scene_of(half_red())),
        ));
        let outer = Arc::new(ImageData::snapshot(
            16,
            16,
            TexelFormat::Rgba8,
            Snapshot::Scene(scene_of(picture(vec![draw_image(
                &inner,
                [0.0, 0.0, 16.0, 16.0],
            )]))),
        ));
        let mut target = Offscreen::new(32, 16).unwrap();
        let frame = Scene {
            ops: vec![LayerOp::AddPicture {
                dx: 0.0,
                dy: 0.0,
                picture: picture(vec![
                    draw_image(&inner, [0.0, 0.0, 16.0, 16.0]),
                    draw_image(&outer, [16.0, 0.0, 32.0, 16.0]),
                ]),
            }],
        };
        let pixels = target.render(&frame).unwrap();
        let red = [255, 0, 0, 255];
        assert_eq!(pixel(&pixels, 32, 4, 8), red, "the snapshot");
        assert_eq!(pixel(&pixels, 32, 12, 8)[3], 0, "the snapshot's clear half");
        assert_eq!(pixel(&pixels, 32, 20, 8), red, "the snapshot of it");
        assert_eq!(pixel(&pixels, 32, 28, 8)[3], 0, "its clear half");
        assert!(inner.take_snapshot().is_none(), "the scene was let go");
        // Drawn again from the cache, the scenes gone.
        let again = target.render(&frame).unwrap();
        assert_eq!(again, pixels);
    }

    /// What a picture in a picture does to the transform and the clip, with
    /// no save of its own, ends with it.
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn a_nested_picture_leaves_the_transform_and_clip_as_they_were() {
        let moves = picture(vec![
            Draw::Translate(16.0, 0.0),
            Draw::Scale(0.25, 0.25),
            Draw::ClipRect {
                ltrb: [0.0, 0.0, 8.0, 8.0],
                op: fl_ui::ClipOp::Intersect,
                anti_alias: false,
            },
        ]);
        let mut draws = vec![Draw::Picture(moves)];
        draws.extend_from_slice(half_red().draws());
        let mut target = Offscreen::new(32, 16).unwrap();
        let pixels = target.render(&scene_of(picture(draws))).unwrap();
        assert_eq!(pixel(&pixels, 32, 4, 8), [255, 0, 0, 255], "as if alone");
        assert_eq!(pixel(&pixels, 32, 17, 1)[3], 0, "not where it moved to");
    }

    /// A snapshot that cannot be drawn draws nothing, and the frame and the
    /// draws around it go on, as upstream's deferred image that failed.
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn a_failed_snapshot_draws_nothing_and_the_frame_goes_on() {
        let failed = Arc::new(ImageData::snapshot(
            16,
            16,
            TexelFormat::Rgba8,
            Snapshot::Failed("refused".into()),
        ));
        let mut target = Offscreen::new(32, 16).unwrap();
        let mut draws = vec![draw_image(&failed, [0.0, 0.0, 16.0, 16.0])];
        draws.extend(half_red().draws().iter().map(|d| match d {
            Draw::Rect { paint, .. } => Draw::Rect {
                ltrb: [16.0, 0.0, 24.0, 16.0],
                paint: paint.clone(),
            },
            other => other.clone(),
        }));
        let frame = Scene {
            ops: vec![LayerOp::AddPicture {
                dx: 0.0,
                dy: 0.0,
                picture: picture(draws),
            }],
        };
        let pixels = target.render(&frame).unwrap();
        assert_eq!(pixel(&pixels, 32, 8, 8)[3], 0, "the failed snapshot");
        assert_eq!(
            pixel(&pixels, 32, 20, 8),
            [255, 0, 0, 255],
            "the draw after it"
        );
    }

    /// The device is described with what its name says of stencil write
    /// masks, to be measured where that is asked for, and the measurement
    /// says what was found: on lavapipe, that both work (#193).
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn stencil_write_masks_are_measured_after_the_device_is_described() {
        let mut target = Offscreen::new(16, 16).unwrap();
        let ctx = &mut target.device.ctx;
        assert!(gpu::describe(ctx, false)
            .unwrap()
            .stencil_masks
            .is_measured());
        let masks = gpu::describe(ctx, true).unwrap().stencil_masks;
        assert!(!masks.is_measured());
        gpu::measure_stencil_masks(ctx, &masks);
        assert!(masks.is_measured());
        let both = fl_ui::gpu::Masks {
            held_back: true,
            per_face: true,
        };
        assert_eq!(masks.wait(), both);
    }

    /// Flutter GPU's commands are carried out in the order they are sent: a
    /// buffer holds what it was made with and then what was written into
    /// it, a write to one that was never made is nothing, one the device
    /// refuses is said of its id and does not stop the next, and a buffer
    /// destroyed is gone.
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn flutter_gpu_s_commands_make_write_and_destroy_buffers() {
        use fl_ui::gpu::Command;
        let mut target = Offscreen::new(16, 16).unwrap();
        let Device { ctx, gpu, .. } = &mut target.device;
        gpu.apply(
            ctx,
            Command::CreateBuffer {
                id: 7,
                size: 8,
                host_visible: true,
                bytes: Some(vec![1, 2, 3, 4]),
            },
        );
        assert_eq!(
            gpu.read_buffer(ctx, 7).as_deref().map(|b| &b[..4]),
            Some(&[1, 2, 3, 4][..])
        );
        gpu.apply(
            ctx,
            Command::WriteBuffer {
                id: 7,
                offset: 2,
                bytes: vec![9, 9, 9, 9, 9, 9],
            },
        );
        assert_eq!(
            gpu.read_buffer(ctx, 7).as_deref(),
            Some(&[1, 2, 9, 9, 9, 9, 9, 9][..])
        );
        // One never made: nothing, and nothing said of it.
        gpu.apply(
            ctx,
            Command::WriteBuffer {
                id: 8,
                offset: 0,
                bytes: vec![1],
            },
        );
        // A private one, which nothing here writes: the application makes
        // one holding bytes only as a host-visible one.
        gpu.apply(
            ctx,
            Command::CreateBuffer {
                id: 9,
                size: 4,
                host_visible: false,
                bytes: None,
            },
        );
        assert_eq!(gpu.buffers(), 2);
        // One the device refuses, which the UI thread would have: past its
        // end. Said of the buffer, which goes: it holds what it held, and
        // the draws after the write were checked against what it was to
        // hold (#132).
        gpu.apply(
            ctx,
            Command::WriteBuffer {
                id: 7,
                offset: 7,
                bytes: vec![5, 5],
            },
        );
        assert!(gpu.read_buffer(ctx, 7).is_none());
        assert_eq!(gpu.buffers(), 1);
        // Destroyed after that, there is nothing left of it to destroy.
        gpu.apply(ctx, Command::DestroyBuffer { id: 7 });
        assert_eq!(gpu.buffers(), 1);
        gpu.apply(ctx, Command::DestroyBuffer { id: 9 });
        gpu.apply(ctx, Command::DestroyBuffer { id: 9 });
        assert_eq!(gpu.buffers(), 0);
        // The rest goes with the target.
    }

    /// A texture is made as it is described and holds what is written to
    /// each level and face, and to no other; a write the device refuses is
    /// said of it; and it is gone when it is destroyed.
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn flutter_gpu_s_commands_make_write_and_destroy_textures() {
        use fl_ui::gpu::{Command, TextureKind, TextureSpec, TextureStorage};
        let mut target = Offscreen::new(16, 16).unwrap();
        let Device { ctx, gpu, .. } = &mut target.device;
        let spec = TextureSpec {
            storage: TextureStorage::DevicePrivate,
            // r8g8b8a8UNormInt
            format: 4,
            width: 4,
            height: 2,
            samples: 1,
            kind: TextureKind::Texture2D,
            render_target: false,
            shader_read: true,
            mip_levels: 2,
            zeroed: false,
        };
        gpu.apply(ctx, Command::CreateTexture { id: 3, spec });
        let level0: Vec<u8> = (0..32).collect();
        let level1: Vec<u8> = (100..108).collect();
        for (level, bytes) in [(0, &level0), (1, &level1)] {
            gpu.apply(
                ctx,
                Command::WriteTexture {
                    id: 3,
                    level,
                    slice: 0,
                    bytes: bytes.clone(),
                },
            );
        }
        assert_eq!(gpu.read_texture(ctx, 3, 0, 0).as_ref(), Some(&level0));
        assert_eq!(gpu.read_texture(ctx, 3, 1, 0).as_ref(), Some(&level1));
        // Refused by the device, as the UI thread would have: a level's
        // bytes are exactly its size. The level holds what it held.
        gpu.apply(
            ctx,
            Command::WriteTexture {
                id: 3,
                level: 1,
                slice: 0,
                bytes: vec![0; 7],
            },
        );
        assert_eq!(gpu.read_texture(ctx, 3, 1, 0).as_ref(), Some(&level1));

        // A cube: each face its own.
        let cube = TextureSpec {
            width: 2,
            height: 2,
            mip_levels: 1,
            kind: TextureKind::Cube,
            ..spec
        };
        gpu.apply(ctx, Command::CreateTexture { id: 4, spec: cube });
        for face in 0..6u8 {
            gpu.apply(
                ctx,
                Command::WriteTexture {
                    id: 4,
                    level: 0,
                    slice: u32::from(face),
                    bytes: vec![face + 1; 16],
                },
            );
        }
        for face in 0..6u8 {
            assert_eq!(
                gpu.read_texture(ctx, 4, 0, u32::from(face)),
                Some(vec![face + 1; 16]),
                "face {face}"
            );
        }

        // One the host is to see, which is how an application makes most of
        // what it writes: made, written and read as a private one is.
        let mapped = TextureSpec {
            storage: TextureStorage::HostVisible,
            mip_levels: 1,
            ..spec
        };
        gpu.apply(
            ctx,
            Command::CreateTexture {
                id: 6,
                spec: mapped,
            },
        );
        gpu.apply(
            ctx,
            Command::WriteTexture {
                id: 6,
                level: 0,
                slice: 0,
                bytes: level0.clone(),
            },
        );
        assert_eq!(gpu.read_texture(ctx, 6, 0, 0).as_ref(), Some(&level0));
        gpu.apply(ctx, Command::DestroyTexture { id: 6 });

        // An attachment with four samples, which nothing writes.
        let msaa = TextureSpec {
            storage: TextureStorage::DeviceTransient,
            samples: 4,
            kind: TextureKind::Texture2DMultisample,
            render_target: true,
            shader_read: false,
            mip_levels: 1,
            ..spec
        };
        gpu.apply(ctx, Command::CreateTexture { id: 5, spec: msaa });
        assert_eq!(gpu.textures(), 3);
        gpu.apply(ctx, Command::DestroyTexture { id: 3 });
        gpu.apply(ctx, Command::DestroyTexture { id: 3 });
        assert_eq!(gpu.textures(), 2);
        assert!(gpu.read_texture(ctx, 3, 0, 0).is_none());
    }

    /// A float snapshot is drawn in its own format and sampled into the
    /// frame's: half red in `Rgba32Float`, drawn as half red.
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn a_float_snapshot_is_drawn_and_sampled() {
        let mut target = Offscreen::new(16, 16).unwrap();
        let caps = match &target.device.ctx {
            Context::Vulkan(_) => target.device.ctx.capabilities().clone(),
            #[allow(unreachable_patterns)]
            _ => unreachable!(),
        };
        let snapshot = Arc::new(ImageData::snapshot(
            16,
            16,
            TexelFormat::Rgba32Float,
            Snapshot::Scene(scene_of(half_red())),
        ));
        let frame = Scene {
            ops: vec![LayerOp::AddPicture {
                dx: 0.0,
                dy: 0.0,
                picture: picture(vec![draw_image(&snapshot, [0.0, 0.0, 16.0, 16.0])]),
            }],
        };
        let pixels = target.render(&frame).unwrap();
        if caps.rgba32_float.render {
            assert_eq!(pixel(&pixels, 16, 4, 8), [255, 0, 0, 255]);
        } else {
            assert_eq!(pixel(&pixels, 16, 4, 8)[3], 0, "drawn as nothing");
        }
        assert_eq!(pixel(&pixels, 16, 12, 8)[3], 0);
    }

    /// A float snapshot keeps colors past one, and screen and multiply over
    /// them hold both sides to one first, as the modes are defined. Left to
    /// the blend unit, screen of two over two is zero, and multiply of a half
    /// over two is one. A device that cannot blend such a target passes
    /// either way.
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn a_float_snapshot_blends_colors_past_one_as_one() {
        let mut target = Offscreen::new(16, 16).unwrap();
        if !target.device.ctx.capabilities().rgba32_float.render {
            eprintln!("skipping: no Rgba32Float target");
            return;
        }
        let rect = |left: f32, right: f32, red: f32, blend_mode| Draw::Rect {
            ltrb: [left, 0.0, right, 16.0],
            paint: Paint {
                color: [red, 0.0, 0.0, 1.0],
                anti_alias: false,
                blend_mode,
                ..Paint::default()
            },
        };
        let (over, screen, multiply) = (3, 14, 24);
        let snapshot = Arc::new(ImageData::snapshot(
            16,
            16,
            TexelFormat::Rgba32Float,
            Snapshot::Scene(scene_of(picture(vec![
                // One rectangle over all of it, by which emblema knows the
                // target is opaque, without which multiply is not left to
                // the blend unit.
                rect(0.0, 16.0, 2.0, over),
                rect(0.0, 8.0, 2.0, screen),
                rect(8.0, 16.0, 0.5, multiply),
            ]))),
        ));
        let frame = Scene {
            ops: vec![LayerOp::AddPicture {
                dx: 0.0,
                dy: 0.0,
                picture: picture(vec![draw_image(&snapshot, [0.0, 0.0, 16.0, 16.0])]),
            }],
        };
        let pixels = target.render(&frame).unwrap();
        assert_eq!(pixel(&pixels, 16, 4, 8), [255, 0, 0, 255], "screen");
        let [red, green, blue, alpha] = pixel(&pixels, 16, 12, 8);
        assert!((127..=128).contains(&red), "multiply: {red}");
        assert_eq!([green, blue, alpha], [0, 0, 255], "multiply");
    }

    /// Smoothing a shape's edges leaves its middle as it is, whatever its
    /// blend mode. PanVK on a Mali-G52 drew wrong pixels there in four of
    /// these modes.
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn a_smoothed_shape_blends_as_a_hard_one_away_from_its_edges() {
        const SIDE: u32 = 400;
        let shapes = |blend_mode, anti_alias| {
            let mut draws = vec![Draw::Rect {
                ltrb: [0.0, 0.0, SIDE as f32, SIDE as f32],
                paint: Paint {
                    color: [0.85, 0.8, 0.7, 1.0],
                    // Smoothed, it alone would have the hard frame drawn at
                    // four samples, and as wrong as the other.
                    anti_alias: false,
                    ..Paint::default()
                },
            }];
            draws.extend((0..64).map(|i| {
                let (x, y) = ((i % 8) as f32 * 48.0 + 8.0, (i / 8) as f32 * 48.0 + 8.0);
                let mut path = fl_ui::Path::default();
                path.move_to([x, y]);
                path.line_to([x + 40.0, y + 6.0]);
                path.line_to([x + 34.0, y + 40.0]);
                path.line_to([x + 4.0, y + 33.0]);
                path.close();
                Draw::Path {
                    path: Arc::new(path),
                    paint: Paint {
                        color: [0.1 + 0.1 * (i % 8) as f32, 0.4, 0.9, 0.7],
                        blend_mode,
                        anti_alias,
                        ..Paint::default()
                    },
                }
            }));
            scene_of(picture(draws))
        };
        let mut target = Offscreen::new(SIDE, SIDE).unwrap();
        for mode in [3, 9, 10, 11, 14, 15, 24] {
            let hard = target.render(&shapes(mode, false)).unwrap();
            let smooth = target.render(&shapes(mode, true)).unwrap();
            let (mut looked, mut wrong) = (0, 0);
            for y in 1..SIDE - 1 {
                for x in 1..SIDE - 1 {
                    let here = pixel(&hard, SIDE, x, y);
                    let edge = (y - 1..=y + 1)
                        .any(|v| (x - 1..=x + 1).any(|u| pixel(&hard, SIDE, u, v) != here));
                    if edge {
                        continue;
                    }
                    looked += 1;
                    let there = pixel(&smooth, SIDE, x, y);
                    wrong += u32::from((0..4).any(|c| here[c].abs_diff(there[c]) > 2));
                }
            }
            assert!(looked > SIDE * SIDE / 2, "{looked} pixels away from edges");
            assert_eq!(wrong, 0, "blend mode {mode}");
        }
    }

    /// Flutter GPU's passes draw what they record: a pipeline is made of
    /// a bundle's shaders, a draw lands with clip space's `y` up, a pass
    /// samples what the pass before it drew, a submission is all of its
    /// passes or none of them, and no more than a few are left unfinished.
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn flutter_gpu_s_passes_draw_what_they_record() {
        use fl_ui::gpu::{
            ColorTarget, Command, Draw, DrawState, Pass, PipelineSpec, Sampler, Step,
            TextureBinding, TextureKind, TextureSpec, TextureStorage, UniformBinding,
            VertexBinding, Viewport,
        };
        const SIDE: u32 = 16;
        const RED: [u8; 4] = [255, 0, 0, 255];
        const BLUE: [u8; 4] = [0, 0, 255, 255];
        let mut target = Offscreen::new(16, 16).unwrap();
        let Device { ctx, gpu, .. } = &mut target.device;

        let bundle = fl_ui::gpu::bundle::parse(include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../fl-ui/tests/gpu_shaders/fixture.shaderbundle"
        )))
        .unwrap();
        let stage = |name: &str| {
            let (_, stage) = bundle.iter().find(|(n, _)| n == name).unwrap();
            Arc::new(stage.clone())
        };
        let pipeline = |fragment: &str| {
            Arc::new(PipelineSpec::of(stage("TexturedVertex"), stage(fragment)).unwrap())
        };
        let unlit = pipeline("UnlitFragment");
        assert_eq!(unlit.strides, [36], "three, two and four floats a vertex");
        let textured = pipeline("TexturedFragment");
        let binding = |spec: &PipelineSpec, texture: bool, fragment: bool, nth: usize| {
            spec.bindings
                .iter()
                .filter(|b| b.texture == texture && b.fragment == fragment)
                .nth(nth)
                .unwrap()
                .binding
        };
        gpu.apply(
            ctx,
            Command::CreatePipeline {
                id: 20,
                spec: Arc::clone(&unlit),
            },
        );
        gpu.apply(
            ctx,
            Command::CreatePipeline {
                id: 21,
                spec: Arc::clone(&textured),
            },
        );
        assert_eq!(gpu.pipelines(), 2);

        let spec = TextureSpec {
            storage: TextureStorage::DevicePrivate,
            // r8g8b8a8UNormInt
            format: 4,
            width: SIDE,
            height: SIDE,
            samples: 1,
            kind: TextureKind::Texture2D,
            render_target: true,
            shader_read: true,
            mip_levels: 1,
            zeroed: false,
        };
        gpu.apply(ctx, Command::CreateTexture { id: 1, spec });
        gpu.apply(ctx, Command::CreateTexture { id: 2, spec });
        let white = TextureSpec {
            width: 1,
            height: 1,
            render_target: false,
            ..spec
        };
        gpu.apply(ctx, Command::CreateTexture { id: 3, spec: white });
        gpu.apply(
            ctx,
            Command::WriteTexture {
                id: 3,
                level: 0,
                slice: 0,
                bytes: vec![255; 4],
            },
        );

        let floats =
            |values: &[f32]| -> Vec<u8> { values.iter().flat_map(|v| v.to_le_bytes()).collect() };
        let buffer = |gpu: &mut gpu::Resources, ctx: &mut Context, id: u64, bytes: Vec<u8>| {
            gpu.apply(
                ctx,
                Command::CreateBuffer {
                    id,
                    size: bytes.len() as u64,
                    host_visible: true,
                    bytes: Some(bytes),
                },
            );
        };
        // Position, texture coordinates, color: the upper half of clip
        // space, which is `y` from 0 to 1, and all of it, with the
        // coordinates' origin at the top left.
        let vertex = |x: f32, y: f32| {
            [
                x,
                y,
                0.0,
                (x + 1.0) / 2.0,
                (1.0 - y) / 2.0,
                1.0,
                1.0,
                1.0,
                1.0,
            ]
        };
        let quad = |y0: f32| {
            [
                (-1.0, y0),
                (1.0, y0),
                (1.0, 1.0),
                (-1.0, y0),
                (1.0, 1.0),
                (-1.0, 1.0),
            ]
            .iter()
            .flat_map(|(x, y)| vertex(*x, *y))
            .collect::<Vec<f32>>()
        };
        buffer(gpu, ctx, 10, floats(&quad(0.0)));
        buffer(gpu, ctx, 11, floats(&quad(-1.0)));
        // `FrameInfo`: a matrix, the identity, and a color at byte 64, in
        // the 128 bytes its compiler gives it.
        let frame_info = |color: [f32; 4]| {
            let mut block = vec![0.0f32; 32];
            for diagonal in [0, 5, 10, 15] {
                block[diagonal] = 1.0;
            }
            block[16..20].copy_from_slice(&color);
            floats(&block)
        };
        buffer(gpu, ctx, 12, frame_info([1.0, 0.0, 0.0, 1.0]));
        buffer(gpu, ctx, 13, frame_info([1.0; 4]));
        // `FragInfo`: a tint, an exposure at byte 16, and two lights from
        // byte 32, sixteen bytes each.
        let mut frag_info = vec![0.0f32; 16];
        frag_info[..4].copy_from_slice(&[1.0; 4]);
        frag_info[4] = 1.0;
        frag_info[8..11].copy_from_slice(&[1.0; 3]);
        buffer(gpu, ctx, 14, floats(&frag_info));

        let over = |texture: u64, clear: [f32; 4]| ColorTarget {
            texture,
            resolve: None,
            level: 0,
            slice: 0,
            // Clear, and store.
            load: 2,
            store: 1,
            clear,
        };
        let whole = Viewport {
            x: 0.0,
            y: SIDE as f32,
            width: SIDE as f32,
            height: -(SIDE as f32),
            min_depth: 0.0,
            max_depth: 1.0,
        };
        let block = |binding, buffer, length| UniformBinding {
            binding,
            buffer,
            offset: 0,
            length,
        };
        let state = Arc::new(DrawState::default());
        let half_red = Draw {
            pipeline: 20,
            state: Arc::clone(&state),
            vertex_buffers: vec![VertexBinding {
                slot: 0,
                buffer: 10,
                offset: 0,
            }],
            indices: None,
            uniforms: vec![block(binding(&unlit, false, false, 0), 12, 128)],
            textures: Vec::new(),
            viewport: whole,
            scissor: None,
            stencil_reference: 0,
            count: 6,
            instances: 1,
        };
        let nearest = Sampler {
            min_filter: 0,
            mag_filter: 0,
            mip_filter: 0,
            width_address_mode: 0,
            height_address_mode: 0,
            max_anisotropy: 1,
        };
        let sampled = |nth, texture| TextureBinding {
            binding: binding(&textured, true, true, nth),
            texture,
            sampler: nearest,
        };
        let copy = Draw {
            pipeline: 21,
            vertex_buffers: vec![VertexBinding {
                slot: 0,
                buffer: 11,
                offset: 0,
            }],
            uniforms: vec![
                block(binding(&textured, false, false, 0), 13, 128),
                block(binding(&textured, false, true, 0), 14, 64),
            ],
            // `base_color` is what the first pass drew, and `detail` white.
            textures: vec![sampled(0, 1), sampled(1, 3)],
            ..half_red.clone()
        };
        gpu.apply(
            ctx,
            Command::Submit {
                steps: vec![
                    Step::Pass(Pass {
                        colors: vec![over(1, [0.0, 0.0, 1.0, 1.0])],
                        depth_stencil: None,
                        draws: vec![half_red.clone()],
                    }),
                    Step::Pass(Pass {
                        colors: vec![over(2, [0.0, 1.0, 0.0, 1.0])],
                        depth_stencil: None,
                        draws: vec![copy.clone()],
                    }),
                ],
                sent: 0,
                done: None,
                presents: Vec::new(),
            },
        );
        for id in [1, 2] {
            let pixels = gpu.read_texture(ctx, id, 0, 0).unwrap();
            assert_eq!(
                pixel(&pixels, SIDE, 8, 2),
                RED,
                "texture {id}: y up is above"
            );
            assert_eq!(pixel(&pixels, SIDE, 8, 13), BLUE, "texture {id}");
            assert_eq!(pixel(&pixels, SIDE, 8, 7), RED, "texture {id}");
            assert_eq!(pixel(&pixels, SIDE, 8, 8), BLUE, "texture {id}");
        }

        // All or none: the first pass would clear texture 2 to green, and
        // the second draws from a buffer that is not there.
        gpu.apply(
            ctx,
            Command::Submit {
                steps: vec![
                    Step::Pass(Pass {
                        colors: vec![over(2, [0.0, 1.0, 0.0, 1.0])],
                        depth_stencil: None,
                        draws: Vec::new(),
                    }),
                    Step::Pass(Pass {
                        colors: vec![over(1, [0.0, 1.0, 0.0, 1.0])],
                        depth_stencil: None,
                        draws: vec![Draw {
                            vertex_buffers: vec![VertexBinding {
                                slot: 0,
                                buffer: 99,
                                offset: 0,
                            }],
                            ..half_red.clone()
                        }],
                    }),
                ],
                sent: 0,
                done: None,
                presents: Vec::new(),
            },
        );
        for id in [1, 2] {
            let pixels = gpu.read_texture(ctx, id, 0, 0).unwrap();
            assert_eq!(
                pixel(&pixels, SIDE, 8, 2),
                RED,
                "texture {id} after a refusal"
            );
            assert_eq!(
                pixel(&pixels, SIDE, 8, 13),
                BLUE,
                "texture {id} after a refusal"
            );
        }

        // The device is never waited for (#133). While it has not finished
        // what it was given, the submissions after go to it too, up to as
        // many as it may have unfinished; the rest are held, with every
        // command after them, until it has. The test's device is not asked
        // what it has finished, where a real one is too quick to see.
        let submit = |gpu: &mut gpu::Resources, ctx: &mut Context| {
            gpu.apply(
                ctx,
                Command::Submit {
                    steps: vec![Step::Pass(Pass {
                        colors: vec![over(2, [0.0, 1.0, 0.0, 1.0])],
                        depth_stencil: None,
                        draws: vec![copy.clone()],
                    })],
                    sent: 0,
                    done: None,
                    presents: Vec::new(),
                },
            );
        };
        gpu.finish(ctx);
        gpu.freeze(true);
        for _ in 0..gpu::MAX_UNFINISHED + 3 {
            submit(gpu, ctx);
        }
        assert_eq!(gpu.unfinished(), gpu::MAX_UNFINISHED);
        assert_eq!(gpu.held(), 3);
        // What comes after a held one is held behind it, whatever it is.
        let small = TextureSpec {
            width: 2,
            height: 2,
            ..spec
        };
        gpu.apply(
            ctx,
            Command::CreateTexture {
                id: 77,
                spec: small,
            },
        );
        assert_eq!((gpu.held(), gpu.textures()), (4, 3), "not made yet");
        gpu.poll(ctx);
        assert_eq!((gpu.unfinished(), gpu.held()), (gpu::MAX_UNFINISHED, 4));
        assert!(gpu.pending());
        // The device seen to finish: each goes in its turn.
        gpu.freeze(false);
        gpu.poll(ctx);
        gpu.finish(ctx);
        assert!(!gpu.pending());
        assert_eq!((gpu.unfinished(), gpu.held()), (0, 0));
        assert_eq!(gpu.textures(), 4, "made in its turn");
        gpu.apply(ctx, Command::DestroyTexture { id: 77 });
        assert_eq!(gpu.textures(), 3);
        let pixels = gpu.read_texture(ctx, 2, 0, 0).unwrap();
        assert_eq!(pixel(&pixels, SIDE, 8, 2), RED);

        // One the device has not finished in time is given up on, and what
        // was held behind it goes on: here, at once.
        gpu.freeze(true);
        gpu.give_up_after(Duration::ZERO);
        for _ in 0..gpu::MAX_UNFINISHED + 2 {
            submit(gpu, ctx);
        }
        gpu.poll(ctx);
        assert_eq!((gpu.unfinished(), gpu.held()), (0, 0), "none waited on");
        gpu.give_up_after(Duration::from_secs(60));
        gpu.finish(ctx);

        // A callback is told as the device finishes, from a thread of its
        // own, where the raster thread is not asking (#326): frozen, it
        // sees nothing finish, and the callback is told all the same. The
        // submission is still the raster thread's to let go of.
        gpu.watch_completions();
        gpu.freeze(true);
        gpu.apply(
            ctx,
            Command::Submit {
                steps: vec![Step::Pass(Pass {
                    colors: vec![over(2, [0.0, 1.0, 0.0, 1.0])],
                    depth_stencil: None,
                    draws: vec![copy.clone()],
                })],
                sent: 0,
                done: Some(u64::MAX - 1),
                presents: Vec::new(),
            },
        );
        let begun = std::time::Instant::now();
        while gpu.told_by_watch() == 0 && begun.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            gpu.told_by_watch(),
            1,
            "told while the raster thread sees nothing"
        );
        assert_eq!(gpu.unfinished(), 1, "and not let go of");
        gpu.freeze(false);
        gpu.finish(ctx);
        assert_eq!(gpu.unfinished(), 0);
        assert_eq!(gpu.told_by_watch(), 1, "once");

        // More than the device may have unfinished, one after another; and
        // a submission of nothing, which is over once those before it are.
        for _ in 0..12 {
            gpu.apply(
                ctx,
                Command::Submit {
                    steps: vec![Step::Pass(Pass {
                        colors: vec![over(2, [0.0, 1.0, 0.0, 1.0])],
                        depth_stencil: None,
                        draws: vec![copy.clone()],
                    })],
                    sent: 0,
                    done: None,
                    presents: Vec::new(),
                },
            );
        }
        gpu.apply(
            ctx,
            Command::Submit {
                steps: Vec::new(),
                sent: 0,
                done: Some(u64::MAX),
                presents: Vec::new(),
            },
        );
        gpu.finish(ctx);
        assert!(!gpu.pending());
        let pixels = gpu.read_texture(ctx, 2, 0, 0).unwrap();
        assert_eq!(pixel(&pixels, SIDE, 8, 2), RED);

        // The UI thread is told whether the device took a submission, and
        // takes back what one it refused was to store (#147): a pass over
        // a texture the device has and one it has not is refused whole,
        // and the first is no longer taken to hold anything; a pass over
        // it alone is taken, and it holds it.
        let known = fl_ui::gpu::TextureRef::for_test(2, spec).unwrap();
        let storing = |colors: Vec<ColorTarget>| {
            vec![Step::Pass(Pass {
                colors,
                depth_stencil: None,
                draws: Vec::new(),
            })]
        };
        let refused = storing(vec![over(2, [0.0; 4]), over(987_654, [0.0; 4])]);
        let sent = fl_ui::gpu::TextureRef::sent_for_test(&refused, &[&known]);
        assert_eq!(known.holds_for_test(0, 0), (true, true), "sent");
        gpu.apply(
            ctx,
            Command::Submit {
                steps: refused,
                sent,
                done: None,
                presents: Vec::new(),
            },
        );
        assert_eq!(known.holds_for_test(0, 0), (false, false), "refused");
        let pixels = gpu.read_texture(ctx, 2, 0, 0).unwrap();
        assert_eq!(pixel(&pixels, SIDE, 8, 2), RED, "and it holds what it held");
        let taken = storing(vec![over(2, [1.0, 0.0, 0.0, 1.0])]);
        let sent = fl_ui::gpu::TextureRef::sent_for_test(&taken, &[&known]);
        gpu.apply(
            ctx,
            Command::Submit {
                steps: taken,
                sent,
                done: None,
                presents: Vec::new(),
            },
        );
        assert_eq!(known.holds_for_test(0, 0), (true, true), "taken");
        gpu.finish(ctx);
        // A texture of the UI thread's that is let go of says so to the
        // raster thread, of which this test has none.
        std::mem::forget(known);

        // Copies in their place among passes: bytes into a texture, a pass
        // that samples that texture into another, and that one into a
        // buffer, all in one submission. A copy leaves what it wrote as a
        // draw after it needs it.
        use fl_ui::gpu::{GpuCopy, Region};
        let whole = Region {
            x: 0,
            y: 0,
            width: SIDE,
            height: SIDE,
            level: 0,
            slice: 0,
        };
        let sampled_only = TextureSpec {
            render_target: false,
            ..spec
        };
        gpu.apply(
            ctx,
            Command::CreateTexture {
                id: 5,
                spec: sampled_only,
            },
        );
        const GREEN: [u8; 4] = [0, 255, 0, 255];
        let texels = (SIDE * SIDE) as usize;
        buffer(gpu, ctx, 15, GREEN.repeat(texels));
        buffer(gpu, ctx, 16, vec![0; texels * 4]);
        gpu.apply(
            ctx,
            Command::Submit {
                steps: vec![
                    Step::Copy(GpuCopy::BufferToTexture {
                        buffer: 15,
                        offset: 0,
                        texture: 5,
                        region: whole,
                    }),
                    Step::Pass(Pass {
                        colors: vec![over(2, [0.0, 0.0, 1.0, 1.0])],
                        depth_stencil: None,
                        draws: vec![Draw {
                            textures: vec![sampled(0, 5), sampled(1, 3)],
                            ..copy.clone()
                        }],
                    }),
                    Step::Copy(GpuCopy::TextureToBuffer {
                        texture: 2,
                        region: whole,
                        buffer: 16,
                        offset: 0,
                    }),
                ],
                sent: 0,
                done: None,
                presents: Vec::new(),
            },
        );
        // Not waited for when it is submitted, and waited for when the
        // buffer it fills is next read or written.
        let drawn = gpu.read_buffer(ctx, 16).unwrap();
        assert_eq!(drawn, GREEN.repeat(texels), "the copy, sampled, copied out");
        assert_eq!(gpu.unfinished(), 0);

        // A pipeline whose shader is no module is said of it, and one that
        // is destroyed is gone; what is left goes with the device.
        let mut broken = (*unlit).clone();
        let mut module = (*broken.vertex).clone();
        module.spirv.truncate(module.spirv.len() / 2);
        broken.vertex = Arc::new(module);
        gpu.apply(
            ctx,
            Command::CreatePipeline {
                id: 22,
                spec: Arc::new(broken),
            },
        );
        assert_eq!(gpu.pipelines(), 2);
        gpu.apply(ctx, Command::DestroyPipeline { id: 20 });
        gpu.apply(ctx, Command::DestroyPipeline { id: 20 });
        assert_eq!(gpu.pipelines(), 1);
    }

    /// A Flutter GPU cube is sampled through a `samplerCube` along a
    /// direction, each direction reading its own face: `+x`, `-x`, `+y`,
    /// `-y`, `+z` and `-z` are the six slices in that order.
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn a_flutter_gpu_cube_is_sampled_along_a_direction() {
        use fl_ui::gpu::{
            ColorTarget, Command, Draw, DrawState, Pass, PipelineSpec, Sampler, Step,
            TextureBinding, TextureKind, TextureSpec, TextureStorage, UniformBinding,
            VertexBinding, Viewport,
        };
        const SIDE: u32 = 4;
        let mut target = Offscreen::new(16, 16).unwrap();
        let Device { ctx, gpu, .. } = &mut target.device;

        let bundle = fl_ui::gpu::bundle::parse(include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../fl-ui/tests/gpu_shaders/fixture.shaderbundle"
        )))
        .unwrap();
        let stage = |name: &str| {
            let (_, stage) = bundle.iter().find(|(n, _)| n == name).unwrap();
            Arc::new(stage.clone())
        };
        let spec =
            Arc::new(PipelineSpec::of(stage("TexturedVertex"), stage("CubeFragment")).unwrap());
        let binding = |texture: bool, fragment: bool| {
            spec.bindings
                .iter()
                .find(|b| b.texture == texture && b.fragment == fragment)
                .unwrap()
                .binding
        };
        gpu.apply(
            ctx,
            Command::CreatePipeline {
                id: 30,
                spec: Arc::clone(&spec),
            },
        );

        let target_spec = TextureSpec {
            storage: TextureStorage::DevicePrivate,
            // r8g8b8a8UNormInt
            format: 4,
            width: SIDE,
            height: SIDE,
            samples: 1,
            kind: TextureKind::Texture2D,
            render_target: true,
            shader_read: true,
            mip_levels: 1,
            zeroed: false,
        };
        gpu.apply(
            ctx,
            Command::CreateTexture {
                id: 1,
                spec: target_spec,
            },
        );
        // A cube of one texel a face, each face its own color.
        let faces: [[u8; 4]; 6] = [
            [255, 0, 0, 255],
            [0, 255, 0, 255],
            [0, 0, 255, 255],
            [255, 255, 0, 255],
            [0, 255, 255, 255],
            [255, 0, 255, 255],
        ];
        let cube = TextureSpec {
            width: 1,
            height: 1,
            kind: TextureKind::Cube,
            render_target: false,
            ..target_spec
        };
        gpu.apply(ctx, Command::CreateTexture { id: 2, spec: cube });
        for (slice, color) in faces.iter().enumerate() {
            gpu.apply(
                ctx,
                Command::WriteTexture {
                    id: 2,
                    level: 0,
                    slice: slice as u32,
                    bytes: color.to_vec(),
                },
            );
        }

        let floats =
            |values: &[f32]| -> Vec<u8> { values.iter().flat_map(|v| v.to_le_bytes()).collect() };
        let buffer = |gpu: &mut gpu::Resources, ctx: &mut Context, id: u64, bytes: Vec<u8>| {
            gpu.apply(
                ctx,
                Command::CreateBuffer {
                    id,
                    size: bytes.len() as u64,
                    host_visible: true,
                    bytes: Some(bytes),
                },
            );
        };
        // All of clip space, white: position, texture coordinates, color.
        let quad: Vec<f32> = [
            (-1.0, -1.0),
            (1.0, -1.0),
            (1.0, 1.0),
            (-1.0, -1.0),
            (1.0, 1.0),
            (-1.0, 1.0),
        ]
        .iter()
        .flat_map(|&(x, y): &(f32, f32)| [x, y, 0.0, 0.0, 0.0, 1.0, 1.0, 1.0, 1.0])
        .collect();
        buffer(gpu, ctx, 10, floats(&quad));
        // `FrameInfo`: the identity, and white at byte 64.
        let mut frame_info = vec![0.0f32; 32];
        for diagonal in [0, 5, 10, 15] {
            frame_info[diagonal] = 1.0;
        }
        frame_info[16..20].copy_from_slice(&[1.0; 4]);
        buffer(gpu, ctx, 11, floats(&frame_info));

        let directions: [[f32; 4]; 6] = [
            [1.0, 0.0, 0.0, 0.0],
            [-1.0, 0.0, 0.0, 0.0],
            [0.0, 1.0, 0.0, 0.0],
            [0.0, -1.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, 0.0],
            [0.0, 0.0, -1.0, 0.0],
        ];
        let anisotropy = gpu::describe(ctx, false).unwrap().max_sampler_anisotropy;
        for (face, (direction, color)) in directions.iter().zip(faces).enumerate() {
            // `CubeInfo`: the direction, in a buffer of its own.
            let id = 20 + face as u64;
            buffer(gpu, ctx, id, floats(direction));
            let draw = Draw {
                pipeline: 30,
                state: Arc::new(DrawState::default()),
                vertex_buffers: vec![VertexBinding {
                    slot: 0,
                    buffer: 10,
                    offset: 0,
                }],
                indices: None,
                uniforms: vec![
                    UniformBinding {
                        binding: binding(false, false),
                        buffer: 11,
                        offset: 0,
                        length: 128,
                    },
                    UniformBinding {
                        binding: binding(false, true),
                        buffer: id,
                        offset: 0,
                        length: 16,
                    },
                ],
                textures: vec![TextureBinding {
                    binding: binding(true, true),
                    texture: 2,
                    // Every other face through the nearest texel, the rest
                    // linearly with all the anisotropy the device has
                    // (#121): a face of one texel reads the same either
                    // way, and a sampler the device refused would draw
                    // nothing.
                    sampler: if face % 2 == 0 {
                        Sampler {
                            min_filter: 0,
                            mag_filter: 0,
                            mip_filter: 0,
                            width_address_mode: 0,
                            height_address_mode: 0,
                            max_anisotropy: 1,
                        }
                    } else {
                        Sampler {
                            min_filter: 1,
                            mag_filter: 1,
                            mip_filter: 1,
                            width_address_mode: 0,
                            height_address_mode: 0,
                            max_anisotropy: anisotropy,
                        }
                    },
                }],
                viewport: Viewport {
                    x: 0.0,
                    y: SIDE as f32,
                    width: SIDE as f32,
                    height: -(SIDE as f32),
                    min_depth: 0.0,
                    max_depth: 1.0,
                },
                scissor: None,
                stencil_reference: 0,
                count: 6,
                instances: 1,
            };
            gpu.apply(
                ctx,
                Command::Submit {
                    steps: vec![Step::Pass(Pass {
                        colors: vec![ColorTarget {
                            texture: 1,
                            resolve: None,
                            level: 0,
                            slice: 0,
                            // Clear to black, and store.
                            load: 2,
                            store: 1,
                            clear: [0.0, 0.0, 0.0, 1.0],
                        }],
                        depth_stencil: None,
                        draws: vec![draw],
                    })],
                    sent: 0,
                    done: None,
                    presents: Vec::new(),
                },
            );
            let pixels = gpu.read_texture(ctx, 1, 0, 0).unwrap();
            assert_eq!(
                pixel(&pixels, SIDE, 1, 1),
                color,
                "direction {direction:?} reads face {face}"
            );
        }
    }

    /// A Flutter GPU array is made of its layers, each written and read
    /// back as its own slice, at every level (#121).
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn a_flutter_gpu_array_holds_each_layer() {
        use fl_ui::gpu::{Command, TextureKind, TextureSpec, TextureStorage};
        const LAYERS: u32 = 9;
        let mut target = Offscreen::new(16, 16).unwrap();
        let Device { ctx, gpu, .. } = &mut target.device;
        let spec = TextureSpec {
            storage: TextureStorage::DevicePrivate,
            // r8g8b8a8UNormInt
            format: 4,
            width: 2,
            height: 2,
            samples: 1,
            kind: TextureKind::Texture2DArray(LAYERS),
            render_target: false,
            shader_read: true,
            mip_levels: 2,
            zeroed: false,
        };
        gpu.apply(ctx, Command::CreateTexture { id: 1, spec });
        for level in 0..2u32 {
            let texels = if level == 0 { 4 } else { 1 };
            for layer in 0..LAYERS {
                let value = (level * 100 + layer) as u8;
                gpu.apply(
                    ctx,
                    Command::WriteTexture {
                        id: 1,
                        level,
                        slice: layer,
                        bytes: vec![value; texels * 4],
                    },
                );
            }
        }
        for level in 0..2u32 {
            for layer in 0..LAYERS {
                let pixels = gpu.read_texture(ctx, 1, level, layer).unwrap();
                let value = (level * 100 + layer) as u8;
                assert!(
                    !pixels.is_empty() && pixels.iter().all(|b| *b == value),
                    "level {level} layer {layer}: {pixels:?}"
                );
            }
        }
    }

    /// A Flutter GPU texture made zeroed reads back zeros at every level
    /// and face before anything has written it; one not made so is refused
    /// a read, holding nothing (#160).
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn a_flutter_gpu_texture_made_zeroed_holds_zeros() {
        use fl_ui::gpu::{Command, TextureKind, TextureSpec, TextureStorage};
        let mut target = Offscreen::new(16, 16).unwrap();
        let Device { ctx, gpu, .. } = &mut target.device;
        let spec = TextureSpec {
            storage: TextureStorage::DevicePrivate,
            // r8g8b8a8UNormInt
            format: 4,
            width: 4,
            height: 4,
            samples: 1,
            kind: TextureKind::Cube,
            render_target: false,
            shader_read: true,
            mip_levels: 2,
            zeroed: true,
        };
        gpu.apply(ctx, Command::CreateTexture { id: 1, spec });
        for level in 0..2 {
            for slice in 0..6 {
                let pixels = gpu.read_texture(ctx, 1, level, slice).unwrap();
                assert!(
                    !pixels.is_empty() && pixels.iter().all(|b| *b == 0),
                    "level {level} slice {slice}"
                );
            }
        }
        let unzeroed = TextureSpec {
            zeroed: false,
            ..spec
        };
        gpu.apply(
            ctx,
            Command::CreateTexture {
                id: 2,
                spec: unzeroed,
            },
        );
        assert!(gpu.read_texture(ctx, 2, 0, 0).is_none(), "holds nothing");
    }

    /// A uniform block or a texture a Flutter GPU draw leaves unbound reads
    /// zeros (#158): a quad over a red target, its fragment block and its
    /// textures left unbound, draws transparent black where the shader
    /// multiplies what it samples, through a `sampler2D` and through a
    /// `samplerCube`.
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn a_flutter_gpu_draw_reads_zeros_where_nothing_is_bound() {
        use fl_ui::gpu::{
            ColorTarget, Command, Draw, DrawState, Pass, PipelineSpec, Step, TextureBinding,
            TextureKind, TextureSpec, TextureStorage, UniformBinding, VertexBinding, Viewport,
            ZERO_CUBE, ZERO_TEXTURE, ZERO_UNIFORMS,
        };
        const SIDE: u32 = 4;
        let mut target = Offscreen::new(16, 16).unwrap();
        let Device { ctx, gpu, .. } = &mut target.device;

        let bundle = fl_ui::gpu::bundle::parse(include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../fl-ui/tests/gpu_shaders/fixture.shaderbundle"
        )))
        .unwrap();
        let stage = |name: &str| {
            let (_, stage) = bundle.iter().find(|(n, _)| n == name).unwrap();
            Arc::new(stage.clone())
        };
        gpu.apply(
            ctx,
            Command::CreateTexture {
                id: 1,
                spec: TextureSpec {
                    storage: TextureStorage::DevicePrivate,
                    // r8g8b8a8UNormInt
                    format: 4,
                    width: SIDE,
                    height: SIDE,
                    samples: 1,
                    kind: TextureKind::Texture2D,
                    render_target: true,
                    shader_read: true,
                    mip_levels: 1,
                    zeroed: false,
                },
            },
        );
        let floats =
            |values: &[f32]| -> Vec<u8> { values.iter().flat_map(|v| v.to_le_bytes()).collect() };
        let buffer = |gpu: &mut gpu::Resources, ctx: &mut Context, id: u64, bytes: Vec<u8>| {
            gpu.apply(
                ctx,
                Command::CreateBuffer {
                    id,
                    size: bytes.len() as u64,
                    host_visible: true,
                    bytes: Some(bytes),
                },
            );
        };
        // All of clip space, white: position, texture coordinates, color.
        let quad: Vec<f32> = [
            (-1.0, -1.0),
            (1.0, -1.0),
            (1.0, 1.0),
            (-1.0, -1.0),
            (1.0, 1.0),
            (-1.0, 1.0),
        ]
        .iter()
        .flat_map(|&(x, y): &(f32, f32)| [x, y, 0.0, 0.0, 0.0, 1.0, 1.0, 1.0, 1.0])
        .collect();
        buffer(gpu, ctx, 10, floats(&quad));
        // `FrameInfo`: the identity, and white at byte 64.
        let mut frame_info = vec![0.0f32; 32];
        for diagonal in [0, 5, 10, 15] {
            frame_info[diagonal] = 1.0;
        }
        frame_info[16..20].copy_from_slice(&[1.0; 4]);
        buffer(gpu, ctx, 11, floats(&frame_info));

        for (id, fragment) in [(30, "TexturedFragment"), (31, "CubeFragment")] {
            let spec =
                Arc::new(PipelineSpec::of(stage("TexturedVertex"), stage(fragment)).unwrap());
            gpu.apply(
                ctx,
                Command::CreatePipeline {
                    id,
                    spec: Arc::clone(&spec),
                },
            );
            let frame = spec
                .bindings
                .iter()
                .find(|b| !b.texture && b.vertex)
                .unwrap();
            // The vertex block bound; the fragment's, and its textures, are
            // what the UI thread gives for nothing bound.
            let mut uniforms = vec![UniformBinding {
                binding: frame.binding,
                buffer: 11,
                offset: 0,
                length: 128,
            }];
            let mut textures = Vec::new();
            for b in spec.bindings.iter().filter(|b| b.fragment) {
                if b.texture {
                    textures.push(TextureBinding {
                        binding: b.binding,
                        texture: if fragment == "CubeFragment" {
                            ZERO_CUBE
                        } else {
                            ZERO_TEXTURE
                        },
                        sampler: fl_ui::gpu::Sampler {
                            min_filter: 0,
                            mag_filter: 0,
                            mip_filter: 0,
                            width_address_mode: 0,
                            height_address_mode: 0,
                            max_anisotropy: 1,
                        },
                    });
                } else {
                    uniforms.push(UniformBinding {
                        binding: b.binding,
                        buffer: ZERO_UNIFORMS,
                        offset: 0,
                        length: u64::from(b.bytes),
                    });
                }
            }
            let draw = Draw {
                pipeline: id,
                state: Arc::new(DrawState::default()),
                vertex_buffers: vec![VertexBinding {
                    slot: 0,
                    buffer: 10,
                    offset: 0,
                }],
                indices: None,
                uniforms,
                textures,
                viewport: Viewport {
                    x: 0.0,
                    y: SIDE as f32,
                    width: SIDE as f32,
                    height: -(SIDE as f32),
                    min_depth: 0.0,
                    max_depth: 1.0,
                },
                scissor: None,
                stencil_reference: 0,
                count: 6,
                instances: 1,
            };
            gpu.apply(
                ctx,
                Command::Submit {
                    steps: vec![Step::Pass(Pass {
                        colors: vec![ColorTarget {
                            texture: 1,
                            resolve: None,
                            level: 0,
                            slice: 0,
                            // Clear to red, and store.
                            load: 2,
                            store: 1,
                            clear: [1.0, 0.0, 0.0, 1.0],
                        }],
                        depth_stencil: None,
                        draws: vec![draw],
                    })],
                    sent: 0,
                    done: None,
                    presents: Vec::new(),
                },
            );
            let pixels = gpu.read_texture(ctx, 1, 0, 0).unwrap();
            assert_eq!(pixel(&pixels, SIDE, 1, 1), [0, 0, 0, 0], "{fragment}");
        }
        // The zeros are none of the application's.
        assert_eq!(gpu.textures(), 1);
    }

    /// Four by four, drawn into and shown.
    const DRAWN: fl_ui::gpu::TextureSpec = fl_ui::gpu::TextureSpec {
        storage: fl_ui::gpu::TextureStorage::DevicePrivate,
        // r8g8b8a8UNormInt
        format: 4,
        width: 4,
        height: 4,
        samples: 1,
        kind: fl_ui::gpu::TextureKind::Texture2D,
        render_target: true,
        shader_read: true,
        mip_levels: 1,
        zeroed: false,
    };

    /// Texture `id` made, and drawn over in one color.
    fn make(id: u64) -> fl_ui::gpu::Command {
        fl_ui::gpu::Command::CreateTexture { id, spec: DRAWN }
    }

    fn cleared(texture: u64, clear: [f32; 4]) -> fl_ui::gpu::Command {
        use fl_ui::gpu::{ColorTarget, Command, Pass, Step};
        Command::Submit {
            steps: vec![Step::Pass(Pass {
                colors: vec![ColorTarget {
                    texture,
                    resolve: None,
                    level: 0,
                    slice: 0,
                    // Clear, and store.
                    load: 2,
                    store: 1,
                    clear,
                }],
                depth_stencil: None,
                draws: Vec::new(),
            })],
            sent: 0,
            done: None,
            presents: Vec::new(),
        }
    }

    /// A triangle of `image`, by its paint's shader.
    fn mesh_of_image(image: &Arc<ImageData>) -> Draw {
        let mut matrix = [0.0; 16];
        for i in [0, 5, 10, 15] {
            matrix[i] = 1.0;
        }
        Draw::Vertices {
            vertices: Arc::new(fl_ui::Vertices {
                mode: 0,
                positions: vec![[0.0, 0.0], [8.0, 0.0], [0.0, 8.0]],
                texture_coordinates: Vec::new(),
                colors: Vec::new(),
                indices: Vec::new(),
            }),
            blend_mode: 3,
            paint: Paint {
                shader: Some(Shader::Image(Arc::new(fl_ui::ImageShader {
                    image: Arc::clone(image),
                    tile: [0, 0],
                    quality: None,
                    matrix,
                }))),
                ..Paint::default()
            },
        }
    }

    #[test]
    #[ignore = "needs a Vulkan driver"]
    fn an_image_only_a_mesh_s_shader_shows_is_put_on_the_device() {
        let mut target = Offscreen::new(8, 8).unwrap();
        let red = [255u8, 0, 0, 255].repeat(16);
        let image = Arc::new(ImageData::new(4, 4, red));
        let drawn = target
            .render(&scene_of(picture(vec![mesh_of_image(&image)])))
            .unwrap();
        assert_eq!(drawn[..4], [255, 0, 0, 255]);
    }

    #[test]
    fn a_scene_is_the_same_picture_but_where_a_texture_may_have_changed() {
        let rect = |x| Draw::Rect {
            ltrb: [x, 0.0, 4.0, 4.0],
            paint: Paint::default(),
        };
        let one = scene_of(picture(vec![rect(0.0)]));
        // The same object, and one made again draw for draw.
        assert!(same_picture(&one, &one, false));
        assert!(same_picture(
            &one,
            &scene_of(picture(vec![rect(0.0)])),
            true
        ));
        assert!(!same_picture(
            &one,
            &scene_of(picture(vec![rect(1.0)])),
            false
        ));
        // The same picture elsewhere, and under a layer.
        let kept = picture(vec![rect(0.0)]);
        let under = |alpha, dx| Scene {
            ops: vec![
                LayerOp::PushOpacity {
                    alpha,
                    dx: 0.0,
                    dy: 0.0,
                },
                LayerOp::AddPicture {
                    dx,
                    dy: 0.0,
                    picture: Arc::clone(&kept),
                },
                LayerOp::Pop,
            ],
        };
        assert!(same_picture(&under(9, 0.0), &under(9, 0.0), false));
        assert!(!same_picture(&under(9, 0.0), &under(8, 0.0), false));
        assert!(!same_picture(&under(9, 0.0), &under(9, 1.0), false));
        // A Flutter GPU texture's own image, though the scene is the same;
        // and an external texture.
        let image = Arc::new(ImageData::of_texture(
            fl_ui::gpu::TextureRef::for_test(3, DRAWN).unwrap(),
        ));
        let gpu = scene_of(picture(vec![draw_image(&image, [0.0, 0.0, 4.0, 4.0])]));
        assert!(!same_picture(&gpu, &gpu, true));
        // And one only a mesh's shader shows.
        let mesh = scene_of(picture(vec![mesh_of_image(&image)]));
        assert!(!same_picture(&mesh, &mesh, true));
        let external = Scene {
            ops: vec![LayerOp::AddTexture {
                dx: 0.0,
                dy: 0.0,
                width: 1.0,
                height: 1.0,
                id: 1,
                freeze: true,
                quality: 0,
            }],
        };
        assert!(!same_picture(&external, &external, false));
    }

    /// A scene that shows Flutter GPU texture `id`, and an external texture
    /// no one has registered, which draws nothing.
    fn showing(id: u64) -> Queued {
        let image = Arc::new(ImageData::of_texture(
            fl_ui::gpu::TextureRef::for_test(id, DRAWN).unwrap(),
        ));
        let mut scene = Scene {
            ops: scene_of(picture(vec![draw_image(&image, [0.0, 0.0, 4.0, 4.0])]))
                .ops
                .clone(),
        };
        scene.ops.push(LayerOp::AddTexture {
            dx: 0.0,
            dy: 0.0,
            width: 1.0,
            height: 1.0,
            id: -1,
            freeze: false,
            quality: 0,
        });
        Queued::new(Arc::new(scene))
    }

    /// Each scene the thread takes is waiting no longer, and what asked to
    /// be told is, once a scene: what a frame loop holds its next frame for
    /// (`RasterThread::full`, `RasterThread::on_taken`, #327).
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn the_thread_says_when_it_takes_a_scene() {
        let _alone = waits_alone();
        let (tx, rx) = mpsc::channel();
        let in_flight = Arc::new(InFlight::default());
        *in_flight.n.lock().unwrap() = 3;
        in_flight.waiting.store(3, Ordering::Release);
        // What was still waiting each time it was told.
        let told = Arc::new(Mutex::new(Vec::new()));
        {
            let (told, waiting) = (Arc::clone(&told), Arc::downgrade(&in_flight));
            *in_flight.taken.lock().unwrap() = Some(Arc::new(move || {
                let left = waiting.upgrade().map(|w| w.waiting.load(Ordering::Acquire));
                told.lock().unwrap().push(left);
            }));
        }
        for _ in 0..3 {
            let scene = Queued::new(scene_of(picture(Vec::new())));
            tx.send(Work::Scene(scene)).unwrap();
        }
        tx.send(Work::Finish).unwrap();
        let raster = {
            let in_flight = Arc::clone(&in_flight);
            std::thread::spawn(move || {
                let (ready, _made) = mpsc::channel();
                let make = || Offscreen::new(4, 4);
                raster_main(make, None, &rx, &ready, &in_flight)
            })
        };
        let r = raster.join().unwrap();
        assert_eq!(r.error, None);
        assert_eq!(r.frames, 3);
        // Told as each was taken, with that one off the count already,
        // and once more when the thread was gone.
        assert_eq!(*told.lock().unwrap(), [Some(2), Some(1), Some(0), Some(0)]);
        assert_eq!(in_flight.waiting.load(Ordering::Acquire), 0);
        assert_eq!(*in_flight.n.lock().unwrap(), 0);
        // One more taken than was submitted is not one fewer than none.
        in_flight.took();
        assert_eq!(in_flight.waiting.load(Ordering::Acquire), 0);
        assert_eq!(told.lock().unwrap().len(), 5);
        // A thread gone with scenes it never took has none waiting on it.
        in_flight.waiting.store(2, Ordering::Release);
        in_flight.gone();
        assert_eq!(told.lock().unwrap().last(), Some(&Some(0)));
    }

    /// [`RasterThread::wait_settled`]'s work is answered in its turn, with
    /// what was sent before it carried out and finished by the device, and
    /// the thread goes on after it.
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn what_was_sent_is_settled_when_it_is_said_to_be() {
        let _alone = waits_alone();
        let (tx, rx) = mpsc::channel();
        let raster = std::thread::spawn(move || {
            let (ready, _made) = mpsc::channel();
            let make = || Offscreen::new(4, 4);
            raster_main(make, None, &rx, &ready, &InFlight::default())
        });
        let (answer, settled) = mpsc::channel();
        for command in [
            make(1),
            cleared(1, RED),
            fl_ui::gpu::Command::DestroyTexture { id: 1 },
        ] {
            tx.send(Work::Gpu(command)).unwrap();
        }
        tx.send(Work::Settled(answer)).unwrap();
        let first = settled.recv_timeout(Duration::from_secs(30));
        // Nothing sent: answered at once, and again.
        let (answer, settled) = mpsc::channel();
        tx.send(Work::Settled(answer)).unwrap();
        let second = settled.recv_timeout(Duration::from_secs(30));
        tx.send(Work::Finish).unwrap();
        // After the end: not answered, and not waited for forever.
        let (answer, late) = mpsc::channel();
        let _ = tx.send(Work::Settled(answer));
        let r = raster.join().unwrap();
        let (first, second) = (first.unwrap(), second.unwrap());
        assert!(first.done && second.done, "{first:?} {second:?}");
        // What the device has from the driver, and the same with nothing
        // sent between the two.
        assert!(first.reserved > 0, "{first:?}");
        assert_eq!(second.reserved, first.reserved);
        assert_eq!(late.recv(), Err(mpsc::RecvError));
        assert_eq!(r.error, None);
    }

    /// What is held behind a device that has not finished is carried out
    /// by the time all is said to be settled, a destroy among it, and is
    /// not said to be while the device has not.
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn settling_carries_out_what_was_held() {
        let _alone = waits_alone();
        const WHITE: [f32; 4] = [1.0; 4];
        let mut target = Offscreen::new(4, 4).unwrap();
        let r = Rastered::default();
        for id in [1, 2] {
            carry_out_gpu(&mut target, &r, make(id));
        }
        target.device.gpu.give_up_after(Duration::from_secs(60));
        target.device.gpu.freeze(true);
        for _ in 0..gpu::MAX_UNFINISHED {
            carry_out_gpu(&mut target, &r, cleared(2, WHITE));
        }
        carry_out_gpu(&mut target, &r, cleared(1, WHITE));
        let destroy = fl_ui::gpu::Command::DestroyTexture { id: 1 };
        carry_out_gpu(&mut target, &r, destroy);
        let Device { ctx, gpu, .. } = &mut target.device;
        assert_eq!((gpu.held(), gpu.textures()), (2, 2));
        assert!(!gpu.settle_all(ctx, Duration::from_millis(60), true));
        assert_eq!((gpu.held(), gpu.textures()), (2, 2));
        gpu.freeze(false);
        assert!(gpu.settle_all(ctx, Duration::from_secs(30), true));
        assert_eq!((gpu.held(), gpu.unfinished(), gpu.textures()), (0, 0, 1));
    }

    /// A scene waits for the held commands that write a texture it shows,
    /// and for no others. Nor longer than the device is given, once, or
    /// than the run goes on.
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn a_scene_waits_for_the_commands_that_write_what_it_shows() {
        let _alone = waits_alone();
        const WHITE: [f32; 4] = [1.0; 4];
        let mut target = Offscreen::new(4, 4).unwrap();
        let r = Rastered::default();
        for id in [1, 2] {
            carry_out_gpu(&mut target, &r, make(id));
        }
        target.device.gpu.give_up_after(Duration::from_secs(60));
        target.device.gpu.freeze(true);
        for _ in 0..gpu::MAX_UNFINISHED {
            carry_out_gpu(&mut target, &r, cleared(2, WHITE));
        }
        carry_out_gpu(&mut target, &r, cleared(1, WHITE));
        assert_eq!(target.device.gpu.held(), 1);
        assert!(await_commands(&mut target, &showing(2)), "none held");
        assert_eq!(target.device.gpu.held(), 1);

        // Held, and the run is to end.
        let interrupt = std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(100));
            fl_ui::gpu::end_soon(true);
        });
        let begun = Instant::now();
        let carried = await_commands(&mut target, &showing(1));
        interrupt.join().unwrap();
        fl_ui::gpu::end_soon(false);
        assert!(!carried);
        assert!(begun.elapsed() >= Duration::from_millis(90));
        assert_eq!(target.device.gpu.held(), 1);

        // The device finishes: it is carried out, and the scene drawn.
        target.device.gpu.freeze(false);
        assert!(await_commands(&mut target, &showing(1)));
        assert_eq!(target.device.gpu.held(), 0);

        // It finishes nothing, with three times what it may have behind it:
        // given up on once, and not for each.
        let Device { ctx, gpu, .. } = &mut target.device;
        gpu.finish(ctx);
        gpu.freeze(true);
        for _ in 0..gpu::MAX_UNFINISHED * 3 {
            carry_out_gpu(&mut target, &r, cleared(2, WHITE));
        }
        carry_out_gpu(&mut target, &r, cleared(1, WHITE));
        target.device.gpu.give_up_after(Duration::from_millis(200));
        assert!(!await_commands(&mut target, &showing(1)));
        assert!(target.device.gpu.held() > gpu::MAX_UNFINISHED);
        target.device.gpu.give_up_after(Duration::from_secs(60));
        let Device { ctx, gpu, .. } = &mut target.device;
        gpu.finish(ctx);
    }

    /// An offscreen target that notes a texel of each frame.
    struct Noted {
        target: Offscreen,
        seen: Arc<Mutex<Vec<[u8; 4]>>>,
    }

    impl Target for Noted {
        fn draw(&mut self, scene: &Scene) -> Result<Option<Vec<u8>>, RasterError> {
            let pixels = self.target.render(scene)?;
            self.seen.lock().unwrap().push(pixel(&pixels, 4, 2, 2));
            Ok(Some(pixels))
        }
        fn device(&mut self) -> &mut Device {
            &mut self.target.device
        }
        fn format(&self) -> PixelFormat {
            self.target.format()
        }
    }

    /// The texel of each frame the raster thread draws of `work`, the
    /// device taking `takes` or more over a submission.
    fn frames_of(work: Vec<Work>, takes: Duration) -> Vec<[u8; 4]> {
        let in_flight = InFlight::default();
        let scenes = work.iter().filter(|w| matches!(w, Work::Scene(_)));
        *in_flight.n.lock().unwrap() = scenes.count();
        let (tx, rx) = mpsc::channel();
        for work in work {
            tx.send(work).unwrap();
        }
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (ready, _made) = mpsc::channel();
        let noted = Arc::clone(&seen);
        let make = move || {
            let mut target = Offscreen::new(4, 4)?;
            target.device.gpu.take_at_least(takes);
            Ok(Noted {
                target,
                seen: noted,
            })
        };
        let r = raster_main(make, None, &rx, &ready, &in_flight);
        assert_eq!(r.error, None);
        assert_eq!(*in_flight.n.lock().unwrap(), 0, "the UI thread is let on");
        let seen = seen.lock().unwrap().clone();
        seen
    }

    /// An application that draws into two textures in turn, all of it sent
    /// before the raster thread looks: each scene shows its own picture,
    /// where the device is behind, and where an external texture asks for
    /// the last scene again.
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn pictures_drawn_into_two_textures_in_turn_are_shown_in_order() {
        let _alone = waits_alone();
        const RED: [f32; 4] = [1.0, 0.0, 0.0, 1.0];
        const GREEN: [f32; 4] = [0.0, 1.0, 0.0, 1.0];
        const BLUE: [f32; 4] = [0.0, 0.0, 1.0, 1.0];
        let in_order = [[255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 255]];
        let sent = |before: usize, again: fn() -> Option<Work>| {
            let mut work: Vec<Work> = [make(1), make(2), make(3)].map(Work::Gpu).into();
            work.extend((0..before).map(|_| Work::Gpu(cleared(3, RED))));
            work.push(Work::Gpu(cleared(1, RED)));
            work.push(Work::Scene(showing(1)));
            work.extend(again());
            work.push(Work::Gpu(cleared(2, GREEN)));
            work.push(Work::Scene(showing(2)));
            work.push(Work::Gpu(cleared(1, BLUE)));
            work.push(Work::Scene(showing(1)));
            work.push(Work::Finish);
            work
        };
        let seen = frames_of(sent(0, || None), Duration::ZERO);
        assert_eq!(seen, in_order);
        let behind = sent(gpu::MAX_UNFINISHED * 2, || None);
        assert_eq!(frames_of(behind, Duration::from_millis(100)), in_order);

        // The run is to end: a scene that would wait is not drawn, and the
        // thread ends as it would have.
        fl_ui::gpu::end_soon(true);
        let behind = sent(gpu::MAX_UNFINISHED * 2, || None);
        let seen = frames_of(behind, Duration::from_millis(100));
        fl_ui::gpu::end_soon(false);
        assert!(seen.is_empty(), "{seen:?}");

        // The scene that was last by then is the one drawn again.
        let mut seen = frames_of(sent(0, || Some(Work::Textures)), Duration::ZERO);
        assert_eq!(seen.len(), 4);
        seen.dedup();
        assert_eq!(seen, in_order);
    }

    /// What draws texture `to` over in `color` with a pipeline, 20, that
    /// `cleared` has no need of: the commands to make it with, and those to
    /// draw.
    fn with_a_pipeline(to: u64, color: [f32; 4]) -> (Vec<Command>, Command) {
        use fl_ui::gpu::{Draw, DrawState, Pass, Step, UniformBinding, VertexBinding, Viewport};
        let bundle = fl_ui::gpu::bundle::parse(include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../fl-ui/tests/gpu_shaders/fixture.shaderbundle"
        )))
        .unwrap();
        let stage = |name: &str| {
            let (_, stage) = bundle.iter().find(|(n, _)| n == name).unwrap();
            Arc::new(stage.clone())
        };
        let spec =
            fl_ui::gpu::PipelineSpec::of(stage("TexturedVertex"), stage("UnlitFragment")).unwrap();
        let floats =
            |values: &[f32]| -> Vec<u8> { values.iter().flat_map(|v| v.to_le_bytes()).collect() };
        let buffer = |id: u64, bytes: Vec<u8>| Command::CreateBuffer {
            id,
            size: bytes.len() as u64,
            host_visible: true,
            bytes: Some(bytes),
        };
        // One triangle over all of it: position, coordinates, color.
        let vertices: Vec<f32> = [(-1.0, -1.0), (3.0, -1.0), (-1.0, 3.0)]
            .iter()
            .flat_map(|(x, y)| [*x, *y, 0.0, 0.0, 0.0, 1.0, 1.0, 1.0, 1.0])
            .collect();
        let mut frame_info = vec![0.0f32; 32];
        for diagonal in [0, 5, 10, 15] {
            frame_info[diagonal] = 1.0;
        }
        frame_info[16..20].copy_from_slice(&color);
        let uniforms = spec
            .bindings
            .iter()
            .filter(|b| !b.texture)
            .map(|b| UniformBinding {
                binding: b.binding,
                buffer: 11,
                offset: 0,
                length: u64::from(b.bytes).min(128),
            })
            .collect();
        let Command::Submit { mut steps, .. } = cleared(to, [0.0; 4]) else {
            unreachable!()
        };
        if let [Step::Pass(Pass { draws, .. })] = &mut steps[..] {
            draws.push(Draw {
                pipeline: 20,
                state: Arc::new(DrawState::default()),
                vertex_buffers: vec![VertexBinding {
                    slot: 0,
                    buffer: 10,
                    offset: 0,
                }],
                indices: None,
                uniforms,
                textures: Vec::new(),
                viewport: Viewport {
                    x: 0.0,
                    y: 4.0,
                    width: 4.0,
                    height: -4.0,
                    min_depth: 0.0,
                    max_depth: 1.0,
                },
                scissor: None,
                stencil_reference: 0,
                count: 3,
                instances: 1,
            });
        }
        let made = vec![
            buffer(10, floats(&vertices)),
            buffer(11, floats(&frame_info)),
            Command::CreatePipeline {
                id: 20,
                spec: Arc::new(spec),
            },
        ];
        let submit = Command::Submit {
            steps,
            sent: 0,
            done: None,
            presents: Vec::new(),
        };
        (made, submit)
    }

    const RED: [f32; 4] = [1.0, 0.0, 0.0, 1.0];
    const GREEN: [f32; 4] = [0.0, 1.0, 0.0, 1.0];

    /// While a pipeline is being built, a display's frames go on: what
    /// waits for it is shown as the last finished picture, and as itself
    /// once it is there, in a frame no one asked for. Frames that are kept
    /// wait for it.
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn frames_go_on_while_a_pipeline_is_built() {
        let _alone = waits_alone();
        for watched in [true, false] {
            let (tx, rx) = mpsc::channel();
            let in_flight = InFlight::default();
            *in_flight.n.lock().unwrap() = 4;
            let seen = Arc::new(Mutex::new(Vec::new()));
            let (ready, _made) = mpsc::channel();
            let noted = Arc::clone(&seen);
            let frozen = Arc::new(AtomicBool::new(watched));
            let thaw = Arc::clone(&frozen);
            let frames = Arc::clone(&seen);
            // Sent before the thread looks, but for the last scene: it goes
            // once two frames have been drawn without the picture.
            let (made, submit) = with_a_pipeline(2, GREEN);
            for command in [make(1), make(2), make(3), cleared(1, RED)] {
                tx.send(Work::Gpu(command)).unwrap();
            }
            tx.send(Work::Scene(showing(1))).unwrap();
            for command in made {
                tx.send(Work::Gpu(command)).unwrap();
            }
            tx.send(Work::Gpu(submit)).unwrap();
            // The second as an application goes on that shows the last
            // picture it asked for until that is drawn.
            tx.send(Work::Scene(showing(2))).unwrap();
            tx.send(Work::Scene(showing(2))).unwrap();
            // One that shows nothing of it.
            tx.send(Work::Scene(showing(3))).unwrap();
            let app = std::thread::spawn(move || {
                let begun = Instant::now();
                let least = if watched { 4 } else { 0 };
                while frames.lock().unwrap().len() < least
                    && begun.elapsed() < Duration::from_secs(20)
                {
                    std::thread::sleep(Duration::from_millis(5));
                }
                tx.send(Work::Scene(showing(2))).unwrap();
                std::thread::sleep(Duration::from_millis(100));
                thaw.store(false, Ordering::SeqCst);
                let total = if watched { 6 } else { 5 };
                while frames.lock().unwrap().len() < total
                    && begun.elapsed() < Duration::from_secs(20)
                {
                    std::thread::sleep(Duration::from_millis(5));
                }
                tx.send(Work::Finish).unwrap();
            });
            let make = move || {
                let target = Offscreen::new(4, 4)?;
                Ok(Watched {
                    noted: Noted {
                        target,
                        seen: noted,
                    },
                    watched,
                    frozen,
                })
            };
            let r = raster_main(make, None, &rx, &ready, &in_flight);
            app.join().unwrap();
            assert_eq!(r.error, None);
            const R: [u8; 4] = [255, 0, 0, 255];
            const G: [u8; 4] = [0, 255, 0, 255];
            let seen = seen.lock().unwrap().clone();
            if watched {
                // Red in place of green; the empty texture as itself; then
                // nothing, which is what was last shown in full; then green
                // unasked.
                assert_eq!(seen, [R, R, R, [0; 4], [0; 4], G]);
            } else {
                assert_eq!(seen, [R, G, G, [0; 4], G]);
            }
        }
    }

    /// A pipeline that cannot be built has what draws with it refused, and
    /// is not tried again; what comes after is carried out. One let go of
    /// while it is being built is no one's. And a run that is to end waits
    /// for none.
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn a_pipeline_not_built_holds_nothing_up_for_good() {
        let _alone = waits_alone();
        let mut target = Offscreen::new(4, 4).unwrap();
        let Device { ctx, gpu, .. } = &mut target.device;
        let (made, submit) = with_a_pipeline(1, GREEN);
        gpu.freeze_builds(true);
        for command in [make(1), cleared(1, RED)].into_iter().chain(made) {
            gpu.apply(ctx, command);
        }
        gpu.apply(ctx, submit);
        assert!(gpu.builds());
        // What comes after is held behind it.
        gpu.apply(ctx, make(2));
        gpu.apply(ctx, cleared(2, RED));
        assert_eq!((gpu.held(), gpu.textures()), (3, 1));
        assert!(fl_ui::gpu::building() > 0);

        // Neither the end of a run nor a wait for it is held up.
        fl_ui::gpu::end_soon(true);
        let begun = Instant::now();
        assert!(!gpu.settle(ctx, Duration::from_secs(60), true));
        fl_ui::gpu::end_soon(false);
        assert!(begun.elapsed() < Duration::from_secs(10));
        assert!(
            !gpu.settle(ctx, Duration::from_millis(100), true),
            "in time"
        );
        // Nor the end of a display's run, whatever ends it.
        let begun = Instant::now();
        assert!(!gpu.settle(ctx, Duration::from_secs(60), false));
        assert!(begun.elapsed() < Duration::from_secs(10));

        gpu.fail_builds("it cannot be");
        gpu.poll(ctx);
        assert_eq!((gpu.held(), gpu.textures()), (0, 2));
        let red = [255, 0, 0, 255];
        assert_eq!(gpu.read_texture(ctx, 1, 0, 0).unwrap()[..4], red);
        let (_, submit) = with_a_pipeline(1, GREEN);
        gpu.apply(ctx, submit);
        assert!(!gpu.builds(), "not tried again");
        assert_eq!(gpu.read_texture(ctx, 1, 0, 0).unwrap()[..4], red);

        // Let go of, with its build still to come.
        gpu.apply(ctx, Command::DestroyPipeline { id: 20 });
        gpu.freeze_builds(false);
        let begun = Instant::now();
        while fl_ui::gpu::building() > 0 && begun.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(5));
        }
        gpu.poll(ctx);
        let (made, submit) = with_a_pipeline(1, GREEN);
        for command in made {
            gpu.apply(ctx, command);
        }
        gpu.apply(ctx, submit);
        assert_eq!(
            gpu.read_texture(ctx, 1, 0, 0).unwrap()[..4],
            [0, 255, 0, 255]
        );
    }

    /// A snapshot of texture `id`, not drawn yet.
    fn snapshot_of(id: u64) -> Arc<ImageData> {
        let scene = Arc::clone(&showing(id).scene);
        let what = Snapshot::Scene(scene);
        Arc::new(ImageData::snapshot(4, 4, TexelFormat::Rgba8, what))
    }

    /// Texture 1 is red and was shown; 2, green, waits for a pipeline that
    /// is not begun.
    fn held_up() -> Offscreen {
        let mut target = Offscreen::new(4, 4).unwrap();
        let Device { ctx, gpu, .. } = &mut target.device;
        gpu.freeze_builds(true);
        let (made, submit) = with_a_pipeline(2, GREEN);
        for command in [make(1), make(2), cleared(1, RED)].into_iter().chain(made) {
            gpu.apply(ctx, command);
        }
        gpu.stand_in(&[1]);
        gpu.stood_in();
        gpu.apply(ctx, submit);
        assert!(gpu.builds());
        target
    }

    /// What stands in for a texture does so for a display's frame, and not
    /// in a snapshot, which is drawn once and kept: neither in one read
    /// back after that frame, nor in one a scene draws beside the texture.
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn a_snapshot_never_keeps_what_stands_in() {
        let _alone = waits_alone();
        let green = [0, 255, 0, 255];
        let seen = Arc::new(Mutex::new(Vec::new()));
        let mut target = Watched {
            noted: Noted {
                target: held_up(),
                seen: Arc::clone(&seen),
            },
            watched: true,
            frozen: Arc::new(AtomicBool::new(true)),
        };
        let (_tx, rx) = mpsc::channel();
        let mut backlog = VecDeque::new();
        let r = Rastered::default();
        // The texture alone: at once, as what was shown before it.
        let alone = showing(2);
        assert!(await_commands(&mut target, &alone));
        draw_frame(&mut target, &r, &rx, &mut backlog, &alone.scene).unwrap();
        assert_eq!(*seen.lock().unwrap(), [[255, 0, 0, 255]]);

        // With a snapshot of it too: only once it is built.
        let direct = Arc::new(ImageData::of_texture(
            fl_ui::gpu::TextureRef::for_test(2, DRAWN).unwrap(),
        ));
        let both = Queued::new(scene_of(picture(vec![
            draw_image(&direct, [0.0, 0.0, 4.0, 4.0]),
            draw_image(&snapshot_of(2), [0.0, 0.0, 4.0, 4.0]),
        ])));
        let thaw = Arc::clone(&target.frozen);
        let later = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            thaw.store(false, Ordering::SeqCst);
        });
        assert!(await_commands(&mut target, &both));
        later.join().unwrap();
        assert!(!target.device().gpu.builds());
        draw_frame(&mut target, &r, &rx, &mut backlog, &both.scene).unwrap();
        assert_eq!(seen.lock().unwrap()[1], green);

        let (read, _) = target
            .device()
            .read_back(&snapshot_of(2), PixelFormat::Rgba8Unorm, true)
            .unwrap();
        assert_eq!(read[..4], green);
    }

    /// A window's frames go on while a pipeline is being built, as a
    /// display's do, and show what was built for once it is there.
    #[cfg(feature = "window")]
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn a_window_is_drawn_while_a_pipeline_is_built() {
        fn shown(window: &mut window::Window) -> [u8; 4] {
            let Offscreen {
                device, surface, ..
            } = window.offscreen();
            let read = device.ctx.read(surface.as_mut().unwrap()).unwrap();
            pixel(&read, 4, 2, 2)
        }
        let _alone = waits_alone();
        let mut window = window::Window::minimized(held_up());
        let (_tx, rx) = mpsc::channel();
        let mut backlog = VecDeque::new();
        let r = Rastered::default();
        let next = showing(2);
        // Ends the wait of a window that waits for the build, which is not
        // to come: a failure, and not a test that never ends.
        let (done, waited) = mpsc::channel::<()>();
        let limit = std::thread::spawn(move || {
            if waited.recv_timeout(Duration::from_secs(10)).is_err() {
                fl_ui::gpu::end_soon(true);
            }
        });
        let at_once = await_commands(&mut window, &next);
        done.send(()).ok();
        limit.join().unwrap();
        fl_ui::gpu::end_soon(false);
        assert!(at_once, "the frame waited for the build");
        draw_frame(&mut window, &r, &rx, &mut backlog, &next.scene).unwrap();
        assert_eq!(shown(&mut window), [255, 0, 0, 255]);

        let Device { ctx, gpu, .. } = window.device();
        gpu.freeze_builds(false);
        gpu.finish(ctx);
        assert!(await_commands(&mut window, &next));
        draw_frame(&mut window, &r, &rx, &mut backlog, &next.scene).unwrap();
        assert_eq!(shown(&mut window), [0, 255, 0, 255]);
    }

    /// Where the window system heeds the alpha of a window's frame, what the
    /// scene leaves clear is black, and what it draws in part is over black.
    #[cfg(feature = "window")]
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn a_window_whose_alpha_is_heeded_is_drawn_over_black() {
        let half = Draw::Rect {
            ltrb: [0.0, 0.0, 2.0, 4.0],
            paint: Paint {
                color: [1.0, 0.0, 0.0, 0.5],
                ..Paint::default()
            },
        };
        let scene = scene_of(picture(vec![half]));
        for (opaque, clear) in [(true, 0), (false, 255)] {
            let mut window = window::Window::minimized(Offscreen::new(4, 4).unwrap());
            window.take_as_opaque(opaque);
            window.draw(&scene).unwrap();
            let Offscreen {
                device, surface, ..
            } = window.offscreen();
            let read = device.ctx.read(surface.as_mut().unwrap()).unwrap();
            assert_eq!(pixel(&read, 4, 3, 1), [0, 0, 0, clear]);
            let [red, green, blue, alpha] = pixel(&read, 4, 1, 1);
            assert!((127..=128).contains(&red) && green == 0 && blue == 0);
            assert_eq!(alpha, if opaque { red } else { 255 });
        }
    }

    /// A texture whose destroy is held stands in for nothing: it would go
    /// from under the frames that draw from it.
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn what_is_to_be_destroyed_stands_in_for_nothing() {
        let _alone = waits_alone();
        let mut target = held_up();
        carry_out_gpu(
            &mut target,
            &Rastered::default(),
            Command::DestroyTexture { id: 1 },
        );
        target.device.gpu.stand_in(&[2]);
        assert!(target.device.gpu.stands_in());
        let shown = target.render(&showing(2).scene).unwrap();
        assert_eq!(pixel(&shown, 4, 2, 2), [0; 4]);
        assert!(!target.device.gpu.shown(1));
        let Device { ctx, gpu, .. } = &mut target.device;
        gpu.freeze_builds(false);
        gpu.finish(ctx);
        assert_eq!(gpu.textures(), 1);
    }

    /// A pipeline let go of before its build was begun is not built: a
    /// thread may be wanted for another.
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn a_build_no_one_wants_is_not_begun() {
        let _alone = waits_alone();
        let mut target = held_up();
        let Device { ctx, gpu, .. } = &mut target.device;
        assert_eq!(gpu.waiting_builds(), 1);
        gpu.fail_builds("it cannot be");
        gpu.poll(ctx);
        gpu.apply(ctx, Command::DestroyPipeline { id: 20 });
        assert_eq!(gpu.waiting_builds(), 0);
    }

    /// The pipeline of a submission behind one that waits for its own is
    /// built meanwhile, though it and what it draws into are made after.
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn a_pipeline_is_built_while_another_s_submission_waits() {
        use fl_ui::gpu::Step;
        let _alone = waits_alone();
        let mut target = held_up();
        let Device { ctx, gpu, .. } = &mut target.device;
        assert_eq!(gpu.building(), 1);
        let (mut made, mut submit) = with_a_pipeline(3, GREEN);
        if let Some(Command::CreatePipeline { id, .. }) = made.last_mut() {
            *id = 21;
        }
        if let Command::Submit { steps, .. } = &mut submit {
            if let [Step::Pass(pass)] = &mut steps[..] {
                pass.draws[0].pipeline = 21;
            }
        }
        // As an application's own is, where the device can.
        let mut target = make(3);
        if let Command::CreateTexture { spec, .. } = &mut target {
            spec.zeroed = true;
        }
        gpu.apply(ctx, target);
        assert_eq!(gpu.textures(), 2, "it is held");
        gpu.apply(ctx, made.pop().unwrap());
        gpu.apply(ctx, submit);
        assert_eq!(gpu.building(), 2);
        // The submissions are carried out in their order all the same.
        assert_eq!(gpu.held(), 3);
        gpu.freeze_builds(false);
        gpu.finish(ctx);
        for id in [2, 3] {
            let read = gpu.read_texture(ctx, id, 0, 0).unwrap();
            assert_eq!(read[..4], [0, 255, 0, 255], "{id}");
        }
    }

    /// A pipeline sent while the device is behind, and nothing is being
    /// built, is made at once, and what draws with it has it built: not
    /// when the device has caught up, by when another may hide it.
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn a_pipeline_is_built_while_the_device_is_behind() {
        let _alone = waits_alone();
        let mut target = Offscreen::new(4, 4).unwrap();
        let Device { ctx, gpu, .. } = &mut target.device;
        gpu.freeze_builds(true);
        gpu.apply(ctx, make(1));
        gpu.freeze(true);
        for _ in 0..=gpu::MAX_UNFINISHED {
            gpu.apply(ctx, cleared(1, RED));
        }
        assert_eq!(gpu.held(), 1);
        assert!(!gpu.builds());
        let before = gpu.pipelines();
        let (made, submit) = with_a_pipeline(2, GREEN);
        gpu.apply(ctx, make(2));
        for command in made {
            gpu.apply(ctx, command);
        }
        assert_eq!(gpu.pipelines(), before + 1);
        gpu.apply(ctx, submit);
        assert_eq!(gpu.building(), 1);
        gpu.freeze(false);
        gpu.freeze_builds(false);
        gpu.finish(ctx);
        let read = gpu.read_texture(ctx, 2, 0, 0).unwrap();
        assert_eq!(read[..4], [0, 255, 0, 255]);
    }

    /// Textures made and let go of during a build take nothing on the
    /// device.
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn textures_let_go_of_during_a_build_are_not_made() {
        let _alone = waits_alone();
        let mut target = held_up();
        let Device { ctx, gpu, .. } = &mut target.device;
        for id in 100..300 {
            gpu.apply(ctx, make(id));
            gpu.apply(ctx, Command::DestroyTexture { id });
        }
        assert_eq!(gpu.textures(), 2);
        assert_eq!(gpu.leaving(), (200, 0, 0));
        gpu.freeze_builds(false);
        gpu.finish(ctx);
        assert_eq!(gpu.textures(), 2);
        assert_eq!(gpu.leaving(), (0, 0, 0));
    }

    /// The last picture stands in for a texture that is itself still to be
    /// made, as one an application makes for each frame is, and for one of
    /// another size it does not.
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn a_picture_stands_in_for_a_texture_not_made_yet() {
        let _alone = waits_alone();
        for (width, expected) in [(4, [255, 0, 0, 255]), (8, [0; 4])] {
            let mut target = held_up();
            let Device { ctx, gpu, .. } = &mut target.device;
            let mut texture = make(3);
            if let Command::CreateTexture { spec, .. } = &mut texture {
                spec.width = width;
            }
            gpu.apply(ctx, texture);
            gpu.apply(ctx, cleared(3, GREEN));
            assert_eq!(gpu.textures(), 2, "it is held");
            gpu.stand_in(&[3]);
            assert!(gpu.stands_in());
            let shown = target.render(&showing(3).scene).unwrap();
            assert_eq!(pixel(&shown, 4, 2, 2), expected, "{width}");
            let Device { ctx, gpu, .. } = &mut target.device;
            gpu.stood_in();
            gpu.freeze_builds(false);
            gpu.finish(ctx);
            let read = gpu.read_texture(ctx, 3, 0, 0).unwrap();
            assert_eq!(read[..4], [0, 255, 0, 255]);
        }
    }

    /// Pipelines made and let go of during a build do not pile up on the
    /// device past a bound: what the application makes is then held too.
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn pipelines_let_go_of_during_a_build_are_bounded() {
        let _alone = waits_alone();
        let mut target = held_up();
        let Device { ctx, gpu, .. } = &mut target.device;
        let before = gpu.pipelines();
        let (made, _) = with_a_pipeline(2, GREEN);
        let spec = made.iter().find_map(|c| match c {
            Command::CreatePipeline { spec, .. } => Some(Arc::clone(spec)),
            _ => None,
        });
        let spec = spec.unwrap();
        for id in 10_000..15_000 {
            let spec = Arc::clone(&spec);
            gpu.apply(ctx, Command::CreatePipeline { id, spec });
            gpu.apply(ctx, Command::DestroyPipeline { id });
        }
        // 64 MiB in 16 KiB each.
        assert_eq!(gpu.pipelines(), before + 4096);
        assert_eq!(gpu.leaving(), (0, 5000, 64 << 20));
        gpu.freeze_builds(false);
        gpu.finish(ctx);
        assert_eq!(gpu.pipelines(), before);
        assert_eq!(gpu.leaving(), (0, 0, 0));
    }

    /// A run that ends while a frame that showed a stand-in is still on its
    /// way to the screen does not take the next one for such a frame, again
    /// and again: it ends, though the flip never comes.
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn a_run_ends_though_the_flip_of_a_stand_in_never_comes() {
        struct Stuck {
            target: Offscreen,
            shown: Arc<std::sync::atomic::AtomicUsize>,
            lands: Arc<AtomicBool>,
        }
        impl Target for Stuck {
            fn draw(&mut self, scene: &Scene) -> Result<Option<Vec<u8>>, RasterError> {
                Target::draw(&mut self.target, scene)
            }
            fn device(&mut self) -> &mut Device {
                self.target.device.gpu.freeze_builds(true);
                &mut self.target.device
            }
            fn format(&self) -> PixelFormat {
                PixelFormat::Rgba8Unorm
            }
            fn is_watched(&self) -> bool {
                true
            }
            fn show(&mut self, _scene: &Scene) -> Result<(), RasterError> {
                self.shown.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
            fn flip_pending(&mut self) -> bool {
                self.shown.load(Ordering::SeqCst) >= 2 && !self.lands.load(Ordering::SeqCst)
            }
            fn wait_flip(&mut self, timeout: Duration) {
                std::thread::sleep(timeout);
            }
        }
        let _alone = waits_alone();
        let shown = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let lands = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let (seen, land) = (Arc::clone(&shown), Arc::clone(&lands));
        let raster = std::thread::spawn(move || {
            let (ready, _made) = mpsc::channel();
            let make = move || {
                let target = Offscreen::new(4, 4)?;
                Ok(Stuck {
                    target,
                    shown: seen,
                    lands: land,
                })
            };
            raster_main(make, None, &rx, &ready, &InFlight::default())
        });
        let (made, submit) = with_a_pipeline(2, GREEN);
        for command in [make(1), make(2), cleared(1, RED)] {
            tx.send(Work::Gpu(command)).unwrap();
        }
        tx.send(Work::Scene(showing(1))).unwrap();
        for command in made {
            tx.send(Work::Gpu(command)).unwrap();
        }
        tx.send(Work::Gpu(submit)).unwrap();
        tx.send(Work::Scene(showing(2))).unwrap();
        let within = |done: &dyn Fn() -> bool| {
            let begun = Instant::now();
            while !done() && begun.elapsed() < Duration::from_secs(20) {
                std::thread::sleep(Duration::from_millis(5));
            }
            done()
        };
        let both = within(&|| shown.load(Ordering::SeqCst) >= 2);
        fl_ui::gpu::end_soon(true);
        tx.send(Work::Scene(showing(1))).unwrap();
        tx.send(Work::Finish).unwrap();
        let ended = within(&|| raster.is_finished());
        // Whatever came of it, so that the thread ends.
        lands.store(true, Ordering::SeqCst);
        let r = raster.join().unwrap();
        fl_ui::gpu::end_soon(false);
        assert!(both, "two frames were not shown");
        assert!(ended, "the run did not end");
        assert_eq!(r.error, None);
    }

    /// A frame that waited for nothing is not drawn again for what was sent
    /// after it, while its flip was waited for.
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn a_frame_shown_whole_is_not_drawn_again() {
        let _alone = waits_alone();
        let mut target = held_up();
        let Device { ctx, gpu, .. } = &mut target.device;
        gpu.stand_in(&[1]);
        assert!(!gpu.stands_in());
        gpu.apply(ctx, cleared(1, GREEN));
        gpu.stand_in_again(&[1]);
        gpu.stood_in();
        assert!(!gpu.stands_in());
    }

    /// A [`Noted`] that is watched as a display is, or is not, and builds
    /// no pipeline while it is told not to.
    struct Watched {
        noted: Noted,
        watched: bool,
        frozen: Arc<AtomicBool>,
    }

    impl Target for Watched {
        fn draw(&mut self, scene: &Scene) -> Result<Option<Vec<u8>>, RasterError> {
            self.noted.draw(scene)
        }
        fn device(&mut self) -> &mut Device {
            let frozen = self.frozen.load(Ordering::SeqCst);
            self.noted.target.device.gpu.freeze_builds(frozen);
            self.noted.device()
        }
        fn format(&self) -> PixelFormat {
            self.noted.format()
        }
        fn is_watched(&self) -> bool {
            self.watched
        }
    }

    /// New frames of external textures that come while a frame waits are
    /// drawn as one, and not across a scene, which may show others.
    #[test]
    fn a_wait_gathers_one_redraw_for_external_textures() {
        let scene = || Work::Scene(Queued::new(Arc::new(Scene { ops: Vec::new() })));
        let mut backlog = VecDeque::new();
        for work in [
            Work::Textures,
            Work::Textures,
            scene(),
            Work::Textures,
            Work::Finish,
            Work::Textures,
        ] {
            queue(&mut backlog, work);
        }
        let kinds: Vec<_> = backlog
            .iter()
            .map(|w| match w {
                Work::Textures => 't',
                Work::Scene(..) => 's',
                _ => 'f',
            })
            .collect();
        assert_eq!(kinds, ['t', 's', 't', 'f']);
    }

    /// A display whose last flip lands when it is told to, drawn into as an
    /// offscreen target is.
    struct LateDisplay {
        target: Offscreen,
        lands: Option<Instant>,
        shown: u32,
        /// When the device has finished the frame, and what was said of
        /// its wait ([`Target::drawn_and_waiting`]), in order.
        drawn: Instant,
        waits: Vec<Option<Instant>>,
    }

    impl Target for LateDisplay {
        fn draw(&mut self, scene: &Scene) -> Result<Option<Vec<u8>>, RasterError> {
            Target::draw(&mut self.target, scene)
        }
        fn device(&mut self) -> &mut Device {
            &mut self.target.device
        }
        fn format(&self) -> PixelFormat {
            PixelFormat::Rgba8Unorm
        }
        fn show(&mut self, _scene: &Scene) -> Result<(), RasterError> {
            self.shown += 1;
            Ok(())
        }
        fn flip_pending(&mut self) -> bool {
            self.lands.is_none_or(|at| Instant::now() < at)
        }
        fn wait_flip(&mut self, timeout: Duration) {
            std::thread::sleep(timeout);
        }
        fn frame_drawn(&mut self) -> bool {
            Instant::now() >= self.drawn
        }
        fn drawn_and_waiting(&mut self, at: Option<Instant>) {
            self.waits.push(at);
        }
    }

    /// A frame waits for a display that is late, and Flutter GPU's commands
    /// are carried out meanwhile; it is shown once the flip before it has
    /// landed. One whose flip never lands is given up on, and the commit
    /// left to say so. A run that is to end does not wait, nor show it.
    /// While it waits, the display is told when the device finished it,
    /// once, and that it waits no longer when it does not (#339).
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn a_late_display_is_waited_for_and_a_stopped_one_is_not() {
        let _alone = waits_alone();
        // Made first: the times below are from when it is there.
        let target = Offscreen::new(4, 4).unwrap();
        let lands = Instant::now() + Duration::from_millis(600);
        let mut display = LateDisplay {
            target,
            lands: Some(lands),
            shown: 0,
            drawn: Instant::now() + Duration::from_millis(200),
            waits: Vec::new(),
        };
        let scene = Scene { ops: Vec::new() };
        let (tx, rx) = mpsc::channel();
        let r = Rastered::default();
        let mut backlog = VecDeque::new();
        tx.send(Work::Gpu(fl_ui::gpu::Command::CreateBuffer {
            id: 1,
            size: 64,
            host_visible: true,
            bytes: None,
        }))
        .unwrap();
        let begun = Instant::now();
        draw_frame(&mut display, &r, &rx, &mut backlog, &scene).unwrap();
        assert!(begun.elapsed() >= Duration::from_millis(500));
        assert_eq!(display.shown, 1);
        assert_eq!(display.device().gpu.buffers(), 1, "carried out meanwhile");
        // Finished 200 ms in and said so then, not when the wait began;
        // and no longer waiting once the flip had landed.
        let [Some(finished), None] = display.waits[..] else {
            panic!("said {:?}", display.waits);
        };
        assert!(finished >= display.drawn);
        assert!(finished < lands);
        display.waits.clear();

        display.lands = None;
        let gpu = &mut display.device().gpu;
        gpu.give_up_after(Duration::from_millis(50));
        let begun = Instant::now();
        draw_frame(&mut display, &r, &rx, &mut backlog, &scene).unwrap();
        assert!(begun.elapsed() >= Duration::from_millis(50));
        assert_eq!(display.shown, 2, "the commit says what is wrong");

        let gpu = &mut display.device().gpu;
        gpu.give_up_after(Duration::from_secs(60));
        // While it waits, and then before it draws.
        let interrupt = std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(100));
            fl_ui::gpu::end_soon(true);
        });
        let waited = draw_frame(&mut display, &r, &rx, &mut backlog, &scene);
        let after = draw_frame(&mut display, &r, &rx, &mut backlog, &scene);
        interrupt.join().unwrap();
        fl_ui::gpu::end_soon(false);
        waited.unwrap();
        after.unwrap();
        assert_eq!(display.shown, 2, "neither is shown");
    }

    /// A Flutter GPU pipeline is prepared from its recipe alone, with a
    /// depth attachment, at four samples, blended, and of a cube, and
    /// nothing is left on the device. One whose shaders are not given, or
    /// that the device has not got what it takes for, is said, and those
    /// after it are built.
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn flutter_gpu_pipelines_are_prepared_from_their_recipes() {
        use fl_ui::gpu::recipe::{add_bundle, Recipe, Shaders, Target, DEFAULT_DEPTH_STENCIL};
        use fl_ui::gpu::{Blend, DrawState, PipelineSpec};

        let bytes = include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../fl-ui/tests/gpu_shaders/fixture.shaderbundle"
        ));
        let bundle = fl_ui::gpu::bundle::parse(bytes).unwrap();
        let stage = |name: &str| {
            let (_, stage) = bundle.iter().find(|(n, _)| n == name).unwrap();
            Arc::new(stage.clone())
        };
        let recipe = |fragment: &str, state: &DrawState, target: &Target| {
            let spec = PipelineSpec::of(stage("TexturedVertex"), stage(fragment)).unwrap();
            Recipe::of(&spec, state, target.clone())
        };
        let plain = Target {
            // r8g8b8a8UNormInt
            colors: vec![4],
            depth_stencil: None,
            samples: 1,
        };
        let deep = Target {
            depth_stencil: Some(DEFAULT_DEPTH_STENCIL),
            samples: 4,
            ..plain.clone()
        };
        let state = DrawState {
            blend: vec![Blend {
                enabled: true,
                ..Blend::default()
            }],
            cull_mode: 2,
            depth_write: true,
            ..DrawState::default()
        };
        // An instanced buffer, of the second half of the first's bytes.
        let mut instanced = recipe("TexturedFragment", &state, &plain);
        instanced.strides.push(64);
        instanced.instanced.push(true);
        let moved = instanced.attributes.last_mut().unwrap();
        (moved.buffer, moved.offset) = (1, 0);
        let good = [
            recipe("TexturedFragment", &DrawState::default(), &plain),
            recipe("CubeFragment", &state, &plain),
            recipe("TexturedFragment", &state, &deep),
            instanced,
        ];
        let mut shaders = Shaders::new();
        add_bundle(&mut shaders, &good[..1], bytes).unwrap();
        assert_eq!(shaders.len(), 2, "the shaders named, and no others");
        add_bundle(&mut shaders, &good, bytes).unwrap();
        assert_eq!(shaders.len(), 3);

        // A stencil alone, as a device that has the format records it.
        let mut stencil = good[0].clone();
        stencil.target.depth_stencil = Some(11);

        let mut target = Offscreen::new(1, 1).unwrap();
        let mut said = Vec::new();
        let mut prepare = |recipes: &[Recipe], shaders: &Shaders| {
            let built = target.prepare_gpu(recipes, shaders, &mut |why| said.push(why));
            let gpu = &target.device.gpu;
            assert_eq!((gpu.textures(), gpu.buffers(), gpu.pipelines()), (0, 0, 0));
            (built, std::mem::take(&mut said))
        };
        assert_eq!(prepare(&good, &shaders), (4, Vec::new()));
        assert_eq!(prepare(&[stencil], &shaders), (1, Vec::new()));

        let (built, why) = prepare(&good[..1], &Shaders::new());
        assert_eq!((built, why.len()), (0, 1));
        assert!(
            why[0].ends_with("its shaders are not in the bundle"),
            "{why:?}"
        );
        // No pixel format 9999, no comparison 99, and a second attachment
        // the shader does not write.
        let mut no_format = good[0].clone();
        no_format.target.colors[0] = 9999;
        let mut no_compare = good[0].clone();
        no_compare.state.depth_compare = 99;
        let mut unwritten = good[0].clone();
        unwritten.target.colors.push(4);
        let bad = [no_format, no_compare, unwritten, good[0].clone()];
        let (built, why) = prepare(&bad, &shaders);
        assert_eq!((built, why.len()), (1, 3), "{why:?}");
        assert!(why[2].ends_with("color attachment 1"), "{why:?}");
    }

    /// The color attachments of one Flutter GPU pass each blend their own
    /// way, where the device blends them so: a quad drawn over two red
    /// targets replaces the first and is added to the second.
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn a_flutter_gpu_pass_blends_each_attachment_its_own_way() {
        use fl_ui::gpu::{
            Blend, ColorTarget, Command, Draw, DrawState, Pass, PipelineSpec, Step, TextureKind,
            TextureSpec, TextureStorage, UniformBinding, VertexBinding, Viewport,
        };
        const SIDE: u32 = 4;
        let mut target = Offscreen::new(16, 16).unwrap();
        let Device { ctx, gpu, .. } = &mut target.device;
        if !gpu::describe(ctx, false).unwrap().independent_blend {
            // The UI thread refuses the draw there, and none reaches here.
            return;
        }

        let bundle = fl_ui::gpu::bundle::parse(include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../fl-ui/tests/gpu_shaders/fixture.shaderbundle"
        )))
        .unwrap();
        let stage = |name: &str| {
            let (_, stage) = bundle.iter().find(|(n, _)| n == name).unwrap();
            Arc::new(stage.clone())
        };
        for id in [1, 2] {
            gpu.apply(
                ctx,
                Command::CreateTexture {
                    id,
                    spec: TextureSpec {
                        storage: TextureStorage::DevicePrivate,
                        // r8g8b8a8UNormInt
                        format: 4,
                        width: SIDE,
                        height: SIDE,
                        samples: 1,
                        kind: TextureKind::Texture2D,
                        render_target: true,
                        shader_read: true,
                        mip_levels: 1,
                        zeroed: false,
                    },
                },
            );
        }
        let floats =
            |values: &[f32]| -> Vec<u8> { values.iter().flat_map(|v| v.to_le_bytes()).collect() };
        let buffer = |gpu: &mut gpu::Resources, ctx: &mut Context, id: u64, bytes: Vec<u8>| {
            gpu.apply(
                ctx,
                Command::CreateBuffer {
                    id,
                    size: bytes.len() as u64,
                    host_visible: true,
                    bytes: Some(bytes),
                },
            );
        };
        // All of clip space, white: position, texture coordinates, color.
        let quad: Vec<f32> = [
            (-1.0, -1.0),
            (1.0, -1.0),
            (1.0, 1.0),
            (-1.0, -1.0),
            (1.0, 1.0),
            (-1.0, 1.0),
        ]
        .iter()
        .flat_map(|&(x, y): &(f32, f32)| [x, y, 0.0, 0.0, 0.0, 1.0, 1.0, 1.0, 1.0])
        .collect();
        buffer(gpu, ctx, 10, floats(&quad));
        // `FrameInfo`: the identity, and blue at byte 64. `TwoFragment`
        // writes it to the first attachment and half of it to the second.
        let mut frame_info = vec![0.0f32; 32];
        for diagonal in [0, 5, 10, 15] {
            frame_info[diagonal] = 1.0;
        }
        frame_info[16..20].copy_from_slice(&[0.0, 0.0, 1.0, 1.0]);
        buffer(gpu, ctx, 11, floats(&frame_info));

        let spec =
            Arc::new(PipelineSpec::of(stage("TexturedVertex"), stage("TwoFragment")).unwrap());
        let frame = spec.bindings.iter().find(|b| !b.texture).unwrap().binding;
        gpu.apply(ctx, Command::CreatePipeline { id: 30, spec });
        // The first as a pass starts, not blended; the second added to
        // what is there (`BlendFactor.one` for both).
        let added = Blend {
            enabled: true,
            source_color: 1,
            destination_color: 1,
            source_alpha: 1,
            destination_alpha: 1,
            ..Blend::default()
        };
        let draw = Draw {
            pipeline: 30,
            state: Arc::new(DrawState {
                blend: vec![Blend::default(), added],
                ..DrawState::default()
            }),
            vertex_buffers: vec![VertexBinding {
                slot: 0,
                buffer: 10,
                offset: 0,
            }],
            indices: None,
            uniforms: vec![UniformBinding {
                binding: frame,
                buffer: 11,
                offset: 0,
                length: 128,
            }],
            textures: Vec::new(),
            viewport: Viewport {
                x: 0.0,
                y: SIDE as f32,
                width: SIDE as f32,
                height: -(SIDE as f32),
                min_depth: 0.0,
                max_depth: 1.0,
            },
            scissor: None,
            stencil_reference: 0,
            count: 6,
            instances: 1,
        };
        let red = |texture| ColorTarget {
            texture,
            resolve: None,
            level: 0,
            slice: 0,
            // Clear to red, and store.
            load: 2,
            store: 1,
            clear: [1.0, 0.0, 0.0, 1.0],
        };
        gpu.apply(
            ctx,
            Command::Submit {
                steps: vec![Step::Pass(Pass {
                    colors: vec![red(1), red(2)],
                    depth_stencil: None,
                    draws: vec![draw],
                })],
                sent: 0,
                done: None,
                presents: Vec::new(),
            },
        );
        let first = gpu.read_texture(ctx, 1, 0, 0).unwrap();
        assert_eq!(pixel(&first, SIDE, 1, 1), [0, 0, 255, 255], "replaced");
        let second = gpu.read_texture(ctx, 2, 0, 0).unwrap();
        let [r, g, b, a] = pixel(&second, SIDE, 1, 1);
        assert_eq!((r, g, a), (255, 0, 255), "added to the red");
        assert!((127..=128).contains(&b), "{b}");
    }

    /// A Flutter GPU buffer read once an instance: a quad over the left
    /// half of clip space drawn twice, each instance with its own offset and
    /// color from the second buffer, so the right half is the second's.
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn a_flutter_gpu_buffer_is_read_once_an_instance() {
        use fl_ui::gpu::{
            Attribute, ColorTarget, Command, Draw, DrawState, Pass, PipelineSpec, Scalar, Step,
            TextureKind, TextureSpec, TextureStorage, UniformBinding, VertexBinding, Viewport,
        };
        const SIDE: u32 = 16;
        let mut target = Offscreen::new(16, 16).unwrap();
        let Device { ctx, gpu, .. } = &mut target.device;

        let bundle = fl_ui::gpu::bundle::parse(include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../fl-ui/tests/gpu_shaders/fixture.shaderbundle"
        )))
        .unwrap();
        let stage = |name: &str| {
            let (_, stage) = bundle.iter().find(|(n, _)| n == name).unwrap();
            Arc::new(stage.clone())
        };
        // Its own layout puts every input in one buffer; this one reads the
        // position once a vertex and the offset and color once an instance.
        let float = |location, buffer, components, offset| Attribute {
            location,
            buffer,
            scalar: Scalar::Float,
            components,
            offset,
        };
        let spec = Arc::new(PipelineSpec {
            strides: vec![8, 24],
            instanced: vec![false, true],
            attributes: vec![float(0, 0, 2, 0), float(1, 1, 2, 0), float(2, 1, 4, 8)],
            ..PipelineSpec::of(stage("InstancedVertex"), stage("UnlitFragment")).unwrap()
        });
        let frame_binding = spec.bindings.iter().find(|b| !b.texture).unwrap().binding;
        gpu.apply(
            ctx,
            Command::CreatePipeline {
                id: 40,
                spec: Arc::clone(&spec),
            },
        );
        let target_spec = TextureSpec {
            storage: TextureStorage::DevicePrivate,
            // r8g8b8a8UNormInt
            format: 4,
            width: SIDE,
            height: SIDE,
            samples: 1,
            kind: TextureKind::Texture2D,
            render_target: true,
            shader_read: true,
            mip_levels: 1,
            zeroed: false,
        };
        gpu.apply(
            ctx,
            Command::CreateTexture {
                id: 1,
                spec: target_spec,
            },
        );

        let floats =
            |values: &[f32]| -> Vec<u8> { values.iter().flat_map(|v| v.to_le_bytes()).collect() };
        let buffer = |gpu: &mut gpu::Resources, ctx: &mut Context, id: u64, bytes: Vec<u8>| {
            gpu.apply(
                ctx,
                Command::CreateBuffer {
                    id,
                    size: bytes.len() as u64,
                    host_visible: true,
                    bytes: Some(bytes),
                },
            );
        };
        // The left half, x from -1 to 0.
        buffer(
            gpu,
            ctx,
            10,
            floats(&[
                -1.0, -1.0, 0.0, -1.0, 0.0, 1.0, -1.0, -1.0, 0.0, 1.0, -1.0, 1.0,
            ]),
        );
        // Each instance: an offset, and a color.
        buffer(
            gpu,
            ctx,
            11,
            floats(&[
                0.0, 0.0, 1.0, 0.0, 0.0, 1.0, //
                1.0, 0.0, 0.0, 0.0, 1.0, 1.0,
            ]),
        );
        // `FrameInfo`: the identity, and white at byte 64.
        let mut frame_info = vec![0.0f32; 32];
        for diagonal in [0, 5, 10, 15] {
            frame_info[diagonal] = 1.0;
        }
        frame_info[16..20].copy_from_slice(&[1.0; 4]);
        buffer(gpu, ctx, 12, floats(&frame_info));

        let draw = Draw {
            pipeline: 40,
            state: Arc::new(DrawState::default()),
            vertex_buffers: vec![
                VertexBinding {
                    slot: 0,
                    buffer: 10,
                    offset: 0,
                },
                VertexBinding {
                    slot: 1,
                    buffer: 11,
                    offset: 0,
                },
            ],
            indices: None,
            uniforms: vec![UniformBinding {
                binding: frame_binding,
                buffer: 12,
                offset: 0,
                length: 128,
            }],
            textures: Vec::new(),
            viewport: Viewport {
                x: 0.0,
                y: SIDE as f32,
                width: SIDE as f32,
                height: -(SIDE as f32),
                min_depth: 0.0,
                max_depth: 1.0,
            },
            scissor: None,
            stencil_reference: 0,
            count: 6,
            instances: 2,
        };
        gpu.apply(
            ctx,
            Command::Submit {
                steps: vec![Step::Pass(Pass {
                    colors: vec![ColorTarget {
                        texture: 1,
                        resolve: None,
                        level: 0,
                        slice: 0,
                        // Clear to black, and store.
                        load: 2,
                        store: 1,
                        clear: [0.0, 0.0, 0.0, 1.0],
                    }],
                    depth_stencil: None,
                    draws: vec![draw],
                })],
                sent: 0,
                done: None,
                presents: Vec::new(),
            },
        );
        let pixels = gpu.read_texture(ctx, 1, 0, 0).unwrap();
        assert_eq!(
            pixel(&pixels, SIDE, 4, 8),
            [255, 0, 0, 255],
            "the first instance"
        );
        assert_eq!(
            pixel(&pixels, SIDE, 12, 8),
            [0, 0, 255, 255],
            "the second, offset"
        );
    }

    /// A Flutter GPU depth attachment at a mip level other than its
    /// texture's base: level 1 of a 32 by 32 depth texture, cleared to a
    /// half, tested `less` beside a 16 by 16 color target. A quad nearer
    /// than the clear draws, one farther does not.
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn a_flutter_gpu_depth_attachment_is_drawn_at_its_level() {
        use fl_ui::gpu::{
            ColorTarget, Command, DepthTarget, Draw, DrawState, Pass, PipelineSpec, Step,
            TextureKind, TextureSpec, TextureStorage, UniformBinding, VertexBinding, Viewport,
        };
        const SIDE: u32 = 16;
        /// `CompareFunction.less`.
        const LESS: u32 = 2;
        let mut target = Offscreen::new(16, 16).unwrap();
        let Device { ctx, gpu, .. } = &mut target.device;

        let bundle = fl_ui::gpu::bundle::parse(include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../fl-ui/tests/gpu_shaders/fixture.shaderbundle"
        )))
        .unwrap();
        let stage = |name: &str| {
            let (_, stage) = bundle.iter().find(|(n, _)| n == name).unwrap();
            Arc::new(stage.clone())
        };
        let spec =
            Arc::new(PipelineSpec::of(stage("TexturedVertex"), stage("UnlitFragment")).unwrap());
        let frame_binding = spec.bindings.iter().find(|b| !b.texture).unwrap().binding;
        gpu.apply(ctx, Command::CreatePipeline { id: 50, spec });

        let color = TextureSpec {
            storage: TextureStorage::DevicePrivate,
            // r8g8b8a8UNormInt
            format: 4,
            width: SIDE,
            height: SIDE,
            samples: 1,
            kind: TextureKind::Texture2D,
            render_target: true,
            shader_read: true,
            mip_levels: 1,
            zeroed: false,
        };
        gpu.apply(ctx, Command::CreateTexture { id: 1, spec: color });
        // Impeller's default depth and stencil format, as the device has it:
        // d24UnormS8Uint where it draws into it, d32FloatS8UInt otherwise.
        let formats = gpu::describe(ctx, false).unwrap().formats;
        let format = [12, 13]
            .into_iter()
            .find(|&f| formats[f as usize].render_target)
            .unwrap();
        let depth = TextureSpec {
            format,
            width: 2 * SIDE,
            height: 2 * SIDE,
            shader_read: false,
            mip_levels: 2,
            ..color
        };
        gpu.apply(ctx, Command::CreateTexture { id: 2, spec: depth });

        let floats =
            |values: &[f32]| -> Vec<u8> { values.iter().flat_map(|v| v.to_le_bytes()).collect() };
        let buffer = |gpu: &mut gpu::Resources, ctx: &mut Context, id: u64, bytes: Vec<u8>| {
            gpu.apply(
                ctx,
                Command::CreateBuffer {
                    id,
                    size: bytes.len() as u64,
                    host_visible: true,
                    bytes: Some(bytes),
                },
            );
        };
        // Two quads, red: the left half at depth a quarter, the right half
        // at three quarters. Position, texture coordinates, color.
        let quad = |x0: f32, x1: f32, z: f32| {
            [
                (x0, -1.0),
                (x1, -1.0),
                (x1, 1.0),
                (x0, -1.0),
                (x1, 1.0),
                (x0, 1.0),
            ]
            .into_iter()
            .flat_map(|(x, y)| [x, y, z, 0.0, 0.0, 1.0, 0.0, 0.0, 1.0])
            .collect::<Vec<f32>>()
        };
        let mut both = quad(-1.0, 0.0, 0.25);
        both.extend(quad(0.0, 1.0, 0.75));
        buffer(gpu, ctx, 10, floats(&both));
        // `FrameInfo`: the identity, and white at byte 64.
        let mut frame_info = vec![0.0f32; 32];
        for diagonal in [0, 5, 10, 15] {
            frame_info[diagonal] = 1.0;
        }
        frame_info[16..20].copy_from_slice(&[1.0; 4]);
        buffer(gpu, ctx, 11, floats(&frame_info));

        let draw = Draw {
            pipeline: 50,
            state: Arc::new(DrawState {
                depth_write: true,
                depth_compare: LESS,
                ..DrawState::default()
            }),
            vertex_buffers: vec![VertexBinding {
                slot: 0,
                buffer: 10,
                offset: 0,
            }],
            indices: None,
            uniforms: vec![UniformBinding {
                binding: frame_binding,
                buffer: 11,
                offset: 0,
                length: 128,
            }],
            textures: Vec::new(),
            viewport: Viewport {
                x: 0.0,
                y: SIDE as f32,
                width: SIDE as f32,
                height: -(SIDE as f32),
                min_depth: 0.0,
                max_depth: 1.0,
            },
            scissor: None,
            stencil_reference: 0,
            count: 12,
            instances: 1,
        };
        gpu.apply(
            ctx,
            Command::Submit {
                steps: vec![Step::Pass(Pass {
                    colors: vec![ColorTarget {
                        texture: 1,
                        resolve: None,
                        level: 0,
                        slice: 0,
                        // Clear to black, and store.
                        load: 2,
                        store: 1,
                        clear: [0.0, 0.0, 0.0, 1.0],
                    }],
                    depth_stencil: Some(DepthTarget {
                        texture: 2,
                        level: 1,
                        slice: 0,
                        // Clear, and keep nothing.
                        depth_load: 2,
                        depth_store: 0,
                        depth_clear: 0.5,
                        stencil_load: 2,
                        stencil_store: 0,
                        stencil_clear: 0,
                    }),
                    draws: vec![draw],
                })],
                sent: 0,
                done: None,
                presents: Vec::new(),
            },
        );
        let pixels = gpu.read_texture(ctx, 1, 0, 0).unwrap();
        assert_eq!(
            pixel(&pixels, SIDE, 4, 8),
            [255, 0, 0, 255],
            "nearer than the clear"
        );
        assert_eq!(
            pixel(&pixels, SIDE, 12, 8),
            [0, 0, 0, 255],
            "farther than the clear"
        );
    }

    /// Flutter GPU's copies move what they name, in their place among a
    /// command buffer's passes: bytes into a texture, part of that texture
    /// into another, and part of that into a buffer, which is then written
    /// and read as any buffer is. A copy the device cannot make undoes the
    /// command buffer it is in.
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn flutter_gpu_s_copies_move_what_they_name() {
        use fl_ui::gpu::{
            Command, GpuCopy, Region, Step, TextureKind, TextureSpec, TextureStorage,
        };
        let mut target = Offscreen::new(16, 16).unwrap();
        let Device { ctx, gpu, .. } = &mut target.device;
        let spec = TextureSpec {
            storage: TextureStorage::DevicePrivate,
            // r8g8b8a8UNormInt
            format: 4,
            width: 4,
            height: 4,
            samples: 1,
            kind: TextureKind::Texture2D,
            render_target: false,
            shader_read: true,
            mip_levels: 1,
            zeroed: false,
        };
        for id in [1, 2] {
            gpu.apply(ctx, Command::CreateTexture { id, spec });
        }
        // Sixteen texels, each its own number in every channel.
        let texels: Vec<u8> = (0..16u8).flat_map(|n| [n; 4]).collect();
        let buffer = |gpu: &mut gpu::Resources, ctx: &mut Context, id: u64, bytes: Vec<u8>| {
            gpu.apply(
                ctx,
                Command::CreateBuffer {
                    id,
                    size: bytes.len() as u64,
                    host_visible: true,
                    bytes: Some(bytes),
                },
            );
        };
        buffer(gpu, ctx, 10, texels.clone());
        buffer(gpu, ctx, 11, vec![0xee; 32]);
        let region = |x, y, width, height| Region {
            x,
            y,
            width,
            height,
            level: 0,
            slice: 0,
        };
        // Into the first, whole; the first's lower right quarter to the
        // second's upper left; that quarter into the second buffer, from
        // its ninth byte. The second texture's other texels are written
        // first, so that what the copy left alone can be told.
        gpu.apply(
            ctx,
            Command::WriteTexture {
                id: 2,
                level: 0,
                slice: 0,
                bytes: vec![0xaa; 64],
            },
        );
        gpu.apply(
            ctx,
            Command::Submit {
                steps: vec![
                    Step::Copy(GpuCopy::BufferToTexture {
                        buffer: 10,
                        offset: 0,
                        texture: 1,
                        region: region(0, 0, 4, 4),
                    }),
                    Step::Copy(GpuCopy::TextureToTexture {
                        source: 1,
                        from: region(2, 2, 2, 2),
                        destination: 2,
                        to: region(0, 0, 2, 2),
                    }),
                    Step::Copy(GpuCopy::TextureToBuffer {
                        texture: 2,
                        region: region(0, 0, 2, 2),
                        buffer: 11,
                        offset: 8,
                    }),
                ],
                sent: 0,
                done: None,
                presents: Vec::new(),
            },
        );
        assert_eq!(gpu.read_texture(ctx, 1, 0, 0).as_ref(), Some(&texels));
        // The lower right quarter is texels 10, 11, 14 and 15.
        let quarter: Vec<u8> = [10u8, 11, 14, 15].iter().flat_map(|n| [*n; 4]).collect();
        let second = gpu.read_texture(ctx, 2, 0, 0).unwrap();
        assert_eq!(&second[..8], &quarter[..8], "its first row");
        assert_eq!(&second[16..24], &quarter[8..], "its second row");
        assert_eq!(&second[8..16], [0xaa; 8], "beside the copy");
        assert_eq!(&second[32..], [0xaa; 32], "below it");
        let filled = gpu.read_buffer(ctx, 11).unwrap();
        assert_eq!(&filled[..8], [0xee; 8], "before the copy");
        assert_eq!(&filled[8..24], &quarter[..]);
        assert_eq!(&filled[24..], [0xee; 8], "after it");
        // The device has finished with the buffer: nothing is left to wait
        // for, and it is written as it was before.
        assert_eq!(gpu.unfinished(), 0);
        gpu.apply(
            ctx,
            Command::WriteBuffer {
                id: 11,
                offset: 8,
                bytes: vec![7; 4],
            },
        );
        assert_eq!(&gpu.read_buffer(ctx, 11).unwrap()[8..12], [7; 4]);
        // While a copy fills it, the device not having finished, a write to
        // it is held and not waited for, with the write to another buffer
        // that follows it (#133); a write to that other buffer alone goes
        // at once. Finished, the write lands over the copy.
        gpu.freeze(true);
        gpu.apply(
            ctx,
            Command::WriteBuffer {
                id: 10,
                offset: 0,
                bytes: vec![1; 4],
            },
        );
        assert_eq!(gpu.held(), 0, "nothing fills that one");
        gpu.apply(
            ctx,
            Command::Submit {
                steps: vec![Step::Copy(GpuCopy::TextureToBuffer {
                    texture: 2,
                    region: region(0, 0, 2, 2),
                    buffer: 11,
                    offset: 8,
                })],
                sent: 0,
                done: None,
                presents: Vec::new(),
            },
        );
        for (id, byte) in [(11, 9), (10, 2)] {
            gpu.apply(
                ctx,
                Command::WriteBuffer {
                    id,
                    offset: 8,
                    bytes: vec![byte; 4],
                },
            );
        }
        assert_eq!((gpu.unfinished(), gpu.held()), (1, 2));
        let written = gpu.read_buffer(ctx, 11).unwrap();
        assert_eq!(&written[8..12], [9; 4], "the write, after the copy");
        assert_eq!(&written[12..24], &quarter[4..], "the rest of the copy");
        assert_eq!(&gpu.read_buffer(ctx, 10).unwrap()[8..12], [2; 4]);
        assert!(!gpu.pending());

        // All or none: the first copy is one the device makes, and the
        // second names a texture that is not there.
        gpu.apply(
            ctx,
            Command::WriteTexture {
                id: 1,
                level: 0,
                slice: 0,
                bytes: vec![0x55; 64],
            },
        );
        gpu.apply(
            ctx,
            Command::Submit {
                steps: vec![
                    Step::Copy(GpuCopy::BufferToTexture {
                        buffer: 10,
                        offset: 0,
                        texture: 1,
                        region: region(0, 0, 4, 4),
                    }),
                    Step::Copy(GpuCopy::TextureToTexture {
                        source: 1,
                        from: region(0, 0, 2, 2),
                        destination: 99,
                        to: region(0, 0, 2, 2),
                    }),
                ],
                sent: 0,
                done: None,
                presents: Vec::new(),
            },
        );
        assert_eq!(
            gpu.read_texture(ctx, 1, 0, 0).unwrap(),
            vec![0x55; 64],
            "as it was written, not as the copy would have left it"
        );
    }

    /// `Texture.asImage`: a frame draws a Flutter GPU texture as what it
    /// holds when the frame is drawn, the texture itself and no copy of
    /// it. Nothing, before anything is in it; what was written; then what
    /// a pass drew, by the same image. It reads back as the texture, and
    /// is noted as shown until the frames that drew it are done.
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn a_flutter_gpu_texture_is_drawn_as_an_image() {
        use fl_ui::gpu::{
            ColorTarget, Command, Pass, Step, TextureKind, TextureRef, TextureSpec, TextureStorage,
        };
        const ID: u64 = 7;
        let mut target = Offscreen::new(16, 16).unwrap();
        let format = target.format();
        let spec = TextureSpec {
            storage: TextureStorage::DevicePrivate,
            // r8g8b8a8UNormInt
            format: 4,
            width: 4,
            height: 4,
            samples: 1,
            kind: TextureKind::Texture2D,
            render_target: true,
            shader_read: true,
            mip_levels: 1,
            zeroed: false,
        };
        let image = Arc::new(ImageData::of_texture(
            TextureRef::for_test(ID, spec).unwrap(),
        ));
        let scene = scene_of(picture(vec![draw_image(&image, [0.0, 0.0, 16.0, 16.0])]));
        let apply = |target: &mut Offscreen, command| {
            let Device { ctx, gpu, .. } = &mut target.device;
            gpu.apply(ctx, command);
        };

        // Not on the device at all, and then with nothing in it: drawn as
        // nothing, and the frame goes on.
        let drawn = target.render(&scene).unwrap();
        assert_eq!(pixel(&drawn, 16, 8, 8), [0, 0, 0, 0]);
        apply(&mut target, Command::CreateTexture { id: ID, spec });
        let drawn = target.render(&scene).unwrap();
        assert_eq!(pixel(&drawn, 16, 8, 8), [0, 0, 0, 0]);
        assert!(!target.device.gpu.shown(ID), "nothing of it was drawn");
        assert!(target.device.read_back(&image, format, true).is_err());

        // Written: its left half red and its right blue.
        let texels: Vec<u8> = (0..16)
            .flat_map(|i| {
                if i % 4 < 2 {
                    [255, 0, 0, 255]
                } else {
                    [0, 0, 255, 255]
                }
            })
            .collect();
        apply(
            &mut target,
            Command::WriteTexture {
                id: ID,
                level: 0,
                slice: 0,
                bytes: texels.clone(),
            },
        );
        let drawn = target.render(&scene).unwrap();
        assert_eq!(pixel(&drawn, 16, 3, 8), [255, 0, 0, 255]);
        assert_eq!(pixel(&drawn, 16, 12, 8), [0, 0, 255, 255]);
        assert!(target.device.gpu.shown(ID));
        let (read, layout) = target.device.read_back(&image, format, true).unwrap();
        assert_eq!(layout, fl_ui::Texels::Rgba8);
        assert_eq!(read, texels);
        // The image is the texture's, and none of the renderer's memory.
        assert_eq!(target.device.images.bytes(), 0);

        // Drawn by a pass: the same image is what the pass left.
        apply(
            &mut target,
            Command::Submit {
                steps: vec![Step::Pass(Pass {
                    colors: vec![ColorTarget {
                        texture: ID,
                        resolve: None,
                        level: 0,
                        slice: 0,
                        // Clear, and store.
                        load: 2,
                        store: 1,
                        clear: [0.0, 1.0, 0.0, 1.0],
                    }],
                    depth_stencil: None,
                    draws: Vec::new(),
                })],
                sent: 0,
                done: None,
                presents: Vec::new(),
            },
        );
        let drawn = target.render(&scene).unwrap();
        assert_eq!(pixel(&drawn, 16, 3, 8), [0, 255, 0, 255]);
        assert_eq!(pixel(&drawn, 16, 12, 8), [0, 255, 0, 255]);

        // As a shader mask's, where no draw of a picture names it: it is
        // found all the same, and the frame is drawn. The mask is the
        // texture's green over a white square, in `modulate`; and the
        // image another of the same texture, which no frame has drawn.
        let unseen = Arc::new(ImageData::of_texture(
            TextureRef::for_test(ID, spec).unwrap(),
        ));
        let masked = Arc::new(Scene {
            ops: vec![
                LayerOp::PushShaderMask {
                    shader: Some(fl_ui::Shader::Image(Arc::new(fl_ui::ImageShader {
                        image: Arc::clone(&unseen),
                        tile: [0, 0],
                        quality: None,
                        matrix: [
                            4.0, 0.0, 0.0, 0.0, 0.0, 4.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0,
                            0.0, 1.0,
                        ],
                    }))),
                    rect: [0.0, 0.0, 16.0, 16.0],
                    // BlendMode.modulate
                    blend_mode: 13,
                    quality: 0,
                },
                LayerOp::AddPicture {
                    dx: 0.0,
                    dy: 0.0,
                    picture: picture(vec![Draw::Rect {
                        ltrb: [0.0, 0.0, 16.0, 16.0],
                        paint: Paint {
                            color: [1.0, 1.0, 1.0, 1.0],
                            anti_alias: false,
                            ..Paint::default()
                        },
                    }]),
                },
                LayerOp::Pop,
            ],
        });
        let drawn = target.render(&masked).unwrap();
        assert_eq!(pixel(&drawn, 16, 8, 8), [0, 255, 0, 255]);

        // Its frames waited for, it is shown no longer, and goes; an image
        // that outlives its texture on the device is drawn as nothing.
        target.device.gpu.settled();
        assert!(!target.device.gpu.shown(ID));
        apply(&mut target, Command::DestroyTexture { id: ID });
        let drawn = target.render(&scene).unwrap();
        assert_eq!(pixel(&drawn, 16, 8, 8), [0, 0, 0, 0]);
        assert_eq!(target.device.gpu.textures(), 0);
    }

    /// For an app whose images were found drawn without their mip chains,
    /// an image is uploaded with none, and drawn at FilterQuality.low it
    /// never has one. The first frame that draws it at medium gives it
    /// one, made on the device from what was uploaded, and it is sampled
    /// through it in that frame; the image with no chain is held for the
    /// frames that may draw it, and no longer. What the frames drew says
    /// which kind of app this is, once its images come to enough (#344).
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn an_image_has_its_mip_chain_from_the_first_draw_that_reads_it() {
        let mut target = Offscreen::new(16, 16).unwrap();
        // Uploaded with its chain where nothing is known of the app.
        let usual = Arc::new(ImageData::new(8, 8, vec![255; 8 * 8 * 4]));
        let Device { ctx, images, .. } = &mut target.device;
        images.upload(ctx, &usual).unwrap();
        assert_eq!(images.bytes(), 8 * 8 * 4 * 4 / 3);
        drop(usual);
        images.finish(ctx).unwrap();
        images.retire(ctx, u64::MAX);
        assert_eq!(images.bytes(), 0);
        images.chains_on_demand(true);
        // White, but for the four texels about the middle of each 4x4
        // block: all a draw at a quarter the size reads of level 0, and a
        // quarter of what the chain's level for it holds.
        let mut texels = vec![255u8; 8 * 8 * 4];
        for (x, y) in (0..8).flat_map(|y| (0..8).map(move |x| (x, y))) {
            if matches!(x % 4, 1 | 2) && matches!(y % 4, 1 | 2) {
                texels[(y * 8 + x) * 4..][..3].fill(0);
            }
        }
        let level0 = texels.len() as u64;
        let image = Arc::new(ImageData::new(8, 8, texels));
        let drawn_at = |quality: i32| Scene {
            ops: vec![LayerOp::AddPicture {
                dx: 0.0,
                dy: 0.0,
                picture: Arc::new(Picture::new(vec![Draw::Image {
                    image: Arc::clone(&image),
                    src: [0.0, 0.0, 8.0, 8.0],
                    dst: [0.0, 0.0, 2.0, 2.0],
                    paint: Paint::default(),
                    quality,
                }])),
            }],
        };

        let low = target.render(&drawn_at(1)).unwrap();
        assert_eq!(pixel(&low, 16, 0, 0), [0, 0, 0, 255]);
        assert_eq!(target.device.images.bytes(), level0, "no chain");

        let medium = target.render(&drawn_at(2)).unwrap();
        let [r, g, b, a] = pixel(&medium, 16, 1, 1);
        assert!((186..=196).contains(&r) && r == g && g == b, "{r} {g} {b}");
        assert_eq!(a, 255);
        // Its chain a third again. The frame is finished by the time an
        // offscreen target has its pixels, and the image with no chain
        // gone with it.
        let chained = level0 * 4 / 3;
        assert_eq!(target.device.images.bytes(), chained);

        // Once.
        let again = target.render(&drawn_at(3)).unwrap();
        assert_eq!(pixel(&again, 16, 1, 1), [r, g, b, a]);
        let Device { ctx, images, .. } = &mut target.device;
        images.read_chain(ctx, &image).unwrap();
        assert_eq!(images.bytes(), chained);

        // The one with no chain is held for the frame that takes the
        // copy, and goes when that frame is done.
        let other = Arc::new(ImageData::new(8, 8, vec![255; 8 * 8 * 4]));
        images.upload(ctx, &other).unwrap();
        images.read_chain(ctx, &other).unwrap();
        assert_eq!(images.bytes(), chained * 2 + level0);
        images.settled(ctx);
        assert_eq!(images.bytes(), chained * 2 + level0, "held");
        images.finish(ctx).unwrap();
        images.retire(ctx, u64::MAX);
        assert_eq!(images.bytes(), chained * 2);

        // Nothing for one never uploaded.
        let unseen = Arc::new(ImageData::new(1, 1, vec![0; 4]));
        images.read_chain(ctx, &unseen).unwrap();
        assert_eq!(images.len(), 2);

        // Too little drawn to say. Then a megapixel drawn and its chain
        // not read says no chains; two such and one read is between the
        // two, and says nothing. One that is gone still counts. More read
        // than not, by the two small ones above, says chains.
        assert_eq!(images.chains_learned(), None);
        let big = || Arc::new(ImageData::new(1024, 1024, vec![0; 1024 * 1024 * 4]));
        let (low, also_low, medium, more) = (big(), big(), big(), big());
        for image in [&low, &also_low, &medium, &more] {
            images.upload(ctx, image).unwrap();
        }
        assert_eq!(images.chains_learned(), None, "uploaded, and not drawn");
        images.drawn(&low);
        assert_eq!(images.chains_learned(), Some(true));
        images.drawn(&also_low);
        images.drawn(&medium);
        images.read_chain(ctx, &medium).unwrap();
        assert_eq!(images.chains_learned(), None);
        drop(low);
        images.retire(ctx, 0);
        assert_eq!(images.chains_learned(), None);
        images.read_chain(ctx, &more).unwrap();
        assert_eq!(images.chains_learned(), Some(false));
    }

    /// An image nothing refers to any more, or one replaced, is held until
    /// the frames that may draw it have finished, rather than waited for
    /// (#203); past a bound the caller waits and everything held goes.
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn a_dead_image_is_held_until_the_frames_that_may_draw_it_finish() {
        let mut target = Offscreen::new(16, 16).unwrap();
        let Device { ctx, images, .. } = &mut target.device;

        let decoded = Arc::new(ImageData::new(8, 4, vec![255; 8 * 4 * 4]));
        images.upload(ctx, &decoded).unwrap();
        let bytes = images.bytes();
        images.submitted(5);
        drop(decoded);
        images.retire(ctx, 4);
        assert_eq!(images.len(), 0, "out of the cache at once");
        assert_eq!(images.bytes(), bytes, "and held for frame 5");
        images.retire(ctx, 5);
        assert_eq!(images.bytes(), 0, "destroyed once frame 5 has finished");

        // Replaced: the first texel is held for the frames before.
        let failed = Arc::new(ImageData::snapshot(
            4,
            4,
            TexelFormat::Rgba8,
            Snapshot::Failed("refused".into()),
        ));
        images.submitted(7);
        images.insert_failed(ctx, &failed).unwrap();
        images.insert_failed(ctx, &failed).unwrap();
        assert_eq!(images.len(), 1);
        assert_eq!(images.bytes(), 8);
        // And for the frame that takes its own texel to the device.
        images.retire(ctx, 7);
        assert_eq!(images.bytes(), 8);
        images.submitted(8);
        images.retire(ctx, 8);
        assert_eq!(images.bytes(), 4);

        // Nothing finishing: held up to the bound, then freed by the caller.
        for frame in 9..9 + 64 {
            images.submitted(frame);
            images.insert_failed(ctx, &failed).unwrap();
            images.retire(ctx, 0);
            assert!(!images.holds_too_much(0), "frame {frame}");
        }
        images.submitted(100);
        images.insert_failed(ctx, &failed).unwrap();
        assert!(images.holds_too_much(0));
        assert!(!images.holds_too_much(100), "but none past frame 100");
        images.free_buried(ctx);
        assert!(!images.holds_too_much(0));
        assert_eq!(images.bytes(), 4, "only the image in use");

        // A new ring after one whose frames could not be waited for: what
        // was held for them, and what dies before the new ring's first
        // frame, waits for that frame, through a wait on the empty new ring.
        let old = Arc::new(ImageData::new(4, 4, vec![255; 4 * 4 * 4]));
        images.upload(ctx, &old).unwrap();
        images.submitted(102);
        images.insert_failed(ctx, &failed).unwrap();
        let held = images.bytes();
        images.new_ring(ctx, false);
        drop(old);
        images.retire(ctx, 0);
        images.settled(ctx);
        assert_eq!(images.bytes(), held, "held for the new ring's first frame");
        images.retire(ctx, 1);
        assert_eq!(images.bytes(), 4, "freed once that frame has finished");
        images.new_ring(ctx, true);

        // At the end, everything goes.
        drop(failed);
        images.submitted(101);
        images.sweep(ctx);
        assert_eq!((images.len(), images.bytes()), (0, 0));
    }

    /// An upload goes to the device with the next frame and is not waited
    /// for, so an image let go of before that frame is kept until it has
    /// finished, though no frame draws it; and nothing is destroyed ahead
    /// of a frame with uploads to take, which could send them and wait.
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn an_image_is_held_until_the_frame_that_uploads_it_finishes() {
        let mut target = Offscreen::new(16, 16).unwrap();
        let Device { ctx, images, .. } = &mut target.device;
        let image = || Arc::new(ImageData::new(8, 4, vec![255; 8 * 4 * 4]));

        images.submitted(5);
        assert!(!images.recorded());
        let undrawn = image();
        images.upload(ctx, &undrawn).unwrap();
        assert!(images.recorded());
        let bytes = images.bytes();
        drop(undrawn);
        images.retire(ctx, 5);
        assert_eq!(images.bytes(), bytes, "frame 6 takes it");
        images.submitted(6);
        assert!(!images.recorded());
        images.retire(ctx, 5);
        assert_eq!(images.bytes(), bytes, "and has not finished");
        images.retire(ctx, 6);
        assert_eq!(images.bytes(), 0);

        // One drawn by frames that have finished, as a frame with an upload
        // to take begins: held until that frame is submitted.
        let (old, new) = (image(), image());
        images.upload(ctx, &old).unwrap();
        images.submitted(7);
        drop(old);
        images.upload(ctx, &new).unwrap();
        images.retire_before(ctx, 7);
        assert_eq!((images.len(), images.bytes()), (1, 2 * bytes));
        images.submitted(8);
        images.free_finished(ctx, 7);
        assert_eq!(images.bytes(), bytes);
        // With none to take, it goes at once.
        drop(new);
        images.retire_before(ctx, 8);
        assert_eq!(images.bytes(), 0);

        // A new ring before any frame took it: its first frame does.
        let late = image();
        images.upload(ctx, &late).unwrap();
        images.new_ring(ctx, true);
        drop(late);
        images.retire(ctx, 0);
        assert_eq!(images.bytes(), bytes);
        images.submitted(1);
        images.retire(ctx, 1);
        assert_eq!(images.bytes(), 0);
    }

    /// Uploads no frame takes are sent on their own once enough is held for
    /// them, and read back as they were given.
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn uploads_no_frame_takes_do_not_pile_up() {
        let mut target = Offscreen::new(16, 16).unwrap();
        let Device { ctx, images, .. } = &mut target.device;
        let host = |ctx: &Context| match ctx {
            Context::Vulkan(vk) => vk.memory_used().host,
            #[allow(unreachable_patterns)]
            _ => 0,
        };
        let before = host(ctx);
        // 4 MiB each, 160 MiB in all.
        let all: Vec<_> = (0..40u8)
            .map(|i| Arc::new(ImageData::new(1024, 1024, vec![i; 1024 * 1024 * 4])))
            .collect();
        let mut most = 0;
        for image in &all {
            images.upload(ctx, image).unwrap();
            most = most.max(host(ctx) - before);
        }
        assert!(most <= 80 << 20, "{most} bytes held for uploads");
        images.finish(ctx).unwrap();
        assert!(!images.recorded());
        // What emblema keeps of them for the next upload is not held for
        // these: no more than its 32 MiB for images, and counted as host
        // memory.
        let kept = match &*ctx {
            Context::Vulkan(vk) => vk.kept_upload_bytes(),
            #[allow(unreachable_patterns)]
            _ => 0,
        };
        assert!(kept <= 32 << 20, "{kept} bytes kept for the next upload");
        assert!(host(ctx) - before - kept < 16 << 20, "let go of once sent");
        for (i, image) in all.iter().enumerate() {
            let (texels, _) = images.read(ctx, image).unwrap().finish().unwrap();
            assert!(texels.iter().all(|t| usize::from(*t) == i), "image {i}");
        }

        // Nor are they held for a frame that does not come, as a minimized
        // window draws none.
        drop(all);
        images.retire(ctx, 0);
        assert_eq!(images.bytes(), 0);
        assert!(!images.take_lost());
    }

    /// Uploads let a waiting frame go first once they have had their time,
    /// or where one would wait for the device, and that once.
    #[test]
    fn uploads_take_turns_with_frames() {
        let mut turns = UploadTurns::default();
        assert!(!turns.yields(true));
        turns.uploaded(UPLOADS_A_FRAME / 2);
        assert!(!turns.yields(true));
        turns.uploaded(UPLOADS_A_FRAME / 2);
        assert!(turns.yields(true));
        turns.frame_begun();
        assert!(!turns.yields(true));

        // No room: a frame is let by, by those behind it too, and then it
        // goes though none was made.
        assert!(turns.yields(false));
        assert!(turns.yields(false));
        assert!(turns.yields(true));
        turns.frame_begun();
        assert!(!turns.yields(false));
        turns.uploaded(Duration::ZERO);
        assert!(turns.yields(false));
    }

    /// An upload that lets a frame go first keeps its place among uploads,
    /// and does not pass what is to find it done.
    #[test]
    fn an_upload_put_off_goes_behind_the_next_scene() {
        let scene = || Work::Scene(Queued::new(scene_of(picture(Vec::new()))));
        let upload = || Work::Upload(Arc::new(ImageData::new(1, 1, vec![0; 4])));
        let at = |work: Vec<Work>| behind_next_scene(&VecDeque::from(work));
        assert_eq!(at(vec![]), None);
        assert_eq!(at(vec![upload(), Work::Trim]), None);
        assert_eq!(at(vec![upload(), scene(), scene()]), Some(2));
        assert_eq!(at(vec![scene(), upload(), upload(), scene()]), Some(3));
        assert_eq!(at(vec![Work::Finish, scene()]), None);
        let (answer, _answered) = mpsc::channel();
        assert_eq!(at(vec![Work::Settled(answer), scene()]), None);

        // Those behind it go with it, and all stay in order.
        let sized = |w| Work::Upload(Arc::new(ImageData::new(w, 1, vec![0; 4 * w as usize])));
        let mut work = VecDeque::from(vec![sized(2), sized(3), Work::Trim, scene(), sized(1)]);
        work.push_back(scene());
        let at = behind_next_scene(&work).unwrap();
        put_off(Arc::new(ImageData::new(9, 1, vec![0; 36])), &mut work, at);
        let order: Vec<u32> = work
            .iter()
            .map(|w| match w {
                Work::Upload(image) => image.width,
                Work::Scene(_) => 100,
                _ => 0,
            })
            .collect();
        assert_eq!(order, [0, 100, 1, 9, 2, 3, 100]);
    }

    /// Images put off do not pile up: past what may wait, they are uploaded
    /// ahead of the frame.
    #[test]
    fn uploads_put_off_are_bounded() {
        // As large as they say, and holding nothing: only the size is read.
        let upload = || Work::Upload(Arc::new(ImageData::new(4096, 2048, Vec::new())));
        let scene = Work::Scene(Queued::new(scene_of(picture(Vec::new()))));
        let mut work = VecDeque::from(vec![scene, upload()]);
        assert_eq!(behind_next_scene(&work), Some(2));
        work.push_back(upload());
        assert_eq!(behind_next_scene(&work), None);
    }

    /// Images decoded together do not hold up the frames sent after them:
    /// of four, each as much as may be recorded at once, the first frame
    /// waits for one, the second for one more, and all are on the device by
    /// the end (#340).
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn frames_go_ahead_of_uploads_that_would_wait() {
        struct Counting {
            target: Offscreen,
            there: Arc<Mutex<Vec<usize>>>,
        }
        impl Target for Counting {
            fn draw(&mut self, scene: &Scene) -> Result<Option<Vec<u8>>, RasterError> {
                let there = self.target.images().len();
                self.there.lock().unwrap().push(there);
                self.target.render(scene).map(Some)
            }
            fn device(&mut self) -> &mut Device {
                &mut self.target.device
            }
            fn format(&self) -> PixelFormat {
                self.target.format()
            }
            fn settle(&mut self) -> bool {
                let there = self.target.images().len();
                self.there.lock().unwrap().push(there);
                true
            }
        }
        let _alone = waits_alone();
        let there = Arc::new(Mutex::new(Vec::new()));
        let images: Vec<_> = (0..4)
            .map(|_| Arc::new(ImageData::new(2048, 1024, vec![7; 2048 * 1024 * 4])))
            .collect();
        let (tx, rx) = mpsc::channel();
        for image in &images {
            tx.send(Work::Upload(Arc::clone(image))).unwrap();
        }
        for _ in 0..2 {
            let scene = scene_of(picture(Vec::new()));
            tx.send(Work::Scene(Queued::new(scene))).unwrap();
        }
        tx.send(Work::Trim).unwrap();
        tx.send(Work::Finish).unwrap();
        let (ready, _made) = mpsc::channel();
        let make = {
            let there = Arc::clone(&there);
            move || {
                Ok(Counting {
                    target: Offscreen::new(4, 4)?,
                    there,
                })
            }
        };
        let r = raster_main(make, None, &rx, &ready, &InFlight::default());
        assert_eq!(r.error, None);
        // At each frame, and where the thread trims.
        assert_eq!(there.lock().unwrap()[..3], [1, 2, 4]);
    }

    /// The upload buffers emblema keeps are given back once the thread has
    /// had nothing to do for a while, and not before: an image of 16 MiB
    /// sent to a thread that is then left alone, against one that is ended
    /// at once (#352).
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn kept_upload_buffers_are_given_back_while_idle() {
        let _alone = waits_alone();
        let run = |rest: Duration| {
            let (tx, rx) = mpsc::channel();
            let (ready, made) = mpsc::channel();
            let raster = std::thread::spawn(move || {
                let make = || Offscreen::new(4, 4);
                raster_main(make, None, &rx, &ready, &InFlight::default())
            });
            // The rest is counted from when there is a device.
            assert!(made.recv().unwrap().is_ok());
            let image = Arc::new(ImageData::new(2048, 2048, vec![7; 2048 * 2048 * 4]));
            tx.send(Work::Upload(image)).unwrap();
            std::thread::sleep(rest);
            tx.send(Work::Finish).unwrap();
            let r = raster.join().unwrap();
            assert_eq!(r.error, None);
            r.upload_buffers_released
        };
        assert_eq!(run(Duration::ZERO), 0);
        let released = run(UPLOAD_BUFFERS_IDLE + UPLOADS_IDLE + Duration::from_secs(1));
        assert!(released >= 16 << 20, "{released} bytes given back");
    }

    /// The buffer emblema keeps for the next picture read back is given back
    /// with the upload buffers, and counted with them.
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn the_kept_readback_buffer_is_given_back_with_the_upload_buffers() {
        let _alone = waits_alone();
        let mut target = Offscreen::new(4, 4).unwrap();
        let format = target.format();
        let device = &mut target.device;
        let image = Arc::new(ImageData::new(512, 256, vec![7; 512 * 256 * 4]));
        device.upload(&image).unwrap();
        // Not while a picture is read back, which it would wait for.
        let read = device.images.read_under_way();
        assert_eq!(device.release_upload_buffers(), 0);
        drop(read);
        assert!(device.release_upload_buffers() > 0, "the upload's");
        let (pixels, _) = device.read_back(&image, format, true).unwrap();
        assert!(pixels.iter().all(|&b| b == 7));
        assert_eq!(device.release_upload_buffers(), 512 * 256 * 4);
        assert_eq!(device.release_upload_buffers(), 0);
    }

    /// A picture read back while the thread has nothing to do, taken a while
    /// after it was asked for: the upload buffers are given back, and the
    /// one it was read through is kept some seconds more for the next, and
    /// then given back too with nothing sent to the thread in between. How
    /// long it is kept to the second is emblema's to test.
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn an_idle_thread_keeps_the_readback_buffer_a_while() {
        let _alone = waits_alone();
        const READ: u64 = 512 * 256 * 4;
        let begin = |rest: Duration| {
            let (tx, rx) = mpsc::channel();
            let (ready, made) = mpsc::channel();
            let (begun, reads) = mpsc::channel();
            let raster = std::thread::spawn(move || {
                let make = move || {
                    let mut target = Offscreen::new(4, 4)?;
                    let format = target.format();
                    let image = Arc::new(ImageData::new(512, 256, vec![7; READ as usize]));
                    let reading = target.device.begin_reading(&image, format, true)?;
                    begun.send(reading).unwrap();
                    Ok(target)
                };
                raster_main(make, None, &rx, &ready, &InFlight::default())
            });
            assert!(made.recv().unwrap().is_ok());
            let reading = reads.recv().unwrap();
            // Something to be idle after.
            tx.send(Work::IfLost(Box::new(|| {}))).unwrap();
            std::thread::spawn(move || {
                std::thread::sleep(UPLOAD_BUFFERS_IDLE * 3 / 2);
                assert_eq!(reading.finish().unwrap().0.len() as u64, READ);
                std::thread::sleep(rest);
                tx.send(Work::Finish).unwrap();
                let r = raster.join().unwrap();
                assert_eq!(r.error, None);
                r.upload_buffers_released
            })
        };
        // Side by side, as the one takes emblema's ten seconds and more.
        let kept = begin(Duration::from_secs(5));
        let given = begin(Duration::from_secs(15));
        let (kept, given) = (kept.join().unwrap(), given.join().unwrap());
        assert!(kept > 0, "the upload's");
        assert_eq!(
            given - kept,
            READ,
            "kept for the next read, and not for ever"
        );
    }

    /// Reads begun and not taken: more than emblema has under way at once,
    /// each of another picture that is let go of at once, all come back as
    /// what they were of, on another thread. Their buffers are given back
    /// once each is taken, and not before.
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn pictures_read_at_once_come_back_as_they_were() {
        let mut target = Offscreen::new(4, 4).unwrap();
        let format = target.format();
        let device = &mut target.device;
        let readings: Vec<_> = (0..12u8)
            .map(|i| {
                let image = Arc::new(ImageData::new(64, 32, vec![i; 64 * 32 * 4]));
                let reading = device.begin_reading(&image, format, true).unwrap();
                assert_eq!(reading.bytes, 64 * 32 * 4);
                drop(image);
                device.images.retire(&mut device.ctx, 0);
                reading
            })
            .collect();
        assert_eq!(device.images.len(), 0, "each was let go of");
        assert_eq!(device.release_upload_buffers(), 0);
        assert!(device.images.reading(), "none was taken");
        let taken = std::thread::spawn(move || {
            readings
                .into_iter()
                .map(|r| r.finish().unwrap().0)
                .collect::<Vec<_>>()
        });
        for (i, texels) in taken.join().unwrap().iter().enumerate() {
            assert_eq!(texels.len(), 64 * 32 * 4);
            assert!(texels.iter().all(|&b| usize::from(b) == i), "picture {i}");
        }
        assert!(!device.images.reading());
        device.release_upload_buffers();
        match &device.ctx {
            Context::Vulkan(vk) => {
                assert_eq!(vk.pending_reads(), 0);
                assert_eq!(vk.kept_readback_bytes(), 0);
            }
            #[allow(unreachable_patterns)]
            _ => unreachable!("an offscreen target is Vulkan's"),
        }
    }

    /// An idle thread goes on asking after a picture still being read back,
    /// and gives the buffers back once it is taken, later than it would have
    /// given up on a frame. And a device lost under
    /// the read is found though nothing more is drawn: the run is told. The
    /// loss is a flag of ours here: that the context hears of one from a read
    /// is emblema's to test.
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn an_idle_thread_hears_how_a_read_ended() {
        let _alone = waits_alone();
        let run = |lose: bool| {
            let (tx, rx) = mpsc::channel();
            let (ready, made) = mpsc::channel();
            let (begun, reads) = mpsc::channel();
            let raster = std::thread::spawn(move || {
                let make = move || {
                    let target = Offscreen::new(4, 4)?;
                    begun.send(target.device.images.read_under_way()).unwrap();
                    Ok(target)
                };
                raster_main(make, None, &rx, &ready, &InFlight::default())
            });
            assert!(made.recv().unwrap().is_ok());
            let read = reads.recv().unwrap();
            let (told, lost) = mpsc::channel();
            tx.send(Work::IfLost(Box::new(move || told.send(()).unwrap())))
                .unwrap();
            let image = Arc::new(ImageData::new(2048, 2048, vec![7; 2048 * 2048 * 4]));
            tx.send(Work::Upload(image)).unwrap();
            std::thread::sleep(UPLOAD_BUFFERS_IDLE * (UPLOAD_BUFFERS_TRIES + 1));
            if lose {
                read.lost();
            }
            drop(read);
            if lose {
                lost.recv_timeout(Duration::from_secs(30)).unwrap();
            } else {
                std::thread::sleep(UPLOAD_BUFFERS_IDLE * 4);
            }
            tx.send(Work::Finish).unwrap();
            raster.join().unwrap()
        };
        let r = run(false);
        assert_eq!(r.error, None);
        let released = r.upload_buffers_released;
        assert!(released >= 16 << 20, "{released} bytes given back");
        assert_eq!(run(true).error.as_deref(), Some("the GPU device is lost"));
    }

    /// A device lost under the last frame fails the run, whether the wait for
    /// that frame is the first to be told or something done after it, and
    /// what is to be called then is called once.
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn a_loss_found_as_the_run_ends_fails_it() {
        #[derive(Clone, Copy, PartialEq)]
        enum Told {
            Never,
            Settling,
            After,
        }
        struct Lost {
            target: Offscreen,
            told: Told,
            settled: bool,
            /// How often what is to be called was.
            calls: Arc<AtomicUsize>,
        }
        impl Target for Lost {
            fn draw(&mut self, scene: &Scene) -> Result<Option<Vec<u8>>, RasterError> {
                self.target.render(scene).map(Some)
            }
            fn device(&mut self) -> &mut Device {
                &mut self.target.device
            }
            fn format(&self) -> PixelFormat {
                self.target.format()
            }
            // Only the end of a run waits, here: nothing is let go of.
            fn settle(&mut self) -> bool {
                self.settled = true;
                if self.told == Told::Settling {
                    self.target.device.ctx.mark_lost();
                }
                self.told != Told::Settling
            }
            // Asked again after that wait, before Flutter GPU's.
            fn is_watched(&self) -> bool {
                if self.settled {
                    let told = usize::from(self.told == Told::Settling);
                    assert_eq!(self.calls.load(Ordering::Acquire), told, "not told at once");
                }
                if self.settled && self.told == Told::After {
                    self.target.device.ctx.mark_lost();
                }
                false
            }
        }
        let _alone = waits_alone();
        let run = |told: Told| {
            let (tx, rx) = mpsc::channel();
            let calls = Arc::new(AtomicUsize::new(0));
            let its = Arc::clone(&calls);
            let called = move || {
                its.fetch_add(1, Ordering::AcqRel);
            };
            tx.send(Work::IfLost(Box::new(called))).unwrap();
            let scene = scene_of(picture(Vec::new()));
            tx.send(Work::Scene(Queued::new(scene))).unwrap();
            tx.send(Work::Finish).unwrap();
            let (ready, _made) = mpsc::channel();
            let its = Arc::clone(&calls);
            let make = move || {
                Ok(Lost {
                    target: Offscreen::new(4, 4)?,
                    told,
                    settled: false,
                    calls: its,
                })
            };
            let r = raster_main(make, None, &rx, &ready, &InFlight::default());
            assert_eq!(r.frames, 1, "the frame itself was drawn");
            (r.error, calls.load(Ordering::Acquire))
        };
        assert_eq!(run(Told::Never), (None, 0));
        let lost = Some("the GPU device is lost".to_owned());
        assert_eq!(run(Told::Settling), (lost.clone(), 1));
        assert_eq!(run(Told::After), (lost, 1));
    }

    /// Before the kept upload buffers are given back the target is asked
    /// to let go of what its finished frames hold, once an idle spell where
    /// every frame is finished, and again a second later while one is not:
    /// here two frames unfinished, then one, then none (#352).
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn finished_frames_are_retired_before_upload_buffers_are_given_back() {
        struct Holding {
            target: Offscreen,
            unfinished: Arc<Mutex<Vec<usize>>>,
            /// What emblema kept of uploads each time it was asked.
            asked: Arc<Mutex<Vec<u64>>>,
        }
        impl Target for Holding {
            fn draw(&mut self, scene: &Scene) -> Result<Option<Vec<u8>>, RasterError> {
                self.target.render(scene).map(Some)
            }
            fn device(&mut self) -> &mut Device {
                &mut self.target.device
            }
            fn format(&self) -> PixelFormat {
                self.target.format()
            }
            fn retire_finished(&mut self) -> usize {
                let kept = match &self.target.device.ctx {
                    Context::Vulkan(vk) => vk.kept_upload_bytes(),
                    #[allow(unreachable_patterns)]
                    _ => 0,
                };
                self.asked.lock().unwrap().push(kept);
                self.unfinished.lock().unwrap().pop().unwrap_or(0)
            }
        }
        let _alone = waits_alone();
        let run = |unfinished: Vec<usize>, rest: Duration| {
            let asked = Arc::new(Mutex::new(Vec::new()));
            let (tx, rx) = mpsc::channel();
            let (ready, made) = mpsc::channel();
            let raster = {
                let asked = Arc::clone(&asked);
                std::thread::spawn(move || {
                    let make = move || {
                        Ok(Holding {
                            target: Offscreen::new(4, 4)?,
                            unfinished: Arc::new(Mutex::new(unfinished)),
                            asked,
                        })
                    };
                    raster_main(make, None, &rx, &ready, &InFlight::default())
                })
            };
            assert!(made.recv().unwrap().is_ok());
            let image = Arc::new(ImageData::new(64, 64, vec![7; 64 * 64 * 4]));
            tx.send(Work::Upload(image)).unwrap();
            std::thread::sleep(rest);
            tx.send(Work::Finish).unwrap();
            assert_eq!(raster.join().unwrap().error, None);
            let asked = asked.lock().unwrap().clone();
            // Asked first, while the upload's buffer was still kept, and
            // with none kept at any later try.
            assert!(asked[0] > 0, "{asked:?}");
            assert!(asked[1..].iter().all(|kept| *kept == 0), "{asked:?}");
            asked.len() as u32
        };
        let spell = UPLOAD_BUFFERS_IDLE;
        // Every frame finished: asked once, however long the spell.
        assert_eq!(run(Vec::new(), spell * 3 + spell / 2), 1);
        // Popped from the end: one unfinished, then two, then none.
        assert_eq!(run(vec![0, 2, 1], spell * 4 + spell / 2), 3);
        // Never finished: no more than the tries allowed.
        assert_eq!(
            run(vec![1; 16], spell * (UPLOAD_BUFFERS_TRIES + 2)),
            UPLOAD_BUFFERS_TRIES
        );
    }

    /// What is built ahead waits for the thread to be idle, goes on until
    /// there is work, and ends with the last step, a second slow one or one
    /// that could not be built; another format begins it again.
    #[test]
    fn pipelines_are_built_ahead_while_idle() {
        let (bgra, rgba) = (PixelFormat::Bgra8Unorm, PixelFormat::Rgba8Unorm);
        let quick = Some(Duration::from_millis(5));
        let slow = Some(AHEAD_SLOW + Duration::from_millis(1));
        let mut ahead = BuildAhead::default();
        assert_eq!(ahead.due(bgra), Some((0, AHEAD_IDLE)));
        ahead.built(0, quick);
        assert_eq!(ahead.due(bgra), Some((1, Duration::ZERO)));
        ahead.interrupted();
        assert_eq!(ahead.due(bgra), Some((1, AHEAD_IDLE)));
        ahead.built(1, quick);
        assert_eq!(ahead.due(rgba), Some((0, AHEAD_IDLE)));
        // One slow step is passed, once idle again, and the next ends it,
        // though quick ones came between.
        ahead.built(0, Some(AHEAD_SLOW));
        assert_eq!(ahead.due(rgba), Some((1, Duration::ZERO)));
        ahead.built(1, slow);
        assert_eq!(ahead.due(rgba), Some((2, AHEAD_IDLE)));
        ahead.built(2, quick);
        assert_eq!(ahead.due(rgba), Some((3, Duration::ZERO)));
        ahead.built(3, slow);
        assert_eq!(ahead.due(rgba), None);
        ahead.interrupted();
        assert_eq!(ahead.due(rgba), None);
        // Another format has a slow step of its own to pass.
        assert_eq!(ahead.due(bgra), Some((0, AHEAD_IDLE)));
        ahead.built(0, slow);
        assert_eq!(ahead.due(bgra), Some((1, AHEAD_IDLE)));
        ahead.built(1, None);
        assert_eq!(ahead.due(bgra), None);
    }

    /// The raster thread builds ahead once a frame is shown to someone, and
    /// neither before one nor for a run whose frames are kept.
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn pipelines_are_built_ahead_after_a_watched_frame() {
        let _alone = waits_alone();
        for (watched, frames) in [(true, 1), (true, 0), (false, 1)] {
            let (tx, rx) = mpsc::channel();
            let (ready, _made) = mpsc::channel();
            let seen: Arc<Mutex<Vec<[u8; 4]>>> = Arc::default();
            let drawn = Arc::clone(&seen);
            let app = std::thread::spawn(move || {
                for _ in 0..frames {
                    let scene = Arc::new(Scene { ops: Vec::new() });
                    tx.send(Work::Scene(Queued::new(scene))).unwrap();
                }
                // Idle from the frame on, however long the device took.
                let begun = Instant::now();
                while (drawn.lock().unwrap().len() as u64) < frames
                    && begun.elapsed() < Duration::from_secs(20)
                {
                    std::thread::sleep(Duration::from_millis(5));
                }
                std::thread::sleep(Duration::from_millis(1000));
                tx.send(Work::Finish).unwrap();
            });
            let make = move || {
                Ok(Watched {
                    noted: Noted {
                        target: Offscreen::new(4, 4)?,
                        seen,
                    },
                    watched,
                    frozen: Arc::default(),
                })
            };
            let r = raster_main(make, None, &rx, &ready, &InFlight::default());
            app.join().unwrap();
            assert_eq!((r.error, r.frames), (None, frames));
            assert_eq!(r.pipelines_ahead > 0, watched && frames > 0);
        }
    }

    /// What the shader blends by a mode of [`blends_ahead`], with the fill that
    /// is listed with it, builds no pipeline once [`Offscreen::prepare`] has
    /// run: with a clip and without, in each format it prepares.
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn a_draw_the_shader_blends_builds_none_once_prepared() {
        let count = |t: &Offscreen| match &t.device.ctx {
            Context::Vulkan(vk) => vk.pipeline_count(),
            #[allow(unreachable_patterns)]
            _ => 0,
        };
        let size = Extent2D::new(64, 64);
        let mut target = Offscreen::new(1, 1).unwrap();
        let caps = target.device.ctx.capabilities();
        if caps.advanced_blend {
            println!("SKIPPED: this device's blend unit has the advanced modes");
            return;
        }
        let mixed = caps.mixed_blend_factors;
        let ahead = blends_ahead(mixed);
        let has = |mode| ahead.iter().any(|(_, m)| *m == mode);
        assert_eq!(has(BlendMode::SrcATop), !mixed);
        target.prepare().unwrap();
        // Whether the shader blended it, and how many pipelines it built.
        let mut draw = |format, clipped, material, mode| {
            let before = count(&target);
            let mut canvas = Canvas::new(size)
                .with_advanced_blends_in_shader(true)
                .with_mixed_blend_factors(mixed)
                .with_samples(canvas_samples(&target.device.ctx));
            canvas.clear(Color::TRANSPARENT);
            let mut triangle = PathBuilder::new();
            triangle.move_to(Vec2::new(32.0, 2.0));
            triangle.line_to(Vec2::new(62.0, 60.0));
            triangle.line_to(Vec2::new(2.0, 50.0));
            triangle.close();
            let triangle = triangle.build();
            let under = EPaint::fill(Color::srgb(0.2, 0.4, 0.6, 0.5));
            canvas.draw_path(&triangle, &under).unwrap();
            if clipped {
                canvas.clip_path(&triangle).unwrap();
            }
            let stop = |at| emblema::GradientStop::new(Color::srgb(at, 0.5, 0.2, 0.7), at);
            let stops = vec![stop(0.0), stop(1.0)];
            let rect = Rect::new(4.0, 4.0, 60.0, 60.0);
            match material {
                MaterialVariant::PlainImage => {
                    canvas.save_layer(Layer::opacity(0.5).with_blend(mode));
                    canvas.draw_rect(rect, &under).unwrap();
                    canvas.draw_path(&triangle, &under).unwrap();
                    canvas.restore();
                }
                MaterialVariant::Gradient => {
                    let end = Vec2::new(64.0, 0.0);
                    let paint = EPaint::linear_gradient(Vec2::ZERO, end, stops);
                    canvas
                        .draw_path(&triangle, &paint.with_blend(mode))
                        .unwrap();
                }
                _ => {
                    canvas
                        .draw_path(&triangle, &under.with_blend(mode))
                        .unwrap();
                }
            }
            let recording = canvas.finish();
            let blended = recording.passes.iter().any(|pass| {
                let mut draws = pass.batch.draws().iter();
                draws.any(|d| {
                    d.shader_blend() == Some(mode) && d.shader_variant().material == material
                })
            });
            let ctx = &mut target.device.ctx;
            let mut surface = ctx.create_surface(size, format).unwrap();
            ctx.draw(&mut surface, &recording).unwrap();
            ctx.destroy_surface(surface);
            (blended, count(&target) - before)
        };
        let mut held = 0;
        for format in [
            PixelFormat::Rgba8Unorm,
            PixelFormat::Bgra8Unorm,
            PixelFormat::Rgb10A2Unorm,
        ] {
            for clipped in [false, true] {
                // One not listed builds its own, and what copies the frame
                // from under it, at the samples of its pass: every one draws
                // with that, and it is not prepared.
                for material in [MaterialVariant::OneColor, MaterialVariant::PlainImage] {
                    let other = draw(format, clipped, material, BlendMode::Hue);
                    assert!(other.0 && other.1 > 0, "{material:?} {other:?}");
                }
                for &(material, mode) in &ahead {
                    // The blend unit has factors for `Screen` and is let.
                    let (blended, built) = draw(format, clipped, material, mode);
                    assert!(blended || mode == BlendMode::Screen, "{material:?} {mode}");
                    if blended {
                        let what = format!("{material:?} {mode} {format:?} {clipped}");
                        assert_eq!(built, 0, "{what}");
                        held += 1;
                    }
                }
            }
        }
        assert!(held >= 6 * (ahead.len() - 2), "{held}");
    }

    /// Frames of what first pages draw, with a clip and without: each builds
    /// pipelines of its own where none are built ahead, and none where they
    /// are. In a frame of each format, that of ten bits with layers of
    /// another. And those in layers build none after [`Offscreen::prepare`].
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn a_frame_after_its_pipelines_are_built_ahead_builds_none() {
        let count = |t: &Offscreen| match &t.device.ctx {
            Context::Vulkan(vk) => vk.pipeline_count(),
            #[allow(unreachable_patterns)]
            _ => 0,
        };
        let size = Extent2D::new(64, 64);
        let stops = |n: u16| -> Vec<_> {
            let at = |i| f32::from(i) / f32::from(n - 1);
            let stop = |i| emblema::GradientStop::new(Color::srgb(at(i), 0.5, 0.2, 1.0), at(i));
            (0..n).map(stop).collect()
        };
        // How many pipelines a frame of each builds: a solid color, a
        // rounded rectangle, gradients of two stops and of three, a layer, one
        // under a filter; and in a layer that starts off the dither's tile
        // those gradients, one of more stops than their shader takes, and a
        // rounded rectangle.
        let drawn = |target: &mut Offscreen, format: PixelFormat| {
            let mut built = Vec::new();
            for (clipped, what) in (0..16).map(|n| (n >= 8, n % 8)) {
                let before = count(target);
                let samples = canvas_samples(&target.device.ctx);
                let mut canvas = Canvas::new(size).with_samples(samples);
                canvas.clear(Color::TRANSPARENT);
                let rect = Rect::new(4.0, 4.0, 60.0, 60.0);
                let fill = EPaint::fill(Color::srgb(0.2, 0.4, 0.6, 0.5));
                // Those in a layer are clipped there.
                if what >= 5 {
                    canvas.save_layer(Layer::opacity(0.5));
                }
                if clipped {
                    let mut triangle = PathBuilder::new();
                    triangle.move_to(Vec2::new(32.0, 2.0));
                    triangle.line_to(Vec2::new(62.0, 60.0));
                    triangle.line_to(Vec2::new(2.0, 50.0));
                    triangle.close();
                    canvas.clip_path(&triangle.build()).unwrap();
                }
                if what == 1 {
                    canvas.draw_rrect(rect, 9.0, &fill).unwrap();
                } else if what == 2 {
                    for n in [2, 3] {
                        let end = Vec2::new(64.0, 0.0);
                        let paint = EPaint::linear_gradient(Vec2::ZERO, end, stops(n));
                        canvas.draw_rect(rect, &paint).unwrap();
                    }
                } else if what >= 5 {
                    let rect = Rect::new(5.0, 5.0, 60.0, 60.0);
                    if what == 7 {
                        canvas.draw_rrect(rect, 9.0, &fill).unwrap();
                    } else {
                        for n in if what == 5 { 2..=3 } else { 9..=9 } {
                            let end = Vec2::new(64.0, 0.0);
                            let paint = EPaint::linear_gradient(Vec2::ZERO, end, stops(n));
                            canvas.draw_rect(rect, &paint).unwrap();
                        }
                    }
                    // Beside it, so that a layer is drawn as one.
                    let corner = Rect::new(5.0, 5.0, 30.0, 30.0);
                    canvas.draw_rect(corner, &fill).unwrap();
                    canvas.restore();
                } else {
                    let layer = Layer::opacity(0.5);
                    match what {
                        3 => canvas.save_layer(layer),
                        4 => canvas
                            .save_layer(layer.with_color_filter(ColorFilter::matrix([0.2; 20]))),
                        _ => canvas.save(),
                    };
                    // Two that overlap, so that a layer is drawn as one.
                    canvas.draw_rect(rect, &fill).unwrap();
                    let corner = Rect::new(0.0, 0.0, 30.0, 30.0);
                    canvas.draw_rect(corner, &fill).unwrap();
                    canvas.restore();
                }
                let ctx = &mut target.device.ctx;
                let mut surface = ctx.create_surface(size, format).unwrap();
                ctx.draw(&mut surface, &canvas.finish()).unwrap();
                ctx.destroy_surface(surface);
                built.push(count(target) - before);
            }
            built
        };

        let mut prepared = Offscreen::new(64, 64).unwrap();
        prepared.prepare().unwrap();
        for format in [
            PixelFormat::Rgba8Unorm,
            PixelFormat::Bgra8Unorm,
            PixelFormat::Rgb10A2Unorm,
        ] {
            let built = drawn(&mut prepared, format);
            for at in (0..16).filter(|at| at % 8 >= 5) {
                assert_eq!(built[at], 0, "prepared: {format:?} {at}");
            }

            let mut cold = Offscreen::new(64, 64).unwrap();
            let built = drawn(&mut cold, format);
            for (at, built) in built.into_iter().enumerate() {
                // At one sample the rounded rectangle on the frame has built
                // what the one in a layer of its format needs.
                let had = at % 8 == 7 && format == format.intermediate();
                assert!(built > 0 || had, "{format:?} {at}");
            }

            let mut target = Offscreen::new(64, 64).unwrap();
            let steps: Vec<_> = ahead_steps(format, canvas_samples(&target.device.ctx)).collect();
            for (at, (_, step)) in steps.iter().enumerate() {
                let had = count(&target);
                assert!(target.device.build_ahead(format, at).is_some());
                let built = count(&target) - had;
                // A frame asked for meanwhile waits for the step. Gradients
                // have two, for two stops and for more: 9.8 ms at most on a
                // Raspberry Pi 5 with nothing kept, of 195 for the slowest.
                let most = match step {
                    Ahead::Masks => 4,
                    Ahead::One(shader, ..) if shader.material == MaterialVariant::Gradient => 2,
                    Ahead::One(..) => 1,
                };
                assert!((1..=most).contains(&built), "step {at} built {built}");
            }
            assert!(target.device.build_ahead(format, steps.len()).is_none());
            assert_eq!(drawn(&mut target, format), [0; 16], "{format:?}");
        }
    }

    /// A snapshot is drawn and waited for, with the uploads before it: none
    /// is left waiting for a frame, and what is let go of goes at once. As of
    /// an app that makes pictures and reads them, and draws no frame.
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn a_snapshot_takes_the_uploads_before_it() {
        let mut target = Offscreen::new(16, 16).unwrap();
        let image = Arc::new(ImageData::new(4, 4, vec![200; 4 * 4 * 4]));
        target.upload(&image).unwrap();
        assert!(target.images().recorded());
        let scene = Arc::new(Scene { ops: Vec::new() });
        for _ in 0..3 {
            let snapshot = Arc::new(ImageData::snapshot(
                4,
                4,
                TexelFormat::Rgba8,
                Snapshot::Scene(Arc::clone(&scene)),
            ));
            target
                .device
                .read_back(&snapshot, PixelFormat::Rgba8Unorm, true)
                .unwrap();
            assert!(!target.images().recorded());
        }
        let Device { ctx, images, .. } = &mut target.device;
        images.retire(ctx, 0);
        assert_eq!(images.len(), 1, "the image alone");
        let (texels, _) = images.read(ctx, &image).unwrap().finish().unwrap();
        assert!(texels.iter().all(|t| *t == 200));
    }

    /// A 16x16 snapshot of `image` on the left and a snapshot of
    /// [`half_red`] on the right.
    pub(crate) fn snapshot_with_both(image: &Arc<ImageData>) -> Arc<ImageData> {
        let snapshot = |scene| {
            Arc::new(ImageData::snapshot(
                16,
                16,
                TexelFormat::Rgba8,
                Snapshot::Scene(scene),
            ))
        };
        let inner = snapshot(scene_of(half_red()));
        snapshot(scene_of(picture(vec![
            draw_image(image, [0.0, 0.0, 8.0, 16.0]),
            draw_image(&inner, [8.0, 0.0, 16.0, 16.0]),
        ])))
    }

    pub(crate) fn is_both(texels: &[u8]) {
        assert_eq!(pixel(texels, 16, 4, 8), [200; 4], "the image");
        assert_eq!(pixel(texels, 16, 9, 8), [255, 0, 0, 255], "the snapshot");
        assert_eq!(pixel(texels, 16, 14, 8), [0; 4], "its clear half");
    }

    /// A snapshot read back is not waited for: it goes to the device with the
    /// read, in one submission. What it draws may be let go of at once, by
    /// the application and here, and the texels are its picture still.
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn a_snapshot_goes_to_the_device_with_its_read() {
        let mut target = Offscreen::new(16, 16).unwrap();
        let device = &mut target.device;
        let format = PixelFormat::Rgba8Unorm;
        // Up already, as is what the device makes once.
        let image = Arc::new(ImageData::new(4, 4, vec![200; 4 * 4 * 4]));
        let first = snapshot_with_both(&image);
        is_both(&device.read_back(&first, format, true).unwrap().0);
        let plain = || {
            Arc::new(ImageData::snapshot(
                16,
                16,
                TexelFormat::Rgba8,
                Snapshot::Scene(scene_of(picture(vec![draw_image(
                    &image,
                    [0.0, 0.0, 16.0, 16.0],
                )]))),
            ))
        };
        let one = plain();
        let before = images::submissions(&device.ctx);
        let reading = device.begin_reading(&one, format, true).unwrap();
        assert_eq!(images::submissions(&device.ctx) - before, 1);
        assert!(reading.finish().unwrap().0.iter().all(|t| *t == 200));

        let readings: Vec<_> = (0..12)
            .map(|_| {
                let image = Arc::new(ImageData::new(4, 4, vec![200; 4 * 4 * 4]));
                let snapshot = snapshot_with_both(&image);
                let reading = device.begin_reading(&snapshot, format, true).unwrap();
                drop((image, snapshot));
                device.images.retire(&mut device.ctx, 0);
                reading
            })
            .collect();
        drop((image, one, first));
        device.images.retire(&mut device.ctx, 0);
        assert_eq!(device.images.len(), 0, "each was let go of");
        for reading in readings {
            is_both(&reading.finish().unwrap().0);
        }
    }

    /// A read refused before it sent anything leaves the drawing to go: it
    /// does at once, and the snapshot is its picture to a frame and to the
    /// next read.
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn a_snapshot_whose_read_is_refused_is_drawn() {
        let mut target = Offscreen::new(16, 16).unwrap();
        let image = Arc::new(ImageData::new(4, 4, vec![200; 4 * 4 * 4]));
        let snapshot = snapshot_with_both(&image);
        let device = &mut target.device;
        device.images.refuse_next_read(false);
        let format = PixelFormat::Rgba8Unorm;
        assert!(device.read_back(&snapshot, format, true).is_err());
        let sent = images::submissions(&device.ctx);
        images::finish(&mut device.ctx).unwrap();
        assert_eq!(images::submissions(&device.ctx), sent, "nothing is left");
        is_both(&device.read_back(&snapshot, format, true).unwrap().0);
        let frame = scene_of(picture(vec![draw_image(&snapshot, [0.0, 0.0, 16.0, 16.0])]));
        is_both(&target.render(&frame).unwrap());
    }

    /// Where the drawing is lost with the read, the snapshot is drawn again
    /// and read again, once: the read is its picture, a frame's and the next
    /// read's are too, and what was in the first image is never shown.
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn a_snapshot_lost_with_its_read_is_drawn_again() {
        let mut target = Offscreen::new(16, 16).unwrap();
        let image = Arc::new(ImageData::new(4, 4, vec![200; 4 * 4 * 4]));
        let device = &mut target.device;
        let format = PixelFormat::Rgba8Unorm;
        // What each holds: the image, and the snapshot one draws.
        let one = snapshot_with_both(&image);
        is_both(&device.read_back(&one, format, true).unwrap().0);
        device.images.sweep(&mut device.ctx);
        let held = device.images.bytes();
        drop(one);
        device.images.sweep(&mut device.ctx);

        let snapshot = snapshot_with_both(&image);
        device.images.refuse_next_read(true);
        is_both(&device.read_back(&snapshot, format, true).unwrap().0);
        assert_eq!(device.images.redrawn(), 1);
        device.images.sweep(&mut device.ctx);
        assert_eq!(device.images.bytes(), held, "the first image is gone");
        is_both(&device.read_back(&snapshot, format, true).unwrap().0);
        assert_eq!(device.images.redrawn(), 1, "it is there to be read");
        let frame = scene_of(picture(vec![draw_image(&snapshot, [0.0, 0.0, 16.0, 16.0])]));
        is_both(&target.render(&frame).unwrap());

        // The read after it refused too: an error, and the picture is kept.
        let device = &mut target.device;
        let snapshot = snapshot_with_both(&image);
        device.images.refuse_next_read(true);
        device.images.refuse_next_read(false);
        assert!(device.read_back(&snapshot, format, true).is_err());
        assert_eq!(device.images.redrawn(), 2, "once more, and no more");
        is_both(&device.read_back(&snapshot, format, true).unwrap().0);
        let frame = scene_of(picture(vec![draw_image(&snapshot, [0.0, 0.0, 16.0, 16.0])]));
        is_both(&target.render(&frame).unwrap());

        // One that was drawn and waited for is only not read.
        let drawn = snapshot_with_both(&image);
        let frame = scene_of(picture(vec![draw_image(&drawn, [0.0, 0.0, 16.0, 16.0])]));
        is_both(&target.render(&frame).unwrap());
        let device = &mut target.device;
        device.images.refuse_next_read(false);
        assert!(device.read_back(&drawn, format, true).is_err());
        is_both(&device.read_back(&drawn, format, true).unwrap().0);
        assert_eq!(device.images.redrawn(), 2);
    }

    /// Where it cannot be drawn again either, the snapshot is one that could
    /// not be drawn: every read says so, a frame draws nothing for it and
    /// goes on, and it is not tried a third time.
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn a_snapshot_lost_twice_draws_nothing() {
        let mut target = Offscreen::new(16, 16).unwrap();
        let image = Arc::new(ImageData::new(4, 4, vec![200; 4 * 4 * 4]));
        let snapshot = snapshot_with_both(&image);
        let device = &mut target.device;
        device.images.refuse_next_read(true);
        device.images.refuse_redraw();
        let format = PixelFormat::Rgba8Unorm;
        for _ in 0..2 {
            assert!(device.read_back(&snapshot, format, true).is_err());
        }
        assert_eq!(device.images.redrawn(), 1);
        let frame = scene_of(picture(vec![draw_image(&snapshot, [0.0, 0.0, 16.0, 16.0])]));
        assert!(target.render(&frame).unwrap().iter().all(|t| *t == 0));
        // What it drew is as it was.
        let other = snapshot_with_both(&image);
        let device = &mut target.device;
        is_both(&device.read_back(&other, format, true).unwrap().0);
    }

    /// What an application or a producer can take back is waited for: a
    /// Flutter GPU texture, in a snapshot's own draws, and an external one.
    #[test]
    fn a_snapshot_of_a_texture_is_waited_for() {
        use fl_ui::gpu::{TextureKind, TextureRef, TextureSpec, TextureStorage};
        let image = |image| scene_of(picture(vec![draw_image(&image, [0.0, 0.0, 4.0, 4.0])]));
        let own = Arc::new(ImageData::new(4, 4, vec![200; 4 * 4 * 4]));
        assert!(only_images(&image(own)));
        let spec = TextureSpec {
            storage: TextureStorage::DevicePrivate,
            // r8g8b8a8UNormInt
            format: 4,
            width: 4,
            height: 4,
            samples: 1,
            kind: TextureKind::Texture2D,
            render_target: true,
            shader_read: true,
            mip_levels: 1,
            zeroed: false,
        };
        let texture = TextureRef::for_test(1, spec).unwrap();
        assert!(!only_images(&image(Arc::new(ImageData::of_texture(
            texture
        )))));
        assert!(!only_images(&Scene {
            ops: vec![LayerOp::AddTexture {
                dx: 0.0,
                dy: 0.0,
                width: 1.0,
                height: 1.0,
                id: 1,
                freeze: false,
                quality: 0,
            }],
        }));
    }

    /// A snapshot for a ten-bit display is drawn in eight bits, which
    /// `toByteData` reads, and keeps its alpha, which two bits would round
    /// to a third or two thirds (#228).
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn a_snapshot_for_a_ten_bit_display_keeps_its_alpha() {
        let mut target = Offscreen::new(16, 16).unwrap();
        let snapshot = Arc::new(ImageData::snapshot(
            16,
            16,
            TexelFormat::Rgba8,
            Snapshot::Scene(scene_of(picture(vec![Draw::Rect {
                ltrb: [0.0, 0.0, 8.0, 16.0],
                paint: Paint {
                    color: [1.0, 0.0, 0.0, 0.5],
                    anti_alias: false,
                    ..Paint::default()
                },
            }]))),
        ));
        let (read, layout) = target
            .device
            .read_back(&snapshot, PixelFormat::Rgb10A2Unorm, true)
            .unwrap();
        assert_eq!(layout, fl_ui::Texels::Rgba8);
        let [r, g, b, a] = pixel(&read, 16, 4, 8);
        assert!((127..=128).contains(&a) && r == a, "{:?}", [r, g, b, a]);
        assert_eq!([g, b], [0, 0]);
        assert_eq!(pixel(&read, 16, 12, 8), [0, 0, 0, 0]);
    }

    /// `Image.toByteData`'s read: a decoded image comes back as the pixels
    /// it was decoded with, from the first level of its mip chain; a
    /// snapshot no frame has drawn is drawn to be read; one that could not
    /// be drawn says so.
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn an_image_reads_back_as_it_was_uploaded_or_drawn() {
        let mut target = Offscreen::new(16, 16).unwrap();
        let format = target.format();
        let pixels: Vec<u8> = (0..8 * 4 * 4).map(|i| (i * 7 % 251) as u8).collect();
        let decoded = Arc::new(ImageData::new(8, 4, pixels.clone()));
        let (read, layout) = target.device.read_back(&decoded, format, true).unwrap();
        assert_eq!(layout, fl_ui::Texels::Rgba8);
        assert_eq!(read, pixels, "the decoded image");

        let snapshot = Arc::new(ImageData::snapshot(
            16,
            16,
            TexelFormat::Rgba8,
            Snapshot::Scene(scene_of(half_red())),
        ));
        let (read, _) = target.device.read_back(&snapshot, format, true).unwrap();
        assert_eq!(pixel(&read, 16, 4, 8), [255, 0, 0, 255]);
        assert_eq!(pixel(&read, 16, 12, 8), [0, 0, 0, 0]);

        let failed = Arc::new(ImageData::snapshot(
            4,
            4,
            TexelFormat::Rgba8,
            Snapshot::Failed("refused".into()),
        ));
        let e = target.device.read_back(&failed, format, true).unwrap_err();
        assert!(e.to_string().contains("could not be drawn"), "{e}");
    }

    /// As many as its line says, one at a time, what is in use counted.
    #[test]
    #[ignore = "needs a Vulkan driver"]
    fn the_blocks_a_run_before_had_are_made_early_and_kept() {
        use emblema::vulkan::gpu::StorageMode;
        let dir = std::env::temp_dir().join(format!("fl-raster-held-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("memory");
        let _ = std::fs::remove_file(&path);
        let kept = || {
            Some(memory::Kept {
                path: path.clone(),
                key: 7,
            })
        };
        // Nothing known, nothing held.
        let mut first = Device::new(64, 48, kept()).unwrap();
        assert!(!first.blocks_due());
        first.hold_blocks();
        assert_eq!(first.held, (HeldBlocks::default(), Duration::ZERO));
        first.save_memory(true);
        first.clear();
        drop(first);
        let samples = requested_samples().unwrap_or(CANVAS_SAMPLES);
        let line = |blocks: &str| {
            let key = memory::key_at_samples(7, samples);
            std::fs::write(&path, format!("{key:016x} 64 48 9 0 0 {blocks}\n")).unwrap();
        };
        line("3 2");
        let mut second = Device::new(64, 48, kept()).unwrap();
        let three = HeldBlocks { device: 3, host: 2 };
        // One with something in it counts, and is not made again. The host's
        // first: where the device has one kind of memory the texture goes
        // into that block too, and a step counts it for either kind.
        let Context::Vulkan(vulkan) = &mut second.ctx;
        let bytes = vulkan
            .gpu_create_buffer(StorageMode::HostVisible, 1 << 16)
            .unwrap();
        let texture = Arc::new(ImageData::new(64, 64, vec![255; 64 * 64 * 4]));
        second.upload(&texture).unwrap();
        second.finish_uploads();
        let used = second.ctx.memory_blocks_used_peak().unwrap();
        assert!(used.host > 0, "{used:?}");
        let all = |blocks: Option<HeldBlocks>| blocks.map_or(0, |b| b.device + b.host);
        // One at a time, where those in use are of either kind, or of both
        // as where the device has one kind of memory, and none are missed.
        let mut there = all(second.ctx.memory_blocks());
        assert!(there < 5);
        while second.blocks_due() {
            second.hold_blocks();
            let now = all(second.ctx.memory_blocks());
            assert!(now <= there + 1, "{} made in one call", now - there);
            there = now;
        }
        assert_eq!(there, 5);
        // What was held and not used is not what it is said to have used:
        // the line comes down by one, and stays at one more than was used.
        assert_eq!(memory::blocks(&second.ctx), used);
        let Context::Vulkan(vulkan) = &mut second.ctx;
        vulkan.gpu_destroy_buffer(bytes);
        second.save_memory(true);
        let next = Device::new(64, 48, kept()).unwrap();
        let fewer = HeldBlocks { device: 2, host: 2 };
        assert_eq!(next.to_hold, fewer);
        drop(next);
        line("3 2");
        second.clear();
        drop(second);
        let mut second = Device::new(64, 48, kept()).unwrap();
        // None before the first frame, then one at a time, then the rest.
        assert_eq!(second.held.0, HeldBlocks::default());
        for (device, host) in [(1, 0), (2, 0), (3, 0), (3, 1), (3, 2)] {
            assert!(second.blocks_due());
            second.hold_blocks();
            assert_eq!(second.held.0, HeldBlocks { device, host });
        }
        second.hold_blocks();
        assert_eq!(second.held.0, three);
        assert!(!second.blocks_due());
        assert!(second.held.1 > Duration::ZERO);
        assert_eq!(second.ctx.memory_blocks(), Some(three));
        // Memory being short, they are let go of.
        second.trim(true);
        second.hold_blocks();
        assert_eq!(second.ctx.memory_blocks(), Some(HeldBlocks::default()));
        second.clear();
        drop(second);
        // At another size the app is not known.
        let mut other = Device::new(65, 48, kept()).unwrap();
        assert!(!other.blocks_due());
        other.clear();
        drop(other);
        // Nor is a line that does not read.
        line("3 x");
        let mut bad = Device::new(64, 48, kept()).unwrap();
        assert!(!bad.blocks_due());
        bad.clear();
        drop(bad);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The raster thread holds them with no scene to draw after the first,
    /// and lets go of them when memory is short.
    #[test]
    #[ignore = "needs a Vulkan driver"]
    fn the_raster_thread_holds_an_app_s_blocks_once_idle() {
        let run = |trim: bool| {
            let raster = RasterThread::spawn_with(
                || {
                    let mut target = Offscreen::new(64, 48)?;
                    target.device.to_hold = HeldBlocks { device: 5, host: 1 };
                    Ok(target)
                },
                None,
            )
            .unwrap();
            assert!(raster.submit(Arc::new(Scene::default())));
            raster.wait_drawn();
            std::thread::sleep(PASS_BUFFERS_IDLE * 10);
            if trim {
                raster.trimmer()();
            }
            let done = raster.finish();
            assert_eq!(done.error, None);
            done
        };
        let done = run(false);
        assert_eq!(done.blocks_held, (5, 1));
        // The one frame used fewer, and that is what is kept of it.
        let (device, host) = done.blocks_peak;
        assert!(device + host < 6, "{device}+{host} blocks");
        assert_eq!(run(true).blocks_held, (0, 0));
    }

    /// The pass's buffers made while the app is idle are the ones its frames
    /// draw with: a frame that clips and antialiases, as a Material app's
    /// hover does, makes none of its own. Made at one sample, as a pass of
    /// a clip alone is, they would not be, and the frame would make two.
    /// At `FL_CANVAS_SAMPLES=1` there is only the stencil buffer to make.
    #[test]
    #[ignore = "app lane: needs a Vulkan driver"]
    fn a_frame_draws_with_the_pass_s_buffers_made_ahead() {
        let mut target = Offscreen::new(64, 48).unwrap();
        let kept = |target: &Offscreen| match &target.device.ctx {
            Context::Vulkan(vk) => vk.pass_buffers_kept(),
            #[allow(unreachable_patterns)]
            _ => unreachable!("an offscreen target is Vulkan's"),
        };
        let format = target.format();
        assert!(target.device.make_pass_buffers(format).is_some());
        // At one sample (`FL_CANVAS_SAMPLES=1`) a pass has no multisample
        // buffer, only the stencil buffer.
        let made = if canvas_samples(&target.device.ctx) > 1 {
            2
        } else {
            1
        };
        assert_eq!(kept(&target), made, "the pass's buffers made ahead");

        let mut path = fl_ui::Path::default();
        path.move_to([4.0, 4.0]);
        path.line_to([60.0, 8.0]);
        path.line_to([8.0, 44.0]);
        path.close();
        let scene = Scene {
            ops: vec![LayerOp::AddPicture {
                dx: 0.0,
                dy: 0.0,
                picture: picture(vec![
                    Draw::ClipRRect {
                        rrect: rr([2.0, 2.0, 62.0, 46.0], [[8.0, 8.0]; 4]),
                        anti_alias: true,
                    },
                    Draw::Path {
                        path: Arc::new(path),
                        paint: Paint::default(),
                    },
                ]),
            }],
        };
        let pixels = target.render(&scene).unwrap();
        assert!(pixels.chunks(4).any(|p| p[3] > 0), "nothing drawn");
        assert_eq!(kept(&target), made, "the frame made buffers of its own");
    }

    /// What crosses from the UI thread to the raster thread is only scenes
    /// and frames; they must be able to (brief M2 §5).
    #[test]
    fn scenes_and_frames_cross_threads() {
        fn crosses<T: Send + Sync>() {}
        crosses::<Scene>();
        crosses::<Picture>();
        crosses::<fl_ui::Frame>();
        crosses::<RasterThread>();
    }
}
