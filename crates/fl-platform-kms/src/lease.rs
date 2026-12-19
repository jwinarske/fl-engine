//! A display another DRM master has leased to this process (#200): a
//! Wayland compositor, or AGL's lease manager ([`crate::Managed`]). Its card comes with no seat, as a
//! descriptor that shows what was leased and nothing else, and goes and
//! comes back, which is to a display what its session's going and coming
//! back is.
//!
//! It goes in two ways. The lessor takes it back, says so
//! ([`Leased::revoked`]), and may lease it again ([`Leased::granted`]). Or
//! the lessor is itself not the card's master for a while, as when it is
//! switched away from: the kernel then refuses the lease's commits and takes
//! them again after. Not every compositor says either: wlroots 0.19 says
//! nothing of the second, nor after one of it that the lease has ended. So
//! the kernel is asked, a few times a second.

use std::os::fd::{AsFd as _, OwnedFd};
use std::path::PathBuf;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use crate::seat::{Activity, SeatError};

/// How often the kernel is asked whether the card may be drawn to.
const LOOK: Duration = Duration::from_millis(250);

/// What the kernel says of a leased card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Says {
    /// It may be drawn to.
    Ours,
    /// Its lessor is not the card's master now.
    Away,
    /// Nothing is leased any more.
    Ended,
}

/// A leased card, and whether it is this process's now.
#[derive(Debug)]
pub struct Leased {
    held: Arc<Held>,
    /// Dropped, it ends the thread that asks.
    _looks: Sender<()>,
}

#[derive(Debug)]
struct Held {
    activity: Arc<Activity>,
    card: Mutex<Card>,
}

/// Which of a leased card's displays is meant.
#[derive(Debug, Clone)]
pub(crate) enum Connector {
    Id(u32),
    /// By name, or the first with a display.
    Named(Option<String>),
}

#[derive(Debug)]
struct Card {
    fd: OwnedFd,
    connector: Connector,
    /// Which of the lessor's leases this is.
    number: u64,
    /// The lessor has said that it took it back.
    revoked: bool,
    /// The kernel lets nothing be done with it, or did not.
    away: bool,
}

impl Leased {
    /// The card as it was leased, with the display's `connector` and the
    /// lease's `number` with whoever asked for it. `ended` is called with
    /// that, on a thread it must not keep, when the kernel says that the
    /// lease is over and the lessor has not: it is to be asked for another.
    pub fn new(
        card: OwnedFd,
        connector: u32,
        number: u64,
        ended: impl Fn(u64) + Send + 'static,
    ) -> Result<Leased, SeatError> {
        Leased::asking(card, Connector::Id(connector), number, ended, asked)
    }

    /// A card whose lessor says nothing of its displays.
    pub(crate) fn managed(
        card: OwnedFd,
        connector: Option<String>,
        ended: impl Fn(u64) + Send + 'static,
    ) -> Result<Leased, SeatError> {
        Leased::asking(card, Connector::Named(connector), 1, ended, asked)
    }

    fn asking(
        card: OwnedFd,
        connector: Connector,
        number: u64,
        over: impl Fn(u64) + Send + 'static,
        ask: fn(&OwnedFd) -> Says,
    ) -> Result<Leased, SeatError> {
        let held = Arc::new(Held {
            activity: Arc::new(Activity::new()),
            card: Mutex::new(Card {
                fd: card,
                connector,
                number,
                revoked: false,
                away: false,
            }),
        });
        let (looks, ended) = mpsc::channel();
        let asks = Arc::clone(&held);
        std::thread::Builder::new()
            .name("fl-leased-card".into())
            .spawn(move || {
                while ended.recv_timeout(LOOK) == Err(RecvTimeoutError::Timeout) {
                    if let Some(number) = asks.look(ask) {
                        over(number);
                    }
                }
            })
            .map_err(|e| SeatError::Seat(format!("the leased card's thread: {e}")))?;
        Ok(Leased {
            held,
            _looks: looks,
        })
    }

    /// The lessor has taken it back: frames are not shown until it is
    /// leased again.
    pub fn revoked(&self) {
        self.held.lock().revoked = true;
        self.held.activity.pause();
    }

    /// It is leased again, as `card`.
    pub fn granted(&self, card: OwnedFd, connector: u32, number: u64) {
        let mut held = self.held.lock();
        *held = Card {
            fd: card,
            connector: Connector::Id(connector),
            number,
            revoked: false,
            away: false,
        };
        self.held.activity.resume();
        drop(held);
        self.held.activity.tell();
    }

    /// Calls `f` each time it has come back, as [`crate::Seat::on_resume`]
    /// does when a session has, on a thread `f` must not keep.
    pub fn on_return(&self, f: impl Fn() + Send + 'static) {
        self.held.activity.on_resume(f);
    }

    pub(crate) fn activity(&self) -> Arc<Activity> {
        Arc::clone(&self.held.activity)
    }

    /// The kernel refused a commit for the card's having no master of ours:
    /// it has been away, though it may be back before it is next asked.
    pub(crate) fn refused(&self) {
        let mut card = self.held.lock();
        if !card.revoked {
            card.away = true;
            self.held.activity.pause();
        }
    }

    /// The card as it is now, and the display's connector.
    pub(crate) fn take(&self) -> Result<(OwnedFd, Connector), SeatError> {
        let card = self.held.lock();
        rustix::io::fcntl_dupfd_cloexec(&card.fd, 3)
            .map(|fd| (fd, card.connector.clone()))
            .map_err(|e| SeatError::Seat(format!("the leased card: {e}")))
    }

