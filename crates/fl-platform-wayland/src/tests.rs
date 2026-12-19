//! The window against a compositor of the tests' own, which offers the
//! shells it is told to, says what a real one does, and keeps what it was
//! asked. No libwayland-server and no display: a socket between two
//! threads.

#![allow(clippy::all)]

use std::collections::HashMap;
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use wayland_protocols::wp::cursor_shape::v1::server::{
    wp_cursor_shape_device_v1::{self, WpCursorShapeDeviceV1},
    wp_cursor_shape_manager_v1::{self, WpCursorShapeManagerV1},
};
use wayland_protocols::wp::fractional_scale::v1::server::{
    wp_fractional_scale_manager_v1::{self, WpFractionalScaleManagerV1},
    wp_fractional_scale_v1::WpFractionalScaleV1,
};
use wayland_protocols::wp::pointer_gestures::zv1::server::{
    zwp_pointer_gesture_pinch_v1::ZwpPointerGesturePinchV1,
    zwp_pointer_gestures_v1::{self, ZwpPointerGesturesV1},
};
use wayland_protocols::wp::presentation_time::server::{
    wp_presentation::{self, WpPresentation},
    wp_presentation_feedback::WpPresentationFeedback,
};
use wayland_protocols::wp::text_input::zv1::server::{
    zwp_text_input_manager_v1::{self, ZwpTextInputManagerV1},
    zwp_text_input_v1::{self, ZwpTextInputV1},
};
use wayland_protocols::wp::text_input::zv3::server::{
    zwp_text_input_manager_v3::{self, ZwpTextInputManagerV3},
    zwp_text_input_v3::{self, ZwpTextInputV3},
};
use wayland_protocols::wp::viewporter::server::{
    wp_viewport::{self, WpViewport},
    wp_viewporter::{self, WpViewporter},
};
use wayland_protocols::xdg::shell::server::{
    xdg_surface::{self, XdgSurface},
    xdg_toplevel::{self, XdgToplevel},
    xdg_wm_base::{self, XdgWmBase},
};
use wayland_server::protocol::{
    wl_buffer::WlBuffer,
    wl_compositor::{self, WlCompositor},
    wl_data_device::{self, WlDataDevice},
    wl_data_device_manager::{self, WlDataDeviceManager},
    wl_data_offer::{self, WlDataOffer},
    wl_data_source::{self, WlDataSource},
    wl_keyboard::{self, WlKeyboard},
    wl_output::{self, WlOutput},
    wl_pointer::{self, WlPointer},
    wl_seat::{self, WlSeat},
    wl_shm::{self, WlShm},
    wl_shm_pool::{self, WlShmPool},
    wl_surface::{self, WlSurface},
    wl_touch::{self, WlTouch},
};
use wayland_server::{
    backend::ClientData, Client, DataInit, Dispatch, Display, DisplayHandle, GlobalDispatch, New,
    Resource,
};

use crate::{Area, Event, Options, Pinch, Role, Shell, Touch, Window};

/// The shells' protocols, as a compositor has them.
#[allow(non_camel_case_types, non_upper_case_globals, unused, clippy::all)]
mod protocols {
    pub mod agl {
        use wayland_server;
        use wayland_server::protocol::*;
        pub mod __interfaces {
            use wayland_server::protocol::__interfaces::*;
            wayland_scanner::generate_interfaces!("protocols/agl-shell.xml");
        }
        use self::__interfaces::*;
        wayland_scanner::generate_server_code!("protocols/agl-shell.xml");
    }
    pub mod ivi {
        use wayland_server;
        use wayland_server::protocol::*;
        pub mod __interfaces {
            use wayland_server::protocol::__interfaces::*;
            wayland_scanner::generate_interfaces!("protocols/ivi-application.xml");
        }
        use self::__interfaces::*;
        wayland_scanner::generate_server_code!("protocols/ivi-application.xml");
    }
    pub mod simple {
        use wayland_server;
        use wayland_server::protocol::*;
        pub mod __interfaces {
            use wayland_server::protocol::__interfaces::*;
            wayland_scanner::generate_interfaces!("protocols/simple-shell.xml");
        }
        use self::__interfaces::*;
        wayland_scanner::generate_server_code!("protocols/simple-shell.xml");
    }
}
use protocols::agl::agl_shell::{self, AglShell};
use protocols::ivi::ivi_application::{self, IviApplication};
use protocols::ivi::ivi_surface::{self, IviSurface};
use protocols::simple::wl_simple_shell::{self, WlSimpleShell};

/// What the compositor offers, and how it answers.
#[derive(Clone)]
struct Offers {
    xdg: bool,
    /// AGL's shell, and whether it is to be had.
    agl: Option<bool>,
    ivi: bool,
    simple: bool,
    viewporter: bool,
    /// A surface's own scale, in 120ths.
    fractional: Option<u32>,
    presentation: bool,
    /// Each output's name, scale and mode.
    outputs: Vec<(&'static str, i32, (i32, i32))>,
    /// Every output is turned on its side.
    turned: bool,
    /// The version of its seat, which has every device, if there is one.
    seat: Option<u32>,
    /// It takes a cursor by name.
    shapes: bool,
    /// The versions of the text input protocol it has.
    text: &'static [u32],
    /// The size its first configure says, zero for the window's to say.
    configure: (i32, i32),
}

impl Default for Offers {
    fn default() -> Offers {
        Offers {
            xdg: false,
            agl: None,
            ivi: false,
            simple: false,
            viewporter: true,
            fractional: None,
            presentation: false,
            outputs: vec![("A-1", 1, (1920, 1080))],
            turned: false,
            seat: None,
            shapes: true,
            text: &[],
            configure: (0, 0),
        }
    }
}

/// What the test has the compositor do.
enum Do {
    Configure((i32, i32), Vec<u32>),
    IviConfigure(i32, i32),
    Scale(u32),
    Enter(usize),
    Close,
    /// The output is unplugged.
    Unplug(usize),
    /// The next frame, as a raster thread presents one, is shown.
    Show,
    /// The client is refused, as for a protocol error.
    Refuse,
    /// What its devices say, or anything else.
    Say(Box<dyn FnOnce(&mut Server) + Send>),
}

struct Server {
    display: DisplayHandle,
    seats: Vec<wayland_server::backend::GlobalId>,
    offers: Offers,
    said: Sender<String>,
    surface: Option<WlSurface>,
    xdg: Option<XdgSurface>,
    toplevel: Option<XdgToplevel>,
    ivi: Option<IviSurface>,
    scale: Option<WpFractionalScaleV1>,
    outputs: HashMap<usize, WlOutput>,
    globals: Vec<wayland_server::backend::GlobalId>,
    feedback: Vec<WpPresentationFeedback>,
    simple: Option<WlSimpleShell>,
    seat: Option<WlSeat>,
    pointer: Option<WlPointer>,
    pinch: Option<ZwpPointerGesturePinchV1>,
    keyboard: Option<WlKeyboard>,
    touch: Option<WlTouch>,
    device: Option<WlDataDevice>,
    /// What the window copied, and as what.
    source: Option<WlDataSource>,
    kinds: Vec<String>,
    /// What it is pasted by another application: `None` for one that gives
    /// nothing and keeps the pipe.
    pasted: Option<&'static str>,
    kept: Vec<std::os::fd::OwnedFd>,
    /// What it does as the window copies, before it answers what is asked
    /// after.
    copying: Option<fn(&mut Server)>,
    v3: Option<ZwpTextInputV3>,
    v1: Option<ZwpTextInputV1>,
    serial: u32,
    configured: bool,
}

impl Server {
    fn say(&self, what: impl Into<String>) {
        let _ = self.said.send(what.into());
    }

    fn configure(&mut self, (width, height): (i32, i32), states: &[u32]) {
        self.serial += 1;
        let states = states.iter().flat_map(|s| s.to_ne_bytes()).collect();
        if let (Some(toplevel), Some(surface)) = (&self.toplevel, &self.xdg) {
            toplevel.configure(width, height, states);
            surface.configure(self.serial);
        }
    }
}

struct Nobody;
impl ClientData for Nobody {}

/// The compositor, until the test is done with it.
struct Compositor {
    does: Sender<Do>,
    said: Receiver<String>,
}

impl Compositor {
    fn with(offers: Offers) -> (Compositor, wayland_client::Connection) {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let (does, todo) = channel::<Do>();
        let (tell, said) = channel();
        std::thread::spawn(move || {
            let mut display = Display::<Server>::new().unwrap();
            let h = display.handle();
            if offers.simple {
                h.create_global::<Server, WlSimpleShell, _>(1, ());
            }
            h.create_global::<Server, WlCompositor, _>(5, ());
            let globals = (0..offers.outputs.len())
                .map(|i| h.create_global::<Server, WlOutput, _>(4, i))
                .collect();
            if offers.viewporter {
                h.create_global::<Server, WpViewporter, _>(1, ());
            }
            if offers.fractional.is_some() {
                h.create_global::<Server, WpFractionalScaleManagerV1, _>(1, ());
            }
            if offers.presentation {
                h.create_global::<Server, WpPresentation, _>(1, ());
            }
            if offers.xdg {
                h.create_global::<Server, XdgWmBase, _>(6, ());
            }
            if offers.agl.is_some() {
                h.create_global::<Server, AglShell, _>(11, ());
            }
            if offers.ivi {
                h.create_global::<Server, IviApplication, _>(1, ());
            }
            let mut seats = Vec::new();
            if let Some(version) = offers.seat {
                seats.push(h.create_global::<Server, WlSeat, _>(version, ()));
                h.create_global::<Server, ZwpPointerGesturesV1, _>(3, ());
                h.create_global::<Server, WlShm, _>(1, ());
                h.create_global::<Server, WlDataDeviceManager, _>(3, ());
                if offers.text.contains(&3) {
                    h.create_global::<Server, ZwpTextInputManagerV3, _>(1, ());
                }
                if offers.text.contains(&1) {
                    h.create_global::<Server, ZwpTextInputManagerV1, _>(1, ());
                }
                if offers.shapes {
                    h.create_global::<Server, WpCursorShapeManagerV1, _>(1, ());
                }
            }
            let mut server = Server {
                display: h.clone(),
                seats,
                offers,
                said: tell,
                surface: None,
                xdg: None,
                toplevel: None,
                ivi: None,
                scale: None,
                outputs: HashMap::new(),
                globals,
                feedback: Vec::new(),
                simple: None,
                seat: None,
                pointer: None,
                pinch: None,
                keyboard: None,
                touch: None,
                device: None,
                source: None,
                kinds: Vec::new(),
                pasted: None,
                kept: Vec::new(),
                copying: None,
                v3: None,
                v1: None,
                serial: 0,
                configured: false,
            };
            let client = display
                .handle()
                .insert_client(ours, Arc::new(Nobody))
                .unwrap();
            loop {
                if display.dispatch_clients(&mut server).is_err() {
                    return;
                }
                let _ = display.flush_clients();
                match todo.recv_timeout(Duration::from_millis(1)) {
                    Ok(what) => act(&mut server, &client, &display.handle(), what),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                    Err(_) => return,
                }
            }
        });
        let connection = wayland_client::Connection::from_socket(theirs).unwrap();
        (Compositor { does, said }, connection)
    }

    fn act(&self, what: Do) {
        self.does.send(what).unwrap();
    }

    fn say(&self, what: impl FnOnce(&mut Server) + Send + 'static) {
        self.act(Do::Say(Box::new(what)));
    }

