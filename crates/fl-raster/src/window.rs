//! A window as the raster thread's target (#191): emblema's Vulkan
//! swapchain on a window the platform made.
//!
//! Nothing here names a window system: the window is its two
//! `raw-window-handle` handles, which emblema makes a Vulkan surface of, or
//! on macOS the `CAMetalLayer` its content is (#192).
//!
//! A frame is drawn straight into the swapchain's image, as a display's is
//! into its ring's buffer, and not waited for: the next is recorded while
//! the device draws it. An image an application has let go of is destroyed
//! once the frames that may draw it have finished, which the swapchain says
//! by the number it gave each ([`crate::images::GpuImages::submitted`]).
//!
//! The swapchain is the size of the window's client area: before each frame
//! it is compared with the area the platform says the window has, and made
//! again if it differs, which some drivers do not report. The view is the
//! window's too once the platform has told the application its new size; a
//! scene laid out before that is drawn at the window's top left, over black
//! where the window is larger and cut off where it is smaller, until the
//! next.
//!
//! A frame of a moment the window has no area, minimized, is recorded and
//! not drawn, whether the platform said so first or the driver did.

use std::time::Instant;

use emblema::Error;

use emblema::present::PresentTarget;
use emblema::vulkan::{VulkanContext, VulkanTexture};
use emblema::wsi::{
    create_window_surface, destroy_surface, swapchain_extent, PresentMode, SwapchainOptions,
    SwapchainTarget,
};
use emblema::{BlendMode, Canvas, Color, Context, Extent2D, Image, Paint, PixelFormat, Rect};
use fl_ui::Scene;

pub use raw_window_handle::{RawDisplayHandle, RawWindowHandle};

use crate::builds;
use crate::damage::Damage;
use crate::repaint::Repaint;
use crate::{canvas_of, patiently, Device, Offscreen, RasterError, Target};

/// What the platform says of its window's client area: its size in
/// physical pixels, or `None` while it has none to draw to (minimized).
type Client = Box<dyn Fn() -> Option<(u32, u32)> + Send>;

/// What is to be done once a first frame is presented.
type Shown = Box<dyn FnOnce() + Send>;

/// A window to draw to, as the platform that made it names it.
pub struct Handles {
    on: On,
    client: Client,
    shown: Option<Shown>,
}

/// What the surface is made on.
enum On {
    Window(RawDisplayHandle, RawWindowHandle),
    /// A `CAMetalLayer`.
    #[cfg(target_os = "macos")]
    Layer(std::ptr::NonNull<std::ffi::c_void>),
}

// SAFETY: the raster thread hands the handles to the driver, once, to make
// a surface on the window. A Win32 window, and a Wayland or an X11 one, may
// be named so from any thread; an AppKit or a UIKit view may not, since
// making a surface on one changes its layer, which only the main thread
// may, so `Window::new` refuses those, and takes the layer itself, which
// Metal draws to from any thread. The caller of `Handles::new` or
// `Handles::metal_layer` answers for what is named.
unsafe impl Send for Handles {}

impl Handles {
    /// `client` says, when asked before a frame, the window's client area
    /// in physical pixels, or `None` while it has nothing to draw to:
    /// minimized, when a swapchain on it has no size. A frame of such a
    /// moment is not drawn. The swapchain follows the area it
    /// says.
    ///
    /// # Safety
    ///
    /// The handles must name a live window, which must stay so until the
    /// raster thread given this has finished ([`crate::RasterThread::finish`]
    /// or its drop): the driver reads the window through them.
    pub unsafe fn new(
        display: RawDisplayHandle,
        window: RawWindowHandle,
        client: impl Fn() -> Option<(u32, u32)> + Send + 'static,
    ) -> Handles {
        Handles {
            on: On::Window(display, window),
            client: Box::new(client),
            shown: None,
        }
    }

    /// `shown` is called on the raster thread once the window's first frame
    /// has been presented.
    #[must_use]
    pub fn when_shown(mut self, shown: impl FnOnce() + Send + 'static) -> Handles {
        self.shown = Some(Box::new(shown));
        self
    }

    /// A window by the `CAMetalLayer` its content is, `client` being as in
    /// [`Handles::new`]. The layer is the platform's to make and to lay out,
    /// on the main thread; the raster thread only draws to it.
    ///
    /// # Safety
    ///
    /// `layer` must be a live `CAMetalLayer`, and stay so until the raster
    /// thread given this has finished, as a window must for
    /// [`Handles::new`].
    #[cfg(target_os = "macos")]
    pub unsafe fn metal_layer(
        layer: std::ptr::NonNull<std::ffi::c_void>,
        client: impl Fn() -> Option<(u32, u32)> + Send + 'static,
    ) -> Handles {
        Handles {
            on: On::Layer(layer),
            client: Box::new(client),
            shown: None,
        }
    }
}

/// The raster thread's device with a window for its target.
pub(crate) struct Window {
    /// The device. Its texture is a test's alone, to see what a window
    /// that is never shown would draw.
    offscreen: Offscreen,
    surface: Option<ash::vk::SurfaceKHR>,
    /// Whether the surface takes its images as opaque, whatever their alpha.
    opaque: bool,
    /// The swapchain's format, kept while there is none.
    format: PixelFormat,
    mode: PresentMode,
    /// `None` until one can be made: while the window has no area, and
    /// after a frame that could not be shown.
    target: Option<SwapchainTarget>,
    client: Client,
    shown: Option<Shown>,
    /// Frames in a row that could not be shown, the window having an area.
    unshown: u32,
    /// [`crate::Rastered::unshown`].
    unshown_all: u64,
    /// Frames presented, each shown.
    presented: u64,
    /// The window's size when the last frame was presented; `None` where the
    /// last one was not.
    showing: Option<(u32, u32)>,
    /// For a frame to draw only what has changed of the one its image holds,
    /// where that is on ([`Repaint::on`]): the swapchain then keeps their
    /// contents.
    repaint: Repaint,
}

