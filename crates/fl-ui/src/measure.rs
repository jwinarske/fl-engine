//! TEMPORARY: one line for each thing a frame spends time on, to the file
//! `FL_MEASURE` names. `begin duration name details`, in microseconds from
//! the first line. Not for merging.

use std::fmt::Arguments;
use std::io::{BufWriter, Write};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

struct Log {
    epoch: Instant,
    out: Mutex<(BufWriter<std::fs::File>, Instant)>,
}

fn log() -> Option<&'static Log> {
    static LOG: OnceLock<Option<Log>> = OnceLock::new();
    LOG.get_or_init(|| {
        let file = std::fs::File::create(std::env::var_os("FL_MEASURE")?).ok()?;
        let epoch = Instant::now();
        Some(Log {
            epoch,
            out: Mutex::new((BufWriter::with_capacity(1 << 20, file), epoch)),
        })
    })
    .as_ref()
}

/// What was begun at `begin` ends now.
pub fn span(name: &str, begin: Instant, details: Arguments<'_>) {
    let Some(log) = log() else { return };
    let took = begin.elapsed().as_micros();
    let at = begin.saturating_duration_since(log.epoch).as_micros();
    let mut out = log.out.lock().unwrap_or_else(|e| e.into_inner());
    let _ = writeln!(out.0, "{at} {took} {name} {details}");
    if out.1.elapsed().as_secs() >= 5 {
        let _ = out.0.flush();
        out.1 = Instant::now();
    }
}

/// Everything said so far is in the file.
pub fn flush() {
    if let Some(log) = log() {
        let _ = log.out.lock().unwrap_or_else(|e| e.into_inner()).0.flush();
    }
}
