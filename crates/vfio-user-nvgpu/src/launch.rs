// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! The cheap ring path of a launch (llm/design/vfio/launch-path.md §3): which reads and
//! flushes a doorbell of the guest may skip.

#[cfg(test)]
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

static FAST: AtomicBool = AtomicBool::new(false);
/// The lean evidence ([`evidence_needed`]).
static LEAN: AtomicBool = AtomicBool::new(false);
/// Ran-ahead checks skipped by the lean evidence (no plan pending).
pub static EVIDENCE_SKIPPED: AtomicU64 = AtomicU64::new(0);
/// BAR1 flushes done and skipped (nothing stored since the last one) under the fast switch.
pub static FLUSH_DONE: AtomicU64 = AtomicU64::new(0);
pub static FLUSH_SKIPPED: AtomicU64 = AtomicU64::new(0);

/// The device-side cuts of the ring path at start (llm/design/vfio/launch-path.md §3): USERD's
/// GPGet and GPPut read as one qword and GPPut alone for the forward record, no BAR1
/// write-combine flush when the device stored nothing through its windows since the last
/// one, no `note_rung` USERD read under the token pool, a ring's trace notes written with
/// one flush; and the lean evidence, the ran-ahead check's USERD read only at a doorbell
/// with plans pending, the one case it logs ([`evidence_needed`]). The order of a ring
/// (plans applied, flush, GPPut read, host doorbell) is kept. The default since 2026-09-29
/// (`LVFIO_LAUNCH_FAST=2`, its variable gone on 2026-09-30): it ran every Linux and
/// Windows gate without an Xid and took the short kernel from 20 to 13 us
/// (llm/runs/night-2026-09-28/README.md).
pub fn configure_fast() {
    set_fast(true);
    LEAN.store(true, Relaxed);
}

/// Whether the lean evidence is on.
pub fn lean() -> bool {
    LEAN.load(Relaxed)
}

/// Whether a doorbell reads USERD for the ran-ahead evidence (mirror.rs `note_ran_ahead`).
/// The check only counts a doorbell whose host channel ran ahead and logs the ones with
/// plans pending (`pending`: being applied, or submitted without a wait since the
/// last forward). The lean evidence skips the uncached read when nothing is pending: the
/// logged lines and the pending count stay exact, the total count covers only the pending
/// doorbells. It never changes a ring's order or content; the forward record is read after
/// the barrier and the flush as before.
pub fn evidence_needed(pending: bool) -> bool {
    if pending || !(lean() || lean_here()) {
        return true;
    }
    EVIDENCE_SKIPPED.fetch_add(1, Relaxed);
    false
}

/// Turn the fast ring path on or off (tests, `configure_fast`).
pub fn set_fast(on: bool) {
    FAST.store(on, Relaxed);
}

/// Whether the fast ring path is on.
#[inline]
pub fn fast() -> bool {
    FAST.load(Relaxed) || fast_here()
}

#[cfg(test)]
thread_local! {
    static FAST_HERE: Cell<bool> = const { Cell::new(false) };
}

#[cfg(test)]
fn fast_here() -> bool {
    FAST_HERE.get()
}

#[cfg(test)]
thread_local! {
    static LEAN_HERE: Cell<bool> = const { Cell::new(false) };
}

#[cfg(test)]
fn lean_here() -> bool {
    LEAN_HERE.get()
}

#[cfg(not(test))]
#[inline]
fn lean_here() -> bool {
    false
}

/// Tests: the lean evidence for the calling thread only.
#[cfg(test)]
pub fn set_lean_here(on: bool) {
    LEAN_HERE.set(on);
}

#[cfg(not(test))]
#[inline]
fn fast_here() -> bool {
    false
}

/// Tests: the fast switch for the calling thread only.
#[cfg(test)]
pub fn set_fast_here(on: bool) {
    FAST_HERE.set(on);
}

/// The fast switch's line for the exit summary.
pub fn fast_summary() -> String {
    format!(
        "launch fast: BAR1 flushes {} done, {} skipped (no device store since the last one); ran-ahead checks skipped with no plan pending: {} (llm/design/vfio/launch-path.md)\n",
        FLUSH_DONE.load(Relaxed),
        FLUSH_SKIPPED.load(Relaxed),
        EVIDENCE_SKIPPED.load(Relaxed),
    )
}

/// Whether a BAR1 write-combine flush is needed: the device stored through its windows
/// since the last flush (`dirty`), or the fast switch is off (every flush runs). The
/// ordering rule: a store of the device is never left in a write-combine buffer when the
/// host doorbell that makes the GPU read it is written; only a flush with nothing to drain
/// is skipped.
pub fn flush_needed(dirty: bool) -> bool {
    if !fast() {
        return true;
    }
    if dirty {
        FLUSH_DONE.fetch_add(1, Relaxed);
    } else {
        FLUSH_SKIPPED.fetch_add(1, Relaxed);
    }
    dirty
}

/// USERD's `(GPGet, GPPut)` from one 8-byte read at GPGet (0x88; GPPut is the next dword,
/// 0x8C): `read` fills the buffer and says whether it could.
pub fn userd_pair(read: impl FnOnce(&mut [u8]) -> Option<bool>) -> Option<(u32, u32)> {
    let mut b = [0u8; 8];
    if !read(&mut b)? {
        return None;
    }
    Some((
        u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
        u32::from_le_bytes([b[4], b[5], b[6], b[7]]),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The lean evidence skips the ran-ahead read only with nothing pending and the switch
    /// on; a doorbell with plans pending always reads.
    #[test]
    fn lean_evidence_reads_whenever_plans_are_pending() {
        set_lean_here(false);
        assert!(evidence_needed(false), "off: every doorbell reads");
        assert!(evidence_needed(true));
        set_lean_here(true);
        let before = EVIDENCE_SKIPPED.load(Relaxed);
        assert!(evidence_needed(true), "pending: read");
        assert!(!evidence_needed(false), "nothing pending: skipped");
        assert!(EVIDENCE_SKIPPED.load(Relaxed) > before);
        set_lean_here(false);
    }

    #[test]
    fn userd_pair_splits_the_qword() {
        // GPGet 0x11 at 0x88, GPPut 0x22 at 0x8C, little endian.
        let q = [0x11u8, 0, 0, 0, 0x22, 0, 0, 0];
        let pair = userd_pair(|b| {
            b.copy_from_slice(&q);
            Some(true)
        });
        assert_eq!(pair, Some((0x11, 0x22)));
        assert_eq!(userd_pair(|_| Some(false)), None);
        assert_eq!(userd_pair(|_| None), None);
    }

    #[test]
    fn flush_gate_skips_only_an_empty_flush() {
        // Off: every flush runs, dirty or not.
        set_fast_here(false);
        assert!(flush_needed(false));
        assert!(flush_needed(true));
        // On: a flush with nothing stored since the last one is skipped, never one after a
        // store.
        set_fast_here(true);
        assert!(flush_needed(true));
        assert!(!flush_needed(false));
        set_fast_here(false);
    }
}