    /// What it has been asked up to and with `last`.
    fn until(&self, last: &str) -> Vec<String> {
        let mut all = Vec::new();
        loop {
            match self.said.recv_timeout(Duration::from_secs(10)) {
                Ok(said) => {
                    let done = said.starts_with(last);
                    all.push(said);
                    if done {
                        return all;
                    }
                }
                Err(_) => panic!("not asked {last}: {all:?}"),
            }
        }
    }
}

fn act(server: &mut Server, client: &Client, handle: &DisplayHandle, what: Do) {
    match what {
        Do::Configure(size, states) => server.configure(size, &states),
        Do::IviConfigure(w, h) => server.ivi.as_ref().unwrap().configure(w, h),
        Do::Scale(scale) => server.scale.as_ref().unwrap().preferred_scale(scale),
        Do::Enter(i) => server.surface.as_ref().unwrap().enter(&server.outputs[&i]),
        Do::Unplug(i) => handle.remove_global::<Server>(server.globals[i].clone()),
        Do::Close => server.toplevel.as_ref().unwrap().close(),
        Do::Show => {
            let now = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
            for asked in server.feedback.drain(..) {
                asked.presented(
                    (now.tv_sec as u64 >> 32) as u32,
                    now.tv_sec as u32,
                    now.tv_nsec as u32,
                    16_666_667,
                    0,
                    0,
                    wayland_protocols::wp::presentation_time::server::wp_presentation_feedback::Kind::Vsync,
                );
            }
        }
        Do::Say(what) => what(server),
        Do::Refuse => {
            let base = server.surface.as_ref().unwrap();
            base.post_error(wl_surface::Error::InvalidSize, "no such size");
            let _ = client;
        }
    }
}

macro_rules! global {
    ($interface:ty, $data:ty, |$server:ident, $handle:ident, $object:ident, $with:ident| $then:expr) => {
        impl GlobalDispatch<$interface, $data> for Server {
            fn bind(
                $server: &mut Server,
                $handle: &DisplayHandle,
                _: &Client,
                new: New<$interface>,
                $with: &$data,
                init: &mut DataInit<'_, Server>,
            ) {
                let $object = init.init(new, ());
                $then;
            }
        }
    };
}

macro_rules! requests {
    ($interface:ty, |$server:ident, $object:ident, $request:ident, $init:ident| $then:expr) => {
        impl Dispatch<$interface, ()> for Server {
            fn request(
                $server: &mut Server,
                _: &Client,
                $object: &$interface,
                $request: <$interface as Resource>::Request,
                _: &(),
                _: &DisplayHandle,
                $init: &mut DataInit<'_, Server>,
            ) {
                $then
            }
        }
    };
}

global!(WlCompositor, (), |_s, _h, _o, _w| ());
global!(WpViewporter, (), |_s, _h, _o, _w| ());
global!(WpFractionalScaleManagerV1, (), |_s, _h, _o, _w| ());
global!(WpPresentation, (), |_s, _h, o, _w| o.clock_id(1));
global!(XdgWmBase, (), |_s, _h, o, _w| o.ping(7));
global!(IviApplication, (), |_s, _h, _o, _w| ());
global!(WlSimpleShell, (), |s, _h, o, _w| s.simple = Some(o));
global!(AglShell, (), |s, _h, o, _w| {
    s.say("agl bound");
    if s.offers.agl == Some(true) {
        o.bound_ok()
    } else {
        o.bound_fail()
    }
});
global!(WlOutput, usize, |s, _h, o, i| {
    let (name, scale, (w, h)) = s.offers.outputs[*i];
    o.geometry(
        0,
        0,
        0,
        0,
        wl_output::Subpixel::Unknown,
        String::new(),
        String::new(),
        if s.offers.turned {
            wl_output::Transform::_270
        } else {
            wl_output::Transform::Normal
        },
    );
    // The first at 60 a second, the second at 30.
    o.mode(wl_output::Mode::Current, w, h, 60_000 / (*i as i32 + 1));
    o.scale(scale);
    o.name(name.into());
    o.done();
    s.outputs.insert(*i, o);
});

global!(WlSeat, (), |s, _h, o, _w| {
    o.capabilities(
        wl_seat::Capability::Pointer | wl_seat::Capability::Keyboard | wl_seat::Capability::Touch,
    );
    s.seat = Some(o);
});
global!(WlShm, (), |_s, _h, _o, _w| ());
global!(WlDataDeviceManager, (), |_s, _h, _o, _w| ());
global!(ZwpPointerGesturesV1, (), |_s, _h, _o, _w| ());
global!(WpCursorShapeManagerV1, (), |_s, _h, _o, _w| ());

global!(ZwpTextInputManagerV3, (), |_s, _h, _o, _w| ());
global!(ZwpTextInputManagerV1, (), |_s, _h, _o, _w| ());

requests!(ZwpTextInputManagerV3, |s, _o, r, i| {
    if let zwp_text_input_manager_v3::Request::GetTextInput { id, .. } = r {
        s.v3 = Some(i.init(id, ()));
    }
});
requests!(ZwpTextInputManagerV1, |s, _o, r, i| {
    let zwp_text_input_manager_v1::Request::CreateTextInput { id } = r else {
        return;
    };
    s.v1 = Some(i.init(id, ()));
});
requests!(ZwpTextInputV3, |s, _o, r, _i| {
    use zwp_text_input_v3::Request as R;
    s.say(match r {
        R::Enable => "enable".into(),
        R::Disable => "disable".into(),
        R::SetSurroundingText {
            text,
            cursor,
            anchor,
        } => format!("around {text:?} {cursor} {anchor}"),
        R::SetTextChangeCause { cause } => format!("cause {:?}", cause.into_result().unwrap()),
        R::SetContentType { hint, purpose } => {
            let (hint, purpose) = (hint.into_result().unwrap(), purpose.into_result().unwrap());
            format!("content {hint:?} {purpose:?}")
        }
        R::SetCursorRectangle {
            x,
            y,
            width,
            height,
        } => format!("caret {x} {y} {width} {height}"),
        R::Commit => "told".into(),
        _ => "text input destroyed".to_owned(),
    })
});
requests!(ZwpTextInputV1, |s, _o, r, _i| {
    use zwp_text_input_v1::Request as R;
    s.say(match r {
        R::Activate { .. } => "activate".into(),
        R::Deactivate { .. } => "deactivate".into(),
        R::ShowInputPanel => "keyboard shown".into(),
        R::HideInputPanel => "keyboard hidden".into(),
        R::Reset => "reset".into(),
        R::SetSurroundingText {
            text,
            cursor,
            anchor,
        } => format!("around {text:?} {cursor} {anchor}"),
        R::SetContentType { hint, purpose } => {
            let (hint, purpose) = (hint.into_result().unwrap(), purpose.into_result().unwrap());
            format!("content {hint:?} {purpose:?}")
        }
        R::SetCursorRectangle {
            x,
            y,
            width,
            height,
        } => format!("caret {x} {y} {width} {height}"),
        R::CommitState { serial } => format!("told {serial}"),
        _ => "another request".to_owned(),
    })
});

requests!(WlSeat, |s, _o, r, i| match r {
    wl_seat::Request::GetPointer { id } => s.pointer = Some(i.init(id, ())),
    wl_seat::Request::GetKeyboard { id } => s.keyboard = Some(i.init(id, ())),
    wl_seat::Request::GetTouch { id } => {
        s.touch = Some(i.init(id, ()));
        s.say("devices");
    }
    _ => {}
});
requests!(WlDataDeviceManager, |s, _o, r, i| match r {
    wl_data_device_manager::Request::GetDataDevice { id, .. } => s.device = Some(i.init(id, ())),
    wl_data_device_manager::Request::CreateDataSource { id } => {
        i.init(id, ());
        s.kinds.clear();
    }
    _ => {}
});
requests!(WlDataDevice, |s, _o, r, _i| match r {
    wl_data_device::Request::SetSelection { source, serial } => {
        if let Some(before) = s.source.take() {
            before.cancelled();
        }
        s.say(match &source {
            Some(_) => format!("copied {serial}"),
            None => format!("cleared {serial}"),
        });
        s.source = source;
        if let Some(then) = s.copying {
            then(s);
        }
    }
    wl_data_device::Request::Release => s.say("data device released"),
    _ => {}
});
requests!(WlDataSource, |s, _o, r, _i| match r {
    wl_data_source::Request::Offer { mime_type } => s.kinds.push(mime_type),
    wl_data_source::Request::Destroy => s.say("source destroyed"),
    _ => {}
});
requests!(WlDataOffer, |s, _o, r, _i| match r {
    wl_data_offer::Request::Receive { mime_type, fd } => {
        s.say(format!("asked {mime_type}"));
        match s.pasted {
            Some(text) => {
                use std::io::Write;
                std::fs::File::from(fd).write_all(text.as_bytes()).unwrap();
            }
            None => s.kept.push(fd),
        }
    }
    wl_data_offer::Request::Destroy => s.say("offer destroyed"),
    _ => {}
});
requests!(WlPointer, |s, _o, r, _i| match r {
    wl_pointer::Request::SetCursor {
        serial,
        surface,
        hotspot_x,
        hotspot_y,
    } => s.say(match surface {
        Some(_) => format!("cursor {serial} at {hotspot_x},{hotspot_y}"),
        None => format!("no cursor {serial}"),
    }),
    wl_pointer::Request::Release => s.say("pointer released"),
    _ => {}
});
requests!(WlKeyboard, |s, _o, r, _i| {
    if let wl_keyboard::Request::Release = r {
        s.say("keyboard released");
    }
});
requests!(WlTouch, |s, _o, r, _i| {
    if let wl_touch::Request::Release = r {
        s.say("touch released");
    }
});
requests!(ZwpPointerGesturesV1, |s, _o, r, i| {
    if let zwp_pointer_gestures_v1::Request::GetPinchGesture { id, .. } = r {
        s.pinch = Some(i.init(id, ()));
    }
});
requests!(ZwpPointerGesturePinchV1, |_s, _o, _r, _i| ());
requests!(WpCursorShapeManagerV1, |_s, _o, r, i| {
    if let wp_cursor_shape_manager_v1::Request::GetPointer {
        cursor_shape_device,
        ..
    } = r
    {
        i.init(cursor_shape_device, ());
    }
});
requests!(WpCursorShapeDeviceV1, |s, _o, r, _i| {
    if let wp_cursor_shape_device_v1::Request::SetShape { serial, shape } = r {
        s.say(format!("shape {serial} {shape:?}"));
    }
});
requests!(WlShm, |_s, _o, r, i| {
    if let wl_shm::Request::CreatePool { id, .. } = r {
        i.init(id, ());
    }
});
requests!(WlShmPool, |s, _o, r, i| {
    if let wl_shm_pool::Request::CreateBuffer {
        id, width, height, ..
    } = r
    {
        i.init(id, ());
        s.say(format!("picture {width}x{height}"));
    }
});
requests!(WlBuffer, |_s, _o, _r, _i| ());

requests!(WlOutput, |_s, _o, _r, _i| ());
requests!(WlCompositor, |s, _o, r, i| {
    if let wl_compositor::Request::CreateSurface { id } = r {
        let surface = i.init(id, ());
        if let Some(simple) = &s.simple {
            simple.surface_id(&surface, 42);
        }
        // The first is the window's, and one after it a cursor's.
        if s.surface.is_none() {
            s.surface = Some(surface);
        } else {
            s.say("another surface");
        }
    }
});
requests!(WlSurface, |s, o, r, _i| match r {
    wl_surface::Request::Commit => {
        s.say("commit");
        if s.toplevel.is_some() && !s.configured {
            s.configured = true;
            let size = s.offers.configure;
            s.configure(size, &[]);
        }
    }
    wl_surface::Request::SetBufferScale { scale } => s.say(format!("buffer scale {scale}")),
    wl_surface::Request::Destroy => {
        let _ = o;
        s.say("surface destroyed");
    }
    _ => {}
});
requests!(WpViewporter, |_s, _o, r, i| {
    if let wp_viewporter::Request::GetViewport { id, .. } = r {
        i.init(id, ());
    }
});
requests!(WpViewport, |s, _o, r, _i| {
    if let wp_viewport::Request::SetDestination { width, height } = r {
        s.say(format!("shown {width}x{height}"));
    }
});
requests!(WpFractionalScaleManagerV1, |s, _o, r, i| {
    if let wp_fractional_scale_manager_v1::Request::GetFractionalScale { id, .. } = r {
        let scale = i.init(id, ());
        scale.preferred_scale(s.offers.fractional.unwrap());
        s.scale = Some(scale);
    }
});
requests!(WpFractionalScaleV1, |_s, _o, _r, _i| ());
requests!(WpPresentation, |s, _o, r, i| {
    if let wp_presentation::Request::Feedback { callback, .. } = r {
        s.feedback.push(i.init(callback, ()));
        s.say("feedback");
    }
});
requests!(WpPresentationFeedback, |_s, _o, _r, _i| ());
requests!(XdgWmBase, |s, _o, r, i| match r {
    xdg_wm_base::Request::GetXdgSurface { id, .. } => s.xdg = Some(i.init(id, ())),
    xdg_wm_base::Request::Pong { serial } => s.say(format!("pong {serial}")),
    _ => {}
});
requests!(XdgSurface, |s, _o, r, i| match r {
    xdg_surface::Request::GetToplevel { id } => s.toplevel = Some(i.init(id, ())),
    xdg_surface::Request::AckConfigure { serial } => s.say(format!("ack {serial}")),
    xdg_surface::Request::Destroy => s.say("xdg_surface destroyed"),
    _ => {}
});
requests!(XdgToplevel, |s, _o, r, _i| match r {
    xdg_toplevel::Request::SetTitle { title } => s.say(format!("title {title}")),
    xdg_toplevel::Request::SetAppId { app_id } => s.say(format!("app {app_id}")),
    xdg_toplevel::Request::SetFullscreen { output } => {
        let on = s.outputs.iter().find(|(_, o)| Some(*o) == output.as_ref());
        s.say(format!("fullscreen {:?}", on.map(|(i, _)| i)));
    }
    xdg_toplevel::Request::Destroy => s.say("toplevel destroyed"),
    _ => {}
});
requests!(IviApplication, |s, _o, r, i| {
    let ivi_application::Request::SurfaceCreate { ivi_id, id, .. } = r;
    s.ivi = Some(i.init(id, ()));
    s.say(format!("ivi surface {ivi_id}"));
});
requests!(IviSurface, |s, _o, r, _i| {
    let ivi_surface::Request::Destroy = r;
    s.say("ivi surface destroyed");
});
requests!(AglShell, |s, o, r, _i| {
    if s.offers.agl != Some(true) && !matches!(r, agl_shell::Request::Destroy) {
        // As AGL's does.
        o.post_error(agl_shell::Error::InvalidArgument, "not bound");
        return;
    }
    let output = |o: &WlOutput| *s.outputs.iter().find(|(_, x)| *x == o).unwrap().0;
    match r {
        agl_shell::Request::Ready => s.say("agl ready"),
        agl_shell::Request::SetBackground { output: o, .. } => {
            s.say(format!("background of {}", output(&o)));
            let (_, scale, (w, h)) = s.offers.outputs[output(&o)];
            s.configured = true;
            s.configure((w / scale, h / scale), &[]);
        }
        agl_shell::Request::SetPanel {
            output: o, edge, ..
        } => {
            let (_, scale, (w, _)) = s.offers.outputs[output(&o)];
            s.say(format!("panel {:?} of {}", edge, output(&o)));
            s.configured = true;
            s.configure((w / scale, 0), &[]);
        }
        agl_shell::Request::SetActivateRegion {
            x,
            y,
            width,
            height,
            ..
        } => s.say(format!("area {x},{y} {width}x{height}")),
        agl_shell::Request::Destroy => s.say("agl destroyed"),
        _ => {}
    }
});
requests!(WlSimpleShell, |s, _o, r, _i| match r {
    wl_simple_shell::Request::SetName {
        surfaceId: surface_id,
        name,
    } => s.say(format!("name {surface_id} {name}")),
    wl_simple_shell::Request::SetGeometry {
        surfaceId: surface_id,
        x,
        y,
        width,
        height,
    } => s.say(format!("geometry {surface_id} {x},{y} {width}x{height}")),
    wl_simple_shell::Request::SetVisible {
        surfaceId: surface_id,
        visible,
    } => s.say(format!("visible {surface_id} {visible}")),
    _ => {}
});

fn options() -> Options {
    Options {
        title: "a title".into(),
        app_id: "an.app".into(),
        width: 800,
        height: 600,
        shell: Shell::Auto,
        role: None,
        ivi_id: None,
        activation_area: None,
        output: None,
        fullscreen: false,
    }
}

fn open(offers: Offers, options: Options) -> (Compositor, Result<Window, crate::WindowError>) {
    let (compositor, connection) = Compositor::with(offers);
    let window = Window::open_on(connection, options);
    (compositor, window)
}

fn next(window: &Window) -> Event {
    window
        .events()
        .recv_timeout(Duration::from_secs(10))
        .unwrap()
}

fn xdg() -> Offers {
    Offers {
        xdg: true,
        ..Offers::default()
    }
}

#[test]
fn an_xdg_window_is_opened_resized_and_closed() {
    let (compositor, window) = open(xdg(), options());
    let window = window.unwrap();
    assert_eq!(window.shell(), Shell::Xdg);
    assert_eq!((window.size(), window.scale()), ((800, 600), 1.0));
    assert_eq!(window.refresh_rate(), Some(60.0));
    let asked = compositor.until("ack");
    for said in ["title a title", "app an.app", "pong 7", "shown 800x600"] {
        assert!(asked.iter().any(|a| a == said), "{said}: {asked:?}");
    }

    compositor.act(Do::Configure((1000, 500), vec![]));
    assert_eq!(
        next(&window),
        Event::Resized {
            width: 1000,
            height: 500
        }
    );
    // The size is said before it is acknowledged: a frame presented
    // between the two would be shown at the one before.
    let asked = compositor.until("ack 2");
    assert_eq!(asked[asked.len() - 2], "shown 1000x500");
    // The window's to say again: what it was opened at.
    compositor.act(Do::Configure((0, 0), vec![]));
    assert_eq!(
        next(&window),
        Event::Resized {
            width: 800,
            height: 600
        }
    );

    compositor.act(Do::Configure((800, 600), vec![9]));
    assert_eq!(next(&window), Event::Minimized);
    assert!(window.state().minimized());
    compositor.act(Do::Configure((800, 600), vec![4]));
    assert_eq!(next(&window), Event::Restored);

    compositor.act(Do::Close);
    assert_eq!(next(&window), Event::CloseRequested);
    drop(window);
    let asked = compositor.until("surface destroyed");
    let of = |what: &str| asked.iter().position(|a| a == what).unwrap();
    assert!(of("toplevel destroyed") < of("xdg_surface destroyed"));
    assert!(of("xdg_surface destroyed") < of("surface destroyed"));
}

#[test]
fn a_fractional_scale_keeps_the_pixels_asked_for_and_follows_after() {
    let (compositor, window) = open(
        Offers {
            fractional: Some(180),
            ..xdg()
        },
        Options {
            width: 1200,
            height: 900,
            ..options()
        },
    );
    let window = window.unwrap();
    assert_eq!((window.size(), window.scale()), ((1200, 900), 1.5));
    let asked = compositor.until("ack");
    assert!(asked.iter().any(|a| a == "shown 800x600"), "{asked:?}");
    // Moved to another display: the same logical size, in other pixels.
    compositor.act(Do::Scale(240));
    assert_eq!(next(&window), Event::ScaleChanged { scale: 2.0 });
    assert_eq!(
        next(&window),
        Event::Resized {
            width: 1600,
            height: 1200
        }
    );
}

#[test]
fn outputs_whole_scales_are_followed_where_the_surface_has_none_of_its_own() {
    let two = vec![("A-1", 1, (1920, 1080)), ("B-1", 2, (3840, 2160))];
    let (compositor, window) = open(
        Offers {
            outputs: two.clone(),
            ..xdg()
        },
        options(),
    );
    let window = window.unwrap();
    compositor.act(Do::Enter(1));
    assert_eq!(next(&window), Event::ScaleChanged { scale: 2.0 });
    assert_eq!(
        next(&window),
        Event::Resized {
            width: 1600,
            height: 1200
        }
    );

    // Back to the first's, when the second is unplugged.
    compositor.act(Do::Enter(0));
    compositor.act(Do::Unplug(1));
    assert_eq!(next(&window), Event::ScaleChanged { scale: 1.0 });

    // With no viewport the scale it is opened at stays: a buffer that is
    // not a multiple of the surface's ends the connection.
    let (compositor, window) = open(
        Offers {
            outputs: two.into_iter().rev().collect(),
            viewporter: false,
            ..xdg()
        },
        options(),
    );
    let window = window.unwrap();
    assert_eq!((window.size(), window.scale()), ((800, 600), 2.0));
    let asked = compositor.until("ack");
    assert!(asked.iter().any(|a| a == "buffer scale 2"), "{asked:?}");
    compositor.act(Do::Enter(1));
    compositor.act(Do::Close);
    assert_eq!(next(&window), Event::CloseRequested);
}

#[test]
fn fullscreen_is_asked_for_on_the_output_named() {
    let offers = Offers {
        outputs: vec![("A-1", 1, (1920, 1080)), ("B-1", 1, (1280, 720))],
        ..xdg()
    };
    let wanted = |output: &str| Options {
        output: Some(output.into()),
        fullscreen: true,
        ..options()
    };
    let (compositor, window) = open(offers.clone(), wanted("B-1"));
    let window = window.unwrap();
    assert_eq!(
        (window.size(), window.refresh_rate()),
        ((1280, 720), Some(30.0))
    );
    compositor.until("fullscreen Some(1)");
    let (compositor, window) = open(offers.clone(), wanted("0"));
    assert_eq!(window.unwrap().size(), (1920, 1080));
    compositor.until("fullscreen Some(0)");
    let (_compositor, window) = open(offers, wanted("C-1"));
    assert_eq!(
        window.unwrap_err().to_string(),
        "no output C-1: the compositor has A-1, B-1"
    );
}

#[test]
fn agl_s_background_fills_its_output_before_the_screen_is_shown() {
    let offers = Offers {
        agl: Some(true),
        ..xdg()
    };
    let (compositor, window) = open(
        offers.clone(),
        Options {
            shell: Shell::Agl,
            activation_area: Some(Area {
                x: 0,
                y: 80,
                width: 1920,
                height: 900,
            }),
            ..options()
        },
    );
    let window = window.unwrap();
    assert_eq!(window.size(), (1920, 1080));
    // Not before it has a frame: AGL's compositor ends on a background with
    // none. What is acknowledged here is configured once the window is open.
    compositor.act(Do::Configure((1920, 1080), vec![]));
    let mut asked = compositor.until("ack 2");
    assert!(!asked.iter().any(|a| a == "agl ready"), "{asked:?}");
    window.drawn()();
    asked.extend(compositor.until("agl ready"));
    window.drawn()();
    let of = |what: &str| asked.iter().position(|a| a == what).unwrap();
    // The role first, then what is behind what; ready when it has its size.
    assert!(of("commit") < of("background of 0"));
    assert!(of("background of 0") < of("area 0,80 1920x900"));
    assert!(of("area 0,80 1920x900") < of("ack 1"));
    drop(window);
    // Once alone.
    let after = compositor.until("agl destroyed");
    assert!(!after.iter().any(|a| a == "agl ready"), "{after:?}");

    let (compositor, window) = open(
        offers,
        Options {
            height: 64,
            role: Some(Role::PanelTop),
            ..options()
        },
    );
    let window = window.unwrap();
    assert_eq!((window.shell(), window.size()), (Shell::Agl, (1920, 64)));
    compositor.until("panel Value(Top) of 0");
}

#[test]
fn agl_s_shell_is_left_to_who_manages_the_screen() {
    let offers = Offers {
        agl: Some(false),
        ..xdg()
    };
    // Another has it.
    let (_compositor, window) = open(
        offers.clone(),
        Options {
            shell: Shell::Agl,
            ..options()
        },
    );
    let why = window.unwrap_err().to_string();
    assert!(why.contains("another client has"), "{why}");
    // An application's window does not ask.
    for shell in [Shell::Auto, Shell::Agl] {
        let (compositor, window) = open(
            offers.clone(),
            Options {
                shell,
                role: Some(Role::Window),
                ..options()
            },
        );
        assert_eq!(window.unwrap().shell(), Shell::Xdg);
        let asked = compositor.until("surface destroyed");
        assert!(!asked.iter().any(|a| a == "agl bound"), "{asked:?}");
    }
}

#[test]
fn an_ivi_surface_has_its_id_and_is_laid_out_by_the_controller() {
    let (compositor, window) = open(
        Offers { ivi: true, ..xdg() },
        Options {
            ivi_id: Some(9),
            ..options()
        },
    );
    let window = window.unwrap();
    // Shown at the size asked until it is told another.
    assert_eq!((window.shell(), window.size()), (Shell::Ivi, (800, 600)));
    compositor.until("ivi surface 9");
    compositor.act(Do::IviConfigure(1024, 768));
    assert_eq!(
        next(&window),
        Event::Resized {
            width: 1024,
            height: 768
        }
    );
    drop(window);
    let asked = compositor.until("surface destroyed");
    assert!(
        asked.iter().any(|a| a == "ivi surface destroyed"),
        "{asked:?}"
    );
}

#[test]
fn a_simple_shell_s_client_lays_itself_out() {
    let (compositor, window) = open(
        Offers {
            simple: true,
            ..Offers::default()
        },
        Options {
            fullscreen: true,
            ..options()
        },
    );
    let window = window.unwrap();
    assert_eq!(
        (window.shell(), window.size()),
        (Shell::Simple, (1920, 1080))
    );
    let asked = compositor.until("visible 42 1");
    assert!(asked.iter().any(|a| a == "name 42 an.app"), "{asked:?}");
    assert!(
        asked.iter().any(|a| a == "geometry 42 0,0 1920x1080"),
        "{asked:?}"
    );
}

#[test]
fn an_output_on_its_side_is_filled() {
    let (compositor, window) = open(
        Offers {
            simple: true,
            turned: true,
            ..Offers::default()
        },
        Options {
            fullscreen: true,
            ..options()
        },
    );
    assert_eq!(window.unwrap().size(), (1080, 1920));
    let asked = compositor.until("visible 42 1");
    assert!(
        asked.contains(&"geometry 42 0,0 1080x1920".to_owned()),
        "{asked:?}"
    );
}

#[test]
fn a_frame_s_blank_is_told() {
    let (compositor, window) = open(
        Offers {
            presentation: true,
            ..xdg()
        },
        options(),
    );
    let window = window.unwrap();
    compositor.until("feedback");
    compositor.act(Do::Show);
    let Event::Vblank(blank) = next(&window) else {
        panic!("not a blank");
    };
    assert!((blank.hz - 60.0).abs() < 0.01);
    assert!(Instant::now().duration_since(blank.at) < Duration::from_secs(5));
    // And again, a while after.
    compositor.until("feedback");
}

#[test]
fn a_connection_that_ends_is_told_last() {
    let (compositor, window) = open(xdg(), options());
    let window = window.unwrap();
    compositor.until("ack");
    compositor.act(Do::Refuse);
    assert_eq!(next(&window), Event::Lost);
    assert!(window
        .events()
        .recv_timeout(Duration::from_secs(5))
        .is_err());
}

#[test]
fn a_shell_that_is_not_there_is_said() {
    let why = |offers: Offers, options: Options| open(offers, options).1.unwrap_err().to_string();
    let named = |shell| Options { shell, ..options() };
    assert!(why(Offers::default(), options()).contains("no shell known here"));
    assert!(why(xdg(), named(Shell::Ivi)).contains("ivi_application"));
    assert!(why(xdg(), named(Shell::Simple)).contains("wl_simple_shell"));
    assert!(why(xdg(), named(Shell::Agl)).contains("agl_shell"));
    let ivi = Offers {
        ivi: true,
        ..Offers::default()
    };
    assert!(why(ivi, named(Shell::Ivi)).contains("by an ID"));
    let panel = Options {
        role: Some(Role::PanelLeft),
        ..named(Shell::Xdg)
    };
    assert!(why(xdg(), panel).contains("they are AGL's"));
    // What would change nothing is refused, not passed over.
    let area = Area {
        x: 0,
        y: 0,
        width: 1,
        height: 1,
    };
    let options = Options {
        activation_area: Some(area),
        ..options()
    };
    assert!(why(xdg(), options).contains("background's alone"));
    let options = Options {
        output: Some("A-1".into()),
        ..self::options()
    };
    assert!(why(xdg(), options).contains("for a fullscreen window"));
}

// Input.

/// A window on a compositor with a seat of this version, once its devices
/// have been taken.
fn seated(version: u32, offers: Offers) -> (Compositor, Window) {
    let (compositor, window) = open(
        Offers {
            seat: Some(version),
            ..offers
        },
        options(),
    );
    compositor.until("devices");
    (compositor, window.unwrap())
}

impl Server {
    fn mouse_enters(&self, serial: u32, x: f64, y: f64) {
        let surface = self.surface.as_ref().unwrap();
        self.pointer.as_ref().unwrap().enter(serial, surface, x, y);
    }

