// SPDX-License-Identifier: MIT

//! Flight recorder (`LVFIO_FLIGHT=<file>`): the last moments of the process with their own time
//! stamps, kept in memory and written at the end. The trace stamps its lines when a run is over
//! and costs over a microsecond a line, so it cannot say where a gap of some hundred
//! microseconds comes from.

use std::io::Write;
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// So many moments are kept.
const KEPT: usize = 1 << 21;

struct Moment {
    at_ns: u64,
    took_ns: u64,
    what: &'static str,
    a: u64,
    b: u64,
}

struct Recorder {
    out: std::fs::File,
    start: Instant,
    ring: Mutex<(Vec<Moment>, usize)>,
}

static RECORDER: LazyLock<Option<Recorder>> = LazyLock::new(|| {
    let path = std::env::var_os("LVFIO_FLIGHT").filter(|v| !v.is_empty())?;
    match std::fs::File::create(&path) {
        Ok(out) => Some(Recorder {
            out,
            start: Instant::now(),
            ring: Mutex::new((Vec::with_capacity(KEPT), 0)),
        }),
        Err(e) => {
            eprintln!("vfio-user-nvgpu: LVFIO_FLIGHT {}: {e}", path.display());
            None
        }
    }
});

/// Open the file, before the process gives up its rights to (confine.rs).
pub fn start() {
    LazyLock::force(&RECORDER);
}

/// Whether it records.
pub fn on() -> bool {
    RECORDER.is_some()
}

/// `what` happens now, with two values of its own.
pub fn note(what: &'static str, a: u64, b: u64) {
    if RECORDER.is_some() {
        put(what, Instant::now(), Duration::ZERO, a, b);
    }
}

/// `what` began at `since` and is over now.
pub fn span(what: &'static str, since: Instant, a: u64, b: u64) {
    if RECORDER.is_some() {
        put(what, since, since.elapsed(), a, b);
    }
}

fn put(what: &'static str, at: Instant, took: Duration, a: u64, b: u64) {
    let Some(r) = RECORDER.as_ref() else { return };
    let m = Moment {
        at_ns: at.saturating_duration_since(r.start).as_nanos() as u64,
        took_ns: took.as_nanos() as u64,
        what,
        a,
        b,
    };
    let mut ring = r.ring.lock().unwrap_or_else(PoisonError::into_inner);
    let (kept, next) = &mut *ring;
    if kept.len() < KEPT {
        kept.push(m);
    } else {
        kept[*next] = m;
        *next = (*next + 1) % KEPT;
    }
}

/// Write what is kept, a line a moment: when, how long (ns), what, its values.
pub fn write() -> std::io::Result<()> {
    let Some(r) = RECORDER.as_ref() else { return Ok(()) };
    let mut ring = r.ring.lock().unwrap_or_else(PoisonError::into_inner);
    let kept = std::mem::take(&mut ring.0);
    let mut kept: Vec<_> = kept.iter().collect();
    kept.sort_by_key(|m| m.at_ns);
    let mut out = std::io::BufWriter::new(&r.out);
    for m in kept {
        writeln!(out, "{} {} {} {:#x} {:#x}", m.at_ns, m.took_ns, m.what.replace(' ', "-"), m.a, m.b)?;
    }
    out.flush()
}
