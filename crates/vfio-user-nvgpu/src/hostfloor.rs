// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! The host VRAM floor (llm/design/vfio/host-resources.md): every host allocation the device
//! makes outside the VM's reservation passes [`HostGuard::admit`] first, in
//! `HostMemory::alloc_object`, `alloc_object_admin` and `map_dma_fixed` (hostmem.rs).
//!
//! - **Floor.** The host keeps at least [`DEFAULT_FLOOR_MIB`] of free VRAM; only maps into a
//!   shadow VA space may go [`MAP_RESERVE`] below it. The free size is the RM's
//!   `NV2080_CTRL_CMD_FB_GET_INFO_V2` `HEAP_FREE` (read-only, the same query the reservation
//!   rule makes at start), cached for [`FREE_TTL`] so the check costs a clock read per
//!   allocation. Below the floor, or when the free size cannot be read, the allocation is
//!   refused with `NV_ERR_NO_MEMORY` before it reaches the RM (fail closed).
//! - **Back-off.** An RM answer of `NV_ERR_NO_MEMORY` to an allocation or a map
//!   ([`HostGuard::note_status`]) refuses every further host allocation for [`BACKOFF`]
//!   without an RM call and drops the cached free size: the device tries once and never
//!   retries into an exhausted RM.
//! - **One log line.** The first refusal is logged, then at most one line per
//!   [`LOG_EVERY`] with the count since; the counters are complete ([`GuardStats`]).
//!
//! The reservation at start is checked by the same floor (`HostMemory::reserve`): refused
//! when it would leave the host less than the floor (or the older 1 GiB headroom rule,
//! whichever is larger).
//!
//! **BAR1** (the host's shared 256 MiB aperture) has a guard of its own, the same type
//! ([`HostGuard::bar1`]): every BAR1 window of the VRAM store is admitted against
//! `BAR1_AVAIL_SIZE` minus the window, cached like the VRAM figure, and kept above
//! [`crate::bar1pool::HOST_BAR1_FLOOR`] (without it a transient BAR1 exhaustion failed the
//! host's vkCreateDevice, 2026-09-25). A cached free size is debited by what is admitted and credited by what
//! the device gives back, so a burst inside the TTL is accounted.

use std::cell::Cell;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixListener};
use std::time::{Duration, Instant};

/// Devices that start together take their VRAM and BAR1 one after another, so that each one
/// sees what the others took and is refused if the rest is too small. Held until dropped, and
/// gone with the process: the name of an abstract socket.
pub fn start_lock(wait: Duration) -> std::io::Result<UnixListener> {
    let name = SocketAddr::from_abstract_name("leandro-vfio-start")?;
    let end = Instant::now() + wait;
    loop {
        match UnixListener::bind_addr(&name) {
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse && Instant::now() < end => {
                std::thread::sleep(Duration::from_millis(20))
            }
            r => return r,
        }
    }
}

/// The floor: 1024 MiB of free host VRAM. 768 MiB was the host desktop's working headroom
/// on the 8 GiB card beside a 3 GiB game VM and its own 2.1 GiB (2026-09-25); every
/// production launcher ran 1024 MiB (`LVFIO_HOST_VRAM_FLOOR_MIB=1024`: Linux B 615,
/// nouveau+NVK, the Windows kit) until the variable went on 2026-09-30.
pub const DEFAULT_FLOOR_MIB: u64 = 1024;
/// How far maps into a shadow VA space may go below the floor ([`crate::limits::map_reserve`]).
/// A new channel or context that is refused fails where the guest asked for it. A refused map
/// cannot: the guest wrote its page table and goes on, and the GPU faults on the hole (host Xid
/// 31, 2026-12-23: 998 MiB free, a guest of 5376 MiB). So the floor stops what grows first and
/// leaves the maps of what runs already their page tables. 768 MiB stay with the host.
pub const MAP_RESERVE: u64 = 256 * MIB;
/// What sets the VRAM floor, for the log.
pub const VRAM_FLOOR: &str = "the device's host VRAM floor";
pub const BAR1_FLOOR: &str = "the device's host BAR1 floor";
/// How long a read free size stands.
pub const FREE_TTL: Duration = Duration::from_millis(250);
/// How long an RM `NV_ERR_NO_MEMORY` stops further host allocations.
pub const BACKOFF: Duration = Duration::from_secs(1);
/// At most one refusal line per this interval (after the first).
pub const LOG_EVERY: Duration = Duration::from_secs(10);
/// `NV_ERR_NO_MEMORY` (nvstatuscodes.h), what a refused allocation returns.
pub const NO_MEMORY: u32 = 0x51;
/// `NV_ERR_INSUFFICIENT_RESOURCES`: the RM's answer to a refused VA allocation
/// (virtual_mem.c `virtmemAllocResources` converts every `vaspaceAlloc` failure to it).
pub const INSUFFICIENT_RESOURCES: u32 = 0x1A;