    /// The node the card was opened by, to be told.
    pub(crate) fn path(&self) -> PathBuf {
        use std::os::fd::AsRawFd as _;
        let fd = self.held.lock().fd.as_raw_fd();
        std::fs::read_link(format!("/proc/self/fd/{fd}")).unwrap_or_default()
    }
}

impl Held {
    fn lock(&self) -> MutexGuard<'_, Card> {
        self.card.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Asks the kernel, and takes what it says. Where that is that the
    /// lease has ended, its number, once.
    fn look(&self, ask: fn(&OwnedFd) -> Says) -> Option<u64> {
        let mut card = self.lock();
        if card.revoked {
            return None;
        }
        match (ask(&card.fd), card.away) {
            (Says::Ended, _) => {
                card.revoked = true;
                self.activity.pause();
                return Some(card.number);
            }
            (Says::Away, false) => {
                card.away = true;
                self.activity.pause();
            }
            (Says::Ours, true) => {
                card.away = false;
                self.activity.resume();
                drop(card);
                self.activity.tell();
            }
            _ => {}
        }
        None
    }
}

/// What the kernel says of `card`. Whether it takes what a master may ask,
/// which for a lease is whether its lessor is the master, is asked as
/// libdrm's `drmIsMaster` does: to let in a client there is none of, which
/// changes nothing and is refused in another way if not for want of the
/// right.
fn asked(card: &OwnedFd) -> Says {
    let denied = |e: &std::io::Error| e.kind() == std::io::ErrorKind::PermissionDenied;
    if drm_ffi::auth::auth_magic_token(card.as_fd(), 0).is_err_and(|e| denied(&e)) {
        return Says::Away;
    }
    match drm_ffi::mode::get_lease(card.as_fd(), None) {
        Ok(lease) if lease.count_objects == 0 => Says::Ended,
        // Gone between the two questions.
        Err(e) if denied(&e) => Says::Away,
        _ => Says::Ours,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Instant;

    use super::*;

    fn file(name: &str) -> (OwnedFd, PathBuf) {
        let path = std::env::temp_dir().join(format!("fl-leased-{}-{name}", std::process::id()));
        (std::fs::File::create(&path).unwrap().into(), path)
    }

    fn told(leased: &Leased) -> Arc<AtomicU32> {
        let told = Arc::new(AtomicU32::new(0));
        let tells = Arc::clone(&told);
        leased.on_return(move || {
            tells.fetch_add(1, Ordering::Relaxed);
        });
        told
    }

    #[test]
    fn a_card_leased_again_is_the_one_taken() {
        let ((first, a), (second, b)) = (file("a"), file("b"));
        let leased = Leased::asking(first, Connector::Id(7), 1, |_| (), |_| Says::Ours).unwrap();
        let (activity, told) = (leased.activity(), told(&leased));
        assert_eq!(leased.path(), a);
        assert!(matches!(leased.take().unwrap().1, Connector::Id(7)));
        leased.revoked();
        // Its lessor is the card's master still, which makes it no more ours.
        std::thread::sleep(LOOK * 2);
        assert!(!activity.is_active());
        assert_eq!((activity.resumes(), told.load(Ordering::Relaxed)), (0, 0));
        leased.granted(second, 9, 2);
        assert!(activity.is_active());
        assert_eq!((activity.resumes(), told.load(Ordering::Relaxed)), (1, 1));
        assert_eq!(leased.path(), b);
        assert!(matches!(leased.take().unwrap().1, Connector::Id(9)));
        for path in [a, b] {
            std::fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn a_card_whose_lessor_was_away_is_back_with_it() {
        static SAYS: Mutex<Says> = Mutex::new(Says::Ours);
        let say = |what| *SAYS.lock().unwrap() = what;
        let ended = Arc::new(AtomicU32::new(0));
        let ends = Arc::clone(&ended);
        let over = move |number| {
            assert_eq!(number, 3);
            ends.fetch_add(1, Ordering::Relaxed);
        };
        let (card, path) = file("c");
        let leased =
            Leased::asking(card, Connector::Id(7), 3, over, |_| *SAYS.lock().unwrap()).unwrap();
        let (activity, told) = (leased.activity(), told(&leased));
        let until = |active: bool| {
            let begun = Instant::now();
            while activity.is_active() != active {
                assert!(begun.elapsed() < Duration::from_secs(5), "not {active}");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        say(Says::Away);
        until(false);
        say(Says::Ours);
        until(true);
        assert_eq!(activity.resumes(), 1);
        // Away and back between two looks, and known by a commit's refusal.
        leased.refused();
        let begun = Instant::now();
        while activity.resumes() != 2 {
            assert!(begun.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(5));
        }
        // Over with nobody's word: said once, and not back by itself.
        assert_eq!(ended.load(Ordering::Relaxed), 0);
        say(Says::Ended);
        until(false);
        std::thread::sleep(LOOK * 2);
        assert!(!activity.is_active());
        assert_eq!(ended.load(Ordering::Relaxed), 1);
        drop(leased);
        assert!(told.load(Ordering::Relaxed) >= 1);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_file_is_asked_without_harm() {
        let (card, path) = file("d");
        // No card at all: not refused for want of the right.
        assert_eq!(asked(&card), Says::Ours);
        std::fs::remove_file(path).unwrap();
    }
}
