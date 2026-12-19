//! A display leased by AGL's `drm-lease-manager` (#200): a daemon that holds
//! the card and divides its displays among whoever asks, each lease by a
//! name of its configuration's. What its `libdlmclient` does, without it.
//!
//! Each lease has a socket of its name. A client asks on it and is answered
//! with a descriptor of the card, or hung up on; hung up on later, it has
//! lost the lease. That is for good: the manager lets a lease go to another
//! client only where it is set up to, for the other to take over from this
//! one, and asking again would take it back.

use std::io::IoSliceMut;
use std::mem::MaybeUninit;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use rustix::event::{poll, PollFd, PollFlags};
use rustix::io::Errno;
use rustix::net::sockopt::{set_socket_timeout, Timeout};
use rustix::net::{
    connect, recvmsg, send, shutdown, socket_with, AddressFamily, RecvAncillaryBuffer,
    RecvAncillaryMessage, RecvFlags, SendFlags, Shutdown, SocketAddrUnix, SocketFlags, SocketType,
};

use crate::lease::Leased;

/// Where the manager's sockets are, unless `DLM_RUNTIME_PATH` says.
const SOCKETS: &str = "/var/run/drm-lease-manager";

/// How long the manager may take over each answer. Long, as its own client
/// waits for good: the manager as it is in 2026 lets nobody have a lease
/// again whose client left while it was being answered.
const ANSWERS: Duration = Duration::from_secs(30);

/// What is asked of it, a C `enum`'s value.
const GET: u32 = 0;
const RELEASE: u32 = 1;

/// A lease of the manager's, its again once this is dropped.
#[derive(Debug)]
pub struct Managed {
    name: String,
    asks: Arc<Asks>,
    thread: Option<JoinHandle<()>>,
}

#[derive(Debug)]
struct Asks {
    socket: OwnedFd,
    /// Given back: its end is no news.
    released: AtomicBool,
}

impl Managed {
    /// Asks the manager for the lease `name`, and waits for it: the card,
    /// with the display of the lease's that `connector` names, or the first
    /// that has one. `ended` is called once, on a thread of its own, if the
    /// lease is lost.
    pub fn open(
        name: &str,
        connector: Option<String>,
        ended: impl FnOnce() + Send + 'static,
    ) -> Result<(Managed, Arc<Leased>), String> {
        let sockets = std::env::var_os("DLM_RUNTIME_PATH")
            .map_or_else(|| PathBuf::from(SOCKETS), PathBuf::from);
        Managed::open_in(&sockets, name, connector, ANSWERS, ended)
    }

