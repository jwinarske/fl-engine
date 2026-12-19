//! `--lease`: a display the Wayland compositor leases out, for
//! fl-platform-kms to draw to. fl-platform-wayland asks for it, and what
//! becomes of it is told from here to the display.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use fl_platform_kms::Leased;
use fl_platform_wayland::{Change, Lease, Wanted};

/// The compositor has gone.
static LOST: AtomicBool = AtomicBool::new(false);

/// Whether the display was lost with its compositor: the run failed, and may
/// be started again once there is one.
pub(crate) fn lost() -> bool {
    LOST.load(Ordering::Acquire)
}

/// The display `--connector` names, or the only one offered.
pub(crate) fn open(app: &crate::AppArgs) -> Result<(Lease, Arc<Leased>), String> {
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
                        let kms = crate::KMS.lock().unwrap_or_else(|e| e.into_inner());
                        LOST.store(true, Ordering::Release);
                        if let Some(wake) = kms.as_ref().and_then(|k| k.wake.as_ref()) {
                            wake.request_exit();
                        }
                    }
                }
            }
        })
        .map_err(|e| format!("its thread: {e}"))?;
    Ok((lease, leased))
}