/// Frames in a row a window may fail to show, its swapchain made again
/// after each, before the run is told: one going out of date twice during
/// a resize is passing, every frame failing is not.
const UNSHOWN_LIMIT: u32 = 8;

/// Whether `e` is the driver saying the window has nothing to draw to.
fn no_area(e: &Error) -> bool {
    matches!(e, Error::Unsupported(why) if why.contains("no area"))
}

fn vulkan(ctx: &mut Context) -> Result<&mut emblema::vulkan::VulkanContext, RasterError> {
    match ctx {
        Context::Vulkan(vk) => Ok(vk),
        #[allow(unreachable_patterns)]
        _ => Err(RasterError::Unsupported("a window without Vulkan".into())),
    }
}

/// A swapchain of `size` on `surface`. With `parts`, for frames of which only
/// what changed may be drawn: its images keep what was drawn in them, asked
/// for as it is made, since asked for after it is made again, 28 ms on a
/// Raspberry Pi 5. And those frames go without the buffers of a whole one,
/// which made again hold it up, 18 to 24 ms there.
fn swapchain(
    vk: &mut VulkanContext,
    surface: ash::vk::SurfaceKHR,
    size: Extent2D,
    mode: PresentMode,
    parts: bool,
) -> Result<SwapchainTarget, Error> {
    let options = SwapchainOptions::new().keep_contents(parts);
    let mut target = SwapchainTarget::with_options(vk, surface, size, mode, options)?;
    target.set_keep_pass_buffers(vk, parts);
    Ok(target)
}

impl Window {
    /// A view of `width` by `height` physical pixels, shown in the window.
    pub(crate) fn new(
        handles: Handles,
        width: u32,
        height: u32,
        pipelines: Option<std::path::PathBuf>,
        memory: Option<crate::memory::Kept>,
    ) -> Result<Window, RasterError> {
        if matches!(
            handles.on,
            On::Window(_, RawWindowHandle::AppKit(_) | RawWindowHandle::UiKit(_))
        ) {
            return Err(RasterError::Unsupported(
                "a window target on an AppKit or UIKit view: its surface is made on the raster thread, and a view's layer is the main thread's; name the layer instead".into(),
            ));
        }
        // The driver asks the system for the window's size on the thread
        // that makes and remakes the swapchain, this one, and a thread not
        // aware of each display's scale is told a size divided by it.
        #[cfg(windows)]
        aware_of_each_display_s_scale();
        // Where it has been held to whole frames on more than one device.
        let repaint = matches!(
            handles.on,
            On::Window(RawDisplayHandle::Wayland(_), RawWindowHandle::Wayland(_))
        );
        let mut device = Device::new(width, height, memory)?;
        device.width = width;
        device.height = height;
        if let Some(path) = pipelines {
            device.keep_pipelines(path);
        }
        // From here the device is let go by `Offscreen`'s drop, and the
        // swapchain and its surface by this one's, before it.
        let mut window = Window {
            offscreen: Offscreen {
                device,
                surface: None,
                _raster_thread: std::marker::PhantomData,
            },
            surface: None,
            opaque: true,
            format: PixelFormat::Bgra8Unorm,
            mode: present_mode(&handles.on),
            target: None,
            client: handles.client,
            shown: handles.shown,
            unshown: 0,
            unshown_all: 0,
            presented: 0,
            showing: None,
            repaint: Repaint::asked(repaint),
        };
        let vk = vulkan(&mut window.offscreen.device.ctx)?;
        let surface = match handles.on {
            // SAFETY: the handles name a live window, which outlives this:
            // `Handles::new`'s caller's to keep.
            On::Window(display, window) => unsafe { create_window_surface(vk, display, window) },
            // SAFETY: the layer is live and outlives this:
            // `Handles::metal_layer`'s caller's to keep.
            #[cfg(target_os = "macos")]
            On::Layer(layer) => unsafe { emblema::wsi::create_metal_surface(vk, layer) },
        }
        .map_err(|e| RasterError::Unsupported(format!("no Vulkan surface on the window: {e}")))?;
        window.surface = Some(surface);
        window.opaque = takes_opaque(vk, surface);
        // None while the window has no area, opened minimized: the first
        // frame after it has one makes it. Any other failure is the run's.
        if let Some((w, h)) = (window.client)() {
            let size = Extent2D::new(w, h);
            let parts = window.repaint.on;
            window.target = match swapchain(vk, surface, size, window.mode, parts) {
                Ok(target) => {
                    window.format = target.format();
                    Some(target)
                }
                Err(e) if no_area(&e) => None,
                Err(e) => {
                    return Err(RasterError::Unsupported(format!(
                        "no swapchain on the window: {e}"
                    )))
                }
            };
        }
        Ok(window)
    }

    /// The swapchain let go, after a frame that could not be shown, which
    /// it may hold acquired, refusing every frame after it: the next frame
    /// makes another.
    fn remake(&mut self) {
        let Device { ctx, images, .. } = &mut self.offscreen.device;
        let Some(old) = self.target.take() else {
            return;
        };
        if let Ok(vk) = vulkan(ctx) {
            let finished = old.wait_for_serial(vk, old.last_serial()).is_ok();
            // Waits for its frames, and the queue, itself.
            old.destroy(vk);
            // The next numbers its frames from 1, and holds none of these.
            images.new_ring(ctx, finished);
            self.repaint.shown.clear();
        }
    }

