//! A display leased from the compositor (`drm-lease-v1`): not a window on
//! it, but one of its displays, handed over for this process to drive
//! itself through KMS. An instrument cluster's beside the compositor's own,
//! or a headset's.
//!
//! The compositor gives a descriptor of the card that shows only what was
//! leased, and takes it back when it loses the card itself, as at every
//! switch of terminals, or when the display is unplugged. It then offers the
//! display again once it can, and it is asked for again here: whoever drives
//! it is told both ([`Change`]).
//!
//! The connection lives on a thread of its own, for as long as the lease is
//! wanted: the lease ends with it.

use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rustix::event::{eventfd, EventfdFlags};
use wayland_client::protocol::{wl_callback, wl_registry};
use wayland_client::{
    delegate_noop, event_created_child, Connection, Dispatch, EventQueue, Proxy, QueueHandle,
};
use wayland_protocols::wp::drm_lease::v1::client::{
    wp_drm_lease_connector_v1::{self, WpDrmLeaseConnectorV1},
    wp_drm_lease_device_v1::{self, WpDrmLeaseDeviceV1},
    wp_drm_lease_request_v1::WpDrmLeaseRequestV1,
    wp_drm_lease_v1::{self, WpDrmLeaseV1},
};

use crate::window::{said, step};

/// How long the compositor has to answer. It need not at all while it is
/// switched away from.
const ANSWERS: Duration = Duration::from_secs(5);

/// How long after a refusal a display still offered is asked for again.
const AGAIN: Duration = Duration::from_secs(1);

/// How long the compositor may take to read that the lease is given back.
const LEAVES: Duration = Duration::from_secs(1);

/// Why there is no lease.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseError(String);

impl std::fmt::Display for LeaseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for LeaseError {}

/// Which display is asked for.
#[derive(Debug, Clone, Default)]
pub struct Wanted {
    /// Its name, `HDMI-A-1`. Without, the one there is.
    pub connector: Option<String>,
    /// The card's node, `/dev/dri/card1`, where the compositor has several
    /// and they have displays of the same name.
    pub device: Option<PathBuf>,
}

/// A display as it was leased.
#[derive(Debug)]
pub struct Granted {
    /// The card, with nothing on it but what was leased.
    pub card: OwnedFd,
    /// The display's connector on it.
    pub connector: u32,
    /// Which of the leases asked for it is, for [`Lease::renewer`].
    pub number: u64,
}

/// What became of a lease.
#[derive(Debug)]
pub enum Change {
    /// The compositor has taken the display back. It is asked for again
    /// when it is offered.
    Revoked,
    /// It is leased again, on this card: nothing made on the one before is
    /// on it.
    Granted(Granted),
    /// The compositor is gone, and why: there is no more to come.
    Ended(String),
}

/// A leased display, the compositor's again once this is dropped.
#[derive(Debug)]
pub struct Lease {
    name: String,
    asks: Arc<Asks>,
    thread: Option<JoinHandle<()>>,
}

/// What is asked of the lease's thread.
#[derive(Debug)]
struct Asks {
    wake: OwnedFd,
    stop: AtomicBool,
    /// The number of the lease that is over, or 0.
    renew: AtomicU64,
}

impl Asks {
    /// Has the thread look at what was asked.
    fn wake(&self) {
        let _ = rustix::io::write(&self.wake, &1u64.to_ne_bytes());
    }
}

impl Lease {
    /// Asks the compositor of the environment for a display, and waits for
    /// it. `told` is called on the lease's own thread as that changes, and
    /// must not wait on the lease.
    pub fn open(
        wanted: &Wanted,
        told: impl FnMut(Change) + Send + 'static,
    ) -> Result<(Lease, Granted), LeaseError> {
        let connection = Connection::connect_to_env()
            .map_err(|e| LeaseError(format!("no Wayland compositor: {e}")))?;
        Lease::open_on(connection, wanted, ANSWERS, told)
    }

