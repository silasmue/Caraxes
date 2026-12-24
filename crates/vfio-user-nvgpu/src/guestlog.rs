// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! Device log lines (stderr) that a guest causes. The log is a plain file beside the VM
//! images in most setups, so what one guest can add to it is limited: [`BURST`] lines at
//! once, [`PER_SECOND`] after that, [`TOTAL`] in the life of the process. What is dropped is
//! counted and said with the next line. The trace gets every line all the same (trace.rs has
//! its own limits).
//!
//! The longest device log of the real runs has 556 lines in all (Linux with KMS, 438 of them
//! from the BAR1 pool), 298 with Windows under a 3D load.

use std::collections::BTreeSet;
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

/// Lines admitted at once.
const BURST: f64 = 1000.0;
/// Lines admitted per second beyond the burst.
const PER_SECOND: f64 = 20.0;
/// Lines admitted in the life of the process.
const TOTAL: u64 = 20_000;

/// What becomes of a line.
#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    /// Written, after this many dropped ones.
    Write(u64),
    /// Written as the last one.
    Last,
    Drop,
}

struct Limiter {
    left: f64,
    at: Option<Instant>,
    written: u64,
    dropped: u64,
}

impl Limiter {
    const fn new() -> Self {
        Limiter { left: BURST, at: None, written: 0, dropped: 0 }
    }

    fn admit(&mut self, now: Instant) -> Verdict {
        if let Some(at) = self.at.replace(now) {
            let gained = now.saturating_duration_since(at).as_secs_f64() * PER_SECOND;
            self.left = (self.left + gained).min(BURST);
        }
        if self.written >= TOTAL || self.left < 1.0 {
            self.dropped += 1;
            return Verdict::Drop;
        }
        self.left -= 1.0;
        self.written += 1;
        if self.written == TOTAL {
            return Verdict::Last;
        }
        Verdict::Write(std::mem::take(&mut self.dropped))
    }
}

static LIMITER: Mutex<Limiter> = Mutex::new(Limiter::new());
static SAID: Mutex<BTreeSet<&'static str>> = Mutex::new(BTreeSet::new());

/// One line of the device log that the guest caused ([`guest_log!`]).
pub fn line(text: std::fmt::Arguments<'_>) {
    let verdict = LIMITER
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .admit(Instant::now());
    match verdict {
        Verdict::Write(0) => eprintln!("vfio-user-nvgpu: {text}"),
        Verdict::Write(n) => eprintln!("vfio-user-nvgpu: {text}\nvfio-user-nvgpu: ({n} earlier line(s) caused by the guest were dropped)"),
        Verdict::Last => eprintln!("vfio-user-nvgpu: {text}\nvfio-user-nvgpu: the log has {TOTAL} lines caused by the guest; later ones are only in the trace"),
        Verdict::Drop => {}
    }
}

/// The first line of `kind` in the life of the process; later ones say nothing.
pub fn once(kind: &'static str, text: std::fmt::Arguments<'_>) {
    if SAID.lock().unwrap_or_else(PoisonError::into_inner).insert(kind) {
        line(text);
    }
}

/// `eprintln!` for a line the guest causes, with the device's prefix and [`line`]'s limits.
#[macro_export]
macro_rules! guest_log {
    ($($arg:tt)*) => { $crate::guestlog::line(format_args!($($arg)*)) };
}

/// Whether somebody reads the lines a doorbell leaves for the trace: the process says once, at
/// its start, when there is none.
static NOTES: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

pub fn set_notes(on: bool) {
    NOTES.store(on, std::sync::atomic::Ordering::Relaxed);
}

pub fn notes() -> bool {
    NOTES.load(std::sync::atomic::Ordering::Relaxed)
}

/// `format!` for a line of the trace on a path nvidia-uvm runs tens of thousands of times a
/// second; empty when nobody reads it ([`set_notes`]).
#[macro_export]
macro_rules! note {
    ($($arg:tt)*) => { if $crate::guestlog::notes() { format!($($arg)*) } else { String::new() } };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn a_burst_passes_and_the_rate_holds_after_it() {
        let t = Instant::now();
        let mut l = Limiter::new();
        for i in 0..BURST as u64 {
            assert_eq!(l.admit(t), Verdict::Write(0), "{i}");
        }
        assert_eq!(l.admit(t), Verdict::Drop);
        assert_eq!(l.admit(t), Verdict::Drop);
        // A second later there is room for the second's lines, and the drops are said once.
        let t = t + Duration::from_secs(1);
        assert_eq!(l.admit(t), Verdict::Write(2));
        for _ in 1..PER_SECOND as u64 {
            assert_eq!(l.admit(t), Verdict::Write(0));
        }
        assert_eq!(l.admit(t), Verdict::Drop);
        // A long pause gives the whole burst back, not more.
        let t = t + Duration::from_secs(3600);
        assert_eq!(l.admit(t), Verdict::Write(1));
        assert_eq!((1..=BURST as u64).filter(|_| l.admit(t) == Verdict::Write(0)).count() as u64, BURST as u64 - 1);
    }

    #[test]
    fn the_total_holds() {
        let mut t = Instant::now();
        let mut l = Limiter::new();
        for i in 1..TOTAL {
            assert_eq!(l.admit(t), Verdict::Write(0), "{i}");
            t += Duration::from_millis(100);
        }
        assert_eq!(l.admit(t), Verdict::Last);
        assert_eq!(l.admit(t + Duration::from_secs(3600)), Verdict::Drop);
    }
}