    /// The newest frame known to have finished, asked without waiting.
    fn finished(&self) -> Result<u64, Error> {
        match (&self.target, &self.offscreen.device.ctx) {
            (Some(target), Context::Vulkan(vk)) => match target.completed_serial(vk) {
                Ok(serial) => Ok(serial.get()),
                Err(Error::DeviceLost) => Err(Error::DeviceLost),
                // Nothing is known to have finished: what waits is held.
                Err(_) => Ok(0),
            },
            // No swapchain, no frame being drawn.
            _ => Ok(0),
        }
    }

    /// `scene`, drawn into the swapchain's next image and presented.
    /// Recorded alone, while the window has no area.
    ///
    /// A frame that cannot be shown is not the run's failure, unless the
    /// device is lost or has stopped, or [`UNSHOWN_LIMIT`] fail in a row:
    /// the swapchain, which may hold the frame's image acquired, is let go,
    /// and the next frame makes another, as it does after the window had no
    /// area. One that cannot be drawn is.
    fn frame(&mut self, scene: &Scene) -> Result<(), RasterError> {
        self.showing = None;
        let before = self.presented;
        let Some(client) = (self.client)() else {
            return self.unseen(scene);
        };
        let (recorded, failed) = match self.acquire(client) {
            Ok(()) => {
                if let Err(e) = self.render(scene) {
                    // The image stays acquired otherwise, and the next
                    // frame's would be refused. Not after a wait that was
                    // given up on: letting the swapchain go waits for the
                    // same frames, and for as long as it takes.
                    if !matches!(e, RasterError::Emblema(Error::Timeout { .. })) {
                        self.remake();
                    }
                    return Err(e);
                }
                (true, self.present().err())
            }
            Err(e) => (false, Some(e)),
        };
        match failed {
            None => {
                self.unshown = 0;
                self.showing = (self.presented > before).then_some(client);
                // A swapchain out of date takes a frame and shows none.
                if self.shown.is_some()
                    && self
                        .target
                        .as_ref()
                        .is_some_and(|t| t.presented_frames() > 0)
                {
                    if let Some(shown) = self.shown.take() {
                        shown();
                    }
                }
                Ok(())
            }
            // A wait for the device given up on, as it has stopped or the
            // run is to end, is the loop's to tell, as a display's is.
            Some(e @ (Error::DeviceLost | Error::Timeout { .. })) => Err(e.into()),
            Some(e) => {
                self.remake();
                if !recorded {
                    if let Err(unseen) = self.unseen(scene) {
                        eprintln!("fl-raster: a frame was not shown in the window: {e}");
                        return Err(unseen);
                    }
                }
                // The window has no area after all: minimized since it was
                // asked, which the driver saw first.
                if no_area(&e) || (self.client)().is_none() {
                    return Ok(());
                }
                self.unshown += 1;
                self.unshown_all += 1;
                if self.unshown >= UNSHOWN_LIMIT {
                    return Err(e.into());
                }
                // Said when it starts, not for each frame after.
                if self.unshown == 1 {
                    eprintln!("fl-raster: a frame was not shown in the window: {e}");
                }
                Ok(())
            }
        }
    }

    /// The image the next frame is drawn into, of a swapchain of `client`'s
    /// size, and the device told its size.
    ///
    /// Before the frame is recorded, which is for that size and format: the
    /// swapchain may be made again here, and a surface may say its own size.
    fn acquire(&mut self, client: (u32, u32)) -> Result<(), Error> {
        let device = &mut self.offscreen.device;
        let vk = match &mut device.ctx {
            Context::Vulkan(vk) => vk,
            #[allow(unreachable_patterns)]
            _ => return Err(Error::Unsupported("a window without Vulkan")),
        };
        let client = Extent2D::new(client.0, client.1);
        if self.target.is_none() {
            // Let go after a frame that could not be shown, or never made,
            // the window having had no area.
            let surface = self
                .surface
                .ok_or(Error::Unsupported("a destroyed target"))?;
            let parts = self.repaint.on;
            self.target = Some(swapchain(vk, surface, client, self.mode, parts)?);
        }
        let target = self
            .target
            .as_mut()
            .ok_or(Error::Unsupported("a destroyed target"))?;
        let behind = device.gpu.unfinished();
        // Not where the surface would give the same size again, as one whose
        // limit the window has outgrown: made again, the swapchain waits for
        // every frame being drawn.
        if target.extent() != client
            && self
                .surface
                .and_then(|on| capabilities(vk, on))
                .is_none_or(|says| swapchain_extent(vk, &says, client) != target.extent())
        {
            // Which it does for five seconds at a time, the application's
            // passes included: they share the queue.
            patiently(behind, || target.reconfigure(vk, client))?;
        }
        let begun = Instant::now();
        // Waits for an image, which the presentation engine gives at the
        // display's rate, and for the frame before the last to be drawn:
        // what paces the thread. An image that does not come while a frame
        // is being drawn may be that frame's, and is waited for as it is;
        // with none being drawn the window system is holding them all. A
        // swapchain out of date is made again here, which waits for the
        // application's passes too: and once more where there were any, as
        // the last may have finished since the wait ran out.
        let mut were = behind > 0;
        patiently(behind, || {
            let acquired = target.acquire(vk).map(drop);
            match acquired {
                Err(Error::Timeout { .. }) => {
                    let are = drawing(target, vk) || device.gpu.keeps_the_device(vk);
                    Err(late(std::mem::replace(&mut were, are) || are))
                }
                acquired => acquired,
            }
        })?;
        device.stages.wait.add(begun);
        self.format = target.format();
        let size = (target.extent().width, target.extent().height);
        if size != (device.width, device.height) {
            // What the device's memory is kept by is the size it was made at
            // ([`crate::memory`]): what was needed at that size is kept at
            // the first resize, before anything is made at the new one, and
            // nothing after, which would be another size's.
            device.save_memory(false);
            device.memory = None;
            // Nor is more held for that size than is already.
            device.to_hold = device.held.0;
            (device.width, device.height) = size;
        }
        Ok(())
    }