    pub(crate) fn open_on(
        connection: Connection,
        wanted: &Wanted,
        answers: Duration,
        told: impl FnMut(Change) + Send + 'static,
    ) -> Result<(Lease, Granted), LeaseError> {
        let lost = |connection: &Connection, e: &str| {
            LeaseError(format!("the Wayland compositor: {}", said(connection, e)))
        };
        let mut queue = connection.new_event_queue::<Lessee>();
        let handle = queue.handle();
        let mut lessee = Lessee::default();
        // What it has is told before this is answered.
        connection.display().get_registry(&handle, ());
        connection.display().sync(&handle, ());
        // Each answer for as long: one card's silence takes none of another's.
        let mut wait = |lessee: &mut Lessee, is: fn(&Lessee) -> bool| {
            let until = Instant::now() + answers;
            while !is(lessee) {
                let left = until.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Ok(false);
                }
                step(&mut queue, lessee, &connection, None, left)
                    .map_err(|e| lost(&connection, &e))?;
            }
            Ok(true)
        };
        if !wait(&mut lessee, |l| l.listed)? {
            return Err(LeaseError("the Wayland compositor does not answer".into()));
        }
        if lessee.devices.is_empty() {
            return Err(LeaseError(
                "the compositor leases no displays: it has no wp_drm_lease_device_v1".into(),
            ));
        }
        // One card's may be late for good, and another's enough.
        if !wait(&mut lessee, |l| l.devices.iter().all(|d| d.told))?
            && !lessee.devices.iter().any(|d| d.told)
        {
            return Err(LeaseError(
                "the compositor does not say which displays it leases: is it switched away from?"
                    .into(),
            ));
        }
        let (device, offer) = lessee.choose(wanted)?;
        let name = lessee.devices[device].offers[offer].name.clone();
        // The one to ask for from now on.
        let wanted = Wanted {
            connector: Some(name.clone()),
            device: lessee.devices[device].node.clone(),
        };
        lessee.ask(device, offer, &handle);
        if !wait(&mut lessee, |l| {
            l.asked
                .as_ref()
                .is_none_or(|a| a.finished || a.card.is_some())
        })? {
            return Err(LeaseError(format!(
                "the compositor does not answer for {name}"
            )));
        }
        let Some(granted) = lessee.granted() else {
            return Err(LeaseError(format!(
                "the compositor refuses to lease {name}: another may have it"
            )));
        };
        let asks = Arc::new(Asks {
            wake: eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK)
                .map_err(|e| LeaseError(format!("eventfd: {e}")))?,
            stop: AtomicBool::new(false),
            renew: AtomicU64::new(0),
        });
        let asked = Arc::clone(&asks);
        let thread = std::thread::Builder::new()
            .name("fl-lease".into())
            .spawn(move || lessee.run(queue, &connection, &wanted, &asked, told))
            .map_err(|e| LeaseError(format!("its thread: {e}")))?;
        let lease = Lease {
            name,
            asks,
            thread: Some(thread),
        };
        Ok((lease, granted))
    }

    /// The display's name, `HDMI-A-1`.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// What to call with a lease's number when that lease is over and the compositor has not said
    /// so: it is given back, which is told as its being taken back, and
    /// asked for again. Not every compositor sees that the kernel ended one.
    /// One that another has followed already is let be.
    pub fn renewer(&self) -> impl Fn(u64) + Send + 'static {
        let asks = Arc::clone(&self.asks);
        move |number| {
            asks.renew.store(number, Ordering::Release);
            asks.wake();
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.asks.stop.store(true, Ordering::Release);
        self.asks.wake();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// A display offered.
struct Offer {
    proxy: WpDrmLeaseConnectorV1,
    name: String,
    description: String,
    connector: u32,
    /// All of that is told.
    told: bool,
}

/// A card of the compositor's.
struct Device {
    proxy: WpDrmLeaseDeviceV1,
    global: u32,
    node: Option<PathBuf>,
    offers: Vec<Offer>,
    /// What it offers has been told.
    told: bool,
}

/// A lease asked for, and what came of it.
struct Asked {
    proxy: WpDrmLeaseV1,
    connector: u32,
    card: Option<OwnedFd>,
    /// The card was handed on.
    held: bool,
    finished: bool,
}

#[derive(Default)]
struct Lessee {
    /// The compositor has answered a sync.
    listed: bool,
    devices: Vec<Device>,
    asked: Option<Asked>,
    /// How many leases have been asked for: the last one's number.
    number: u64,
}

impl Lessee {
    fn bind(&mut self, registry: &wl_registry::WlRegistry, global: u32, h: &QueueHandle<Lessee>) {
        self.devices.push(Device {
            proxy: registry.bind(global, 1, h, ()),
            global,
            node: None,
            offers: Vec::new(),
            told: false,
        });
    }

    /// Every display offered that `wanted` may mean, by where it is.
    fn offered(&self, wanted: &Wanted) -> Vec<(usize, usize)> {
        let mut found = Vec::new();
        for (d, device) in self.devices.iter().enumerate() {
            if wanted.device.is_some() && wanted.device != device.node {
                continue;
            }
            for (o, offer) in device.offers.iter().enumerate() {
                let named = wanted.connector.as_ref().is_none_or(|n| *n == offer.name);
                if offer.told && named {
                    found.push((d, o));
                }
            }
        }
        found
    }

    /// The one display `wanted` means, or why there is none.
    fn choose(&self, wanted: &Wanted) -> Result<(usize, usize), LeaseError> {
        let all = self.offered(&Wanted::default());
        let found = self.offered(wanted);
        let list = |which: &[(usize, usize)]| {
            let said: Vec<String> = which
                .iter()
                .map(|&(d, o)| {
                    let (device, offer) = (&self.devices[d], &self.devices[d].offers[o]);
                    let mut said = offer.name.clone();
                    if !offer.description.is_empty() {
                        said += &format!(" ({})", offer.description);
                    }
                    if let Some(node) = device.node.as_ref().filter(|_| self.devices.len() > 1) {
                        said += &format!(" on {}", node.display());
                    }
                    said
                })
                .collect();
            said.join(", ")
        };
        match found[..] {
            [one] => Ok(one),
            [] if all.is_empty() => Err(LeaseError(
                "the compositor offers no display to lease: most offer only those that say they are no desktop's, as a headset does, or that they are set up to"
                    .into(),
            )),
            [] => Err(LeaseError(format!(
                "the compositor does not offer {}; it offers {}",
                match (&wanted.connector, &wanted.device) {
                    (Some(name), Some(node)) => format!("{name} on {}", node.display()),
                    (Some(name), None) => name.clone(),
                    (None, node) => format!(
                        "a display on {}",
                        node.as_deref().unwrap_or(Path::new("any card")).display()
                    ),
                },
                list(&all)
            ))),
            _ => Err(LeaseError(format!(
                "the compositor offers several displays, and one is to be named: {}",
                list(&found)
            ))),
        }
    }

    fn ask(&mut self, device: usize, offer: usize, h: &QueueHandle<Lessee>) {
        let device = &self.devices[device];
        let offer = &device.offers[offer];
        let request = device.proxy.create_lease_request(h, ());
        request.request_connector(&offer.proxy);
        self.number += 1;
        self.asked = Some(Asked {
            proxy: request.submit(h, ()),
            connector: offer.connector,
            card: None,
            held: false,
            finished: false,
        });
    }

    /// The card of a lease just granted, to be handed on.
    fn granted(&mut self) -> Option<Granted> {
        let asked = self.asked.as_mut().filter(|a| !a.finished)?;
        let card = asked.card.take()?;
        asked.held = true;
        Some(Granted {
            card,
            connector: asked.connector,
            number: self.number,
        })
    }

    /// The lease's thread: what becomes of it, until it is done with.
    fn run(
        mut self,
        mut queue: EventQueue<Lessee>,
        connection: &Connection,
        wanted: &Wanted,
        asks: &Asks,
        mut told: impl FnMut(Change),
    ) {
        let handle = queue.handle();
        let mut not_before = Instant::now();
        loop {
            if let Some(over) = self.asked.take_if(|a| a.finished) {
                over.proxy.destroy();
                if over.held {
                    told(Change::Revoked);
                } else {
                    not_before = Instant::now() + AGAIN;
                }
            }
            if let Some(granted) = self.granted() {
                told(Change::Granted(granted));
            }
            let mut wait = Duration::from_secs(3600);
            if self.asked.is_none() {
                if let Some(&(device, offer)) = self.offered(wanted).first() {
                    wait = not_before.saturating_duration_since(Instant::now());
                    if wait.is_zero() {
                        self.ask(device, offer, &handle);
                        continue;
                    }
                }
            }
            match step(&mut queue, &mut self, connection, Some(&asks.wake), wait) {
                Ok(false) => {}
                Ok(true) => {
                    let _ = rustix::io::read(&asks.wake, &mut [0; 8]);
                    if asks.stop.load(Ordering::Acquire) {
                        break;
                    }
                    if asks.renew.swap(0, Ordering::AcqRel) == self.number {
                        if let Some(asked) = self.asked.as_mut().filter(|a| a.held) {
                            asked.finished = true;
                        }
                    }
                }
                Err(e) => {
                    told(Change::Ended(said(connection, &e)));
                    return;
                }
            }
        }
        if let Some(asked) = self.asked.take() {
            asked.proxy.destroy();
        }
        // Read by the compositor before the connection is closed on it, if
        // it reads at all.
        self.listed = false;
        connection.display().sync(&handle, ());
        let until = Instant::now() + LEAVES;
        while !self.listed {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() || step(&mut queue, &mut self, connection, None, left).is_err() {
                break;
            }
        }
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for Lessee {
    fn event(
        lessee: &mut Lessee,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Lessee>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            lessee.listed = true;
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for Lessee {
    fn event(
        lessee: &mut Lessee,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        h: &QueueHandle<Lessee>,
    ) {
        match event {
            wl_registry::Event::Global {
                name, interface, ..
            } if interface == WpDrmLeaseDeviceV1::interface().name => {
                lessee.bind(registry, name, h);
            }
            wl_registry::Event::GlobalRemove { name } => lessee.devices.retain(|device| {
                if device.global == name {
                    device.offers.iter().for_each(|o| o.proxy.destroy());
                    device.proxy.release();
                }
                device.global != name
            }),
            _ => {}
        }
    }
}

impl Dispatch<WpDrmLeaseDeviceV1, ()> for Lessee {
    fn event(
        lessee: &mut Lessee,
        proxy: &WpDrmLeaseDeviceV1,
        event: wp_drm_lease_device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Lessee>,
    ) {
        use wp_drm_lease_device_v1::Event as E;
        let Some(device) = lessee.devices.iter_mut().find(|d| d.proxy == *proxy) else {
            // Let go of, with what it still offers.
            if let E::Connector { id } = event {
                id.destroy();
            }
            return;
        };
        match event {
            // Of no use but for which card it is.
            E::DrmFd { fd } => device.node = node(&fd),
            E::Connector { id } => device.offers.push(Offer {
                proxy: id,
                name: String::new(),
                description: String::new(),
                connector: 0,
                told: false,
            }),
            E::Done => device.told = true,
            _ => {}
        }
    }

    event_created_child!(Lessee, WpDrmLeaseDeviceV1, [
        wp_drm_lease_device_v1::EVT_CONNECTOR_OPCODE => (WpDrmLeaseConnectorV1, ()),
    ]);
}

impl Dispatch<WpDrmLeaseConnectorV1, ()> for Lessee {
    fn event(
        lessee: &mut Lessee,
        proxy: &WpDrmLeaseConnectorV1,
        event: wp_drm_lease_connector_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Lessee>,
    ) {
        use wp_drm_lease_connector_v1::Event as E;
        for device in &mut lessee.devices {
            let Some(at) = device.offers.iter().position(|o| o.proxy == *proxy) else {
                continue;
            };
            let offer = &mut device.offers[at];
            match event {
                E::Name { name } => offer.name = name,
                E::Description { description } => offer.description = description,
                E::ConnectorId { connector_id } => offer.connector = connector_id,
                E::Done => offer.told = true,
                // As it is once leased, which the lease outlives.
                E::Withdrawn => {
                    proxy.destroy();
                    device.offers.remove(at);
                }
                _ => {}
            }
            return;
        }
    }
}

impl Dispatch<WpDrmLeaseV1, ()> for Lessee {
    fn event(
        lessee: &mut Lessee,
        proxy: &WpDrmLeaseV1,
        event: wp_drm_lease_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Lessee>,
    ) {
        let Some(asked) = lessee.asked.as_mut().filter(|a| a.proxy == *proxy) else {
            return;
        };
        match event {
            wp_drm_lease_v1::Event::LeaseFd { leased_fd } => asked.card = Some(leased_fd),
            wp_drm_lease_v1::Event::Finished => asked.finished = true,
            _ => {}
        }
    }
}

delegate_noop!(Lessee: WpDrmLeaseRequestV1);

/// The node a descriptor of a card was opened by.
fn node(card: &OwnedFd) -> Option<PathBuf> {
    use std::os::fd::AsRawFd as _;
    let path = std::fs::read_link(format!("/proc/self/fd/{}", card.as_raw_fd())).ok()?;
    path.is_absolute().then_some(path)
}
