// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! A stopwatch for the paths nvidia-uvm runs tens of thousands of times a second: it reads the
//! processor's own counter, which takes a third of the time `Instant::now` takes.

use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// How the counter runs against the clock, found once.
struct Rate {
    /// Nanoseconds per tick; `None` where the counter stops or changes its pace: the clock is
    /// read instead, in nanoseconds since `start`.
    tick: Option<f64>,
    start: Instant,
}

fn rate() -> &'static Rate {
    static RATE: OnceLock<Rate> = OnceLock::new();
    RATE.get_or_init(|| {
        let start = Instant::now();
        Rate { tick: steady().then(|| measured(start)), start }
    })
}

/// The invariant TSC bit (CPUID 8000_0007h EDX 8).
fn steady() -> bool {
    use std::arch::x86_64::__cpuid;
    // SAFETY: every x86-64 processor has CPUID; the first call says how far the leaves go.
    unsafe { __cpuid(0x8000_0000).eax >= 0x8000_0007 && __cpuid(0x8000_0007).edx & (1 << 8) != 0 }
}

fn measured(start: Instant) -> f64 {
    let t0 = counter();
    while start.elapsed() < Duration::from_millis(2) {
        std::hint::spin_loop();
    }
    let ticks = counter().wrapping_sub(t0).max(1);
    start.elapsed().as_nanos() as f64 / ticks as f64
}

fn counter() -> u64 {
    // SAFETY: every x86-64 processor has it, and Linux leaves it readable.
    unsafe { std::arch::x86_64::_rdtsc() }
}

#[derive(Clone, Copy, Debug)]
pub struct Watch(u64);

impl Watch {
    pub fn start() -> Watch {
        let r = rate();
        Watch(if r.tick.is_some() { counter() } else { r.start.elapsed().as_nanos() as u64 })
    }

    pub fn nanos(self) -> u64 {
        let d = Watch::start().0.saturating_sub(self.0);
        rate().tick.map_or(d, |t| (d as f64 * t) as u64)
    }

    pub fn elapsed(self) -> Duration {
        Duration::from_nanos(self.nanos())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_agrees_with_the_clock() {
        // Between two looks at the clock, and around two: whatever else runs here.
        for _ in 0..20 {
            let outer = Instant::now();
            let w = Watch::start();
            let inner = Instant::now();
            std::thread::sleep(Duration::from_millis(5));
            let least = inner.elapsed();
            let d = w.elapsed();
            let most = outer.elapsed();
            assert!(d >= least.mul_f64(0.99) && d <= most.mul_f64(1.01), "{least:?} <= {d:?} <= {most:?}");
        }
    }
}
