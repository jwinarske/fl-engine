//! The clipboard: the compositor's selection, its text alone, as the stock
//! Linux embedder has it through GTK.
//!
//! A selection is not given to the compositor but kept by who copied it: the
//! window answers each application that pastes for as long as it is open. A
//! client is told the selection only while it has the keyboard, and takes it
//! only by the number of something the user did.

use std::fs::File;
use std::hash::{BuildHasher, Hasher};
use std::io::{ErrorKind, Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use rustix::event::{poll, PollFd, PollFlags, Timespec};
use rustix::fs::{fcntl_getfl, fcntl_setfl, OFlags};
use wayland_client::globals::GlobalList;
use wayland_client::protocol::{
    wl_callback::{self, WlCallback},
    wl_data_device::{self, WlDataDevice},
    wl_data_device_manager::WlDataDeviceManager,
    wl_data_offer::{self, WlDataOffer},
    wl_data_source::{self, WlDataSource},
    wl_seat::WlSeat,
};
use wayland_client::{
    delegate_noop, event_created_child, Connection, Dispatch, Proxy, QueueHandle,
};

use crate::window::App;

/// What text is offered as, all of it UTF-8. The first an offer has is what
/// is asked of it.
const TEXT: [&str; 3] = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"];

/// How long a paste waits for more from the application that copied, and for
/// the whole: the app waits with it.
const QUIET: Duration = Duration::from_secs(1);
const WHOLE: Duration = Duration::from_secs(5);

/// The most text pasted.
const MOST: usize = 16 << 20;

/// How long an application that pastes may leave what it is given unread,
/// and take for the whole, and how many are answered at once.
const UNREAD: Duration = Duration::from_secs(10);
const TAKEN: Duration = Duration::from_secs(60);
const ANSWERED: usize = 16;

/// A selection of another's, or the window's own as it is told it.
struct Offer {
    offer: WlDataOffer,
    /// The best of [`TEXT`] it has, and as it names it.
    text: Option<(usize, String)>,
    /// It is something the window copied.
    own: bool,
}

struct Device {
    /// The registry's name of its seat.
    seat: u32,
    device: WlDataDevice,
    /// The last thing done on the seat: the compositor's number for it, and
    /// the order it came in among all seats'.
    done: Option<(u32, u64)>,
    /// Being described: what it is for is said after.
    coming: Option<Offer>,
    selection: Option<Offer>,
    /// What is being dragged over the window, which takes nothing. Kept
    /// until it is past: an offer let go of before ends the drag.
    dragged: Option<Offer>,
}

impl Device {
    fn release(self) {
        let offers = [self.coming, self.selection, self.dragged];
        for offer in offers.into_iter().flatten() {
            offer.offer.destroy();
        }
        if self.device.version() >= 2 {
            self.device.release();
        }
    }
}

struct Copied {
    text: Arc<str>,
    /// What gives it to others, and the number it was copied by. `None` with
    /// no compositor to say it to, nothing yet to say it by, or once
    /// refused: the text is the app's alone.
    source: Option<(WlDataSource, u32)>,
}

impl Copied {
    fn release(self) {
        if let Some((source, _)) = self.source {
            source.destroy();
        }
    }
}

/// The compositor has said all it had to before this copy, by its count.
struct Told(u64);

/// What is needed of the window while there is one.
struct Reach {
    connection: Connection,
    handle: QueueHandle<App>,
    manager: WlDataDeviceManager,
}

struct Board {
    reach: Option<Reach>,
    devices: Vec<Device>,
    copied: Option<Copied>,
    /// Counts what is done on the seats.
    turn: u64,
    /// Counts the copies, and whether what the compositor says may still be
    /// from before the last.
    copies: u64,
    untold: bool,
    /// A type the window's own selections have beside the text's, to be known
    /// by.
    mark: String,
}

impl Board {
    /// The seat last used.
    fn used(&self) -> Option<(&Device, u32)> {
        self.devices
            .iter()
            .filter_map(|d| d.done.map(|(serial, turn)| (d, serial, turn)))
            .max_by_key(|(_, _, turn)| *turn)
            .map(|(device, serial, _)| (device, serial))
    }

    /// The selection a paste is of: of the seat last used, if it has one.
    fn selection(&self) -> Option<&Offer> {
        self.devices
            .iter()
            .filter(|d| d.selection.is_some())
            .max_by_key(|d| d.done.map(|(_, turn)| turn))?
            .selection
            .as_ref()
    }

    /// Makes `copied` the selection, or nothing.
    fn select(&mut self, text: Option<&str>) {
        let mut before = self.copied.take();
        let used = self.used().map(|(d, serial)| (d.device.clone(), serial));
        let reached = self.reach.as_ref().zip(used);
        let text: Option<Arc<str>> = text.map(Into::into);
        let mut source = None;
        if let Some((reach, (device, serial))) = reached {
            source = text.as_ref().map(|text| {
                let source = reach
                    .manager
                    .create_data_source(&reach.handle, Arc::clone(text));
                for kind in TEXT {
                    source.offer(kind.into());
                }
                source.offer(self.mark.clone());
                (source, serial)
            });
            // Weston to 14 and GNOME to 50 refuse a second by the same number
            // while there is the first. Otherwise the first goes after, for
            // there to be one throughout: GNOME puts back one that goes with
            // none after.
            let same = |c: &mut Copied| c.source.as_ref().is_some_and(|(_, by)| *by == serial);
            if let Some(before) = before.take_if(same) {
                before.release();
            }
            device.set_selection(source.as_ref().map(|(source, _)| source), serial);
            self.copies += 1;
            self.untold = true;
            let display = reach.connection.display();
            display.sync(&reach.handle, Told(self.copies));
        }
        // A compositor does not say that it refused one, so it is not waited
        // for to be canceled.
        if let Some(before) = before {
            before.release();
        }
        self.copied = text.map(|text| Copied { text, source });
        // Nor are the others' what is pasted now.
        for device in &mut self.devices {
            if let Some(offer) = device.selection.take() {
                offer.offer.destroy();
            }
        }
        if let Some(reach) = &self.reach {
            // What does not go now goes with the window's thread's next.
            let _ = reach.connection.flush();
        }
    }
}

/// The clipboard of the window's seats, which other applications copy to and
/// paste from, reached from any thread. Once the window is closed, and where
/// the compositor has none, it is the app's alone.
#[derive(Clone)]
pub struct Clipboard(Arc<Mutex<Board>>);

impl std::fmt::Debug for Clipboard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Clipboard").finish_non_exhaustive()
    }
}