const MIB: u64 = 1 << 20;

/// Whether an RM status means the host ran out of memory (not a VA collision or a bad
/// argument): the statuses after which the device stops instead of splitting or retrying.
pub fn is_exhaustion(st: u32) -> bool {
    st == NO_MEMORY
}

/// Counters of the guard, for the soak line and the exit summary.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GuardStats {
    /// Allocations admitted.
    pub admitted: u64,
    /// Refused because the host's free VRAM was below the floor.
    pub below_floor: u64,
    /// Refused because the free size could not be read.
    pub unknown_free: u64,
    /// Refused during a back-off after an RM `NV_ERR_NO_MEMORY`.
    pub backoff: u64,
    /// RM answers of `NV_ERR_NO_MEMORY` seen.
    pub rm_no_memory: u64,
    /// Free-size reads made (the cache's misses).
    pub reads: u64,
}

impl GuardStats {
    pub fn refused(&self) -> u64 {
        self.below_floor + self.unknown_free + self.backoff
    }
}

/// The floor check with its cached free size, the back-off and the log limiter.
pub struct HostGuard {
    /// "VRAM" or "BAR1", for the log.
    resource: &'static str,
    /// What sets the floor, for the log.
    env: &'static str,
    floor: u64,
    cached: Cell<Option<(Instant, Option<u64>)>>,
    /// Bytes debited from the cached free size since it was read.
    debited: Cell<u64>,
    /// The needs are estimates (limits.rs `vram_need`): a refusal that rests on debits reads
    /// the free size first.
    estimates: bool,
    backoff_until: Cell<Option<Instant>>,
    last_log: Cell<Option<Instant>>,
    unlogged: Cell<u64>,
    stats: Cell<GuardStats>,
    /// Tests: collect the lines instead of printing them.
    #[cfg(test)]
    pub lines: std::cell::RefCell<Vec<String>>,
}

impl HostGuard {
    /// The host VRAM guard.
    pub fn new(floor: u64) -> Self {
        HostGuard {
            estimates: true,
            ..Self::with("VRAM", VRAM_FLOOR, floor)
        }
    }

    /// A guard of `resource` (for the log) whose floor `env` sets.
    pub fn with(resource: &'static str, env: &'static str, floor: u64) -> Self {
        HostGuard {
            resource,
            env,
            floor,
            cached: Cell::new(None),
            debited: Cell::new(0),
            estimates: false,
            backoff_until: Cell::new(None),
            last_log: Cell::new(None),
            unlogged: Cell::new(0),
            stats: Cell::new(GuardStats::default()),
            #[cfg(test)]
            lines: Default::default(),
        }
    }

    /// The device's VRAM guard: [`DEFAULT_FLOOR_MIB`].
    pub fn device() -> Self {
        Self::new(DEFAULT_FLOOR_MIB * MIB)
    }

    /// The host BAR1 guard.
    pub fn bar1() -> Self {
        Self::with("BAR1", BAR1_FLOOR, crate::bar1pool::HOST_BAR1_FLOOR)
    }

