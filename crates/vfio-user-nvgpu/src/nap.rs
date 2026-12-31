// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! A core at rest until one cache line is written (`MONITORX`/`MWAITX`, AMD APM volume 3).
//!
//! A reactor that polls memory without a pause takes the clock from its neighbours. On a Ryzen
//! 3800X the guest's core ran at 3.1 GHz instead of 3.9 whenever it shared an L3 with the
//! reactor, and PPO lost 15 % (llm/design/vfio/launch-path.md §8). A core in `MWAITX` draws little,
//! and a store to the line wakes it at once.

use std::sync::atomic::{AtomicU32, Ordering};

/// The longest nap in ticks of the TSC, about a microsecond: what the reactor also watches
/// (eventfds, the interrupt page) waits no longer than that.
const TICKS: u32 = 4000;

/// Whether this CPU has `MONITORX` (CPUID 8000_0001h, ECX bit 29).
#[cfg(target_arch = "x86_64")]
fn supported() -> bool {
    use std::sync::OnceLock;
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        use std::arch::x86_64::__cpuid;
        // SAFETY: every x86-64 CPU has CPUID; the extended leaf is asked for only if there.
        unsafe { __cpuid(0x8000_0000).eax >= 0x8000_0001 && __cpuid(0x8000_0001).ecx & 1 << 29 != 0 }
    })
}

/// Rest while `word` holds `idle`, for `TICKS` at most. Returns at once on a CPU that
/// cannot, after one `PAUSE`.
#[cfg(target_arch = "x86_64")]
#[inline]
pub fn while_idle(word: &AtomicU32, idle: u32) {
    if !supported() {
        std::hint::spin_loop();
        return;
    }
    // SAFETY: MONITORX reads the line `word` lies in and changes no register or flag; the
    // CPU has the instruction (`supported`).
    unsafe {
        std::arch::asm!(".byte 0x0f, 0x01, 0xfa", in("rax") word.as_ptr(), in("ecx") 0, in("edx") 0,
            options(nostack, preserves_flags));
    }
    // A store between the last look and MONITORX would not wake the core: look again.
    if word.load(Ordering::Acquire) != idle {
        return;
    }
    // SAFETY: MWAITX changes no register, memory or flag. ECX bit 1: at most EBX ticks. EAX
    // 0xf0: C0, the shortest way back. RBX is LLVM's own, so it is swapped in and out.
    unsafe {
        std::arch::asm!("xchg {t:r}, rbx", ".byte 0x0f, 0x01, 0xfb", "xchg {t:r}, rbx",
            t = inout(reg) u64::from(TICKS) => _, in("eax") 0xf0, in("ecx") 2,
            options(nostack, preserves_flags));
    }
}

#[cfg(not(target_arch = "x86_64"))]
#[inline]
pub fn while_idle(_: &AtomicU32, _: u32) {
    std::hint::spin_loop();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// A nap ends on its own, does not begin when the word was written before, and every
    /// store of another thread is seen.
    #[test]
    fn a_nap_ends_by_itself_or_by_a_store() {
        let w = AtomicU32::new(0);
        let t = Instant::now();
        for _ in 0..1000 {
            while_idle(&w, 0);
        }
        assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
        std::thread::scope(|s| {
            s.spawn(|| {
                for n in 1..=10_000u32 {
                    while w.load(Ordering::Acquire) != 0 {
                        std::hint::spin_loop();
                    }
                    w.store(n, Ordering::Release);
                }
            });
            for n in 1..=10_000u32 {
                while w.load(Ordering::Acquire) == 0 {
                    while_idle(&w, 0);
                }
                assert_eq!(w.swap(0, Ordering::AcqRel), n);
            }
        });
    }
}
