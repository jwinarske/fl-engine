//! A window as the raster thread's target (#191): emblema's Vulkan
//! swapchain on a window the platform made.
//!
//! Nothing here names a window system: the window is its two
//! `raw-window-handle` handles, which emblema makes a Vulkan surface of, or
//! on macOS the `CAMetalLayer` its content is (#192).
//!
//! A frame is drawn as the offscreen target draws it, into a texture the
//! view's size, and waited for; then that texture is drawn into the
//! swapchain's image and presented. A copy a frame more than a display's
//! ring costs, for this reason: an image an application has let go of is
//! destroyed once the frames that may draw it have finished, and emblema's
//! swapchain does not say when one has, as its scanout ring does. The
//! texture is finished before the next frame is recorded, and the copy
//! draws nothing of the application's.
//!
//! The swapchain and the texture are the size of the window's client
//! area: before each frame both are compared with the area the platform
//! says the window has, and made again if they differ, which some drivers
//! do not report. The view is the window's too once the platform has told
//! the application its new size; a scene laid out before that is drawn at
//! the window's top left, over black where the window is larger and cut
//! off where it is smaller, until the next.
//!
//! A frame of a moment the window has no area, minimized, is drawn and not
//! shown, whether the platform said so first or the driver did.

use std::time::Instant;

use emblema::Error;

use emblema::present::PresentTarget;
use emblema::wsi::{create_window_surface, destroy_surface, PresentMode, SwapchainTarget};
use emblema::{Canvas, Color, Context, Extent2D, Paint, PixelFormat, Rect, Surface};
use fl_ui::Scene;

pub use raw_window_handle::{RawDisplayHandle, RawWindowHandle};