impl Clipboard {
    pub(crate) fn new(
        globals: &GlobalList,
        handle: &QueueHandle<App>,
        connection: &Connection,
    ) -> Clipboard {
        let reach = globals.bind(handle, 1..=3, ()).ok().map(|manager| Reach {
            connection: connection.clone(),
            handle: handle.clone(),
            manager,
        });
        Clipboard(Arc::new(Mutex::new(Board {
            reach,
            devices: Vec::new(),
            copied: None,
            turn: 0,
            copies: 0,
            untold: false,
            // Not one another process would have by chance.
            mark: format!(
                "application/x-fl-engine-{:016x}",
                std::collections::hash_map::RandomState::new()
                    .build_hasher()
                    .finish()
            ),
        })))
    }

    fn board(&self) -> MutexGuard<'_, Board> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A seat there is now.
    pub(crate) fn add(&self, seat: u32, of: &WlSeat) {
        let mut board = self.board();
        let Some(reach) = &board.reach else { return };
        let device = reach.manager.get_data_device(of, &reach.handle, ());
        board.devices.push(Device {
            seat,
            device,
            done: None,
            coming: None,
            selection: None,
            dragged: None,
        });
    }

    /// The seat is gone.
    pub(crate) fn remove(&self, seat: u32) {
        let mut board = self.board();
        if let Some(at) = board.devices.iter().position(|d| d.seat == seat) {
            board.devices.swap_remove(at).release();
        }
    }

    /// Something was done on the seat, which a copy may be because of.
    pub(crate) fn done(&self, seat: u32, serial: u32) {
        let mut board = self.board();
        board.turn += 1;
        let turn = board.turn;
        if let Some(device) = board.devices.iter_mut().find(|d| d.seat == seat) {
            device.done = Some((serial, turn));
        }
    }