    /// Draws `scene` into the image acquired, and does not wait for it.
    fn render(&mut self, scene: &Scene) -> Result<(), RasterError> {
        let finished = self.finished()?;
        let Device {
            ctx,
            images,
            glyphs,
            gpu,
            width,
            height,
            stages,
            clipped,
            ..
        } = &mut self.offscreen.device;
        let target = self
            .target
            .as_mut()
            .ok_or_else(|| RasterError::Unsupported("a destroyed target".into()))?;
        let begun = Instant::now();
        let behind = gpu.unfinished();
        let size = (*width, *height);
        let only = if self.repaint.small(size) {
            self.repaint.of(scene, target.buffer_age(), size)
        } else {
            None
        };
        let (mut canvas, slots) = canvas_of(
            ctx,
            images,
            glyphs,
            gpu,
            (*width, *height),
            self.format,
            false,
            scene,
            finished,
            only,
            &mut |ctx| Ok(settled(target, ctx, behind)?),
        )?;
        if !self.opaque {
            over_black(&mut canvas, only, size)?;
        }
        let recording = canvas.finish();
        Device::note_clip(clipped, &recording, crate::canvas_samples(ctx));
        stages.record.add(begun);
        let textures = slots
            .table
            .iter()
            .map(|image| match image {
                Image::Vulkan(texture) => Ok(texture),
                #[allow(unreachable_patterns)]
                _ => Err(RasterError::Unsupported(
                    "an image of another backend".into(),
                )),
            })
            .collect::<Result<Vec<&VulkanTexture>, RasterError>>()?;
        let begun = Instant::now();
        builds::missing(ctx, self.format, &recording);
        target.submit_recording(vulkan(ctx)?, &recording, &textures)?;
        drop(textures);
        drop(slots);
        // What the cache holds now, this frame may draw.
        images.submitted(target.last_serial().get());
        images.free_finished(ctx, finished);
        stages.draw.add(begun);
        if let Some(only) = only {
            self.repaint.frames += 1;
            if self.repaint.check {
                let got = vulkan(ctx)?.read_texture(target.acquired_image()?)?;
                let target = &*target;
                let opaque = self.opaque;
                self.repaint.hold(
                    &mut self.offscreen.device,
                    self.format,
                    &got,
                    scene,
                    only,
                    &mut |ctx| Ok(settled(target, ctx, behind)?),
                    |canvas| {
                        if !opaque {
                            over_black(canvas, None, size)?;
                        }
                        Ok(())
                    },
                )?;
            }
        }
        Ok(())
    }

    /// Presents the image [`Window::render`] drew into: the window system
    /// waits for its drawing, and this thread does not.
    fn present(&mut self) -> Result<(), Error> {
        let Device { ctx, stages, .. } = &mut self.offscreen.device;
        let (Some(target), Context::Vulkan(vk)) = (self.target.as_mut(), ctx) else {
            return Err(Error::Unsupported("a destroyed target"));
        };
        let before = target.presented_frames();
        let begun = Instant::now();
        target.present(vk)?;
        // A swapchain out of date takes a frame and shows none.
        if target.presented_frames() > before {
            self.presented += 1;
            self.repaint.presented(Instant::now());
        }
        stages.show.add(begun);
        Ok(())
    }

    /// A frame nobody sees: recorded for what that does besides, taking in
    /// external textures' new frames and letting go of images the
    /// application has, and not drawn.
    fn unseen(&mut self, scene: &Scene) -> Result<(), RasterError> {
        let finished = self.finished()?;
        let Offscreen {
            device, surface, ..
        } = &mut self.offscreen;
        let Device {
            ctx,
            images,
            glyphs,
            gpu,
            width,
            height,
            clipped,
            ..
        } = device;
        let behind = gpu.unfinished();
        let target = self.target.as_ref();
        let format = surface
            .as_ref()
            .map_or(self.format, |_| PixelFormat::Rgba8Unorm);
        let (mut canvas, slots) = canvas_of(
            ctx,
            images,
            glyphs,
            gpu,
            (*width, *height),
            format,
            false,
            scene,
            finished,
            None,
            &mut |ctx| match target {
                Some(target) => Ok(settled(target, ctx, behind)?),
                None => Ok(()),
            },
        )?;
        if let Some(texture) = surface {
            if !self.opaque {
                over_black(&mut canvas, None, (*width, *height))?;
            }
            let recording = canvas.finish();
            Device::note_clip(clipped, &recording, crate::canvas_samples(ctx));
            builds::missing(ctx, format, &recording);
            ctx.draw_with_images(texture, &recording, &slots.table)?;
        }
        drop(slots);
        // No frame is submitted to take them, and none may be for long.
        images.finish(ctx)?;
        images.free_finished(ctx, finished);
        Ok(())
    }
}

/// Puts what `canvas` has drawn over black: a surface that does not take its
/// images as opaque shows what is behind the window through what the scene
/// leaves clear. With `only`, there alone: the rest is so already.
fn over_black(
    canvas: &mut Canvas,
    only: Option<[u32; 4]>,
    (width, height): (u32, u32),
) -> Result<(), Error> {
    let [l, t, r, b] = only.unwrap_or([0, 0, width, height]).map(|v| v as f32);
    let whole = Rect::new(l, t, r, b);
    let black = Paint::fill(Color::rgba8(0, 0, 0, 255)).with_blend(BlendMode::DstOver);
    canvas.draw_rect(whole, &black)?;
    Ok(())
}

/// What a wait for an image that ran out is: one for the device, while it is
/// `drawing`, to be waited on as that is ([`patiently`]); and otherwise the
/// window system's, which holds them all, as it may a window nothing of
/// which is seen. That frame is not shown, and the run goes on.
fn late(drawing: bool) -> Error {
    if drawing {
        Error::Timeout {
            what: "a window's image, with a frame being drawn",
        }
    } else {
        Error::Backend {
            backend: "vulkan",
            detail: "the window system gave no image to draw into".into(),
        }
    }
}

