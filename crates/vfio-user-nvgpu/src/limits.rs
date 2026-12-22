// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! What one VM may take of the host at most (docs/vfio/host-resources.md §"The VM's share").
//! The host driver gives every client the same card: its channel IDs, the GSP heap, the
//! runlists, its locks. A device that passes on whatever its guest asks for lets one guest use
//! them up for the desktop and for every other VM.
//!
//! Each limit is a multiple of the largest value seen in real runs (24 Windows runs with 3D
//! load, 83 Linux runs with CUDA and Vulkan, December 2026); the number stands at the
//! constant. A refused request ends like one on a card with nothing left: the allocation
//! answers with the RM's status, and a host object refused at a doorbell sends the channel's
//! RC to the guest (ctrl.rs `after_mirror_builds`). One log line per kind; [`HostLimits::line`]
//! has the counts.

use std::cell::Cell;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::hostfloor::NO_MEMORY;

/// `NV_ERR_NO_FREE_FIFOS` (nvstatuscodes.h): the RM has no channel ID left.
pub const NO_FREE_FIFOS: u32 = 0x4F;

// ---- host objects ---------------------------------------------------------------------

/// Host channels for the guest (seen: 35). The card has 4096 channel IDs for all clients.
pub const MAX_CHANNELS: usize = 256;
/// Host channel groups for the guest (seen: 35).
pub const MAX_TSGS: usize = 128;
/// Of these, groups on the graphics engine, each with a context in host VRAM (seen: 19).
pub const MAX_GR_TSGS: usize = 64;
/// Shadow VA spaces (seen: 15).
pub const MAX_VASPACES: usize = 64;
/// Host engine objects on the guest's channels (seen: 146).
pub const MAX_ENGINE_OBJECTS: usize = 2048;
/// Sparse ranges over all VA spaces (seen: 0; shadow.rs keeps each VA space below the same
/// number).
pub const MAX_SPARSE: usize = 4096;
/// Host objects of any kind (seen: 5073). The map budget (shadow.rs, 32768 mappings, about
/// one virtual object each) ends first.
pub const MAX_OBJECTS: usize = 40960;

// ---- the registry's objects (no host object behind them) ---------------------------------

/// Handles the guest may have live (seen: 649).
pub const MAX_HANDLES: usize = 65536;
/// Engine objects under one channel (seen: 8).
pub const MAX_ENGINE_OBJECTS_PER_CHANNEL: usize = 64;
/// Bytes of parameters kept of an engine object or a VA space (seen: 16 and 56).
pub const MAX_KEPT_PARAMS: usize = 256;
/// Leaves cached over all page-table roots (seen: 90807 on one root).
pub const MAX_CACHED_LEAVES: usize = 8 << 20;

/// The kinds of host object that have a cap of their own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Channel,
    Tsg,
    GrTsg,
    VaSpace,
    Engine,
    Sparse,
}

const KINDS: usize = 6;

impl Kind {
    /// The kind of a guest's host object by the name it is allocated under (hostmem.rs
    /// `live`); `None` for the device's own objects and those only [`MAX_OBJECTS`] bounds.
    pub fn of(what: &str) -> Option<Kind> {
        Some(match what {
            "shadow-channel" | "shadow-gr-channel" | "channel" => Kind::Channel,
            "shadow-tsg" | "tsg" => Kind::Tsg,
            GR_GROUP => Kind::GrTsg,
            "shadow-vaspace" | "vaspace" => Kind::VaSpace,
            "shadow-engine" | "engine-object" | "video-object" => Kind::Engine,
            "shadow-virtual-sparse" => Kind::Sparse,
            _ => return None,
        })
    }

    fn cap(self) -> usize {
        match self {
            Kind::Channel => MAX_CHANNELS,
            Kind::Tsg => MAX_TSGS,
            Kind::GrTsg => MAX_GR_TSGS,
            Kind::VaSpace => MAX_VASPACES,
            Kind::Engine => MAX_ENGINE_OBJECTS,
            Kind::Sparse => MAX_SPARSE,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Kind::Channel => "channels",
            Kind::Tsg => "channel groups",
            Kind::GrTsg => "graphics channel groups",
            Kind::VaSpace => "VA spaces",
            Kind::Engine => "engine objects",
            Kind::Sparse => "sparse ranges",
        }
    }
}

