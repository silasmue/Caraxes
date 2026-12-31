// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! The device lock (llm/design/vfio/execution.md §9).
//!
//! Every thread that takes the device lock (D) takes it through [`lock`] with a label: the
//! vfio-user server loop by region and direction, the doorbell and re-arm readers, the
//! usermode page's reactor, the display clock, the BAR2 flush clock, the held-ring completer,
//! the exit. The flight recorder (flight.rs) gets every hold under its label and the work
//! done in it ([`work`]).

use std::borrow::Cow;
use std::ops::{Deref, DerefMut};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// `d` of work `kind`/`key` under the device lock (a GSP RPC by function and command), for the
/// flight recorder.
pub fn work(kind: &'static str, key: Cow<'static, str>, d: Duration) {
    crate::flight::note(kind, d.as_nanos() as u64, key.bytes().take(8).fold(0, |v, b| v << 8 | u64::from(b)));
}

/// The device lock taken by `label`.
pub struct Held<'a, T> {
    guard: Option<MutexGuard<'a, T>>,
    label: &'static str,
    t0: Instant,
}

/// Take `m` for `label`.
pub fn lock<'a, T>(m: &'a Mutex<T>, label: &'static str) -> Held<'a, T> {
    Held::new(m.lock().unwrap_or_else(PoisonError::into_inner), label)
}

/// Take `m` for `label` if nobody holds it; `None` while it is held (the display clock
/// then ticks without it, display/core_path.rs).
pub fn try_lock<'a, T>(m: &'a Mutex<T>, label: &'static str) -> Option<Held<'a, T>> {
    let guard = match m.try_lock() {
        Ok(g) => g,
        Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => return None,
    };
    Some(Held::new(guard, label))
}

impl<'a, T> Held<'a, T> {
    fn new(guard: MutexGuard<'a, T>, label: &'static str) -> Self {
        // No doorbell passes the device from here on (early.rs).
        crate::early::GATE.taken();
        Held {
            guard: Some(guard),
            label,
            t0: Instant::now(),
        }
    }
}

impl<T> Deref for Held<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        self.guard.as_ref().expect("held")
    }
}

impl<T> DerefMut for Held<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        self.guard.as_mut().expect("held")
    }
}

impl<T> Drop for Held<'_, T> {
    fn drop(&mut self) {
        drop(self.guard.take());
        crate::flight::span(self.label, self.t0, 0, 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guards_lock_mutate_try_lock_and_unlock() {
        let m = Mutex::new(7u32);
        {
            let mut g = lock(&m, "test: hold");
            *g += 3;
            assert!(try_lock(&m, "test: busy").is_none());
        }
        {
            let mut g = try_lock(&m, "test: try").unwrap();
            assert_eq!(*g, 10);
            *g = 12;
        }
        assert_eq!(*m.lock().unwrap(), 12);
    }

    #[test]
    fn guards_recover_a_poisoned_lock() {
        let m = Mutex::new(0u32);
        assert!(std::panic::catch_unwind(|| {
            let mut g = lock(&m, "test: poison");
            *g = 4;
            panic!("poison the real mutex");
        }).is_err());
        assert!(m.is_poisoned());
        {
            let mut g = lock(&m, "test: recovery");
            assert_eq!(*g, 4);
            *g += 1;
        }
        assert_eq!(*try_lock(&m, "test: poisoned try").unwrap(), 5);
    }
}