/// Whether the device is still drawing a frame `target` was given.
fn drawing(target: &SwapchainTarget, vk: &VulkanContext) -> bool {
    target
        .completed_serial(vk)
        .is_ok_and(|done| done < target.last_serial())
}

/// Waits for every frame `target` has been given.
fn settled(target: &SwapchainTarget, ctx: &Context, behind: usize) -> Result<(), Error> {
    match ctx {
        Context::Vulkan(vk) => {
            patiently(behind, || target.wait_for_serial(vk, target.last_serial()))
        }
        #[allow(unreachable_patterns)]
        _ => Err(Error::Unsupported("a window without Vulkan")),
    }
}

/// Whether `surface` offers to take its images as opaque, which emblema
/// then asks of it.
fn takes_opaque(vk: &VulkanContext, surface: ash::vk::SurfaceKHR) -> bool {
    capabilities(vk, surface).is_some_and(|says| {
        says.supported_composite_alpha
            .contains(ash::vk::CompositeAlphaFlagsKHR::OPAQUE)
    })
}

/// What `surface` says of itself now; `None` where the driver cannot say.
fn capabilities(
    vk: &VulkanContext,
    surface: ash::vk::SurfaceKHR,
) -> Option<ash::vk::SurfaceCapabilitiesKHR> {
    let loader = ash::khr::surface::Instance::new(vk.raw_entry(), vk.raw_instance());
    // SAFETY: the surface was made of this context's instance, with the
    // extension the loader is of, and lives.
    unsafe { loader.get_physical_device_surface_capabilities(vk.raw_physical_device(), surface) }
        .ok()
}

/// How a window's frames are shown: first in, first out, each at the
/// display's next refresh and none dropped, as a display's ring shows them.
///
/// Not a Wayland one's. A compositor takes no frame of a window nothing of
/// which is shown, behind another or on another workspace, and few say so:
/// the raster thread would wait for an image until it is seen again, with
/// everything the application asks of it. There the newest frame is shown
/// at each refresh, where the driver can. Frames are begun at the
/// display's blanks all the same.
fn present_mode(on: &On) -> PresentMode {
    match on {
        On::Window(RawDisplayHandle::Wayland(_), _) => PresentMode::Mailbox,
        _ => PresentMode::Fifo,
    }
}

/// This thread told each display's own scale, where the system can: the
/// raster thread's, which makes the swapchain. Windows 10 1607 on; looked
/// up, not imported, so a system without it still starts the process.
#[cfg(windows)]
fn aware_of_each_display_s_scale() {
    type SetThreadDpiAwarenessContext = unsafe extern "system" fn(isize) -> isize;
    /// `((DPI_AWARENESS_CONTEXT)-4)`.
    const PER_MONITOR_AWARE_V2: isize = -4;
    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleW(name: *const u16) -> isize;
        fn GetProcAddress(
            module: isize,
            name: *const std::ffi::c_char,
        ) -> Option<SetThreadDpiAwarenessContext>;
    }
    let user32: Vec<u16> = "user32.dll\0".encode_utf16().collect();
    // SAFETY: the name is NUL-terminated. user32 is loaded where a window
    // is; where it is not, nothing is looked for.
    let module = unsafe { GetModuleHandleW(user32.as_ptr()) };
    if module == 0 {
        return;
    }
    // SAFETY: the module is user32 and the name NUL-terminated; the
    // function of that name has the type it is taken as.
    if let Some(set) = unsafe { GetProcAddress(module, c"SetThreadDpiAwarenessContext".as_ptr()) } {
        // SAFETY: the context is one of the system's constants.
        unsafe { set(PER_MONITOR_AWARE_V2) };
    }
}

#[cfg(test)]
impl Window {
    /// Minimized for good, and so with no surface: frames are recorded as
    /// in any window, and drawn into `offscreen`'s texture to be looked at.
    pub(crate) fn minimized(offscreen: Offscreen) -> Window {
        Window {
            offscreen,
            surface: None,
            opaque: true,
            format: PixelFormat::Bgra8Unorm,
            mode: PresentMode::Fifo,
            target: None,
            client: Box::new(|| None),
            shown: None,
            unshown: 0,
            unshown_all: 0,
            presented: 0,
            showing: None,
            repaint: Repaint::default(),
        }
    }

    /// Whether the surface is to be one that takes its images as opaque.
    pub(crate) fn take_as_opaque(&mut self, opaque: bool) {
        self.opaque = opaque;
    }

    /// The texture the last frame was drawn into.
    pub(crate) fn offscreen(&mut self) -> &mut Offscreen {
        &mut self.offscreen
    }
}

impl Target for Window {
    fn retire_finished(&mut self) -> usize {
        match (&mut self.target, &mut self.offscreen.device.ctx) {
            (Some(target), Context::Vulkan(vk)) => target.retire_finished_frames(vk),
            #[allow(unreachable_patterns)]
            _ => 0,
        }
    }

    fn draw(&mut self, scene: &Scene) -> Result<Option<Vec<u8>>, RasterError> {
        self.frame(scene)?;
        Ok(None)
    }

    fn device(&mut self) -> &mut Device {
        &mut self.offscreen.device
    }

    fn format(&self) -> PixelFormat {
        self.format
    }

    fn settle(&mut self) -> bool {
        let Device { ctx, gpu, .. } = &self.offscreen.device;
        let Some(target) = &self.target else {
            return true;
        };
        // A wait that fails is the next frame's to report. A loss is the
        // context's by then.
        settled(target, ctx, gpu.unfinished()).is_ok()
    }

    fn is_watched(&self) -> bool {
        true
    }