use crate::{Device, Offscreen, RasterError, Target};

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
    /// moment is drawn and not shown. The swapchain follows the area it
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
    /// The device, and the texture each frame is drawn into.
    offscreen: Offscreen,
    surface: Option<ash::vk::SurfaceKHR>,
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
    /// A size the texture could not be made at: not tried again until the
    /// window is another.
    unmade: Option<(u32, u32)>,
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
        let texture = device
            .ctx
            .create_surface(Extent2D::new(width, height), PixelFormat::Rgba8Unorm)?;
        // From here the device and its texture are let go by `Offscreen`'s
        // drop, and the swapchain and its surface by this one's, before it.
        let mut window = Window {
            offscreen: Offscreen {
                device,
                surface: Some(texture),
                _raster_thread: std::marker::PhantomData,
            },
            surface: None,
            mode: present_mode(&handles.on),
            target: None,
            client: handles.client,
            shown: handles.shown,
            unshown: 0,
            unshown_all: 0,
            presented: 0,
            unmade: None,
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
        // None while the window has no area, opened minimized: the first
        // frame after it has one makes it. Any other failure is the run's.
        if let Some((w, h)) = (window.client)() {
            window.target = match swapchain(vk, surface, Extent2D::new(w, h), window.mode) {
                Ok(target) => Some(target),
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
        let Ok(vk) = vulkan(&mut self.offscreen.device.ctx) else {
            return;
        };
        if let Some(old) = self.target.take() {
            old.destroy(vk);
        }
    }

    /// The texture made again at `size`, the window's client area, for
    /// this frame and those after. The swapchain, which samples the old one
    /// in the frames it has in flight, is let go before the old texture,
    /// which waits for them; the next frame shown makes another.
    ///
    /// A size the texture cannot be made at, past the device's largest
    /// image or its memory, is not the run's failure: frames go on at the
    /// size they were, cut off, until the window is another.
    ///
    /// What the device's memory is kept by is the size it was made at
    /// ([`crate::memory`]): what was needed at that size is kept at the
    /// first resize, and nothing after, which would be another size's.
    fn resize(&mut self, (width, height): (u32, u32)) {
        if self.unmade == Some((width, height)) {
            return;
        }
        // Before the new texture is made, whose memory is another size's.
        let device = &mut self.offscreen.device;
        device.save_memory();
        device.memory = None;
        let made = self
            .offscreen
            .device
            .ctx
            .create_surface(Extent2D::new(width, height), PixelFormat::Rgba8Unorm);
        let texture = match made {
            Ok(texture) => texture,
            Err(e) => {
                eprintln!(
                    "fl-raster: no texture at the window's {width}x{height}, \
                     drawing at {}x{}: {e}",
                    self.offscreen.device.width, self.offscreen.device.height
                );
                self.unmade = Some((width, height));
                return;
            }
        };
        self.unmade = None;
        self.remake();
        let device = &mut self.offscreen.device;
        if let Some(old) = self.offscreen.surface.replace(texture) {
            device.ctx.destroy_surface(old);
        }
        device.width = width;
        device.height = height;
    }

    /// Draws `scene` into the texture, and waits for it: the window's size,
    /// the texture made again first if the window has been resized.
    fn render(&mut self, scene: &Scene) -> Result<(), RasterError> {
        if let Some(client) = (self.client)() {
            let device = &self.offscreen.device;
            if client == (device.width, device.height) {
                // Back at the texture's size: a size that failed is tried
                // again when the window is next at it.
                self.unmade = None;
            } else {
                self.resize(client);
            }
        }
        let Device {
            ctx,
            images,
            glyphs,
            gpu,
            width,
            height,
            stages,
            ..
        } = &mut self.offscreen.device;
        let begun = Instant::now();
        let (recording, slots) = crate::record(
            ctx,
            images,
            glyphs,
            gpu,
            (*width, *height),
            PixelFormat::Rgba8Unorm,
            scene,
            // Each frame is waited for, and so finished, before the next.
            u64::MAX,
            &mut || Ok(()),
        )?;
        stages.record.add(begun);
        let texture = self
            .offscreen
            .surface
            .as_mut()
            .ok_or_else(|| RasterError::Unsupported("a destroyed target".into()))?;
        let begun = Instant::now();
        ctx.draw_with_images(texture, &recording, &slots.table)?;
        stages.draw.add(begun);
        // Waited for, so finished: what this frame buried is drawn by
        // nothing.
        images.free_buried(ctx);
        Ok(())
    }

    /// Draws the texture into the swapchain's next image and presents it:
    /// at the window's top left, over black where the window is larger.
    /// Nothing, while the window has no area.
    ///
    /// A frame that cannot be shown is not the run's failure, unless the
    /// device is lost or [`UNSHOWN_LIMIT`] fail in a row: the swapchain,
    /// which may hold the frame's image acquired, is let go, and the next
    /// frame makes another, as it does after the window had no area.
    fn present(&mut self) -> Result<(), RasterError> {
        let Some(client) = (self.client)() else {
            return Ok(());
        };
        match self.show(client) {
            Ok(()) => {
                self.unshown = 0;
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
            Err(Error::DeviceLost) => Err(Error::DeviceLost.into()),
            Err(e) => {
                self.remake();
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

    /// [`Window::present`]'s frame, into a swapchain of `client`'s size.
    fn show(&mut self, client: (u32, u32)) -> Result<(), Error> {
        let Device {
            ctx,
            width,
            height,
            stages,
            ..
        } = &mut self.offscreen.device;
        let vk = match ctx {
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
            self.target = Some(swapchain(vk, surface, client, self.mode)?);
        }
        let (Some(target), Some(Surface::Vulkan(texture))) =
            (self.target.as_mut(), self.offscreen.surface.as_ref())
        else {
            return Err(Error::Unsupported("a destroyed target"));
        };
        if target.extent() != client {
            target.reconfigure(vk, client)?;
        }
        let before = target.presented_frames();
        let begun = Instant::now();
        // Waits for an image, which the presentation engine gives at the
        // display's rate: what paces the thread.
        target.acquire(vk)?;
        stages.wait.add(begun);
        let begun = Instant::now();
        // One sample: the copy is of whole pixels, and an application's
        // frame is drawn at the samples it is drawn at, `FL_CANVAS_SAMPLES`
        // or one where multisampling is drawn wrong, not again at four.
        let mut canvas = Canvas::new(target.extent()).with_samples(1);
        canvas.clear(Color::rgba8(0, 0, 0, 255));
        let whole = Rect::new(0.0, 0.0, *width as f32, *height as f32);
        canvas.draw_rect(whole, &Paint::image(0, whole).with_anti_alias(false))?;
        target.submit_recording(vk, &canvas.finish(), &[texture])?;
        target.present(vk)?;
        // A swapchain out of date takes a frame and shows none.
        if target.presented_frames() > before {
            self.presented += 1;
        }
        stages.show.add(begun);
        Ok(())
    }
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

/// A swapchain on `surface` of `extent`.
fn swapchain(
    vk: &mut emblema::vulkan::VulkanContext,
    surface: ash::vk::SurfaceKHR,
    extent: Extent2D,
    mode: PresentMode,
) -> Result<SwapchainTarget, Error> {
    SwapchainTarget::new(vk, surface, extent, mode)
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
    /// Minimized for good, and so with no surface: frames are drawn into
    /// `offscreen`'s texture as in any window, and not shown.
    pub(crate) fn minimized(offscreen: Offscreen) -> Window {
        Window {
            offscreen,
            surface: None,
            mode: PresentMode::Fifo,
            target: None,
            client: Box::new(|| None),
            shown: None,
            unshown: 0,
            unshown_all: 0,
            presented: 0,
            unmade: None,
        }
    }

    /// The texture the last frame was drawn into.
    pub(crate) fn offscreen(&mut self) -> &mut Offscreen {
        &mut self.offscreen
    }
}

impl Target for Window {
    fn draw(&mut self, scene: &Scene) -> Result<Option<Vec<u8>>, RasterError> {
        self.render(scene)?;
        self.present()?;
        Ok(None)
    }

    fn device(&mut self) -> &mut Device {
        &mut self.offscreen.device
    }

    /// The texture's, which is what a frame's pipelines are built for.
    fn format(&self) -> PixelFormat {
        PixelFormat::Rgba8Unorm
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

    fn presented(&self) -> Option<u64> {
        Some(self.presented)
    }
}

impl Drop for Window {
    /// The swapchain, then its surface, then with `Offscreen` the texture
    /// and the device: each before what it was made on.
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