/// The VM's share of the host, checked where every host object is made (hostmem.rs
/// `admit_class`), so builds in flight count and no path goes round it.
#[derive(Default)]
pub struct HostLimits {
    /// Refusals per [`Kind`], and those of [`MAX_OBJECTS`].
    refused: [Cell<u64>; KINDS + 1],
}

impl HostLimits {
    /// Whether one more object `what` fits beside `live`. `Err(NO_MEMORY)` refuses it, the
    /// status of a host with nothing left.
    pub fn admit(&self, what: &str, live: &[(u32, u32, &'static str)]) -> Result<(), u32> {
        if live.len() >= MAX_OBJECTS {
            return self.refuse(KINDS, "host objects", MAX_OBJECTS);
        }
        let Some(kind) = Kind::of(what) else {
            return Ok(());
        };
        let held = |k: Kind| live.iter().filter(|(_, _, w)| Kind::of(w) == Some(k)).count();
        if held(kind) >= kind.cap() {
            return self.refuse(kind as usize, kind.name(), kind.cap());
        }
        // A graphics group is a group too.
        if matches!(kind, Kind::Tsg | Kind::GrTsg) && held(Kind::Tsg) + held(Kind::GrTsg) >= MAX_TSGS {
            return self.refuse(Kind::Tsg as usize, Kind::Tsg.name(), MAX_TSGS);
        }
        Ok(())
    }

    fn refuse(&self, i: usize, name: &str, cap: usize) -> Result<(), u32> {
        let n = &self.refused[i];
        n.set(n.get() + 1);
        if n.get() == 1 {
            eprintln!(
                "vfio-user-nvgpu: limit: the VM holds {cap} {name} on the host; more are refused [host protection]"
            );
        }
        Err(NO_MEMORY)
    }

    /// Refusals so far, over all kinds.
    pub fn refused(&self) -> u64 {
        self.refused.iter().map(Cell::get).sum()
    }

    /// The exit summary's part.
    pub fn line(&self) -> String {
        format!("host share: {} object(s) refused", self.refused())
    }
}

/// A graphics group of the guest: its first object makes the host build a context in VRAM.
pub const GR_GROUP: &str = "shadow-gr-tsg";

/// Host VRAM an allocation `what` may take outside the VM's slice, for the floor
/// (hostfloor.rs), so that a burst inside one reading of the free size counts. Estimates
/// above the real sizes: a Windows desktop with 19 graphics contexts took less than 81 MiB for
/// everything. A map may take one more page-table page.
pub fn vram_need(what: &str) -> u64 {
    match what {
        GR_GROUP => 16 << 20,
        "shadow map" => 16 << 10,
        w => match Kind::of(w) {
            Some(Kind::Channel | Kind::VaSpace) => 1 << 20,
            _ => 0,
        },
    }
}

/// A guest request beyond what the device keeps for a guest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    pub status: u32,
    pub why: String,
}

impl Refusal {
    /// The first refusal of a `kind` is logged.
    pub fn new(status: u32, kind: &'static str, why: String) -> Self {
        static SEEN: std::sync::Mutex<Vec<&'static str>> = std::sync::Mutex::new(Vec::new());
        let mut seen = SEEN.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if !seen.contains(&kind) {
            seen.push(kind);
            eprintln!("vfio-user-nvgpu: limit: {kind}: {why}; refused [host protection]");
        }
        Refusal { status, why: format!("{kind}: {why}") }
    }
}

/// Lines kept for the trace between two trapped accesses (seen: 14574 in one go).
pub const MAX_NOTES: usize = 65536;

/// The last [`MAX_NOTES`] lines and how many were dropped before them.
#[derive(Default)]
pub struct NoteRing {
    lines: VecDeque<String>,
    dropped: u64,
}

impl NoteRing {
    pub fn push(&mut self, line: String) {
        if self.lines.len() >= MAX_NOTES {
            self.lines.pop_front();
            self.dropped += 1;
        }
        self.lines.push_back(line);
    }