    fn keyboard_enters(&self, modifiers: u32) {
        let keyboard = self.keyboard.as_ref().unwrap();
        keyboard.enter(1, self.surface.as_ref().unwrap(), Vec::new());
        keyboard.modifiers(1, modifiers, 0, 0, 0);
    }

    fn keymap(&self, text: &[u8]) {
        use std::io::{Seek, Write};
        use std::os::fd::AsFd;
        let mut file = std::fs::File::from(
            rustix::fs::memfd_create("keymap", rustix::fs::MemfdFlags::CLOEXEC).unwrap(),
        );
        file.write_all(text).unwrap();
        // Read to its end by another, as one file sent to many is.
        file.seek(std::io::SeekFrom::End(0)).unwrap();
        self.keyboard.as_ref().unwrap().keymap(
            wl_keyboard::KeymapFormat::XkbV1,
            file.as_fd(),
            text.len() as u32,
        );
    }

    fn key(&self, code: u32, pressed: bool) {
        self.keyboard.as_ref().unwrap().key(
            1,
            1,
            code,
            if pressed {
                wl_keyboard::KeyState::Pressed
            } else {
                wl_keyboard::KeyState::Released
            },
        );
    }
}

const LEFT: u32 = 0x110;
const KEY_A: u32 = 30;
const KEY_LEFTSHIFT: u32 = 42;

fn button(pressed: bool, x: f64, y: f64) -> Event {
    Event::MouseButton {
        button: 1,
        pressed,
        x,
        y,
    }
}

#[test]
fn the_mouse_is_told_in_the_window_s_pixels_and_let_go_as_it_leaves() {
    let (compositor, window) = seated(
        9,
        Offers {
            fractional: Some(180),
            ..xdg()
        },
    );
    compositor.say(|s| {
        s.mouse_enters(5, 10.0, 20.0);
        let pointer = s.pointer.as_ref().unwrap();
        pointer.frame();
        pointer.motion(1, 11.0, 20.5);
        pointer.button(6, 1, LEFT, wl_pointer::ButtonState::Pressed);
        // A button there is no name for.
        pointer.button(6, 1, 0x11f, wl_pointer::ButtonState::Pressed);
        pointer.frame();
        pointer.leave(7, s.surface.as_ref().unwrap());
        pointer.frame();
        // Not over it: nobody's.
        pointer.motion(1, 1.0, 1.0);
    });
    assert_eq!(next(&window), Event::MouseMoved { x: 15.0, y: 30.0 });
    assert_eq!(next(&window), Event::MouseMoved { x: 16.5, y: 30.75 });
    assert_eq!(next(&window), button(true, 16.5, 30.75));
    assert_eq!(next(&window), button(false, 16.5, 30.75));
    assert_eq!(next(&window), Event::MouseLeft);
    compositor.act(Do::Close);
    assert_eq!(next(&window), Event::CloseRequested);
}

#[test]
fn a_wheel_s_notches_and_two_fingers_are_told_by_the_frame() {
    use wl_pointer::{Axis, AxisSource};
    let scrolled = |delta_x, delta_y, touchpad| Event::Scroll {
        x: 1.0,
        y: 2.0,
        delta_x,
        delta_y,
        touchpad,
    };
    let (compositor, window) = seated(9, xdg());
    compositor.say(|s| {
        s.mouse_enters(5, 1.0, 2.0);
        let pointer = s.pointer.as_ref().unwrap();
        // Half a notch, whatever the distance is said to be.
        pointer.axis_source(AxisSource::Wheel);
        pointer.axis_value120(Axis::VerticalScroll, 60);
        pointer.axis(1, Axis::VerticalScroll, 7.5);
        pointer.frame();
        for (x, y) in [(0.0, 20.0), (5.0, 10.0)] {
            pointer.axis_source(AxisSource::Finger);
            pointer.axis(1, Axis::HorizontalScroll, x);
            pointer.axis(1, Axis::VerticalScroll, y);
            pointer.frame();
        }
        pointer.axis_source(AxisSource::Finger);
        pointer.axis_stop(1, Axis::VerticalScroll);
        pointer.axis_stop(1, Axis::HorizontalScroll);
        pointer.frame();
        // Again, with none under way, and one cut off by the mouse leaving.
        pointer.axis_source(AxisSource::Finger);
        pointer.axis_stop(1, Axis::VerticalScroll);
        pointer.frame();
        pointer.axis_source(AxisSource::Finger);
        pointer.axis(1, Axis::VerticalScroll, 10.0);
        pointer.frame();
        pointer.leave(6, s.surface.as_ref().unwrap());
    });
    let ended = Event::ScrollEnded { x: 1.0, y: 2.0 };
    for event in [
        Event::MouseMoved { x: 1.0, y: 2.0 },
        scrolled(0.0, 0.5, false),
        scrolled(0.0, 2.0, true),
        scrolled(0.5, 1.0, true),
        ended.clone(),
        scrolled(0.0, 1.0, true),
        ended,
        Event::MouseLeft,
    ] {
        assert_eq!(next(&window), event);
    }

    // A seat from before frames: each is told as it comes.
    let (compositor, window) = seated(4, xdg());
    compositor.say(|s| {
        s.mouse_enters(5, 1.0, 2.0);
        let pointer = s.pointer.as_ref().unwrap();
        pointer.axis(1, Axis::VerticalScroll, 10.0);
    });
    assert_eq!(next(&window), Event::MouseMoved { x: 1.0, y: 2.0 });
    assert_eq!(next(&window), scrolled(0.0, 1.0, false));
}

fn pinched(pinch: Pinch) -> Event {
    Event::Pinch {
        pinch,
        x: 1.0,
        y: 2.0,
    }
}

#[test]
fn a_pinch_is_told_and_ends_with_the_mouse() {
    let (compositor, window) = seated(9, xdg());
    compositor.say(|s| {
        s.mouse_enters(5, 1.0, 2.0);
        let (pinch, surface) = (s.pinch.as_ref().unwrap(), s.surface.as_ref().unwrap());
        pinch.begin(6, 1, surface, 2);
        pinch.update(1, 0.0, 0.0, 1.5, 180.0);
        pinch.end(6, 1, 0);
        pinch.begin(6, 1, surface, 2);
        s.pointer.as_ref().unwrap().leave(7, surface);
        pinch.update(1, 0.0, 0.0, 1.5, 180.0);
        pinch.end(6, 1, 1);
    });
    for event in [
        Event::MouseMoved { x: 1.0, y: 2.0 },
        pinched(Pinch::Began),
        pinched(Pinch::Changed {
            scale: 1.5,
            turned: std::f64::consts::PI,
        }),
        pinched(Pinch::Ended),
        pinched(Pinch::Began),
        pinched(Pinch::Ended),
        Event::MouseLeft,
    ] {
        assert_eq!(next(&window), event);
    }
}

#[test]
fn each_finger_is_told_from_its_down_to_its_up() {
    let (compositor, window) = seated(9, xdg());
    compositor.say(|s| {
        let (touch, surface) = (s.touch.as_ref().unwrap(), s.surface.as_ref().unwrap());
        // Never down here.
        touch.motion(1, 4, 9.0, 9.0);
        touch.up(1, 1, 4);
        touch.down(1, 1, surface, 0, 1.0, 2.0);
        touch.down(1, 1, surface, 1, 3.0, 4.0);
        touch.motion(1, 0, 5.0, 6.0);
        touch.frame();
        touch.up(1, 1, 0);
        touch.frame();
        // The compositor's number again is another finger.
        touch.down(1, 1, surface, 0, 7.0, 8.0);
        touch.cancel();
        touch.motion(1, 0, 9.0, 9.0);
    });
    let finger = |id, touch, x, y| Event::Touch { id, touch, x, y };
    for event in [
        finger(0, Touch::Down, 1.0, 2.0),
        finger(1, Touch::Down, 3.0, 4.0),
        finger(0, Touch::Moved, 5.0, 6.0),
        finger(0, Touch::Up, 5.0, 6.0),
        finger(2, Touch::Down, 7.0, 8.0),
        finger(1, Touch::Canceled, 3.0, 4.0),
        finger(2, Touch::Canceled, 7.0, 8.0),
    ] {
        assert_eq!(next(&window), event);
    }
    compositor.act(Do::Close);
    assert_eq!(next(&window), Event::CloseRequested);
}

/// The next key told: its keysym, whether it went down, and the state.
fn key(window: &Window) -> (u32, bool, u32) {
    match next(window) {
        Event::Key(key) => (key.keyval, key.pressed, key.state),
        other => panic!("not a key: {other:?}"),
    }
}

#[test]
fn keys_are_the_compositor_s_keymap_s_and_come_up_with_the_focus() {
    let Some(text) = crate::keymap::tests::text("fr", "") else {
        return;
    };
    let (compositor, window) = seated(9, xdg());
    compositor.say(move |s| {
        s.keyboard.as_ref().unwrap().repeat_info(0, 0);
        s.keymap(&text);
        // Before it has the keyboard, none.
        s.key(KEY_A, true);
        // With Shift down already.
        s.keyboard_enters(1);
        s.key(KEY_LEFTSHIFT, false);
        s.keyboard.as_ref().unwrap().modifiers(2, 0, 0, 0, 0);
        s.key(KEY_A, true);
        s.key(KEY_A, false);
        s.key(KEY_LEFTSHIFT, true);
        s.keyboard.as_ref().unwrap().modifiers(3, 1, 0, 0, 0);
        s.key(KEY_A, true);
        s.keyboard
            .as_ref()
            .unwrap()
            .leave(4, s.surface.as_ref().unwrap());
        s.key(KEY_A, false);
    });
    let Event::LayoutChanged(layout) = next(&window) else {
        panic!("not a layout");
    };
    let keycode = (KEY_A + 8) as u16;
    assert_eq!(
        [layout.lookup(keycode, 0, 0), layout.lookup(keycode, 0, 1)],
        [0x71, 0x51]
    );
    const SHIFT: u32 = 0xffe1;
    assert_eq!(next(&window), Event::Modifiers { state: 1 });
    assert_eq!(key(&window), (SHIFT, false, 1));
    assert_eq!(next(&window), Event::Modifiers { state: 0 });
    assert_eq!(key(&window), (0x71, true, 0));
    assert_eq!(key(&window), (0x71, false, 0));
    assert_eq!(key(&window), (SHIFT, true, 0));
    assert_eq!(next(&window), Event::Modifiers { state: 1 });
    assert_eq!(key(&window), (0x51, true, 1));
    // The last down first, and no modifier left.
    assert_eq!(key(&window), (0x51, false, 1));
    assert_eq!(key(&window), (SHIFT, false, 1));
    assert_eq!(next(&window), Event::Modifiers { state: 0 });
    compositor.act(Do::Close);
    assert_eq!(next(&window), Event::CloseRequested);
}

#[test]
fn a_key_held_repeats_until_it_is_up() {
    let Some(text) = crate::keymap::tests::text("us", "") else {
        return;
    };
    let (compositor, window) = seated(9, xdg());
    compositor.say(move |s| {
        s.keyboard.as_ref().unwrap().repeat_info(200, 20);
        s.keymap(&text);
        s.keyboard_enters(0);
        s.key(KEY_LEFTSHIFT, true);
        s.key(KEY_A, true);
    });
    assert!(matches!(next(&window), Event::LayoutChanged(_)));
    assert_eq!(next(&window), Event::Modifiers { state: 0 });
    assert_eq!(key(&window).0, 0xffe1);
    for _ in 0..4 {
        assert_eq!(key(&window), (0x61, true, 0));
    }
    compositor.say(|s| s.key(KEY_A, false));
    while key(&window).1 {}
    // Up, it is not told again; and nor does Shift, still down, repeat.
    std::thread::sleep(Duration::from_millis(60));
    compositor.act(Do::Close);
    assert_eq!(next(&window), Event::CloseRequested);
}

#[test]
fn a_keymap_that_is_none_leaves_the_keys_their_places() {
    let (compositor, window) = seated(9, xdg());
    compositor.say(|s| {
        s.keymap(b"no keymap");
        s.keyboard_enters(0);
        s.key(KEY_A, true);
    });
    let Event::Key(key) = next(&window) else {
        panic!("not a key");
    };
    assert_eq!((key.keycode, key.keyval, key.pressed), (38, 0, true));
}

#[test]
fn a_seat_s_devices_gone_let_go_of_what_they_held() {
    let (compositor, window) = seated(9, xdg());
    compositor.say(|s| {
        s.mouse_enters(5, 1.0, 2.0);
        let (pointer, surface) = (s.pointer.as_ref().unwrap(), s.surface.as_ref().unwrap());
        pointer.button(6, 1, LEFT, wl_pointer::ButtonState::Pressed);
        s.touch.as_ref().unwrap().down(1, 1, surface, 0, 3.0, 4.0);
        s.keyboard_enters(0);
        s.key(KEY_A, true);
        s.seat
            .as_ref()
            .unwrap()
            .capabilities(wl_seat::Capability::empty());
    });
    assert_eq!(next(&window), Event::MouseMoved { x: 1.0, y: 2.0 });
    assert_eq!(next(&window), button(true, 1.0, 2.0));
    assert!(matches!(next(&window), Event::Touch { .. }));
    assert_eq!(key(&window), (0, true, 0));
    assert_eq!(next(&window), button(false, 1.0, 2.0));
    assert_eq!(next(&window), Event::MouseLeft);
    assert_eq!(key(&window), (0, false, 0));
    assert_eq!(next(&window), Event::Modifiers { state: 0 });
    assert_eq!(
        next(&window),
        Event::Touch {
            id: 0,
            touch: Touch::Canceled,
            x: 3.0,
            y: 4.0
        }
    );
    let asked = compositor.until("touch released");
    for gone in ["pointer released", "keyboard released"] {
        assert!(asked.iter().any(|a| a == gone), "{asked:?}");
    }
    // And back.
    compositor.say(|s| {
        s.seat
            .as_ref()
            .unwrap()
            .capabilities(wl_seat::Capability::Touch);
    });
    compositor.until("devices");
}

#[test]
fn the_cursor_is_asked_for_by_name() {
    use fl_input::MouseCursor;
    let (compositor, window) = seated(9, xdg());
    let mut cursor = window.cursor();
    // Chosen before the mouse is there: shown as it comes.
    cursor.activate("text");
    compositor.say(|s| s.mouse_enters(5, 1.0, 2.0));
    let asked = compositor.until("shape 5 Value(Text)");
    assert!(
        asked
            .iter()
            .all(|a| !a.starts_with("shape") || a.contains("5")),
        "{asked:?}"
    );
    cursor.activate("none");
    compositor.until("no cursor 5");
    cursor.activate("pointer");
    compositor.until("shape 5 Value(Pointer)");
    // Its serial is the last the mouse came by.
    compositor.say(|s| {
        s.pointer
            .as_ref()
            .unwrap()
            .leave(6, s.surface.as_ref().unwrap());
        s.mouse_enters(7, 1.0, 2.0);
    });
    compositor.until("shape 7 Value(Pointer)");
    drop(window);
    // To no window, and no harm.
    cursor.activate("wait");
}

/// Where a compositor takes no cursor by name, it is drawn from a theme: of
/// the window's scale, and shown at the size it is at one.
#[test]
fn the_cursor_is_the_theme_s_where_it_has_no_name() {
    // `XCURSOR_THEME` and the rest are the process's: this reads whatever
    // theme there is, and has nothing to say where there is none, but in CI,
    // where there is to be one.
    if xcursor::CursorTheme::load("Adwaita")
        .load_icon("default")
        .is_none()
    {
        assert!(std::env::var_os("CI").is_none(), "no cursor theme");
        return;
    }
    let (compositor, window) = seated(
        9,
        Offers {
            fractional: Some(240),
            shapes: false,
            ..xdg()
        },
    );
    compositor.say(|s| s.mouse_enters(5, 1.0, 2.0));
    let asked = compositor.until("cursor 5 at");
    let side = |said: &str| -> u32 {
        let said = asked.iter().rev().find(|a| a.starts_with(said)).unwrap();
        let (_, size) = said.split_once(' ').unwrap();
        size.split_once('x').unwrap().0.parse().unwrap()
    };
    assert!(asked.iter().any(|a| a == "another surface"), "{asked:?}");
    assert!(side("picture") > side("shown"), "{asked:?}");
    drop(window);
}

#[test]
fn what_is_still_is_told_where_it_is_at_the_scale_there_is_now() {
    let (compositor, window) = seated(
        9,
        Offers {
            fractional: Some(120),
            ..xdg()
        },
    );
    compositor.say(|s| {
        s.mouse_enters(5, 100.0, 50.0);
        let (touch, surface) = (s.touch.as_ref().unwrap(), s.surface.as_ref().unwrap());
        touch.down(1, 1, surface, 0, 10.0, 20.0);
        s.scale.as_ref().unwrap().preferred_scale(240);
        s.pointer
            .as_ref()
            .unwrap()
            .button(6, 1, LEFT, wl_pointer::ButtonState::Pressed);
        touch.up(1, 1, 0);
    });
    assert_eq!(next(&window), Event::MouseMoved { x: 100.0, y: 50.0 });
    assert!(matches!(next(&window), Event::Touch { x: 10.0, .. }));
    assert_eq!(next(&window), Event::ScaleChanged { scale: 2.0 });
    assert!(matches!(next(&window), Event::Resized { .. }));
    assert_eq!(next(&window), button(true, 200.0, 100.0));
    let up = Event::Touch {
        id: 0,
        touch: Touch::Up,
        x: 20.0,
        y: 40.0,
    };
    assert_eq!(next(&window), up);
}

/// A key's release the compositor sends late, but before it is asked whether
/// the key is still down: no repeat is made of the time between.
#[test]
fn a_release_on_its_way_stops_the_repeat() {
    let Some(text) = crate::keymap::tests::text("us", "") else {
        return;
    };
    let (compositor, window) = seated(9, xdg());
    compositor.say(move |s| {
        s.keyboard.as_ref().unwrap().repeat_info(100, 20);
        s.keymap(&text);
        s.keyboard_enters(0);
        s.key(KEY_A, true);
    });
    // Held up as the repeat comes due, with the key let go meanwhile.
    compositor.say(|s| {
        std::thread::sleep(Duration::from_millis(200));
        s.key(KEY_A, false);
    });
    assert!(matches!(next(&window), Event::LayoutChanged(_)));
    assert_eq!(next(&window), Event::Modifiers { state: 0 });
    assert_eq!(key(&window), (0x61, true, 0));
    assert_eq!(key(&window), (0x61, false, 0));
}

#[test]
fn a_compositor_that_repeats_keys_itself_does() {
    let (compositor, window) = seated(10, xdg());
    compositor.say(|s| {
        let keyboard = s.keyboard.as_ref().unwrap();
        keyboard.repeat_info(0, 0);
        s.keyboard_enters(0);
        s.key(KEY_A, true);
        keyboard.key(1, 1, KEY_A, wl_keyboard::KeyState::Repeated);
        s.key(KEY_A, false);
    });
    for pressed in [true, true, false] {
        assert_eq!(key(&window).1, pressed);
    }
}

/// With no keymap a modifier is one still, and no key is left without a name.
#[test]
fn keys_with_no_keymap_are_a_us_keyboard_s() {
    const ENTER: u32 = 28;
    let (compositor, window) = seated(9, xdg());
    compositor.say(|s| {
        s.keyboard_enters(0);
        for code in [KEY_LEFTSHIFT, ENTER] {
            s.key(code, true);
        }
        for code in [ENTER, KEY_LEFTSHIFT] {
            s.key(code, false);
        }
    });
    assert_eq!(key(&window), (0xffe1, true, 0));
    assert_eq!(key(&window), (0xff0d, true, 1));
    assert_eq!(key(&window), (0xff0d, false, 1));
    assert_eq!(key(&window), (0xffe1, false, 1));
}

#[test]
fn modifiers_said_before_the_keyboard_is_given_are_told_with_it() {
    let Some(text) = crate::keymap::tests::text("us", "") else {
        return;
    };
    let (compositor, window) = seated(9, xdg());
    compositor.say(move |s| {
        s.keymap(&text);
        let (keyboard, surface) = (s.keyboard.as_ref().unwrap(), s.surface.as_ref().unwrap());
        keyboard.modifiers(1, 4, 0, 0, 0);
        keyboard.enter(1, surface, Vec::new());
        keyboard.leave(1, surface);
        // Given back: what was held before is not held now.
        keyboard.enter(1, surface, Vec::new());
        s.key(KEY_A, true);
    });
    assert!(matches!(next(&window), Event::LayoutChanged(_)));
    assert_eq!(next(&window), Event::Modifiers { state: 4 });
    assert_eq!(next(&window), Event::Modifiers { state: 0 });
    assert_eq!(key(&window), (0x61, true, 0));
}

#[test]
fn a_keymap_shorter_than_it_is_said_to_be_is_read() {
    use std::os::fd::AsFd;
    let Some(text) = crate::keymap::tests::text("us", "") else {
        return;
    };
    let (compositor, window) = seated(9, xdg());
    compositor.say(move |s| {
        let file = tempfile(&text[..text.len() - 1]);
        s.keyboard.as_ref().unwrap().keymap(
            wl_keyboard::KeymapFormat::XkbV1,
            file.as_fd(),
            text.len() as u32,
        );
    });
    assert!(matches!(next(&window), Event::LayoutChanged(_)));
}

fn tempfile(text: &[u8]) -> std::fs::File {
    use std::io::Write;
    let mut file = std::fs::File::from(
        rustix::fs::memfd_create("keymap", rustix::fs::MemfdFlags::CLOEXEC).unwrap(),
    );
    file.write_all(text).unwrap();
    file
}

/// Seats come and go, of the first version too, which has no release.
#[test]
fn a_seat_is_taken_as_it_comes_and_let_go_as_it_goes() {
    let (compositor, window) = seated(1, xdg());
    compositor.say(|s| {
        s.mouse_enters(5, 1.0, 2.0);
        let gone = s.seats.remove(0);
        s.display.remove_global::<Server>(gone);
    });
    assert_eq!(next(&window), Event::MouseMoved { x: 1.0, y: 2.0 });
    assert_eq!(next(&window), Event::MouseLeft);
    compositor.say(|s| {
        let new = s.display.create_global::<Server, WlSeat, _>(9, ());
        s.seats.push(new);
    });
    compositor.until("devices");
    compositor.say(|s| s.mouse_enters(6, 3.0, 4.0));
    assert_eq!(next(&window), Event::MouseMoved { x: 3.0, y: 4.0 });
    compositor.until("shape 6");
}

#[test]
fn a_keyboard_beside_the_one_in_use_does_not_change_its_layout() {
    let (Some(fr), Some(us)) = (
        crate::keymap::tests::text("fr", ""),
        crate::keymap::tests::text("us", ""),
    ) else {
        return;
    };
    let (compositor, window) = seated(9, xdg());
    compositor.say(move |s| {
        s.keymap(&fr);
        s.keyboard_enters(0);
        let new = s.display.create_global::<Server, WlSeat, _>(9, ());
        s.seats.push(new);
    });
    compositor.until("devices");
    let Event::LayoutChanged(french) = next(&window) else {
        panic!("not a layout");
    };
    assert_eq!(next(&window), Event::Modifiers { state: 0 });
    compositor.say(move |s| {
        s.keymap(&us);
        s.keyboard_enters(0);
        s.key(KEY_A, true);
    });
    // Only as it is given the window.
    let Event::LayoutChanged(american) = next(&window) else {
        panic!("not a layout");
    };
    assert_ne!(french, american);
    assert_eq!(next(&window), Event::Modifiers { state: 0 });
    assert_eq!(key(&window).0, 0x61);
}

// The clipboard.

impl Server {
    /// The selection is this, as a client with the keyboard is told it.
    fn selects(&mut self, kinds: &[&str]) -> WlDataOffer {
        let device = self.device.as_ref().unwrap();
        let client = device.client().unwrap();
        let offer = client
            .create_resource::<WlDataOffer, (), Server>(&self.display, device.version(), ())
            .unwrap();
        device.data_offer(&offer);
        for kind in kinds {
            offer.offer((*kind).into());
        }
        offer
    }