    /// `bytes` the device gave back (an unmapped window): added to the cached free size.
    pub fn credit(&self, bytes: u64) {
        if let Some((at, Some(f))) = self.cached.get() {
            self.cached.set(Some((at, Some(f.saturating_add(bytes)))));
        }
    }

    /// The floor in bytes (0: off).
    pub fn floor(&self) -> u64 {
        self.floor
    }

    pub fn stats(&self) -> GuardStats {
        self.stats.get()
    }

    fn bump(&self, f: impl FnOnce(&mut GuardStats)) {
        let mut s = self.stats.get();
        f(&mut s);
        self.stats.set(s);
    }

    /// The free size, from the cache while it is younger than [`FREE_TTL`].
    fn free(&self, now: Instant, read: impl Fn() -> Option<u64>) -> Option<u64> {
        if let Some((at, f)) = self.cached.get() {
            if now.saturating_duration_since(at) < FREE_TTL {
                return f;
            }
        }
        let f = read();
        self.bump(|s| s.reads += 1);
        self.cached.set(Some((now, f)));
        self.debited.set(0);
        f
    }

    /// Forget the cached free size: the next admission reads it.
    pub fn refresh(&self) {
        self.cached.set(None);
    }

    /// The last free size read, if any (for the soak line; no RM call).
    pub fn last_free(&self) -> Option<u64> {
        self.cached.get().and_then(|(_, f)| f)
    }

    /// Admit a host allocation of `what` that takes `need` bytes of the resource (`read`
    /// gives the host's free size in bytes, or `None` when it cannot be read): the free
    /// size minus `need` must stay at the floor. `Err(NO_MEMORY)` refuses it; the caller
    /// fails the guest-visible operation. An admitted `need` is debited from the cached
    /// free size.
    pub fn admit(&self, what: &str, need: u64, now: Instant, read: impl Fn() -> Option<u64>) -> Result<(), u32> {
        self.admit_below(what, need, 0, now, read)
    }

    /// [`Self::admit`] with a floor `reserve` bytes lower.
    pub fn admit_below(
        &self,
        what: &str,
        need: u64,
        reserve: u64,
        now: Instant,
        read: impl Fn() -> Option<u64>,
    ) -> Result<(), u32> {
        let r = self.resource;
        let floor = self.floor.saturating_sub(reserve);
        if let Some(until) = self.backoff_until.get() {
            if now < until {
                self.bump(|s| s.backoff += 1);
                self.log(now, || format!("host {r}: {what} refused: back-off after the host RM answered NO_MEMORY"));
                return Err(NO_MEMORY);
            }
            self.backoff_until.set(None);
        }
        if self.floor == 0 {
            self.bump(|s| s.admitted += 1);
            return Ok(());
        }
        let fits = |f: u64| f.saturating_sub(need) >= floor && f >= need;
        let mut free = self.free(now, &read);
        if self.estimates && self.debited.get() > 0 && free.is_some_and(|f| !fits(f)) {
            self.refresh();
            free = self.free(now, &read);
        }
        match free {
            Some(f) if fits(f) => {
                self.bump(|s| s.admitted += 1);
                if let Some((at, Some(c))) = self.cached.get() {
                    self.cached.set(Some((at, Some(c.saturating_sub(need)))));
                    self.debited.set(self.debited.get().saturating_add(need));
                }
                Ok(())
            }
            Some(f) => {
                self.bump(|s| s.below_floor += 1);
                self.log(now, || {
                    format!(
                        "host {r}: {what} refused: {} MiB free, {} MiB asked, the floor is {} MiB",
                        f / MIB,
                        need.div_ceil(MIB),
                        floor / MIB
                    )
                });
                Err(NO_MEMORY)
            }
            None => {
                self.bump(|s| s.unknown_free += 1);
                self.log(now, || format!("host {r}: {what} refused: the host's free {r} cannot be read (fail closed)"));
                Err(NO_MEMORY)
            }
        }
    }