    /// The window is closing, or lost: no one is left to answer who pastes.
    pub(crate) fn close(&self) {
        let mut board = self.board();
        for device in std::mem::take(&mut board.devices) {
            device.release();
        }
        if let Some((source, _)) = board.copied.as_mut().and_then(|c| c.source.take()) {
            source.destroy();
        }
        // And with it the connection, which is not to outlive the window's.
        board.reach = None;
    }
}

impl fl_input::text::Clipboard for Clipboard {
    fn set_text(&mut self, text: &str) {
        self.board().select(Some(text));
    }

    fn clear(&mut self) {
        self.board().select(None);
    }

    /// Waits for the application that copied it, a second at most between
    /// what it sends.
    fn text(&mut self) -> Option<String> {
        let from = {
            let board = self.board();
            if let Some(copied) = &board.copied {
                return Some(copied.text.to_string());
            }
            let offer = board.selection()?;
            let (_, kind) = offer.text.as_ref()?;
            let (from, to) = std::io::pipe().ok()?;
            offer.offer.receive(kind.clone(), to.as_fd());
            board.reach.as_ref()?.connection.flush().ok()?;
            OwnedFd::from(from)
            // Our end for writing goes here: the pipe ends with the other's.
        };
        match read(from.into()) {
            Ok(text) => Some(String::from_utf8_lossy(&text).into_owned()),
            Err(e) => {
                eprintln!("fl-platform-wayland: the clipboard's text: {e}");
                None
            }
        }
    }

    fn has_text(&mut self) -> bool {
        let board = self.board();
        match &board.copied {
            Some(copied) => !copied.text.is_empty(),
            None => board.selection().is_some_and(|offer| offer.text.is_some()),
        }
    }
}

/// Waits until `fd` is ready; false if it was not in time.
fn ready(fd: &File, on: PollFlags, wait: Duration) -> std::io::Result<bool> {
    let until = Instant::now() + wait;
    loop {
        let left = until.saturating_duration_since(Instant::now());
        let left = Timespec {
            tv_sec: left.as_secs() as _,
            tv_nsec: left.subsec_nanos() as _,
        };
        match poll(&mut [PollFd::new(fd, on)], Some(&left)) {
            Ok(n) => return Ok(n > 0),
            Err(rustix::io::Errno::INTR) => {}
            Err(e) => return Err(e.into()),
        }
    }
}