    fn selected(&mut self, kinds: &[&str]) {
        let offer = self.selects(kinds);
        self.device.as_ref().unwrap().selection(Some(&offer));
    }

    /// What the window gives who pastes what it copied, as `kind`.
    fn pastes(&self, kind: &str) -> std::fs::File {
        use std::os::fd::AsFd;
        let (from, to) = std::io::pipe().unwrap();
        self.source.as_ref().unwrap().send(kind.into(), to.as_fd());
        std::os::fd::OwnedFd::from(from).into()
    }
}

/// Has the compositor do it, and waits until the window has been told.
fn told(compositor: &Compositor, window: &Window, what: impl FnOnce(&mut Server) + Send + 'static) {
    compositor.say(what);
    // Where nothing else puts the mouse.
    compositor.say(|s| s.mouse_enters(90, 90.0, 90.0));
    while !matches!(next(window), Event::MouseMoved { x, .. } if x == 90.0) {}
}

use fl_input::text::Clipboard as _;

#[test]
fn what_another_application_copied_is_pasted() {
    let (compositor, window) = seated(5, xdg());
    let mut clipboard = window.clipboard();
    assert!(!clipboard.has_text());
    assert_eq!(clipboard.text(), None);

    told(&compositor, &window, |s| {
        s.pasted = Some("a 😄\n");
        s.selected(&["text/html", "text/plain", "TEXT/PLAIN;charset=UTF-8"]);
    });
    // Known without asking for it.
    assert!(clipboard.has_text());
    assert_eq!(clipboard.text().as_deref(), Some("a 😄\n"));
    // As the type it is sure of, by the name it was given.
    compositor.until("asked TEXT/PLAIN;charset=UTF-8");

    // One that has no text, after it: the one before is let go of.
    told(&compositor, &window, |s| s.selected(&["image/png"]));
    compositor.until("offer destroyed");
    assert!(!clipboard.has_text());
    assert_eq!(clipboard.text(), None);

    // What is dragged over the window is not the clipboard.
    told(&compositor, &window, |s| s.selected(&["UTF8_STRING"]));
    compositor.until("offer destroyed");
    told(&compositor, &window, |s| {
        let offer = s.selects(&["image/png"]);
        let surface = s.surface.clone().unwrap();
        let device = s.device.as_ref().unwrap();
        device.enter(8, &surface, 1.0, 1.0, Some(&offer));
    });
    assert!(clipboard.has_text());
    // Nor is it let go of while it is there, which would end the drag.
    // What the window asks for next is heard after all it asked before.
    compositor.say(|s| s.mouse_enters(91, 1.0, 1.0));
    let asked = compositor.until("shape 91");
    assert!(!asked.iter().any(|a| a == "offer destroyed"), "{asked:?}");
    compositor.say(|s| s.device.as_ref().unwrap().leave());
    compositor.until("offer destroyed");
    told(&compositor, &window, |s| {
        s.device.as_ref().unwrap().selection(None)
    });
    assert!(!clipboard.has_text());
}

#[test]
fn what_is_copied_is_given_to_who_pastes() {
    use std::io::Read;
    let (compositor, window) = seated(5, xdg());
    let mut clipboard = window.clipboard();
    // Before the user has done anything the compositor would take none.
    clipboard.set_text("early");
    assert_eq!(clipboard.text().as_deref(), Some("early"));

    told(&compositor, &window, |s| {
        s.mouse_enters(5, 1.0, 1.0);
        let pointer = s.pointer.as_ref().unwrap();
        pointer.button(33, 1, LEFT, wl_pointer::ButtonState::Pressed);
    });
    // More than a pipe holds, to one who reads it late.
    let text = "fl 😄 ".repeat(40_000);
    clipboard.set_text(&text);
    compositor.until("copied 33");
    let (give, given) = channel();
    compositor.say(move |s| {
        let pasted = [s.pastes("UTF8_STRING"), s.pastes("image/png")];
        give.send((pasted, s.kinds.clone())).unwrap();
    });
    let ([mut as_text, mut as_picture], kinds) = given.recv().unwrap();
    assert_eq!(
        kinds[..3],
        ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"]
    );
    std::thread::sleep(Duration::from_millis(50));
    let mut got = String::new();
    as_text.read_to_string(&mut got).unwrap();
    assert!(got == text, "{} bytes of {}", got.len(), text.len());
    // What it is not is nothing.
    assert_eq!(as_picture.read(&mut [0]).unwrap(), 0);

    // The compositor tells the window its own: nothing is asked of it.
    told(&compositor, &window, |s| {
        let kinds = s.kinds.clone();
        s.selected(&kinds.iter().map(String::as_str).collect::<Vec<_>>());
    });
    assert!(clipboard.text() == Some(text));

    // Another application copies: the window's is gone.
    told(&compositor, &window, |s| {
        s.source.take().unwrap().cancelled();
        s.pasted = Some("theirs");
        s.selected(&["text/plain"]);
    });
    let asked = compositor.until("source destroyed");
    assert!(!asked.iter().any(|a| a.starts_with("asked")), "{asked:?}");
    assert_eq!(clipboard.text().as_deref(), Some("theirs"));
    clipboard.clear();
    compositor.until("cleared 33");
    assert_eq!(clipboard.text(), None);
}

/// Two copies, the first of which the window is told of after the second is
/// made. The second is the clipboard, and the first is let go of, whether
/// or not the compositor says it is no longer wanted.
#[test]
fn a_copy_told_of_late_does_not_end_the_next() {
    let (compositor, window) = seated(5, xdg());
    let mut clipboard = window.clipboard();
    told(&compositor, &window, |s| {
        s.keyboard_enters(0);
        s.key(KEY_A, true);
    });
    clipboard.set_text("first");
    clipboard.set_text("second");
    let asked = compositor.until("source destroyed");
    assert_eq!(asked.iter().filter(|a| *a == "copied 1").count(), 1);
    compositor.until("copied 1");
    let selects = |s: &mut Server| {
        let kinds = s.kinds.clone();
        s.selected(&kinds.iter().map(String::as_str).collect::<Vec<_>>());
    };
    told(&compositor, &window, selects);
    assert_eq!(clipboard.text().as_deref(), Some("second"));

    // Another's, with the keyboard elsewhere: what it is is not told, and
    // the window's own is no longer it.
    told(&compositor, &window, |s| {
        s.source.take().unwrap().cancelled()
    });
    assert!(!clipboard.has_text());
    assert_eq!(clipboard.text(), None);
}

/// GNOME's clipboard manager puts back what was copied when it goes, and what
/// another application copied may be on its way as the window copies: what is
/// said before the compositor has the window's does not end it.
#[test]
fn what_was_said_before_a_copy_does_not_end_it() {
    let (compositor, window) = seated(5, xdg());
    let mut clipboard = window.clipboard();
    let pressed = |serial| {
        move |s: &mut Server| {
            s.mouse_enters(5, 1.0, 1.0);
            let pointer = s.pointer.as_ref().unwrap();
            pointer.button(serial, 1, LEFT, wl_pointer::ButtonState::Pressed);
        }
    };
    told(&compositor, &window, pressed(33));
    told(&compositor, &window, |s| {
        s.pasted = Some("put back");
        s.copying = Some(|s| {
            s.selected(&["text/plain"]);
            let kinds = s.kinds.clone();
            s.selected(&kinds.iter().map(String::as_str).collect::<Vec<_>>());
        });
    });
    clipboard.set_text("first");
    compositor.until("copied 33");
    told(&compositor, &window, pressed(34));
    clipboard.set_text("second");
    // There is one throughout: the first goes once there is the second.
    let asked = compositor.until("copied 34");
    assert!(!asked.iter().any(|a| a == "source destroyed"), "{asked:?}");
    compositor.until("source destroyed");
    told(&compositor, &window, |s| s.say("told"));
    let asked = compositor.until("told");
    assert!(!asked.iter().any(|a| a == "source destroyed"), "{asked:?}");
    assert_eq!(clipboard.text().as_deref(), Some("second"));

    // Refused at once: the text is the app's still, until there is another's.
    told(&compositor, &window, pressed(35));
    told(&compositor, &window, |s| {
        s.copying = Some(|s| s.source.take().unwrap().cancelled());
    });
    clipboard.set_text("refused");
    compositor.until("copied 35");
    told(&compositor, &window, |_| ());
    assert_eq!(clipboard.text().as_deref(), Some("refused"));
    told(&compositor, &window, |s| s.selected(&["text/plain"]));
    assert_eq!(clipboard.text().as_deref(), Some("put back"));
}

/// A compositor need not say that it did not take the window's, its number
/// being too old: what it says the clipboard is after that is.
#[test]
fn a_copy_that_was_not_taken_gives_way() {
    let (compositor, window) = seated(5, xdg());
    let mut clipboard = window.clipboard();
    told(&compositor, &window, |s| {
        s.keyboard_enters(0);
        s.key(KEY_A, true);
    });
    clipboard.set_text("mine");
    compositor.until("copied 1");
    told(&compositor, &window, |s| {
        s.pasted = Some("theirs");
        s.selected(&["text/plain"]);
    });
    assert_eq!(clipboard.text().as_deref(), Some("theirs"));
}

/// The app's thread waits for a paste, and so not for long.
#[test]
fn an_application_that_gives_nothing_is_not_waited_for() {
    let (compositor, window) = seated(5, xdg());
    let mut clipboard = window.clipboard();
    told(&compositor, &window, |s| s.selected(&["text/plain"]));
    let begun = Instant::now();
    assert_eq!(clipboard.text(), None);
    let waited = begun.elapsed();
    assert!(waited >= Duration::from_millis(900), "{waited:?}");
    assert!(waited < Duration::from_secs(5), "{waited:?}");
}

#[test]
fn the_clipboard_outlives_the_window_as_the_app_s_own() {
    let (compositor, window) = seated(5, xdg());
    let mut clipboard = window.clipboard();
    told(&compositor, &window, |s| {
        s.keyboard_enters(0);
        s.key(KEY_A, true);
    });
    clipboard.set_text("kept");
    compositor.until("copied 1");
    drop(window);
    // No one is left to answer for it.
    let asked = compositor.until("surface destroyed");
    for gone in ["data device released", "source destroyed"] {
        assert!(asked.iter().any(|a| a == gone), "{gone}: {asked:?}");
    }
    assert_eq!(clipboard.text().as_deref(), Some("kept"));
    clipboard.set_text("after");
    assert_eq!(clipboard.text().as_deref(), Some("after"));
}

// Input methods, through the app's text input.

use fl_input::text::{Content, Direct, ImEvent, Purpose, TextInput};
use fl_input::xkb::state;

/// A field of the app's, and the window's text input under it.
struct Typed(TextInput);

impl Typed {
    fn new(window: &Window) -> Typed {
        Typed(TextInput::new(Box::new(window.typing(Box::new(Direct)))))
    }