    fn open_in(
        sockets: &Path,
        name: &str,
        connector: Option<String>,
        answers: Duration,
        ended: impl FnOnce() + Send + 'static,
    ) -> Result<(Managed, Arc<Leased>), String> {
        if name.is_empty() || name.contains('/') {
            return Err(format!("{name:?} is no lease's name"));
        }
        let silent = |what: &str, e: Errno| match e {
            Errno::AGAIN => "the lease manager does not answer".to_owned(),
            e => format!("{what}: {e}"),
        };
        let path = sockets.join(name);
        let address = SocketAddrUnix::new(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let socket = socket_with(
            AddressFamily::UNIX,
            SocketType::SEQPACKET,
            SocketFlags::CLOEXEC,
            None,
        )
        .map_err(|e| format!("a socket: {e}"))?;
        for which in [Timeout::Send, Timeout::Recv] {
            set_socket_timeout(&socket, which, Some(answers))
                .map_err(|e| format!("a socket: {e}"))?;
        }
        rustix::io::retry_on_intr(|| connect(&socket, &address)).map_err(|e| match e {
            Errno::NOENT => absent(sockets, name),
            // Its socket outlives it.
            Errno::CONNREFUSED => format!("no lease manager runs at {}", sockets.display()),
            e => silent(&path.display().to_string(), e),
        })?;
        ask(&socket, GET).map_err(|e| silent("asking the lease manager", e))?;
        let card = answer(&socket)
            .map_err(|e| silent("the lease manager's answer", e))?
            .ok_or_else(|| {
                "the lease manager refuses it: another has it, or the card has not what it takes"
                    .to_owned()
            })?;
        let asks = Arc::new(Asks {
            socket,
            released: AtomicBool::new(false),
        });
        // Over, says the kernel: as if hung up on.
        let hangs_up = Arc::clone(&asks);
        let leased = Leased::managed(card, connector, move |_| {
            let _ = shutdown(&hangs_up.socket, Shutdown::Both);
        })
        .map_err(|e| e.to_string())?;
        let leased = Arc::new(leased);
        let (waits, held) = (Arc::clone(&asks), Arc::clone(&leased));
        let thread = std::thread::Builder::new()
            .name("fl-managed".into())
            .spawn(move || {
                until_hung_up(&waits.socket);
                held.revoked();
                if !waits.released.load(Ordering::Acquire) {
                    ended();
                }
            })
            .map_err(|e| format!("its thread: {e}"))?;
        let managed = Managed {
            name: name.to_owned(),
            asks,
            thread: Some(thread),
        };
        Ok((managed, leased))
    }

    /// The lease's name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Gives the lease back. Where the manager keeps a crashed client's
    /// picture, this is what tells an end from a crash.
    pub fn release(&self) {
        if !self.asks.released.swap(true, Ordering::AcqRel) {
            let _ = ask(&self.asks.socket, RELEASE);
        }
    }
}

impl Drop for Managed {
    fn drop(&mut self) {
        self.release();
        // What was sent is still read.
        let _ = shutdown(&self.asks.socket, Shutdown::Both);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn ask(socket: &OwnedFd, what: u32) -> Result<(), Errno> {
    rustix::io::retry_on_intr(|| send(socket, &what.to_ne_bytes(), SendFlags::NOSIGNAL)).map(drop)
}

/// The card, or none if the manager hung up.
fn answer(socket: &OwnedFd) -> Result<Option<OwnedFd>, Errno> {
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = RecvAncillaryBuffer::new(&mut space);
    let mut byte = [0];
    let got = rustix::io::retry_on_intr(|| {
        recvmsg(
            socket,
            &mut [IoSliceMut::new(&mut byte)],
            &mut control,
            RecvFlags::CMSG_CLOEXEC,
        )
    });
    match got {
        Ok(got) if got.bytes == 0 => return Ok(None),
        // Hung up on with what was asked unread.
        Err(Errno::CONNRESET) => return Ok(None),
        Ok(_) => {}
        Err(e) => return Err(e),
    }
    for message in control.drain() {
        if let RecvAncillaryMessage::ScmRights(mut fds) = message {
            if let Some(card) = fds.next() {
                return Ok(Some(card));
            }
        }
    }
    Err(Errno::PROTO)
}

fn until_hung_up(socket: &OwnedFd) {
    loop {
        match poll(&mut [PollFd::new(socket, PollFlags::IN)], None) {
            Ok(_) => {}
            Err(Errno::INTR) => continue,
            Err(_) => return,
        }
        // It has nothing more to say: what it does is let go of.
        let mut said = [0; 16];
        match rustix::net::recv(socket, &mut said, RecvFlags::DONTWAIT) {
            Ok((_, 0)) => return,
            Ok(_) | Err(Errno::AGAIN | Errno::INTR) => {}
            Err(_) => return,
        }
    }
}

/// Why there is no socket of that name to ask on.
fn absent(sockets: &Path, name: &str) -> String {
    let mut names: Vec<String> = std::fs::read_dir(sockets)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|other| !other.ends_with(".lock") && other != name)
        .collect();
    names.sort();
    if names.is_empty() {
        format!("no lease manager runs at {}", sockets.display())
    } else {
        format!(
            "there is no lease {name} at {}; there is {}",
            sockets.display(),
            names.join(", ")
        )
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::{channel, Receiver};

    use std::io::IoSlice;

    use rustix::net::{accept, bind, listen, sendmsg, SendAncillaryBuffer, SendAncillaryMessage};

    use super::*;

    const LONG: Duration = Duration::from_secs(5);

    /// What a manager does with who asks.
    #[derive(Clone, Copy, PartialEq)]
    enum Does {
        Grant,
        Refuse,
        Nothing,
        /// Answers with no descriptor.
        Babble,
    }

    /// A manager's directory with one lease, `cluster`. Told of are what it
    /// is asked, and the client's hanging up as 9.
    fn manager(test: &str, does: Does) -> (PathBuf, Receiver<u32>, std::sync::mpsc::Sender<()>) {
        let sockets =
            std::env::temp_dir().join(format!("fl-managed-{}-{test}", std::process::id()));
        std::fs::create_dir_all(&sockets).unwrap();
        let path = sockets.join("cluster");
        let _ = std::fs::remove_file(&path);
        std::fs::write(sockets.join("cluster.lock"), "").unwrap();
        let unix = AddressFamily::UNIX;
        let socket = socket_with(unix, SocketType::SEQPACKET, SocketFlags::CLOEXEC, None).unwrap();
        bind(&socket, &SocketAddrUnix::new(&path).unwrap()).unwrap();
        listen(&socket, 1).unwrap();
        let (tell, asked) = channel();
        let (hang_up, hangs_up) = channel::<()>();
        std::thread::spawn(move || {
            let client = accept(&socket).unwrap();
            let read = || {
                let mut what = [0; 4];
                match rustix::net::recv(&client, &mut what, RecvFlags::empty()) {
                    Ok((_, 4)) => u32::from_ne_bytes(what),
                    _ => 9,
                }
            };
            tell.send(read()).unwrap();
            let card = std::fs::File::open("/dev/null").unwrap();
            let fds = [std::os::fd::AsFd::as_fd(&card)];
            let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
            let mut control = SendAncillaryBuffer::new(&mut space);
            match does {
                Does::Refuse => return,
                Does::Grant => assert!(control.push(SendAncillaryMessage::ScmRights(&fds))),
                Does::Nothing | Does::Babble => {}
            }
            if does != Does::Nothing {
                let byte = [IoSlice::new(&[0])];
                sendmsg(&client, &byte, &mut control, SendFlags::empty()).unwrap();
            }
            if does == Does::Grant && hangs_up.recv().is_ok() {
                return;
            }
            loop {
                let what = read();
                if tell.send(what).is_err() || what == 9 {
                    return;
                }
            }
        });
        (sockets, asked, hang_up)
    }

    fn refused(test: &str, does: Does, answers: Duration) -> String {
        let (sockets, _asked, _hang_up) = manager(test, does);
        let why = Managed::open_in(&sockets, "cluster", None, answers, || ());
        std::fs::remove_dir_all(sockets).unwrap();
        why.map(drop).unwrap_err()
    }

    #[test]
    fn a_lease_is_had_and_given_back() {
        let (sockets, asked, hang_up) = manager("had", Does::Grant);
        let (tell, ended) = channel();
        let (managed, leased) = Managed::open_in(&sockets, "cluster", None, LONG, move || {
            tell.send(()).unwrap();
        })
        .unwrap();
        assert_eq!(managed.name(), "cluster");
        assert_eq!(asked.recv_timeout(LONG), Ok(GET));
        assert_eq!(leased.path(), Path::new("/dev/null"));
        assert!(leased.activity().is_active());
        drop(hang_up);
        managed.release();
        assert_eq!(asked.recv_timeout(LONG), Ok(RELEASE));
        drop(managed);
        // Asked once, and its own end is no news.
        assert_eq!(asked.recv_timeout(LONG), Ok(9));
        assert!(ended.recv_timeout(LONG).is_err());
        std::fs::remove_dir_all(sockets).unwrap();
    }

    #[test]
    fn a_lease_gone_to_another_is_told() {
        let (sockets, _asked, hang_up) = manager("gone", Does::Grant);
        let (tell, ended) = channel();
        let (_managed, leased) = Managed::open_in(&sockets, "cluster", None, LONG, move || {
            tell.send(()).unwrap();
        })
        .unwrap();
        assert!(ended.recv_timeout(Duration::from_millis(200)).is_err());
        hang_up.send(()).unwrap();
        assert_eq!(ended.recv_timeout(LONG), Ok(()));
        assert!(!leased.activity().is_active());
        std::fs::remove_dir_all(sockets).unwrap();
    }

    #[test]
    fn why_there_is_no_lease_is_said() {
        assert!(refused("refused", Does::Refuse, LONG).contains("another has it"));
        let short = Duration::from_millis(200);
        assert!(refused("silent", Does::Nothing, short).contains("does not answer"));
        assert!(refused("babble", Does::Babble, LONG).contains("answer"));

        let (sockets, _asked, _hang_up) = manager("names", Does::Grant);
        let open = |name: &str, sockets: &Path| {
            Managed::open_in(sockets, name, None, LONG, || ())
                .map(drop)
                .unwrap_err()
        };
        assert!(open("screen", &sockets).ends_with("; there is cluster"));
        // One that has ended leaves its sockets.
        let left = SocketAddrUnix::new(sockets.join("left")).unwrap();
        let unix = AddressFamily::UNIX;
        let socket = socket_with(unix, SocketType::SEQPACKET, SocketFlags::CLOEXEC, None).unwrap();
        bind(&socket, &left).unwrap();
        drop(socket);
        assert!(open("left", &sockets).contains("no lease manager runs"));
        assert!(open("../x", &sockets).contains("no lease's name"));
        assert!(open("screen", &sockets.join("none")).contains("no lease manager runs"));
        std::fs::remove_dir_all(sockets).unwrap();
    }
}