    /// The RM's answer to an admitted allocation or map: `NV_ERR_NO_MEMORY` starts the
    /// back-off and drops the cached free size.
    pub fn note_status(&self, what: &str, st: u32, now: Instant) {
        if !is_exhaustion(st) {
            return;
        }
        self.bump(|s| s.rm_no_memory += 1);
        self.cached.set(None);
        self.backoff_until.set(Some(now + BACKOFF));
        let r = self.resource;
        self.log(now, || {
            format!(
                "host {r}: the host RM answered NO_MEMORY to {what}; no host {r} allocation for {} ms",
                BACKOFF.as_millis()
            )
        });
    }

    /// One line now if none was written in the last [`LOG_EVERY`], else count it.
    fn log(&self, now: Instant, line: impl FnOnce() -> String) {
        let due = self
            .last_log
            .get()
            .is_none_or(|t| now.saturating_duration_since(t) >= LOG_EVERY);
        if !due {
            self.unlogged.set(self.unlogged.get() + 1);
            return;
        }
        let skipped = self.unlogged.replace(0);
        self.last_log.set(Some(now));
        let s = self.stats.get();
        let text = format!(
            "ERROR: {}; {} refusal(s) so far ({} below the floor, {} unknown free, {} in back-off), {} NO_MEMORY answer(s){} [host protection, {}]",
            line(),
            s.refused(),
            s.below_floor,
            s.unknown_free,
            s.backoff,
            s.rm_no_memory,
            if skipped > 0 { format!(", {skipped} event(s) since the last line") } else { String::new() },
            self.env
        );
        #[cfg(test)]
        self.lines.borrow_mut().push(text.clone());
        eprintln!("vfio-user-nvgpu: {text}");
    }

    /// The check of the reservation at start: `size` more bytes held must leave the host
    /// `max(floor, headroom)` free. Returns the refusal text.
    pub fn check_reservation(&self, size: u64, free: u64, headroom: u64) -> Result<(), String> {
        let keep = self.floor.max(headroom);
        if size.saturating_add(keep) > free {
            return Err(format!(
                "refused: reserving {} MiB would leave the host {} MiB of VRAM, below the {} MiB it keeps (floor {} MiB, {VRAM_FLOOR}; headroom {} MiB) (free {} MiB = min(HEAP_FREE, nvidia-smi); shortfall {} MiB); choose a smaller profile or free host VRAM",
                size / MIB,
                free.saturating_sub(size) / MIB,
                keep / MIB,
                self.floor / MIB,
                headroom / MIB,
                free / MIB,
                (size + keep - free).div_ceil(MIB)
            ));
        }
        Ok(())
    }