/// What another application writes to the pipe, to its end.
fn read(mut from: File) -> std::io::Result<Vec<u8>> {
    let late = || std::io::Error::new(ErrorKind::TimedOut, "it did not come in time");
    let until = Instant::now() + WHOLE;
    let mut text = Vec::new();
    let mut part = vec![0; 1 << 16];
    loop {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() || !ready(&from, PollFlags::IN, left.min(QUIET))? {
            return Err(late());
        }
        match from.read(&mut part) {
            Ok(0) => return Ok(text),
            Ok(n) if text.len() + n > MOST => {
                let most = format!("it is over {} MiB", MOST >> 20);
                return Err(std::io::Error::new(ErrorKind::FileTooLarge, most));
            }
            Ok(n) => text.extend_from_slice(&part[..n]),
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

/// Gives an application that pastes the text, for as long as it reads it.
fn write(mut to: File, text: &[u8]) -> std::io::Result<()> {
    fcntl_setfl(&to, fcntl_getfl(&to)? | OFlags::NONBLOCK)?;
    let until = Instant::now() + TAKEN;
    let mut left = text;
    while !left.is_empty() {
        match to.write(left) {
            Ok(0) => break,
            Ok(n) => left = &left[n..],
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                let wait = until.saturating_duration_since(Instant::now());
                if wait.is_zero() || !ready(&to, PollFlags::OUT, wait.min(UNREAD))? {
                    break;
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Answers on a thread of its own: an application reads as it likes, and the
/// window's thread waits for none.
fn answer(fd: OwnedFd, text: Arc<str>) {
    static NOW: AtomicUsize = AtomicUsize::new(0);
    struct One;
    impl Drop for One {
        fn drop(&mut self) {
            NOW.fetch_sub(1, Ordering::AcqRel);
        }
    }
    let one = One;
    if NOW.fetch_add(1, Ordering::AcqRel) >= ANSWERED {
        // Told there is nothing, as its pipe ends.
        return;
    }
    let _ = std::thread::Builder::new()
        .name("fl-clipboard".into())
        .spawn(move || {
            let _one = one;
            // One that stops reading has what it wanted.
            let _ = write(fd.into(), text.as_bytes());
        });
}

impl Dispatch<WlDataDevice, ()> for App {
    fn event(
        app: &mut App,
        device: &WlDataDevice,
        event: wl_data_device::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        use wl_data_device::Event as E;
        let mut board = app.seats.clipboard.board();
        let board = &mut *board;
        let device = board.devices.iter_mut().find(|d| &d.device == device);
        let Some(device) = device else {
            // Of a seat that is gone.
            if let E::DataOffer { id } = event {
                id.destroy();
            }
            return;
        };
        let replace = |offer: &mut Option<Offer>, by: Option<Offer>| {
            if let Some(gone) = std::mem::replace(offer, by) {
                gone.offer.destroy();
            }
        };
        match event {
            E::DataOffer { id } => replace(
                &mut device.coming,
                Some(Offer {
                    offer: id,
                    text: None,
                    own: false,
                }),
            ),
            E::Enter { .. } => {
                let dragged = device.coming.take();
                replace(&mut device.dragged, dragged);
            }
            // A drop is refused, what was dragged never having been accepted.
            E::Leave | E::Drop => replace(&mut device.dragged, None),
            E::Selection { id } => {
                let told = device.coming.take_if(|o| Some(&o.offer) == id.as_ref());
                // Another's, whether or not the window's was ever taken:
                // unless it is from before the window's, which is not known
                // to have been refused.
                let given = |c: &Copied| c.source.is_some();
                let before = board.untold && board.copied.as_ref().is_some_and(given);
                if !before && told.as_ref().is_some_and(|offer| !offer.own) {
                    if let Some(copied) = board.copied.take() {
                        copied.release();
                    }
                }
                replace(&mut device.selection, told);
            }
            _ => {}
        }
    }

    event_created_child!(App, WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (WlDataOffer, ()),
    ]);
}

impl Dispatch<WlDataOffer, ()> for App {
    fn event(
        app: &mut App,
        offer: &WlDataOffer,
        event: wl_data_offer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        let wl_data_offer::Event::Offer { mime_type } = event else {
            return;
        };
        let mut board = app.seats.clipboard.board();
        let own = mime_type == board.mark;
        let text = TEXT.iter().position(|t| t.eq_ignore_ascii_case(&mime_type));
        let coming = board.devices.iter_mut().filter_map(|d| d.coming.as_mut());
        for coming in coming.filter(|c| &c.offer == offer) {
            coming.own |= own;
            if let Some(text) = text {
                if coming.text.as_ref().is_none_or(|(best, _)| text < *best) {
                    coming.text = Some((text, mime_type.clone()));
                }
            }
        }
    }
}

impl Dispatch<WlDataSource, Arc<str>> for App {
    fn event(
        app: &mut App,
        source: &WlDataSource,
        event: wl_data_source::Event,
        text: &Arc<str>,
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        match event {
            wl_data_source::Event::Send { mime_type, fd } => {
                if TEXT.contains(&mime_type.as_str()) {
                    answer(fd, Arc::clone(text));
                }
            }
            wl_data_source::Event::Cancelled => {
                let mut board = app.seats.clipboard.board();
                let board = &mut *board;
                let now = |c: &Copied| c.source.as_ref().is_some_and(|(s, _)| s == source);
                if board.untold {
                    // Refused, as GNOME does without the keyboard, so far as
                    // is known: the text is still what the app copied.
                    if let Some(copied) = board.copied.as_mut().filter(|c| now(c)) {
                        copied.source = None;
                    }
                } else {
                    board.copied.take_if(|c| now(c));
                }
                source.destroy();
                // Told without the keyboard, the window is not told what
                // there is instead: not what it copied, at any rate.
                for device in &mut board.devices {
                    if let Some(gone) = device.selection.take_if(|offer| offer.own) {
                        gone.offer.destroy();
                    }
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WlCallback, Told> for App {
    fn event(
        app: &mut App,
        _: &WlCallback,
        event: wl_callback::Event,
        copy: &Told,
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            let mut board = app.seats.clipboard.board();
            if board.copies == copy.0 {
                board.untold = false;
            }
        }
    }
}

delegate_noop!(App: ignore WlDataDeviceManager);