    /// A field is given the keyboard, with a text and the caret at its end.
    fn field(&mut self, client: i64, text: &str, content: Content) {
        self.0.set_client(client);
        self.0.set_content(content);
        let mut same = [0.0; 16];
        (same[0], same[5], same[10], same[15]) = (1.0, 1.0, 1.0, 1.0);
        self.0.set_editable_transform(same);
        self.0.set_marked_text_rect(10.0, 20.0, 2.0, 16.0);
        let end = text.encode_utf16().count() as i64;
        self.0.set_editing_state(text, end, end, -1, -1);
        self.0.show();
    }

    /// The window's next event, which is of text, done to the field: without
    /// which field it is for.
    fn takes(&mut self, window: &Window) -> Vec<ImEvent> {
        let Event::Text(mut events) = next(window) else {
            panic!("not text");
        };
        for event in &events {
            self.0.im_event(event, &mut Vec::new());
        }
        self.0.im_events_told();
        assert!(matches!(events.remove(0), ImEvent::For(_)));
        events
    }

    fn text(&self) -> String {
        self.0.model().text()
    }
}

fn plain() -> Content {
    Content {
        autocorrect: true,
        suggestions: true,
        ..Content::default()
    }
}

fn preedit(text: &str, cursor: usize) -> ImEvent {
    ImEvent::PreeditChanged {
        text: text.into(),
        cursor,
    }
}

fn by(version: &'static [u32]) -> Offers {
    Offers {
        text: version,
        ..xdg()
    }
}

#[test]
fn an_input_method_composes_in_the_field() {
    // v3, where there are both.
    let (compositor, window) = seated(5, by(&[1, 3]));
    let mut typed = Typed::new(&window);
    typed.field(1, "a😄", plain());
    compositor.say(|s| {
        let surface = s.surface.clone().unwrap();
        s.v3.as_ref().unwrap().enter(&surface);
    });
    let asked = compositor.until("told");
    let asked: Vec<_> = asked.iter().skip_while(|a| *a != "enable").collect();
    assert_eq!(
        asked,
        [
            "enable",
            "content ContentHint(Completion | Spellcheck) Normal",
            "caret 10 20 2 16",
            "around \"a😄\" 5 5",
            "told"
        ]
    );

    compositor.say(|s| {
        let v3 = s.v3.as_ref().unwrap();
        v3.preedit_string(Some("かん".into()), 3, 3);
        v3.done(1);
    });
    assert_eq!(
        typed.takes(&window),
        [ImEvent::PreeditStart, preedit("かん", 1)]
    );
    assert_eq!(typed.text(), "a😄かん");
    // Committed, with the next begun, and what is before the caret deleted:
    // in characters, whatever their width.
    compositor.say(|s| {
        let v3 = s.v3.as_ref().unwrap();
        v3.commit_string(Some("漢".into()));
        v3.preedit_string(Some("じ".into()), -1, -1);
        v3.done(1);
    });
    assert_eq!(
        typed.takes(&window),
        [ImEvent::Commit("漢".into()), preedit("じ", 1)]
    );
    assert_eq!(typed.text(), "a😄漢じ");
    // It is told its own doing, with no cause but itself, and what it
    // composes is none of the text.
    let asked = compositor.until("told");
    assert_eq!(asked, ["around \"a😄漢\" 8 8", "told"]);
    compositor.say(|s| {
        let v3 = s.v3.as_ref().unwrap();
        v3.delete_surrounding_text(7, 0);
        v3.commit_string(Some("!".into()));
        v3.done(2);
    });
    typed.takes(&window);
    assert_eq!(typed.text(), "a!");
    assert_eq!(compositor.until("told"), ["around \"a!\" 2 2", "told"]);

    // The caret's own place, where nothing is composed.
    typed.0.set_caret_rect(30.0, 20.0, 2.0, 16.0);
    assert_eq!(compositor.until("told"), ["caret 30 20 2 16", "told"]);

    // Changed by the app, and then given up.
    typed.0.set_editing_state("b", 1, 1, -1, -1);
    let asked = compositor.until("told");
    assert_eq!(asked, ["around \"b\" 1 1", "cause Other", "told"]);
    compositor.say(|s| {
        let v3 = s.v3.as_ref().unwrap();
        v3.preedit_string(Some("か".into()), 0, 0);
        v3.done(5);
    });
    typed.takes(&window);
    typed.0.hide();
    assert_eq!(compositor.until("told"), ["disable", "told"]);
    assert_eq!(
        typed.takes(&window),
        [preedit("", 0), ImEvent::PreeditEnd],
        "what was composed goes"
    );
    assert_eq!(typed.text(), "b");
    drop(window);
    compositor.until("text input destroyed");
}

#[test]
fn what_is_said_of_one_field_is_not_typed_in_the_next() {
    let (compositor, window) = seated(5, by(&[3]));
    let mut typed = Typed::new(&window);
    compositor.say(|s| {
        let surface = s.surface.clone().unwrap();
        s.v3.as_ref().unwrap().enter(&surface);
    });
    typed.field(1, "", plain());
    compositor.until("told");
    // A password's text is told to no one, but for its length.
    let password = Content {
        obscured: true,
        ..plain()
    };
    typed.field(2, "secret", password);
    let mut asked = Vec::new();
    // Off and on, or on at once, as the window's thread comes to it.
    while !asked.iter().any(|a: &String| a.contains("Password")) {
        asked.extend(compositor.until("told"));
    }
    assert!(!asked.iter().any(|a| a.contains("secret")), "{asked:?}");
    assert!(asked.iter().any(|a| a == "around \"******\" 6 6"));
    // Never from one to the next without the first's end.
    let at = |what| asked.iter().position(|a| a == what);
    assert!(at("disable").is_some() && at("disable") < at("enable"));
    assert!(
        asked.contains(&"content ContentHint(HiddenText | SensitiveData) Password".to_owned()),
        "{asked:?}"
    );
    let states = 1 + asked.iter().filter(|a| *a == "told").count() as u32;
    compositor.say(move |s| {
        let v3 = s.v3.as_ref().unwrap();
        v3.commit_string(Some("late".into()));
        v3.done(1);
        v3.commit_string(Some("x".into()));
        v3.done(states);
    });
    assert_eq!(typed.takes(&window), [ImEvent::Commit("x".into())]);
    assert_eq!(typed.text(), "secretx");
    compositor.until("told");
    compositor.say(move |s| {
        let v3 = s.v3.as_ref().unwrap();
        v3.delete_surrounding_text(1, 0);
        v3.done(states);
    });
    typed.takes(&window);
    assert_eq!(typed.text(), "secret");

    // Another window has it: nothing said after is heard.
    compositor.say(move |s| {
        let surface = s.surface.clone().unwrap();
        let v3 = s.v3.as_ref().unwrap();
        v3.leave(&surface);
        v3.commit_string(Some("not here".into()));
        v3.done(states);
    });
    typed.0.set_client(3);
    compositor.say(|s| {
        s.pointer
            .as_ref()
            .unwrap()
            .enter(9, s.surface.as_ref().unwrap(), 70.0, 1.0);
    });
    while let Ok(event) = window.events().recv_timeout(Duration::from_millis(200)) {
        assert!(!matches!(event, Event::Text(_)), "{event:?}");
    }
}

/// Cleared by the app, as a chat's field is when it sends, what was being
/// composed in it does not come back.
#[test]
fn what_the_app_clears_as_it_is_composed_is_gone() {
    for version in [&[3][..], &[1]] {
        let (compositor, window) = seated(5, by(if version[0] == 3 { &[3] } else { &[1] }));
        let mut typed = Typed::new(&window);
        compositor.say(|s| {
            let surface = s.surface.clone().unwrap();
            match &s.v3 {
                Some(v3) => v3.enter(&surface),
                None => s.keyboard_enters(0),
            }
        });
        typed.field(1, "", plain());
        compositor.until(if version[0] == 3 { "told" } else { "told 1" });
        let compose = |serial, text: &'static str| {
            compositor.say(move |s| match &s.v3 {
                Some(v3) => {
                    v3.preedit_string(Some(text.into()), 0, 0);
                    v3.done(serial);
                }
                None => {
                    let v1 = s.v1.as_ref().unwrap();
                    v1.preedit_string(serial, text.into(), text.into());
                }
            });
        };
        compose(1, "hello");
        loop {
            match next(&window) {
                Event::Text(events) => {
                    for event in &events {
                        typed.0.im_event(event, &mut Vec::new());
                    }
                    break;
                }
                Event::Key(_) | Event::LayoutChanged(_) => {}
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(typed.text(), "hello");
        // As it was told before: the text without what is composed.
        typed.0.set_editing_state("", 0, 0, -1, -1);
        if version[0] == 3 {
            assert_eq!(compositor.until("told"), ["disable", "told"]);
            let asked = compositor.until("told");
            assert_eq!(asked[0], "enable", "{asked:?}");
        } else {
            let asked = compositor.until("told 2");
            assert_eq!(asked[0], "reset", "{asked:?}");
        }
        // What it said by the time before is not heard.
        compose(1, "hellox");
        compose(if version[0] == 3 { 3 } else { 2 }, "y");
        assert_eq!(typed.takes(&window), [preedit("", 0), ImEvent::PreeditEnd]);
        typed.takes(&window);
        assert_eq!(typed.text(), "y");
    }
}

/// What was said of a field the app has left since is not the next one's.
#[test]
fn what_comes_late_is_not_the_next_field_s() {
    let (compositor, window) = seated(5, by(&[3]));
    let mut typed = Typed::new(&window);
    typed.field(1, "", plain());
    compositor.say(|s| {
        let surface = s.surface.clone().unwrap();
        s.v3.as_ref().unwrap().enter(&surface);
    });
    compositor.until("told");
    compositor.say(|s| {
        let v3 = s.v3.as_ref().unwrap();
        v3.commit_string(Some("one".into()));
        v3.done(1);
    });
    let Event::Text(late) = next(&window) else {
        panic!("not text");
    };
    typed.field(2, "two", plain());
    for event in &late {
        typed.0.im_event(event, &mut Vec::new());
    }
    typed.0.im_events_told();
    assert_eq!(typed.text(), "two");
}

#[test]
fn a_keyboard_on_the_screen_types_by_the_first_protocol() {
    let (compositor, window) = seated(5, by(&[1]));
    let mut typed = Typed::new(&window);
    let number = Content {
        purpose: Purpose::Number,
        ..Content::default()
    };
    typed.field(1, "12", number);
    // No one is at the window yet, whose keyboard it would be.
    told(&compositor, &window, |_| ());
    let asked = compositor.until("shape 90");
    assert!(!asked.iter().any(|a| a == "activate"), "{asked:?}");
    compositor.say(|s| {
        let (touch, surface) = (s.touch.as_ref().unwrap(), s.surface.as_ref().unwrap());
        touch.down(3, 0, surface, 0, 1.0, 1.0);
    });
    assert!(matches!(next(&window), Event::Touch { .. }));
    assert_eq!(
        compositor.until("told"),
        [
            "activate",
            "keyboard shown",
            "content ContentHint(0x0) Number",
            "caret 10 20 2 16",
            "around \"12\" 2 2",
            "told 1"
        ]
    );
    compositor.say(|s| {
        let v1 = s.v1.as_ref().unwrap();
        v1.enter(s.surface.as_ref().unwrap());
        v1.modifiers_map(b"Shift\0Control\0".to_vec());
        v1.preedit_string(1, "34".into(), "34".into());
        v1.commit_string(1, "34".into());
    });
    typed.takes(&window);
    assert_eq!(
        typed.takes(&window),
        [ImEvent::Commit("34".into()), ImEvent::PreeditEnd]
    );
    assert_eq!(typed.text(), "1234");
    assert_eq!(compositor.until("told"), ["around \"1234\" 4 4", "told 2"]);
    // Its Backspace: by the text, counted from the caret or, as by some of
    // Weston's, from the start, or as a key, which is let go with it.
    compositor.say(|s| {
        let v1 = s.v1.as_ref().unwrap();
        v1.delete_surrounding_text(-1, 1);
        v1.commit_string(2, String::new());
    });
    typed.takes(&window);
    assert_eq!(typed.text(), "123");
    compositor.until("told 3");
    compositor.say(|s| {
        let v1 = s.v1.as_ref().unwrap();
        v1.delete_surrounding_text(2, 1);
        v1.commit_string(3, String::new());
    });
    typed.takes(&window);
    assert_eq!(typed.text(), "12");
    compositor.until("told 4");
    compositor.say(|s| {
        let v1 = s.v1.as_ref().unwrap();
        v1.keysym(0, 0, 0xff08, 1, 2);
    });
    let key = |window: &Window| loop {
        match next(window) {
            Event::Key(key) => return (key.pressed, key.keycode, key.keyval, key.state),
            Event::LayoutChanged(_) => {}
            other => panic!("{other:?}"),
        }
    };
    assert_eq!(key(&window), (true, 22, 0xff08, state::CONTROL));
    typed.0.hide();
    compositor.until("keyboard hidden");
    compositor.until("deactivate");
    assert_eq!(key(&window), (false, 22, 0xff08, state::CONTROL));
}

/// Where the first protocol's input method goes to another window, what it
/// was composing stays, and it is not taken back unasked.
#[test]
fn a_keyboard_gone_to_another_window_is_left_there() {
    let (compositor, window) = seated(5, by(&[1]));
    let mut typed = Typed::new(&window);
    typed.field(1, "", plain());
    compositor.say(|s| {
        let (touch, surface) = (s.touch.as_ref().unwrap(), s.surface.as_ref().unwrap());
        touch.down(3, 0, surface, 0, 1.0, 1.0);
    });
    assert!(matches!(next(&window), Event::Touch { .. }));
    compositor.until("told 1");
    compositor.say(|s| {
        let v1 = s.v1.as_ref().unwrap();
        v1.enter(s.surface.as_ref().unwrap());
        v1.preedit_string(1, "as".into(), "as".into());
        v1.leave();
    });
    typed.takes(&window);
    assert_eq!(typed.takes(&window), [ImEvent::PreeditSettled("as".into())]);
    assert_eq!(typed.text(), "as");
    typed.0.set_editing_state("changed", 7, 7, -1, -1);
    told(&compositor, &window, |_| ());
    let asked = compositor.until("shape 90");
    let asks = [
        "activate",
        "deactivate",
        "keyboard shown",
        "keyboard hidden",
    ];
    assert!(
        !asked.iter().any(|a| asks.contains(&a.as_str())),
        "{asked:?}"
    );
}

/// Cleared and closed at once, as by a chat's button, or first shown and then
/// hidden, as a password may be.
#[test]
fn what_is_left_of_a_composition_is_for_the_field_that_has_it() {
    let composed = |before: &'static str| {
        let (compositor, window) = seated(5, by(&[1]));
        let mut typed = Typed::new(&window);
        typed.field(1, before, plain());
        compositor.say(|s| {
            let (touch, surface) = (s.touch.as_ref().unwrap(), s.surface.as_ref().unwrap());
            touch.down(3, 0, surface, 0, 1.0, 1.0);
        });
        assert!(matches!(next(&window), Event::Touch { .. }));
        compositor.until("told 1");
        compositor.say(|s| {
            let v1 = s.v1.as_ref().unwrap();
            v1.enter(s.surface.as_ref().unwrap());
            v1.preedit_string(1, "word".into(), "word".into());
        });
        typed.takes(&window);
        (compositor, window, typed)
    };
    for hidden_first in [false, true] {
        let (compositor, window, mut typed) = composed("");
        if hidden_first {
            typed.0.hide();
        }
        typed.0.set_editing_state("", 0, 0, -1, -1);
        typed.0.hide();
        compositor.until("deactivate");
        typed.takes(&window);
        assert_eq!(typed.text(), "");
    }

    let (compositor, window, mut typed) = composed("a😄");
    typed.0.set_content(Content {
        obscured: true,
        ..plain()
    });
    typed.takes(&window);
    assert_eq!(typed.text(), "a😄word");
    let asked = compositor.until("around \"******\" 6 6");
    let mut texts = asked.iter().filter(|a| a.starts_with("around"));
    assert!(!texts.any(|a| a.contains("word")), "{asked:?}");
    // Five at once, of which one is wider than it is told to be.
    compositor.say(|s| {
        let v1 = s.v1.as_ref().unwrap();
        v1.delete_surrounding_text(-5, 5);
        v1.commit_string(9, String::new());
    });
    typed.takes(&window);
    assert_eq!(typed.text(), "a");
}