    /// The lines, oldest first, and before them one line about those dropped.
    pub fn take(&mut self) -> Vec<String> {
        let dropped = std::mem::take(&mut self.dropped);
        let lines = std::mem::take(&mut self.lines);
        (dropped > 0)
            .then(|| format!("{dropped} earlier event line(s) dropped"))
            .into_iter()
            .chain(lines)
            .collect()
    }
}

// ---- interrupts --------------------------------------------------------------------------

/// Raises of one guest vector per second (seen: 280 in the mean over twelve minutes of a
/// Windows desktop with 3D load). The host's non-stall events are engine-wide, so another
/// client's work raises this guest's vectors too.
pub const RAISES_PER_SECOND: u32 = 10_000;
/// Raises that pass at once after a quiet time.
pub const RAISE_BURST: u32 = 1_000;

/// The event thread's rate limit (mirror.rs `event_loop`): above the rate a raise is delayed
/// and merged with the next ones of its vector, never dropped, so a completion reaches the
/// guest at most one interval late.
pub struct RaisePacer {
    /// Per vector below 64: when the budget is full again.
    full_at: [Option<Instant>; 64],
    held: u64,
    /// Events that waited for a later raise.
    pub delayed: u64,
}

impl Default for RaisePacer {
    fn default() -> Self {
        RaisePacer { full_at: [None; 64], held: 0, delayed: 0 }
    }
}

impl RaisePacer {
    const INTERVAL: Duration = Duration::from_nanos(1_000_000_000 / RAISES_PER_SECOND as u64);

    /// Take one raise of `vector` from its budget at `now`, if there is one.
    fn take(&mut self, now: Instant, vector: usize) -> bool {
        let full = self.full_at[vector].map_or(now, |t| t.max(now));
        if full - now > Self::INTERVAL * (RAISE_BURST - 1) {
            return false;
        }
        self.full_at[vector] = Some(full + Self::INTERVAL);
        true
    }

    /// An event for `vector`: whether to raise it now. Else [`Self::due`] gives it later.
    pub fn event(&mut self, now: Instant, vector: u32) -> bool {
        // The engines' vectors are below 64 (mirror.rs `engine_vectors_are_in_the_chip_table`).
        let Some(bit) = 1u64.checked_shl(vector) else { return true };
        if self.held & bit == 0 && self.take(now, vector as usize) {
            return true;
        }
        self.held |= bit;
        self.delayed += 1;
        false
    }

    /// Whether a raise waits; the caller comes back after [`Self::INTERVAL`].
    pub fn wait(&self) -> Option<Duration> {
        (self.held != 0).then_some(Self::INTERVAL)
    }

