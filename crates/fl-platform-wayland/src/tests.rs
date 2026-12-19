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

use wayland_protocols::wp::fractional_scale::v1::server::{
    wp_fractional_scale_manager_v1::{self, WpFractionalScaleManagerV1},
    wp_fractional_scale_v1::WpFractionalScaleV1,
};
use wayland_protocols::wp::presentation_time::server::{
    wp_presentation::{self, WpPresentation},
    wp_presentation_feedback::WpPresentationFeedback,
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
    wl_compositor::{self, WlCompositor},
    wl_output::{self, WlOutput},
    wl_surface::{self, WlSurface},
};
use wayland_server::{
    backend::ClientData, Client, DataInit, Dispatch, Display, DisplayHandle, GlobalDispatch, New,
    Resource,
};

use crate::{Area, Event, Options, Role, Shell, Window};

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
}

struct Server {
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
            let mut server = Server {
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

requests!(WlOutput, |_s, _o, _r, _i| ());
requests!(WlCompositor, |s, _o, r, i| {
    if let wl_compositor::Request::CreateSurface { id } = r {
        let surface = i.init(id, ());
        if let Some(simple) = &s.simple {
            simple.surface_id(&surface, 42);
        }
        s.surface = Some(surface);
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
    let asked = compositor.until("agl ready");
    let of = |what: &str| asked.iter().position(|a| a == what).unwrap();
    // The role first, then what is behind what; ready when it has its size.
    assert!(of("commit") < of("background of 0"));
    assert!(of("background of 0") < of("area 0,80 1920x900"));
    assert!(of("area 0,80 1920x900") < of("ack 1"));
    drop(window);
    compositor.until("agl destroyed");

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
