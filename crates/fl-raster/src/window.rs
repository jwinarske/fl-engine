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
use emblema::wsi::{create_window_surface, destroy_surface, PresentMode, SwapchainTarget};
use emblema::{BlendMode, Canvas, Color, Context, Extent2D, Image, Paint, PixelFormat, Rect};
use fl_ui::Scene;

pub use raw_window_handle::{RawDisplayHandle, RawWindowHandle};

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
    /// with `FL_RASTER_REPAINT=1`: the swapchain then keeps their contents.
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
            repaint: Repaint::asked(false),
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
            window.target = match swapchain(
                vk,
                surface,
                Extent2D::new(w, h),
                window.mode,
                window.repaint.on,
            ) {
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
            self.target = Some(swapchain(vk, surface, client, self.mode, self.repaint.on)?);
        }
        let target = self
            .target
            .as_mut()
            .ok_or(Error::Unsupported("a destroyed target"))?;
        // Not where the surface would give the same size again, as one whose
        // limit the window has outgrown (#313): made again, the swapchain
        // waits for every frame being drawn.
        if target.extent() != client
            && self
                .surface
                .and_then(|on| capabilities(vk, on))
                .is_none_or(|says| extent_on(&says, client) != target.extent())
        {
            target.reconfigure(vk, client)?;
        }
        let begun = Instant::now();
        // Waits for an image, which the presentation engine gives at the
        // display's rate, and for the frame before the last to be drawn:
        // what paces the thread. An image that does not come while a frame
        // is being drawn may be that frame's, and is waited for as it is;
        // with none being drawn the window system is holding them all.
        patiently(device.gpu.unfinished(), || {
            let acquired = target.acquire(vk).map(drop);
            match acquired {
                Err(Error::Timeout { .. }) => Err(late(drawing(target, vk))),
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
            device.save_memory();
            device.memory = None;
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

/// The size of the swapchain emblema makes for a window of `client`'s size on
/// a surface that says `says`: the surface's own, where it has one, else the
/// window's, within what the surface allows. emblema's own rule, which it does
/// not offer: `resolve_extent` in emblema-present-vk's `swapchain.rs`.
fn extent_on(says: &ash::vk::SurfaceCapabilitiesKHR, client: Extent2D) -> Extent2D {
    let own = says.current_extent;
    if own.width != u32::MAX {
        return Extent2D::new(own.width, own.height);
    }
    let (least, most) = (says.min_image_extent, says.max_image_extent);
    Extent2D::new(
        client.width.min(most.width).max(least.width),
        client.height.min(most.height).max(least.height),
    )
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

/// A swapchain on `surface` of `extent`, whose images keep their pictures
/// if it `keeps`, for a frame to draw only what has changed of one.
fn swapchain(
    vk: &mut emblema::vulkan::VulkanContext,
    surface: ash::vk::SurfaceKHR,
    extent: Extent2D,
    mode: PresentMode,
    keeps: bool,
) -> Result<SwapchainTarget, Error> {
    let mut target = SwapchainTarget::new(vk, surface, extent, mode)?;
    if keeps {
        if let Err(e) = target.set_keep_contents(vk, true) {
            target.destroy(vk);
            return Err(e);
        }
    }
    Ok(target)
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
    use super::{extent_on, late};
    use ash::vk::{Extent2D as Size, SurfaceCapabilitiesKHR};
    use emblema::{Error, Extent2D};

    #[test]
    fn a_swapchain_is_the_surface_s_size_or_the_window_s_within_its_limit() {
        let size = |width, height| Size { width, height };
        let says = |own, most| {
            SurfaceCapabilitiesKHR::default()
                .current_extent(own)
                .min_image_extent(size(1, 1))
                .max_image_extent(most)
        };
        let any = size(u32::MAX, u32::MAX);
        let window = Extent2D::new(1600, 900);
        assert_eq!(extent_on(&says(any, any), window), window);
        // The i.MX 8M Plus's, after a first swapchain (#313).
        let first = Extent2D::new(960, 480);
        assert_eq!(extent_on(&says(any, size(960, 480)), window), first);
        let wide = Extent2D::new(1600, 400);
        let cut = Extent2D::new(960, 400);
        assert_eq!(extent_on(&says(any, size(960, 480)), wide), cut);
        // Smaller than the surface allows.
        let least = says(any, any).min_image_extent(size(64, 48));
        assert_eq!(
            extent_on(&least, Extent2D::new(8, 200)),
            Extent2D::new(64, 200)
        );
        // A surface of its own size, as on Windows.
        assert_eq!(
            extent_on(&says(size(800, 600), any), window),
            Extent2D::new(800, 600)
        );
    }

    /// Only a wait for the device is one that can end the run.
    #[test]
    fn a_window_system_holding_every_image_is_not_the_device_stopped() {
        assert!(matches!(late(true), Error::Timeout { .. }));
        assert!(matches!(late(false), Error::Backend { .. }));
    }
}
