//! The lease against a compositor of the tests' own, as the window's are
//! (tests.rs). The cards are files: what is leased is only passed on.

#![allow(clippy::all)]

use std::fs::File;
use std::os::fd::{AsFd as _, AsRawFd as _, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::time::Duration;

use wayland_protocols::wp::drm_lease::v1::server::{
    wp_drm_lease_connector_v1::{self, WpDrmLeaseConnectorV1},
    wp_drm_lease_device_v1::{self, WpDrmLeaseDeviceV1},
    wp_drm_lease_request_v1::{self, WpDrmLeaseRequestV1},
    wp_drm_lease_v1::{self, WpDrmLeaseV1},
};
use wayland_server::backend::{ClientData, ClientId, DisconnectReason};
use wayland_server::{
    Client, DataInit, Dispatch, Display, DisplayHandle, GlobalDispatch, New, Resource,
};

use crate::lease::{Change, Granted, Lease, LeaseError, Wanted};

/// The client, which says when it is gone.
struct Goes(Sender<String>);

impl ClientData for Goes {
    fn initialized(&self, _: ClientId) {}
    fn disconnected(&self, _: ClientId, _: DisconnectReason) {
        let _ = self.0.send("gone".into());
    }
}

/// What a compositor has: each card's file, and its displays' names.
type Cards = Vec<(&'static str, Vec<&'static str>)>;

struct Server {
    handle: DisplayHandle,
    cards: Cards,
    devices: Vec<(WpDrmLeaseDeviceV1, usize)>,
    offers: Vec<(WpDrmLeaseConnectorV1, String)>,
    lease: Option<WpDrmLeaseV1>,
    grants: bool,
    said: Sender<String>,
}

type Do = Box<dyn FnOnce(&mut Server) + Send>;

struct Compositor {
    does: Sender<Do>,
    said: Receiver<String>,
}

impl Compositor {
    fn with(cards: Cards, grants: bool) -> (Compositor, wayland_client::Connection) {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let (does, todo) = channel::<Do>();
        let (tell, said) = channel();
        std::thread::spawn(move || {
            let mut display = Display::<Server>::new().unwrap();
            let mut handle = display.handle();
            for card in 0..cards.len() {
                handle.create_global::<Server, WpDrmLeaseDeviceV1, _>(1, card);
            }
            let mut server = Server {
                handle: handle.clone(),
                cards,
                devices: Vec::new(),
                offers: Vec::new(),
                lease: None,
                grants,
                said: tell,
            };
            let goes = Arc::new(Goes(server.said.clone()));
            handle.insert_client(ours, goes).unwrap();
            loop {
                display.dispatch_clients(&mut server).unwrap();
                loop {
                    match todo.try_recv() {
                        Ok(does) => does(&mut server),
                        Err(std::sync::mpsc::TryRecvError::Empty) => break,
                        Err(_) => return,
                    }
                }
                let _ = display.flush_clients();
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        let connection = wayland_client::Connection::from_socket(theirs).unwrap();
        (Compositor { does, said }, connection)
    }

    fn say(&self, what: impl FnOnce(&mut Server) + Send + 'static) {
        self.does.send(Box::new(what)).unwrap();
    }

    fn until(&self, what: &str) {
        loop {
            let said = self.said.recv_timeout(Duration::from_secs(5));
            if said.unwrap_or_else(|_| panic!("not asked: {what}")) == what {
                return;
            }
        }
    }
}

fn node(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("fl-lease-{}-{name}", std::process::id()))
}

fn card(name: &str) -> OwnedFd {
    // Never cut short: another test may have it open.
    let file = File::options()
        .create(true)
        .write(true)
        .truncate(false)
        .open(node(name));
    file.unwrap().into()
}

impl Server {
    /// Offers display `name` of the card that is `device`'s.
    fn offer(&mut self, device: usize, name: &str) {
        let device = self.devices[device].0.clone();
        let client = device.client().unwrap();
        let offer = client
            .create_resource::<WpDrmLeaseConnectorV1, _, Server>(&self.handle, 1, ())
            .unwrap();
        device.connector(&offer);
        offer.name(name.into());
        offer.description(format!("{name}'s panel"));
        offer.connector_id(40 + name.len() as u32);
        offer.done();
        self.offers.push((offer, name.into()));
    }

    fn withdraw(&mut self, name: &str) {
        self.offers.retain(|(offer, of)| {
            if of == name {
                offer.withdrawn();
            }
            of != name
        });
        self.devices[0].0.done();
    }
}

impl GlobalDispatch<WpDrmLeaseDeviceV1, usize> for Server {
    fn bind(
        server: &mut Server,
        _: &DisplayHandle,
        _: &Client,
        device: New<WpDrmLeaseDeviceV1>,
        at: &usize,
        init: &mut DataInit<'_, Server>,
    ) {
        let device = init.init(device, ());
        let (name, displays) = server.cards[*at].clone();
        // One that says nothing is switched away from.
        server.devices.push((device.clone(), *at));
        if name.is_empty() {
            return;
        }
        device.drm_fd(card(name).as_fd());
        for display in displays {
            server.offer(server.devices.len() - 1, display);
        }
        device.done();
    }
}

impl Dispatch<WpDrmLeaseDeviceV1, ()> for Server {
    fn request(
        _: &mut Server,
        _: &Client,
        device: &WpDrmLeaseDeviceV1,
        request: wp_drm_lease_device_v1::Request,
        _: &(),
        _: &DisplayHandle,
        init: &mut DataInit<'_, Server>,
    ) {
        match request {
            wp_drm_lease_device_v1::Request::CreateLeaseRequest { id } => {
                init.init(id, ());
            }
            wp_drm_lease_device_v1::Request::Release => device.released(),
            _ => {}
        }
    }
}

impl Dispatch<WpDrmLeaseConnectorV1, ()> for Server {
    fn request(
        _: &mut Server,
        _: &Client,
        _: &WpDrmLeaseConnectorV1,
        _: wp_drm_lease_connector_v1::Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Server>,
    ) {
    }
}

impl Dispatch<WpDrmLeaseRequestV1, ()> for Server {
    fn request(
        server: &mut Server,
        _: &Client,
        _: &WpDrmLeaseRequestV1,
        request: wp_drm_lease_request_v1::Request,
        _: &(),
        _: &DisplayHandle,
        init: &mut DataInit<'_, Server>,
    ) {
        match request {
            wp_drm_lease_request_v1::Request::RequestConnector { connector } => {
                let name = server.offers.iter().find(|(o, _)| *o == connector);
                let name = name.map_or("withdrawn", |(_, name)| name);
                let _ = server.said.send(format!("asked for {name}"));
            }
            wp_drm_lease_request_v1::Request::Submit { id } => {
                let lease = init.init(id, ());
                if server.grants {
                    lease.lease_fd(card("leased").as_fd());
                    server.lease = Some(lease);
                } else {
                    lease.finished();
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WpDrmLeaseV1, ()> for Server {
    fn request(
        server: &mut Server,
        _: &Client,
        _: &WpDrmLeaseV1,
        _: wp_drm_lease_v1::Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Server>,
    ) {
        let _ = server.said.send("given back".into());
    }
}

fn named(connector: &str) -> Wanted {
    Wanted {
        connector: Some(connector.into()),
        device: None,
    }
}

/// How long these wait for a compositor that does not answer.
const SHORT: Duration = Duration::from_millis(300);

fn open(
    connection: wayland_client::Connection,
    wanted: &Wanted,
    answers: Duration,
) -> Result<(Lease, Granted, Receiver<Change>), LeaseError> {
    let (tx, changes) = channel();
    Lease::open_on(connection, wanted, answers, move |change| {
        let _ = tx.send(change);
    })
    .map(|(lease, granted)| (lease, granted, changes))
}

const LONG: Duration = Duration::from_secs(5);

fn refused(cards: Cards, grants: bool, wanted: &Wanted, answers: Duration) -> String {
    let (_compositor, connection) = Compositor::with(cards, grants);
    open(connection, wanted, answers)
        .map(|_| ())
        .unwrap_err()
        .to_string()
}

fn path(fd: &OwnedFd) -> PathBuf {
    std::fs::read_link(format!("/proc/self/fd/{}", fd.as_raw_fd())).unwrap()
}

#[test]
fn the_display_offered_is_leased_and_given_back() {
    let (compositor, connection) = Compositor::with(vec![("a", vec!["HDMI-A-1"])], true);
    let (lease, granted, _changes) = open(connection, &Wanted::default(), LONG).unwrap();
    assert_eq!(lease.name(), "HDMI-A-1");
    assert_eq!(granted.connector, 48);
    assert_eq!(path(&granted.card), node("leased"));
    compositor.until("asked for HDMI-A-1");
    drop(lease);
    compositor.until("given back");
    compositor.until("gone");
}

#[test]
fn a_display_taken_back_is_asked_for_again_once_offered() {
    let (compositor, connection) = Compositor::with(vec![("a", vec!["HDMI-A-1", "DP-1"])], true);
    let (_lease, _, changes) = open(connection, &named("DP-1"), LONG).unwrap();
    compositor.until("asked for DP-1");
    // Withdrawn as it is leased, which takes nothing from it.
    compositor.say(|s| s.withdraw("DP-1"));
    assert!(changes.recv_timeout(SHORT).is_err());
    compositor.say(|s| s.lease.take().unwrap().finished());
    assert!(matches!(changes.recv_timeout(LONG), Ok(Change::Revoked)));
    compositor.until("given back");
    // The other is not what was asked for.
    assert!(changes.recv_timeout(SHORT).is_err());
    compositor.say(|s| {
        s.offer(0, "DP-1");
        s.devices[0].0.done();
    });
    compositor.until("asked for DP-1");
    let Ok(Change::Granted(granted)) = changes.recv_timeout(LONG) else {
        panic!("not leased again");
    };
    assert_eq!(granted.connector, 44);

    // Refused, it is asked for again after a while, and not at once.
    compositor.say(|s| {
        s.grants = false;
        s.lease.take().unwrap().finished();
    });
    assert!(matches!(changes.recv_timeout(LONG), Ok(Change::Revoked)));
    compositor.until("asked for DP-1");
    let begun = std::time::Instant::now();
    compositor.say(|s| s.grants = true);
    compositor.until("asked for DP-1");
    assert!(begun.elapsed() > Duration::from_millis(800));
    assert!(matches!(changes.recv_timeout(LONG), Ok(Change::Granted(_))));
}

#[test]
fn a_compositor_gone_is_told() {
    let (compositor, connection) = Compositor::with(vec![("a", vec!["DP-1"])], true);
    let (_lease, _, changes) = open(connection, &Wanted::default(), LONG).unwrap();
    drop(compositor);
    assert!(matches!(changes.recv_timeout(LONG), Ok(Change::Ended(_))));
}

#[test]
fn one_of_several_is_to_be_named() {
    let two = || vec![("a", vec!["HDMI-A-1", "DP-1"]), ("b", vec!["DP-1"])];
    let why = refused(two(), true, &Wanted::default(), LONG);
    assert!(why.contains("one is to be named") && why.contains("HDMI-A-1 (HDMI-A-1's panel)"));
    let why = refused(two(), true, &named("DP-1"), LONG);
    assert!(
        why.contains(&format!("on {}", node("b").display())),
        "{why}"
    );
    let why = refused(two(), true, &named("DP-2"), LONG);
    assert!(
        why.contains("does not offer DP-2; it offers HDMI-A-1"),
        "{why}"
    );
    let wanted = Wanted {
        device: Some(node("b")),
        ..named("DP-1")
    };
    let (_compositor, connection) = Compositor::with(two(), true);
    let (lease, _, _) = open(connection, &wanted, LONG).unwrap();
    assert_eq!(lease.name(), "DP-1");
}

#[test]
fn why_there_is_no_lease_is_said() {
    let any = Wanted::default();
    assert!(refused(vec![], true, &any, LONG).contains("no wp_drm_lease_device_v1"));
    assert!(refused(vec![("a", vec![])], true, &any, LONG).contains("offers no display"));
    assert!(refused(vec![("a", vec!["DP-1"])], false, &any, LONG).contains("refuses to lease DP-1"));
    assert!(refused(vec![("", vec![])], true, &any, SHORT).contains("switched away"));
    // One card's silence does not keep another's display back.
    let (_compositor, connection) = Compositor::with(vec![("", vec![]), ("a", vec!["DP-1"])], true);
    assert!(open(connection, &any, SHORT * 3).is_ok());
}

#[test]
fn a_lease_the_compositor_does_not_see_end_is_asked_for_again() {
    let (compositor, connection) = Compositor::with(vec![("a", vec!["DP-1"])], true);
    let (lease, first, changes) = open(connection, &Wanted::default(), LONG).unwrap();
    compositor.until("asked for DP-1");
    let renew = lease.renewer();
    renew(first.number);
    assert!(matches!(changes.recv_timeout(LONG), Ok(Change::Revoked)));
    compositor.until("given back");
    compositor.until("asked for DP-1");
    let Ok(Change::Granted(second)) = changes.recv_timeout(LONG) else {
        panic!("not leased again");
    };
    // Said late of the first, it takes nothing from the second.
    renew(first.number);
    assert!(changes.recv_timeout(SHORT).is_err());
    renew(second.number);
    assert!(matches!(changes.recv_timeout(LONG), Ok(Change::Revoked)));
    drop(lease);
    compositor.until("given back");
}

#[test]
fn a_compositor_that_reads_nothing_is_not_waited_for() {
    let (_theirs, ours) = UnixStream::pair().unwrap();
    let connection = wayland_client::Connection::from_socket(ours).unwrap();
    let why = open(connection, &Wanted::default(), SHORT).map(|_| ());
    assert!(why.unwrap_err().to_string().contains("does not answer"));

    // Nor once it has leased a display.
    let (compositor, connection) = Compositor::with(vec![("a", vec!["DP-1"])], true);
    let (lease, _, _changes) = open(connection, &Wanted::default(), LONG).unwrap();
    let (thaw, frozen) = channel::<()>();
    compositor.say(move |_| {
        let _ = frozen.recv();
    });
    let begun = std::time::Instant::now();
    drop(lease);
    assert!(begun.elapsed() < Duration::from_secs(4));
    drop(thaw);
}