    /// One summary line.
    pub fn line(&self) -> String {
        let s = self.stats.get();
        format!(
            "host {} floor {} MiB{}: {} admitted, {} refused ({} below the floor, {} unknown free, {} in back-off), {} NO_MEMORY answer(s), {} free-size read(s)",
            self.resource,
            self.floor / MIB,
            if self.floor == 0 { " (off)" } else { "" },
            s.admitted,
            s.refused(),
            s.below_floor,
            s.unknown_free,
            s.backoff,
            s.rm_no_memory,
            s.reads
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;

    /// The device keeps 1 GiB of host VRAM free.
    #[test]
    fn the_device_floor_is_one_gib() {
        assert_eq!(DEFAULT_FLOOR_MIB * MIB, GIB);
    }

    #[test]
    fn below_the_floor_is_refused_and_the_free_size_is_cached() {
        let g = HostGuard::new(768 * MIB);
        let t = Instant::now();
        let reads = Cell::new(0);
        let free = Cell::new(2 * GIB);
        let read = || {
            reads.set(reads.get() + 1);
            Some(free.get())
        };
        assert_eq!(g.admit("channel", 0, t, read), Ok(()));
        // Inside the TTL the cached size stands: no read, even though the host changed.
        free.set(431 * MIB);
        for i in 0..100 {
            assert_eq!(g.admit("map", 0, t + Duration::from_millis(i), read), Ok(()));
        }
        assert_eq!(reads.get(), 1);
        // After the TTL the new size refuses (the 2026-09-25 incident's 431 MiB).
        assert_eq!(g.admit("map", 0, t + FREE_TTL, read), Err(NO_MEMORY));
        assert_eq!(reads.get(), 2);
        let s = g.stats();
        assert_eq!((s.admitted, s.below_floor, s.reads), (101, 1, 2));
        // The host frees memory again: admitted after the next read.
        free.set(900 * MIB);
        assert_eq!(g.admit("map", 0, t + FREE_TTL * 2, read), Ok(()));
    }

    /// Between the floor and the reserve below it a map of a shadow VA space is admitted, a new
    /// channel is not; below the reserve and in a back-off nothing is.
    #[test]
    fn maps_may_use_the_reserve_below_the_floor() {
        use crate::limits::{map_reserve, vram_need, GR_CHANNEL, GR_GROUP};
        let g = HostGuard::device();
        let t = Instant::now();
        let ask = |what: &str, free: u64, t: Instant| {
            g.refresh();
            g.admit_below(what, vram_need(what), map_reserve(what), t, || Some(free))
        };
        for what in ["shadow map", "shadow-virtual-fixed", "shadow-virtual-sparse"] {
            assert_eq!(ask(what, 998 * MIB, t), Ok(()), "{what}");
            assert_eq!(ask(what, 767 * MIB, t), Err(NO_MEMORY), "{what}");
        }
        for what in [GR_GROUP, GR_CHANNEL, "shadow-channel", "shadow-vaspace", "shadow-engine", "gfxp-virtual"] {
            assert_eq!(ask(what, 998 * MIB, t), Err(NO_MEMORY), "{what}");
            assert_eq!(ask(what, 2 * GIB, t), Ok(()), "{what}");
        }
        g.note_status("shadow map", NO_MEMORY, t);
        assert_eq!(ask("shadow map", 2 * GIB, t), Err(NO_MEMORY));
        assert_eq!(MAP_RESERVE, GIB - 768 * MIB);
    }

    #[test]
    fn an_unreadable_free_size_refuses_and_zero_admits_everything() {
        let g = HostGuard::new(768 * MIB);
        assert_eq!(g.admit("vas", 0, Instant::now(), || None), Err(NO_MEMORY));
        assert_eq!(g.stats().unknown_free, 1);
        let off = HostGuard::new(0);
        let t = Instant::now();
        assert_eq!(off.admit("vas", 0, t, || panic!("no read with the floor off")), Ok(()));
    }

    #[test]
    fn no_memory_backs_off_once_and_logs_once() {
        let g = HostGuard::new(768 * MIB);
        let t = Instant::now();
        let read = || Some(4 * GIB);
        assert_eq!(g.admit("map", 0, t, read), Ok(()));
        g.note_status("map", NO_MEMORY, t);
        // A storm of attempts inside the back-off: none reaches the RM, one line in all.
        for i in 1..1000 {
            assert_eq!(g.admit("map", 0, t + Duration::from_micros(i), read), Err(NO_MEMORY));
        }
        assert_eq!(g.lines.borrow().len(), 1, "{:?}", g.lines.borrow());
        let s = g.stats();
        assert_eq!((s.rm_no_memory, s.backoff), (1, 999));
        // After the back-off one attempt goes through again (and re-reads the free size).
        assert_eq!(g.admit("map", 0, t + BACKOFF, read), Ok(()));
        // Other statuses (a VA collision's INSUFFICIENT_RESOURCES) start nothing.
        g.note_status("vas", INSUFFICIENT_RESOURCES, t + BACKOFF);
        assert_eq!(g.admit("map", 0, t + BACKOFF, read), Ok(()));
        // The next line comes only after LOG_EVERY, with the count of the silent ones.
        g.note_status("map", NO_MEMORY, t + LOG_EVERY + BACKOFF);
        let lines = g.lines.borrow();
        assert_eq!(lines.len(), 2);
        assert!(lines[1].contains("event(s) since the last line"), "{}", lines[1]);
    }

    /// VRAM: what a burst takes inside the TTL is debited as an estimate, so the burst ends at
    /// the floor; a refusal that rests on the debits reads the free size first.
    #[test]
    fn a_burst_is_debited_and_an_estimate_alone_never_refuses() {
        let g = HostGuard::new(GIB);
        let t = Instant::now();
        let free = Cell::new(GIB + 64 * MIB);
        let read = || Some(free.get());
        // The host really gives 16 MiB to each: four fit, the fifth would pass the floor.
        for i in 0..4 {
            assert_eq!(g.admit("group", 16 * MIB, t, read), Ok(()), "{i}");
            free.set(free.get() - 16 * MIB);
        }
        assert_eq!(g.admit("group", 16 * MIB, t, read), Err(NO_MEMORY));
        // Exactly at the floor afterwards is enough, one byte more is not.
        free.set(GIB + 16 * MIB);
        g.refresh();
        assert_eq!(g.admit("group", 16 * MIB + 1, t, read), Err(NO_MEMORY));
        assert_eq!(g.admit("group", 16 * MIB, t, read), Ok(()));
        // Estimates above what the host really took: read again, admitted.
        let reads = g.stats().reads;
        assert_eq!(g.admit("group", 16 * MIB, t, read), Ok(()));
        assert_eq!(g.stats().reads, reads + 1);
        // Freed memory is seen after the TTL as before.
        free.set(GIB);
        assert_eq!(g.admit("group", 16 * MIB, t + FREE_TTL, read), Err(NO_MEMORY));
        free.set(GIB + 32 * MIB);
        assert_eq!(g.admit("group", 16 * MIB, t + FREE_TTL * 2, read), Ok(()));
    }

    /// BAR1: a window is admitted only when the free size minus the window stays at the
    /// floor; admissions inside the TTL are debited, a given-back window is credited.
    #[test]
    fn a_bar1_window_needs_its_size_above_the_floor() {
        let g = HostGuard::with("BAR1", BAR1_FLOOR, 96 * MIB);
        let t = Instant::now();
        let reads = Cell::new(0);
        // 13:22 on 2026-09-25: 98 MiB free with the pool and two windows held.
        let read = || {
            reads.set(reads.get() + 1);
            Some(160 * MIB)
        };
        assert_eq!(g.admit("window", 32 * MIB, t, read), Ok(()));
        // 128 MiB left in the cache: the next 32 MiB window would leave 96, still admitted;
        // the third would leave 64, refused, without a new read.
        assert_eq!(g.admit("window", 32 * MIB, t, read), Ok(()));
        assert_eq!(g.admit("window", 32 * MIB, t, read), Err(NO_MEMORY));
        assert_eq!(reads.get(), 1);
        // The device evicts one of its own windows: credited, the next map fits again.
        g.credit(32 * MIB);
        assert_eq!(g.admit("window", 32 * MIB, t, read), Ok(()));
        let s = g.stats();
        assert_eq!((s.admitted, s.below_floor), (3, 1));
        assert!(g.lines.borrow()[0].contains("host BAR1: window refused"), "{:?}", g.lines.borrow());
        assert!(g.lines.borrow()[0].contains(BAR1_FLOOR));
    }

    #[test]
    fn the_reservation_keeps_the_larger_of_floor_and_headroom() {
        let g = HostGuard::new(768 * MIB);
        // 3 GiB profile with 4.5 GiB free: 1.5 GiB left, above both.
        assert!(g.check_reservation(3 * GIB, 4 * GIB + 512 * MIB, GIB).is_ok());
        // 3.5 GiB left 0.9 GiB: below the 1 GiB headroom.
        assert!(g.check_reservation(3 * GIB, 3 * GIB + 900 * MIB, GIB).is_err());
        // A floor above the headroom decides.
        let g = HostGuard::new(2 * GIB);
        let e = g.check_reservation(3 * GIB, 4 * GIB + 512 * MIB, GIB).unwrap_err();
        assert!(e.contains("floor 2048 MiB"), "{e}");
    }
}