    /// The vectors to raise now, a bit each.
    pub fn due(&mut self, now: Instant) -> u64 {
        let mut out = 0;
        for v in 0..64 {
            if self.held & (1 << v) != 0 && self.take(now, v) {
                out |= 1 << v;
            }
        }
        self.held &= !out;
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn held(n: usize, what: &'static str) -> Vec<(u32, u32, &'static str)> {
        (0..n as u32).map(|h| (1, h, what)).collect()
    }

    /// Every kind: one below its cap is admitted, at the cap and above it refused, and a free
    /// makes room again.
    #[test]
    fn a_kind_ends_at_its_cap_and_a_free_makes_room() {
        for (what, cap) in [
            ("shadow-channel", MAX_CHANNELS),
            ("shadow-gr-channel", MAX_CHANNELS),
            ("shadow-tsg", MAX_TSGS),
            ("shadow-gr-tsg", MAX_GR_TSGS),
            ("shadow-vaspace", MAX_VASPACES),
            ("shadow-engine", MAX_ENGINE_OBJECTS),
            ("engine-object", MAX_ENGINE_OBJECTS),
            ("shadow-virtual-sparse", MAX_SPARSE),
        ] {
            let l = HostLimits::default();
            let mut live = held(cap - 1, what);
            assert_eq!(l.admit(what, &live), Ok(()), "{what}");
            live.push((1, 0xffff, what));
            assert_eq!(l.admit(what, &live), Err(NO_MEMORY), "{what}");
            live.push((1, 0x1_0000, what));
            assert_eq!(l.admit(what, &live), Err(NO_MEMORY), "{what}");
            assert_eq!(l.refused(), 2, "{what}");
            live.truncate(cap - 1);
            assert_eq!(l.admit(what, &live), Ok(()), "{what}");
        }
    }

    /// The groups' cap counts both sorts; the names of a channel are one kind.
    #[test]
    fn graphics_groups_count_as_groups() {
        let l = HostLimits::default();
        let mut live = held(MAX_TSGS - 10, "shadow-tsg");
        live.extend(held(9, "shadow-gr-tsg"));
        assert_eq!(l.admit("shadow-gr-tsg", &live), Ok(()));
        assert_eq!(l.admit("shadow-tsg", &live), Ok(()));
        live.push((1, 9, "shadow-gr-tsg"));
        assert_eq!(l.admit("shadow-gr-tsg", &live), Err(NO_MEMORY));
        assert_eq!(l.admit("shadow-tsg", &live), Err(NO_MEMORY));
        let mut live = held(MAX_CHANNELS / 2, "shadow-channel");
        live.extend(held(MAX_CHANNELS / 2, "shadow-gr-channel"));
        assert_eq!(l.admit("shadow-gr-channel", &live), Err(NO_MEMORY));
    }

    /// The total covers every object, also those without a cap of their own; the device's own
    /// objects are not counted against the guest's kinds.
    #[test]
    fn the_total_covers_every_object() {
        let l = HostLimits::default();
        let mut live = held(MAX_OBJECTS - 1, "shadow-virtual");
        assert_eq!(l.admit("shadow-virtual", &live), Ok(()));
        live.push((1, 0, "shadow-virtual"));
        assert_eq!(l.admit("shadow-virtual", &live), Err(NO_MEMORY));
        assert_eq!(l.admit("os-event", &live), Err(NO_MEMORY));
        live.pop();
        assert_eq!(l.admit("shadow-virtual", &live), Ok(()));
        assert_eq!(l.admit("shadow-channel", &held(MAX_CHANNELS, "inv-channel")), Ok(()));
    }

    #[test]
    fn the_notes_keep_the_newest_and_say_what_is_gone() {
        let mut r = NoteRing::default();
        for i in 0..MAX_NOTES {
            r.push(i.to_string());
        }
        let all = r.take();
        assert_eq!((all.len(), all[0].as_str()), (MAX_NOTES, "0"));
        assert!(r.take().is_empty(), "taken");
        for i in 0..MAX_NOTES + 3 {
            r.push(i.to_string());
        }
        let all = r.take();
        assert_eq!(all.len(), MAX_NOTES + 1);
        assert_eq!((all[0].as_str(), all[1].as_str()), ("3 earlier event line(s) dropped", "3"));
        r.push("next".into());
        assert_eq!(r.take(), ["next"], "the count starts again");
    }

    /// A burst passes at once; above it a raise waits for the budget, is merged and comes
    /// later; a quiet time gives the budget back; the vectors do not share it.
    #[test]
    fn raises_above_the_rate_are_merged_and_come_later() {
        let mut p = RaisePacer::default();
        let t = Instant::now();
        for i in 0..RAISE_BURST {
            assert!(p.event(t, 4), "{i}");
        }
        assert_eq!(p.wait(), None);
        assert!(!p.event(t, 4) && !p.event(t, 4), "above the burst");
        assert!(p.event(t, 5), "another vector");
        assert_eq!(p.delayed, 2);
        assert_eq!(p.due(t), 0, "not yet");
        let t1 = t + p.wait().expect("one waits");
        assert_eq!(p.due(t1), 1 << 4, "both events in one raise");
        assert_eq!((p.wait(), p.due(t1 + Duration::from_secs(1))), (None, 0));
        // At the rate nothing waits.
        let mut t2 = t1;
        for i in 0..5000 {
            t2 += RaisePacer::INTERVAL;
            assert!(p.event(t2, 4), "{i}");
        }
        // A flood of a second: the rate, not the events, decides the raises.
        let (mut raises, step) = (0, Duration::from_micros(1));
        for i in 0..1_000_000 {
            let now = t2 + step * i;
            raises += p.due(now).count_ones();
            raises += u32::from(p.event(now, 4));
        }
        assert!((RAISES_PER_SECOND - 1..=RAISES_PER_SECOND + 1).contains(&raises), "{raises}");
        // After a quiet time the whole burst is there again.
        let t3 = t2 + Duration::from_secs(3);
        p.due(t3);
        for i in 0..RAISE_BURST - 1 {
            assert!(p.event(t3, 4), "{i}");
        }
        assert!(p.event(t3, 100), "a vector outside the mask passes");
    }
}