    /// Uncovered, or back from minimized, a window has to be drawn again.
    fn loses_its_frame(&self) -> bool {
        true
    }

    fn unshown(&self) -> u64 {
        self.unshown_all
    }

    /// Not once the window is of another size, or has no area: the frame is
    /// drawn, at the size it has.
    fn still_shows(&self) -> bool {
        self.target.is_some() && self.showing.is_some() && self.showing == (self.client)()
    }

    fn presented(&self) -> Option<u64> {
        Some(self.presented)
    }

    fn repaints(&self) -> bool {
        self.repaint.on
    }

    fn changed(&mut self, damage: Damage) {
        self.repaint.changed(damage, Instant::now());
    }

    fn compares(&mut self) -> bool {
        self.repaint.compares(Instant::now())
    }

    fn compared(&mut self, damage: Damage) {
        let Device { width, height, .. } = self.offscreen.device;
        self.repaint
            .compared(damage, (width, height), Instant::now());
    }

    fn repainted(&self) -> (u64, u64) {
        (self.repaint.frames, self.repaint.wrong)
    }
}

impl Drop for Window {
    /// The swapchain, which waits for its frames, then its surface, then
    /// with `Offscreen` the images and the device: each before what it was
    /// made on.
    fn drop(&mut self) {
        let Ok(vk) = vulkan(&mut self.offscreen.device.ctx) else {
            return;
        };
        if let Some(target) = self.target.take() {
            target.destroy(vk);
        }
        if let Some(surface) = self.surface.take() {
            // SAFETY: the swapchain made on it is destroyed, above.
            unsafe { destroy_surface(vk, surface) };
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use super::{late, vulkan, SwapchainTarget, Window};
    use crate::{waits_alone, Offscreen};
    use ash::vk;
    use emblema::present::PresentTarget as _;
    use emblema::{Error, Extent2D, PixelFormat};
    use fl_ui::gpu::{ColorTarget, Command, Pass, Step, TextureKind, TextureSpec, TextureStorage};
    use fl_ui::{
        Clip, Draw, ImageData, LayerOp, Paint, Picture, RRect, Scene, Snapshot, TexelFormat,
    };

    /// A pass of the application's that keeps the device for a time.
    struct Busy {
        raw: ash::Device,
        queue: vk::Queue,
        event: vk::Event,
        pool: vk::CommandPool,
        over: Option<std::thread::JoinHandle<()>>,
    }

    impl Drop for Busy {
        /// The device let go of, whatever became of the test, and then what
        /// kept it.
        fn drop(&mut self) {
            if let Some(over) = self.over.take() {
                let _ = over.join();
            }
            // SAFETY: the event is set, so the queue finishes, and nothing
            // else has these. The test's thread is the queue's.
            unsafe {
                let _ = self.raw.queue_wait_idle(self.queue);
                self.raw.destroy_event(self.event, None);
                self.raw.destroy_command_pool(self.pool, None);
            }
        }
    }

    /// Keeps the device from what it is given after this, for `time`: a
    /// pass of the application's that takes as long, submitted behind it.
    /// To be dropped before the window. `None`, with nothing left running, on
    /// a driver that makes no image, sampler or pipeline while a submission
    /// runs, as lavapipe before Mesa 26.3 holds a lock for both: whatever is
    /// tried there comes after the pass, and there is no wait to test.
    fn busy_for(window: &mut Window, time: Duration) -> Option<Busy> {
        let device = &mut window.offscreen.device;
        let vk = vulkan(&mut device.ctx).unwrap();
        let raw = vk.raw_device().clone();
        // SAFETY: what is made here is used by this submission alone, on
        // the thread the queue is used on, and is destroyed after it.
        let (event, pool, commands) = unsafe {
            let event = raw
                .create_event(&vk::EventCreateInfo::default(), None)
                .unwrap();
            let pool = raw
                .create_command_pool(
                    &vk::CommandPoolCreateInfo::default()
                        .queue_family_index(vk.queue_family_index()),
                    None,
                )
                .unwrap();
            let commands = raw
                .allocate_command_buffers(
                    &vk::CommandBufferAllocateInfo::default()
                        .command_pool(pool)
                        .command_buffer_count(1),
                )
                .unwrap();
            raw.begin_command_buffer(commands[0], &vk::CommandBufferBeginInfo::default())
                .unwrap();
            raw.cmd_wait_events(
                commands[0],
                &[event],
                vk::PipelineStageFlags::HOST,
                vk::PipelineStageFlags::ALL_COMMANDS,
                &[],
                &[],
                &[],
            );
            raw.end_command_buffer(commands[0]).unwrap();
            (event, pool, commands)
        };
        let queue = vk.raw_queue();
        // Before the submission: no call after it may return until it is set.
        let sets = raw.clone();
        let over = std::thread::spawn(move || {
            std::thread::sleep(time);
            // SAFETY: the device and the event outlive this thread, which
            // `Busy` joins.
            let _ = unsafe { sets.set_event(event) };
        });
        let busy = Busy {
            raw,
            queue,
            event,
            pool,
            over: Some(over),
        };
        let begun = Instant::now();
        // SAFETY: recorded above, and used by this alone.
        unsafe {
            busy.raw.queue_submit(
                queue,
                &[vk::SubmitInfo::default().command_buffers(&commands)],
                vk::Fence::null(),
            )
        }
        .unwrap();
        device.gpu.apply(
            &mut device.ctx,
            Command::Submit {
                steps: vec![Step::Pass(Pass {
                    colors: vec![ColorTarget {
                        texture: 1,
                        resolve: None,
                        level: 0,
                        slice: 0,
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
        // SAFETY: made and destroyed here, and used by nothing.
        unsafe {
            let sampler = busy
                .raw
                .create_sampler(&vk::SamplerCreateInfo::default(), None)
                .unwrap();
            busy.raw.destroy_sampler(sampler, None);
        }
        if begun.elapsed() >= time / 2 {
            eprintln!("skipping: the driver makes nothing while a submission runs");
            return None;
        }
        assert_eq!(device.gpu.unfinished(), 1);
        Some(busy)
    }

    /// The size a test says its window has.
    type Says = Arc<Mutex<(u32, u32)>>;

    /// A window on a surface with nothing behind it, and what it says of its
    /// size; `None` where there is no such surface to draw to.
    fn unseen() -> Option<(Window, Says)> {
        let mut window = Window::minimized(Offscreen::new(64, 48).unwrap());
        let vk = vulkan(&mut window.offscreen.device.ctx).unwrap();
        let surface = match emblema::wsi::create_headless_surface(vk) {
            Ok(surface) => surface,
            Err(e) => {
                eprintln!("skipping: {e}");
                return None;
            }
        };
        window.surface = Some(surface);
        let size = Extent2D::new(64, 48);
        window.target = match SwapchainTarget::new(vk, surface, size, window.mode) {
            Ok(target) => Some(target),
            Err(e) => {
                eprintln!("skipping: {e}");
                return None;
            }
        };
        let client = Arc::new(Mutex::new((64, 48)));
        let says = Arc::clone(&client);
        window.client = Box::new(move || Some(*says.lock().unwrap()));
        let device = &mut window.offscreen.device;
        device.gpu.apply(
            &mut device.ctx,
            Command::CreateTexture {
                id: 1,
                spec: TextureSpec {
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
                },
            },
        );
        Some((window, client))
    }

    /// A frame that needs several pipelines has them built together before it
    /// is drawn, and the draw builds none: one read back and a window's, with
    /// a layer and a clip, and the same drawn as a snapshot. The same frame
    /// again builds nothing.
    #[test]
    #[ignore = "needs a Vulkan driver"]
    fn a_frame_s_pipelines_are_built_together() {
        use crate::builds::TOGETHER;
        let count = |device: &mut crate::Device| vulkan(&mut device.ctx).unwrap().pipeline_count();
        let corners = |ltrb| RRect {
            ltrb,
            radii: [[6.0, 6.0]; 4],
        };
        let paint = |color| Paint {
            color,
            ..Paint::default()
        };
        let picture = |draws| LayerOp::AddPicture {
            dx: 0.0,
            dy: 0.0,
            picture: Arc::new(Picture::new(draws)),
        };
        let shapes = vec![
            Draw::Rect {
                ltrb: [0.0, 0.0, 64.0, 48.0],
                paint: paint([0.2, 0.4, 0.6, 1.0]),
            },
            Draw::RRect {
                rrect: corners([4.0, 4.0, 40.0, 40.0]),
                paint: paint([1.0, 0.5, 0.0, 0.5]),
            },
        ];
        let scene = Scene {
            ops: vec![
                picture(shapes.clone()),
                LayerOp::PushOpacity {
                    alpha: 128,
                    dx: 0.0,
                    dy: 0.0,
                },
                LayerOp::PushClipRRect {
                    rrect: corners([2.0, 2.0, 60.0, 44.0]),
                    clip: Clip::AntiAlias,
                },
                picture(shapes),
                LayerOp::Pop,
                LayerOp::Pop,
            ],
        };
        let Some((mut window, _)) = unseen() else {
            return;
        };
        for shown in [false, true] {
            let before = count(&mut window.offscreen.device);
            TOGETHER.set(0);
            for again in [false, true] {
                if shown {
                    window.frame(&scene).unwrap();
                } else {
                    window.offscreen.render(&scene).unwrap();
                }
                let built = count(&mut window.offscreen.device) - before;
                assert!(built >= 2, "{built}");
                assert_eq!(TOGETHER.get(), built, "shown {shown}, again {again}");
            }
        }
        assert_eq!(window.unshown_all, 0);
        // And snapshots', each of its own format on a target of ten bits.
        let scene = Arc::new(scene);
        for format in [TexelFormat::Rgba8, TexelFormat::Rgba32Float] {
            let mut target = Offscreen::new(64, 48).unwrap();
            let device = &mut target.device;
            let float = device.ctx.capabilities().rgba32_float;
            if format == TexelFormat::Rgba32Float && !(float.render && float.blend) {
                eprintln!("skipping {format:?}: the device does not blend it");
                continue;
            }
            let what = Snapshot::Scene(Arc::clone(&scene));
            let image = Arc::new(ImageData::snapshot(64, 48, format, what));
            let before = count(device);
            TOGETHER.set(0);
            device
                .read_back(&image, PixelFormat::Rgb10A2Unorm, true)
                .unwrap();
            let built = count(device) - before;
            assert!(built >= 2, "{built}");
            assert_eq!(TOGETHER.get(), built, "{format:?}");
        }
    }

    /// A window resized while a pass of the application's keeps the device
    /// for longer than emblema's five seconds is drawn at its new size once
    /// that is done, and with none of its frames lost.
    #[test]
    #[ignore = "needs a Vulkan driver"]
    fn a_resize_waits_out_a_pass_longer_than_one_wait() {
        let _alone = waits_alone();
        let Some((mut window, client)) = unseen() else {
            return;
        };
        let scene = Scene { ops: Vec::new() };
        window.frame(&scene).unwrap();
        let presented = window.presented;
        let Some(busy) = busy_for(&mut window, Duration::from_millis(5600)) else {
            return;
        };
        *client.lock().unwrap() = (96, 80);
        let begun = Instant::now();
        let drawn = window.frame(&scene);
        let took = begun.elapsed();
        drop(busy);
        drawn.unwrap();
        assert!(took >= Duration::from_secs(5), "{took:?}");
        assert_eq!(window.presented, presented + 1);
        assert_eq!(window.unshown_all, 0);
        let extent = window.target.as_ref().unwrap().extent();
        assert_eq!(extent, Extent2D::new(96, 80));
    }

    /// A swapchain for frames drawn in part keeps its images' pictures, or
    /// none would be; and it is made once: made again to keep them, it would
    /// wait for a pass of the application's under way, as the last here does.
    #[test]
    #[ignore = "needs a Vulkan driver"]
    fn a_swapchain_that_keeps_its_pictures_is_made_once() {
        use crate::Target;
        let _alone = waits_alone();
        let Some((mut window, _)) = unseen() else {
            return;
        };
        window.remake();
        window.repaint.on = true;
        let scene = Scene { ops: Vec::new() };
        for _ in 0..12 {
            window.changed(super::Damage::Rect([0, 0, 12, 12]));
            window.frame(&scene).unwrap();
        }
        assert!(window.repaint.frames > 0);
        window.remake();
        // No longer than it takes to tell: a GPU's own driver may reset one
        // kept busy for some seconds.
        let Some(busy) = busy_for(&mut window, Duration::from_millis(1500)) else {
            return;
        };
        let (surface, mode) = (window.surface.unwrap(), window.mode);
        let vk = vulkan(&mut window.offscreen.device.ctx).unwrap();
        let begun = Instant::now();
        let made = super::swapchain(vk, surface, Extent2D::new(64, 48), mode, true);
        let once = begun.elapsed();
        let mut made = made.unwrap();
        let kept = made.set_keep_contents(vk, true);
        let asked = begun.elapsed();
        let again = made.set_keep_contents(vk, false);
        let twice = begun.elapsed();
        window.target = Some(made);
        drop(busy);
        kept.unwrap();
        again.unwrap();
        assert!(asked < Duration::from_millis(750), "{once:?}, {asked:?}");
        assert!(twice > Duration::from_millis(1000), "{twice:?}");
    }

    /// The buffer a frame is drawn through stays while others go without it,
    /// where they may be drawn in part, for longer than emblema keeps what
    /// nothing uses.
    #[test]
    #[ignore = "needs a Vulkan driver"]
    fn a_whole_frame_s_buffer_outlasts_the_frames_without_it() {
        for parts in [true, false] {
            let Some((mut window, _)) = unseen() else {
                return;
            };
            window.remake();
            window.repaint.on = parts;
            // A path's edges are smoothed by more samples, in such a buffer.
            let mut path = fl_ui::Path::default();
            path.move_to([1.0, 1.0]);
            path.line_to([11.0, 3.0]);
            path.line_to([4.0, 11.0]);
            path.close();
            let triangle = fl_ui::Draw::Path {
                path: Arc::new(path),
                paint: fl_ui::Paint {
                    anti_alias: true,
                    ..fl_ui::Paint::default()
                },
            };
            let picture = Arc::new(fl_ui::Picture::new(vec![triangle]));
            let scene = Scene {
                ops: vec![fl_ui::LayerOp::AddPicture {
                    dx: 0.0,
                    dy: 0.0,
                    picture,
                }],
            };
            window.frame(&scene).unwrap();
            let kept = |window: &mut Window| {
                let vk = vulkan(&mut window.offscreen.device.ctx).unwrap();
                vk.pass_buffers_kept()
            };
            if crate::canvas_samples(&window.offscreen.device.ctx) == 1 {
                eprintln!("skipping: nothing is multisampled on this device");
                return;
            }
            assert_eq!(kept(&mut window), 1);
            // Of nothing, which go without it, as one drawn in part does.
            for _ in 0..80 {
                window.frame(&Scene { ops: Vec::new() }).unwrap();
                std::thread::sleep(Duration::from_millis(15));
            }
            assert_eq!(kept(&mut window), usize::from(parts));
            // Not where memory is short.
            window.offscreen.device.trim(true);
            assert_eq!(kept(&mut window), 0);
        }
    }

    /// The same where the swapchain is made again as an image is asked for,
    /// with none of the window's own frames being drawn: the wait is known
    /// for the device's, and not taken for the window system's, for which
    /// the swapchain would be let go.
    #[test]
    #[ignore = "needs a Vulkan driver"]
    fn an_image_waits_out_a_pass_longer_than_one_wait() {
        let _alone = waits_alone();
        let Some((mut window, client)) = unseen() else {
            return;
        };
        let scene = Scene { ops: Vec::new() };
        window.frame(&scene).unwrap();
        assert!(crate::Target::settle(&mut window));
        let presented = window.presented;
        let Some(busy) = busy_for(&mut window, Duration::from_millis(10_800)) else {
            return;
        };
        let device = &mut window.offscreen.device;
        let vk = vulkan(&mut device.ctx).unwrap();
        assert!(device.gpu.keeps_the_device(vk));
        // Given up on, so that asking for an image is what makes it.
        let target = window.target.as_mut().unwrap();
        let failed = target.reconfigure(vk, Extent2D::new(96, 80));
        assert!(matches!(failed, Err(Error::Timeout { .. })), "{failed:?}");
        assert_eq!(target.extent(), Extent2D::new(64, 48));
        // The size it has, so the frame does not ask for another.
        assert_eq!(*client.lock().unwrap(), (64, 48));
        let drawn = window.frame(&scene);
        drop(busy);
        drawn.unwrap();
        assert_eq!(window.presented, presented + 1);
        assert_eq!(window.unshown_all, 0);
        let device = &mut window.offscreen.device;
        let vk = vulkan(&mut device.ctx).unwrap();
        assert!(!device.gpu.keeps_the_device(vk));
    }

    /// Only a wait for the device is one that can end the run.
    #[test]
    fn a_window_system_holding_every_image_is_not_the_device_stopped() {
        assert!(matches!(late(true), Error::Timeout { .. }));
        assert!(matches!(late(false), Error::Backend { .. }));
    }
}
