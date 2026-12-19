//! `--lease`: a display another process leases out, for fl-platform-kms to
//! draw to. A Wayland compositor, which fl-platform-wayland asks, or with
//! `--lease-manager` AGL's lease manager, which fl-platform-kms does. What
//! becomes of it is told from here to the display.

use std::sync::{Arc, Mutex, MutexGuard};

use fl_platform_kms::{Leased, Managed};

/// Why the display was lost for good.
static LOST: Mutex<Option<String>> = Mutex::new(None);

fn why() -> MutexGuard<'static, Option<String>> {
    LOST.lock().unwrap_or_else(|e| e.into_inner())
}

/// Why the display was lost, with its lessor or to another: the run failed,
/// and may be started again once there is one.
pub(crate) fn lost() -> Option<String> {
    why().clone()
}

/// What to say of the run's failing with `e`: that the display was lost, if
/// that is why. Waited for a moment, as the kernel may refuse the display
/// before its lessor says that it is gone.
pub(crate) fn instead_of(e: String) -> String {
    for _ in 0..30 {
        if let Some(why) = lost() {
            return why;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    e
}

/// The display is lost, and the run over.
fn end(said: &str) {
    let kms = crate::KMS.lock().unwrap_or_else(|e| e.into_inner());
    why().get_or_insert_with(|| said.to_owned());
    if let Some(wake) = kms.as_ref().and_then(|k| k.wake.as_ref()) {
        wake.request_exit();
    }
}

/// Who leases the display out. Let go of, the display goes with it.
pub(crate) enum Lessor {
    #[cfg(all(feature = "window", target_os = "linux"))]
    Compositor(fl_platform_wayland::Lease),
    Manager(Managed),
}

impl Lessor {
    /// What it is called: the display, or the manager's lease.
    pub(crate) fn name(&self) -> &str {
        match self {
            #[cfg(all(feature = "window", target_os = "linux"))]
            Lessor::Compositor(lease) => lease.name(),
            Lessor::Manager(managed) => managed.name(),
        }
    }

    /// The run is over, and not by a crash.
    pub(crate) fn release(&self) {
        match self {
            // The compositor's goes with the process either way.
            #[cfg(all(feature = "window", target_os = "linux"))]
            Lessor::Compositor(_) => {}
            Lessor::Manager(managed) => managed.release(),
        }
    }
}

pub(crate) fn open(app: &crate::AppArgs) -> Result<(Lessor, Arc<Leased>), String> {
    if let Some(name) = &app.lease_manager {
        let (managed, leased) = Managed::open(name, app.connector.clone(), || {
            end("the lease manager gave the display to another, or is gone");
        })
        .map_err(|e| format!("{name}: {e}"))?;
        return Ok((Lessor::Manager(managed), leased));
    }
    #[cfg(all(feature = "window", target_os = "linux"))]
    return compositors(app).map(|(lease, leased)| (Lessor::Compositor(lease), leased));
    #[cfg(not(all(feature = "window", target_os = "linux")))]
    Err("to lease from a Wayland compositor, build fl-dart with `--features kms,window`".into())
}

/// The display `--connector` names, or the only one offered.
#[cfg(all(feature = "window", target_os = "linux"))]
fn compositors(app: &crate::AppArgs) -> Result<(fl_platform_wayland::Lease, Arc<Leased>), String> {
    use fl_platform_wayland::{Change, Lease, Wanted};
    let wanted = Wanted {
        connector: app.connector.clone(),
        // By the node itself, which a link may have been given for.
        device: app
            .lease_device
            .as_ref()
            .map(|node| node.canonicalize().unwrap_or_else(|_| node.clone())),
    };
    // What is told before there is a display to tell it to waits.
    let (tx, changes) = std::sync::mpsc::channel();
    let (lease, granted) = Lease::open(&wanted, move |change| {
        let _ = tx.send(change);
    })
    .map_err(|e| e.to_string())?;
    let leased = Arc::new(
        Leased::new(
            granted.card,
            granted.connector,
            granted.number,
            lease.renewer(),
        )
        .map_err(|e| e.to_string())?,
    );
    let (tells, name) = (Arc::clone(&leased), lease.name().to_owned());
    std::thread::Builder::new()
        .name("fl-leased".into())
        .spawn(move || {
            for change in changes {
                match change {
                    Change::Revoked => {
                        tells.revoked();
                        eprintln!("fl-dart: --lease: {name}: taken back by the compositor");
                    }
                    Change::Granted(granted) => {
                        eprintln!("fl-dart: --lease: {name}: leased again");
                        tells.granted(granted.card, granted.connector, granted.number);
                    }
                    Change::Ended(why) => {
                        eprintln!("fl-dart: --lease: the Wayland compositor: {why}");
                        tells.revoked();
                        end("the Wayland compositor is gone, and the leased display with it");
                    }
                }
            }
        })
        .map_err(|e| format!("its thread: {e}"))?;
    Ok((lease, leased))
}
