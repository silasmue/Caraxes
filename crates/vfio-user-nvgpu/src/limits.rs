// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! What one VM may take of the host at most (docs/vfio/host-resources.md §8).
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
            "shadow-channel" | GR_CHANNEL | "channel" => Kind::Channel,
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
    /// Refusals per [`Kind`], those of [`MAX_OBJECTS`] and those of a pause.
    refused: [Cell<u64>; KINDS + 2],
    /// Hung graphics work of this VM.
    pub strikes: std::cell::RefCell<Strikes>,
}

impl HostLimits {
    /// Whether one more object `what` fits beside `live`. `Err(NO_MEMORY)` refuses it, the
    /// status of a host with nothing left.
    pub fn admit(&self, what: &str, live: &[(u32, u32, &'static str)]) -> Result<(), u32> {
        if matches!(what, GR_GROUP | GR_CHANNEL) && self.strikes.borrow().paused(Instant::now()) {
            return self.refuse_with(KINDS + 1, || "graphics work is paused; new graphics channels are refused".into());
        }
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
        self.refuse_with(i, || format!("the VM holds {cap} {name} on the host; more are refused"))
    }

    fn refuse_with(&self, i: usize, line: impl FnOnce() -> String) -> Result<(), u32> {
        let n = &self.refused[i];
        n.set(n.get() + 1);
        if n.get() == 1 {
            eprintln!("vfio-user-nvgpu: limit: {} [host protection]", line());
        }
        Err(NO_MEMORY)
    }

    /// Refusals so far, over all kinds.
    pub fn refused(&self) -> u64 {
        self.refused.iter().map(Cell::get).sum()
    }

    /// The exit summary's part.
    pub fn line(&self) -> String {
        let s = self.strikes.borrow();
        format!(
            "host share: {} object(s) refused; hung graphics groups: {}, {} pause(s)",
            self.refused(),
            s.count,
            s.pauses
        )
    }
}

/// A graphics group of the guest: its first object makes the host build a context in VRAM.
pub const GR_GROUP: &str = "shadow-gr-tsg";
/// A channel in one.
pub const GR_CHANNEL: &str = "shadow-gr-channel";

/// VRAM for page tables of our own (owntables.rs).
pub const TABLES: &str = "shadow-tables";

/// Host VRAM an allocation `what` may take outside the VM's slice, for the floor
/// (hostfloor.rs), so that a burst inside one reading of the free size counts. Estimates
/// above the real sizes: a Windows desktop with 19 graphics contexts took less than 81 MiB for
/// everything. A map may take one more page-table page.
pub fn vram_need(what: &str) -> u64 {
    match what {
        GR_GROUP => 16 << 20,
        "shadow map" => 16 << 10,
        TABLES => crate::owntables::CHUNK_MAX,
        w => match Kind::of(w) {
            Some(Kind::Channel | Kind::VaSpace) => 1 << 20,
            _ => 0,
        },
    }
}

/// How far below the floor (hostfloor.rs) an allocation `what` may go: maps into a shadow VA
/// space and the ranges they need ([`crate::hostfloor::MAP_RESERVE`]), nothing else.
pub fn map_reserve(what: &str) -> u64 {
    if what == "shadow map" || what == TABLES || what.starts_with("shadow-virtual") {
        crate::hostfloor::MAP_RESERVE
    } else {
        0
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
/// Windows desktop with 3D load, 50,000 while a CUDA program launches and waits blocked: at
/// 10,000 every wait beyond the burst took 100 us). The host's non-stall events are
/// engine-wide, so another client's work raises this guest's vectors too.
pub const RAISES_PER_SECOND: u32 = 100_000;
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

    /// Whether a raise waits; the caller comes back after `Self::INTERVAL`.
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

// ---- the card's and the host driver's time -----------------------------------------------

/// The number `env` holds, or `default`; a value that is no number is reported.
fn env_number(env: &str, default: u64) -> u64 {
    match std::env::var(env) {
        Err(_) => default,
        Ok(v) => v.trim().parse().unwrap_or_else(|_| {
            eprintln!("vfio-user-nvgpu: ERROR: {env}={v:?} is no number; using {default}");
            default
        }),
    }
}

/// The longest time slice in us of a guest's channel group on the graphics engine, which it
/// shares with the desktop; 0: the guest's own value.
pub const TSG_SLICE_ENV: &str = "CARAXES_TSG_SLICE_MAX_US";
/// The host driver gives a group 1024 us, CUDA asks for 2048 us, a Windows guest for 400,
/// 1000 and 16000 us.
pub const GR_SLICE_MAX_US: u64 = 4000;
/// The longest slice on every other engine (seen: 16000).
pub const OTHER_SLICE_MAX_US: u64 = 16_000;
/// The shortest slice (seen: 400): below it the engine mostly switches.
pub const SLICE_MIN_US: u64 = 400;

/// The shortest time slice in us of a guest's channel group on the graphics engine, and of a
/// group with a 3D object where the guest asks for none; 0: the host driver's 1024 us. Two busy
/// VMs take turns at the end of a slice, and each turn waits until the engine is idle. With the
/// default, 95 of 100 frames of a third client beside two busy VMs take at most 7 ms, one
/// refresh at 144 Hz; with 4000 us it needs [`gr_low`] for that (docs/performance.md).
pub const GR_SLICE_ENV: &str = "CARAXES_GR_SLICE_MIN_US";

/// [`GR_SLICE_ENV`], for a group that got no slice yet: what to ask the host for.
pub fn graphics_slice_min() -> u64 {
    static MIN: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MIN.get_or_init(|| env_number(GR_SLICE_ENV, if gr_low() { 4000 } else { 2000 }))
}

/// The time slice a host group gets when the guest asks for `us`; `graphics`: it is on the
/// graphics engine (mirror.rs `graphics_group`).
pub fn host_timeslice(graphics: bool, us: u64) -> u64 {
    static MAX: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let us = if graphics { us.max(graphics_slice_min()) } else { us };
    clamp_timeslice(graphics, us, *MAX.get_or_init(|| env_number(TSG_SLICE_ENV, GR_SLICE_MAX_US)))
}

fn clamp_timeslice(graphics: bool, us: u64, gr_max: u64) -> u64 {
    if gr_max == 0 {
        return us;
    }
    let max = if graphics { gr_max } else { gr_max.max(OTHER_SLICE_MAX_US) };
    us.max(SLICE_MIN_US).min(max)
}

/// The longest single wait of the host driver for a guest's channel group to leave its
/// engine, in ms; 0: the host's own timeout in one call. The driver holds its lock for the
/// whole wait, so nothing else on the card can be allocated, freed or displayed meanwhile.
pub const PREEMPT_STEP_ENV: &str = "CARAXES_PREEMPT_STEP_MS";
/// As long as an idle request may take (gsprpc.rs `IDLE_WAIT_CAP`).
pub const PREEMPT_STEP: Duration = Duration::from_millis(50);
/// Between two such waits the lock is free.
pub const PREEMPT_PAUSE: Duration = Duration::from_millis(10);
/// All steps together: above the host's own context-switch timeout (4.29 s), after which it
/// has taken a group off that does not leave.
pub const PREEMPT_LIMIT: Duration = Duration::from_secs(5);
/// The most a guest may ask for (`NVA06C_CTRL_CMD_PREEMPT_MAX_MANUAL_TIMEOUT_US`).
const MANUAL_MAX_US: u32 = 1_000_000;

/// The step from the environment, zero for none.
pub fn preempt_step() -> Duration {
    static STEP: std::sync::OnceLock<Duration> = std::sync::OnceLock::new();
    *STEP.get_or_init(|| Duration::from_millis(env_number(PREEMPT_STEP_ENV, PREEMPT_STEP.as_millis() as u64).min(1000)))
}

/// How long a guest's `NVA06C PREEMPT` {bWait @0, bManualTimeout @1, timeoutUs @4} may take in
/// all; `None`: not its 8 bytes. Without bWait it gets one step: a second request before the
/// first one ended is undefined (ctrla06c.h:186-189).
pub fn preempt_limit(params: &[u8]) -> Option<Duration> {
    let p: &[u8; 8] = params.try_into().ok()?;
    let us = u32::from_le_bytes([p[4], p[5], p[6], p[7]]);
    Some(match (p[0] != 0, p[1] != 0) {
        (false, _) => Duration::ZERO,
        (true, true) => Duration::from_micros(us.min(MANUAL_MAX_US) as u64),
        (true, false) => PREEMPT_LIMIT,
    })
}

/// The parameters of a `PREEMPT` that waits for `t`.
pub fn preempt_params(t: Duration) -> [u8; 8] {
    let mut p = [1, 1, 0, 0, 0, 0, 0, 0];
    p[4..].copy_from_slice(&(t.as_micros() as u32).clamp(1, MANUAL_MAX_US).to_le_bytes());
    p
}

/// How a wait in steps ended.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Waited {
    /// The last call's status.
    pub status: u32,
    pub calls: u32,
    pub took: Duration,
    /// The last call used up its step: the work did not leave the engine.
    pub busy: bool,
}

impl Waited {
    /// The time in steps of `step` that ended without the work leaving. Unlike `took` it leaves
    /// out what a call waited for other clients of the driver.
    pub fn held(&self, step: Duration) -> Duration {
        step * (self.calls - u32::from(!self.busy))
    }
}

/// Call the host with waits of at most `step` until it answers before the step is over or
/// `limit` has passed (at least one call), with a pause between two calls. `call` gets the
/// wait and returns the status and the time it took.
pub fn in_steps(
    limit: Duration,
    step: Duration,
    mut call: impl FnMut(Duration) -> (u32, Duration),
    mut pause: impl FnMut(Duration),
) -> Waited {
    let mut w = Waited::default();
    loop {
        let wait = match limit.saturating_sub(w.took) {
            Duration::ZERO => step,
            left => left.min(step),
        };
        let (status, took) = call(wait);
        w.status = status;
        w.calls += 1;
        w.took += took;
        w.busy = status != 0 && took >= wait / 2;
        if !w.busy || w.took >= limit {
            return w;
        }
        pause(PREEMPT_PAUSE);
        w.took += PREEMPT_PAUSE;
    }
}

/// The share of the host driver's time in percent the VM's calls may take over long; 0: no
/// limit.
pub const HOST_TIME_ENV: &str = "CARAXES_HOST_TIME_SHARE";
/// Seen: 17 % over a whole run (12.5 s of 72 s, a Linux guest).
pub const HOST_TIME_SHARE: u64 = 50;
/// Time that passes at once after a quiet time (seen: 12.5 s in a whole run).
pub const HOST_TIME_BURST: Duration = Duration::from_secs(10);
/// The longest pause at a time.
const HOST_TIME_PAUSE_MAX: Duration = Duration::from_secs(2);

/// The time this process's calls spent in the host driver, in a bucket that empties at the
/// VM's share. The driver serializes most calls of all its clients.
pub struct HostTime {
    share: u64,
    s: std::sync::Mutex<HostTimeState>,
}

#[derive(Default)]
struct HostTimeState {
    level: Duration,
    at: Option<Instant>,
    total: Duration,
    calls: u64,
    highest: Duration,
    paused: Duration,
    pauses: u64,
}

impl HostTime {
    pub fn new(share: u64) -> Self {
        HostTime { share: share.min(100), s: Default::default() }
    }

    fn state(&self, now: Instant) -> std::sync::MutexGuard<'_, HostTimeState> {
        let mut s = self.s.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let gone = s.at.map_or(Duration::ZERO, |t| now.saturating_duration_since(t));
        s.level = s.level.saturating_sub(gone * self.share as u32 / 100);
        s.at = Some(s.at.map_or(now, |t| t.max(now)));
        s
    }

    /// A host call that ended at `now` took `took`.
    pub fn charge(&self, now: Instant, took: Duration) {
        let mut s = self.state(now);
        s.level += took;
        s.total += took;
        s.calls += 1;
        s.highest = s.highest.max(s.level);
    }

    /// How long the caller waits before the VM's next host calls: until the bucket is down at
    /// the burst again.
    pub fn owed(&self, now: Instant) -> Duration {
        if self.share == 0 {
            return Duration::ZERO;
        }
        let over = self.state(now).level.saturating_sub(HOST_TIME_BURST);
        (over * 100 / self.share as u32).min(HOST_TIME_PAUSE_MAX)
    }

    /// Wait for [`Self::owed`]. The caller holds no lock another VM or the host waits for.
    pub fn pause(&self) {
        let d = self.owed(Instant::now());
        if d.is_zero() {
            return;
        }
        let first = {
            let mut s = self.state(Instant::now());
            s.pauses += 1;
            s.paused += d;
            s.pauses == 1
        };
        if first {
            eprintln!(
                "vfio-user-nvgpu: limit: the VM's host calls took more than {} % of the time; its requests wait [host protection]",
                self.share
            );
        }
        std::thread::sleep(d);
    }

    /// The exit summary's line.
    pub fn line(&self) -> String {
        let s = self.state(Instant::now());
        format!(
            "host calls: {} in {} ms; at most {} ms of the {} ms that pass at once were used; waited {} time(s), {} ms",
            s.calls,
            s.total.as_millis(),
            s.highest.as_millis(),
            HOST_TIME_BURST.as_millis(),
            s.pauses,
            s.paused.as_millis()
        )
    }
}

/// This process's calls (one VM).
pub fn host_time() -> &'static HostTime {
    static T: std::sync::OnceLock<HostTime> = std::sync::OnceLock::new();
    T.get_or_init(|| HostTime::new(env_number(HOST_TIME_ENV, HOST_TIME_SHARE)))
}

/// `call` with its time charged to [`host_time`].
pub fn host_call<R>(call: impl FnOnce() -> R) -> R {
    let t = Instant::now();
    let r = call();
    let now = Instant::now();
    host_time().charge(now, now - t);
    r
}

// ---- hung graphics work ------------------------------------------------------------------

/// How many hung graphics groups within [`STRIKE_WINDOW`] pause the VM's graphics work; 0:
/// never, and the host writes a channel's errors into the guest's own page as before.
pub const STRIKES_ENV: &str = "CARAXES_GR_STRIKES";
/// One hang happens to a faulty application (seen in 107 real runs: none).
pub const STRIKES: u64 = 2;
pub const STRIKE_WINDOW: Duration = Duration::from_secs(60);
/// As many within [`STRIKE_FORGOTTEN`] pause it too, however far apart.
pub const STRIKES_LONG: usize = 5;
/// The first pause; each further one is twice as long, up to [`STRIKE_PAUSE_MAX`].
pub const STRIKE_PAUSE: Duration = Duration::from_secs(60);
pub const STRIKE_PAUSE_MAX: Duration = Duration::from_secs(15 * 60);
/// A hang counts for this long; after as long without one the pauses start short again.
pub const STRIKE_FORGOTTEN: Duration = Duration::from_secs(3600);
/// A freed group that needs longer to leave the engine hung (mirror.rs `leave_graphics`).
pub const LEAVE_MAX: Duration = Duration::from_millis(500);

/// The VM's graphics groups that held the engine until the host took them off. Every client's
/// graphics work waits meanwhile, up to the host's context-switch timeout for each. It lives
/// with the host connection, so a guest reboot does not clear it.
pub struct Strikes {
    allowed: usize,
    recent: VecDeque<Instant>,
    last: Option<Instant>,
    paused_until: Option<Instant>,
    next_pause: Duration,
    pub count: u64,
    pub pauses: u64,
}

impl Default for Strikes {
    fn default() -> Self {
        Self::new(env_number(STRIKES_ENV, STRIKES) as usize)
    }
}

impl Strikes {
    pub fn new(allowed: usize) -> Self {
        Strikes {
            allowed,
            recent: VecDeque::new(),
            last: None,
            paused_until: None,
            next_pause: STRIKE_PAUSE,
            count: 0,
            pauses: 0,
        }
    }

    /// Whether hangs count at all.
    pub fn on(&self) -> bool {
        self.allowed != 0
    }

    /// One group hung. The length of the pause it starts, if it does.
    pub fn strike(&mut self, now: Instant) -> Option<Duration> {
        if !self.on() {
            return None;
        }
        self.count += 1;
        if self.last.is_some_and(|t| now.saturating_duration_since(t) >= STRIKE_FORGOTTEN) {
            self.next_pause = STRIKE_PAUSE;
        }
        self.last = Some(now);
        self.recent.retain(|t| now.saturating_duration_since(*t) < STRIKE_FORGOTTEN);
        self.recent.push_back(now);
        let close = self.recent.iter().filter(|t| now.saturating_duration_since(**t) < STRIKE_WINDOW).count();
        if close < self.allowed && self.recent.len() < STRIKES_LONG.max(self.allowed) {
            return None;
        }
        self.recent.clear();
        self.pauses += 1;
        let pause = self.next_pause;
        self.next_pause = (pause * 2).min(STRIKE_PAUSE_MAX);
        self.paused_until = Some(now + pause);
        Some(pause)
    }

    pub fn paused(&self, now: Instant) -> bool {
        self.paused_until.is_some_and(|t| now < t)
    }
}

/// End a guest's graphics group that has held the engine longer than this many ms without
/// letting others in (mirror.rs `probe_graphics`); 0: wait for the host's own timeout. A
/// legal computation in one long shader ends with it too.
pub const GR_HANG_ENV: &str = "CARAXES_GR_HANG_MS";

pub fn gr_hang() -> Duration {
    static D: std::sync::OnceLock<Duration> = std::sync::OnceLock::new();
    *D.get_or_init(|| Duration::from_millis(env_number(GR_HANG_ENV, 0)))
}

/// 1: the guest's graphics groups at interleave level LOW, below the desktop's MEDIUM: the
/// desktop's groups stand in the runlist before every one of them, so the desktop waits for
/// one slice at most, not for one of each VM. Any client may ask for LOW (ctrla06c.h).
///
/// Off by default: the runlist grows by the desktop's entries times the LOW groups, and what
/// the driver does when they no longer fit is not known. Run with 36 LOW groups (two Windows
/// VMs) beside a desktop of eight programs.
pub const GR_LOW_ENV: &str = "CARAXES_GR_INTERLEAVE_LOW";

pub fn gr_low() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    // Host drivers before 620 build the runlist without levels (`_gpuGetSchedulerPolicyGr`).
    *ON.get_or_init(|| {
        env_number(GR_LOW_ENV, 0) != 0
            && matches!(crate::hostabi::current().version, nvrm_sys::DriverVersion::V620 | nvrm_sys::DriverVersion::V621)
    })
}

/// 1: every graphics context of the guest switches compute work at instruction level (CILP),
/// whatever its driver asked for, so a compute shader without an end leaves the engine too.
pub const GR_CILP_ENV: &str = "CARAXES_GR_CILP";

pub fn gr_cilp() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| env_number(GR_CILP_ENV, 0) != 0)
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

    /// The time slice below, at and above both ends, on the graphics engine and elsewhere.
    #[test]
    fn a_time_slice_stays_between_its_ends() {
        let on = |graphics, us| clamp_timeslice(graphics, us, GR_SLICE_MAX_US);
        for (us, want) in [
            (0, 400), (399, 400), (400, 400), (1024, 1024), (2048, 2048), (3999, 3999), (4000, 4000),
            (4001, 4000), (16_000, 4000), (1 << 32, 4000), (u64::MAX, 4000),
        ] {
            assert_eq!(on(true, us), want, "{us}");
        }
        for (us, want) in [(0, 400), (400, 400), (4001, 4001), (16_000, 16_000), (16_001, 16_000), (u64::MAX, 16_000)] {
            assert_eq!(on(false, us), want, "{us}");
        }
        assert_eq!(clamp_timeslice(true, 20_000, 20_000), 20_000, "a larger limit");
        assert_eq!(clamp_timeslice(false, 20_000, 20_000), 20_000);
        assert_eq!(clamp_timeslice(true, 100, 100), 100, "a limit below the shortest slice");
        assert_eq!(clamp_timeslice(true, u64::MAX, 0), u64::MAX, "off");
    }

    #[test]
    fn a_preemption_waits_as_asked_and_not_longer() {
        let p = |wait: u8, manual: u8, us: u32| {
            let mut p = vec![wait, manual, 0, 0];
            p.extend_from_slice(&us.to_le_bytes());
            preempt_limit(&p)
        };
        assert_eq!(p(1, 0, 7), Some(PREEMPT_LIMIT), "the driver's timeout");
        assert_eq!(p(1, 1, 999_999), Some(Duration::from_micros(999_999)));
        assert_eq!(p(1, 1, 1_000_000), Some(Duration::from_secs(1)));
        assert_eq!(p(1, 1, u32::MAX), Some(Duration::from_secs(1)));
        assert_eq!(p(0, 1, u32::MAX), Some(Duration::ZERO));
        assert_eq!(p(0, 0, 0), Some(Duration::ZERO));
        for n in [0, 7, 9, 64] {
            assert_eq!(preempt_limit(&vec![1; n]), None, "{n}");
        }
        assert_eq!(preempt_params(PREEMPT_STEP), [1, 1, 0, 0, 0x50, 0xC3, 0, 0], "50000 us");
        assert_eq!(preempt_params(Duration::from_secs(9))[4..], 1_000_000u32.to_le_bytes());
    }

    #[test]
    fn a_long_wait_is_cut_into_steps() {
        const TIMEOUT: u32 = 0x65;
        let step = PREEMPT_STEP;
        let ms = Duration::from_millis;
        // Work that leaves: one call.
        let w = in_steps(PREEMPT_LIMIT, step, |t| { assert_eq!(t, step); (0, ms(3)) }, |_| panic!("no pause"));
        assert_eq!(w, Waited { status: 0, calls: 1, took: ms(3), busy: false });
        // An error at once is an answer, not a wait.
        let w = in_steps(PREEMPT_LIMIT, step, |_| (0x40, ms(1)), |_| panic!("no pause"));
        assert_eq!((w.status, w.calls, w.busy), (0x40, 1, false));
        // Work that leaves in the third step.
        let (mut n, mut pauses) = (0, 0);
        let w = in_steps(PREEMPT_LIMIT, step, |t| { n += 1; if n < 3 { (TIMEOUT, t) } else { (0, ms(1)) } }, |_| pauses += 1);
        assert_eq!((w, pauses), (Waited { status: 0, calls: 3, took: ms(121), busy: false }, 2));
        assert_eq!(w.held(step), ms(100), "the two steps it stayed");
        // One call that waited for the driver itself: the work did not hold anything.
        let w = in_steps(PREEMPT_LIMIT, step, |_| (0, ms(3000)), |_| panic!("no pause"));
        assert_eq!((w.calls, w.held(step)), (1, Duration::ZERO));
        // Work that never leaves: no call above the step, all of them end at the limit.
        let w = in_steps(PREEMPT_LIMIT, step, |t| { assert!(t <= step); (TIMEOUT, t) }, |_| ());
        assert!(w.busy && w.status == TIMEOUT);
        assert!(w.took >= PREEMPT_LIMIT && w.took <= PREEMPT_LIMIT + step, "{w:?}");
        assert!(w.held(step) >= LEAVE_MAX, "{w:?}");
        // The guest's own shorter time, and none: one call each.
        let w = in_steps(ms(20), step, |t| { assert_eq!(t, ms(20)); (TIMEOUT, t) }, |_| ());
        assert_eq!((w.calls, w.busy), (1, true));
        let w = in_steps(Duration::ZERO, step, |t| { assert_eq!(t, step); (TIMEOUT, t) }, |_| ());
        assert_eq!((w.calls, w.busy), (1, true));
    }

    /// The bucket: nothing is owed up to the burst, above it the excess at the VM's share, and
    /// time gives it back.
    #[test]
    fn host_time_above_the_burst_is_waited_for() {
        let h = HostTime::new(50);
        let t = Instant::now();
        let ms = Duration::from_millis;
        h.charge(t, HOST_TIME_BURST - ms(1));
        assert_eq!(h.owed(t), Duration::ZERO, "below");
        h.charge(t, ms(1));
        assert_eq!(h.owed(t), Duration::ZERO, "at");
        h.charge(t, ms(100));
        assert_eq!(h.owed(t), ms(200), "above: 100 ms at a share of one half");
        assert_eq!(h.owed(t + ms(200)), Duration::ZERO, "waited for");
        h.charge(t + ms(200), Duration::from_secs(9));
        assert_eq!(h.owed(t + ms(200)), HOST_TIME_PAUSE_MAX);
        assert_eq!(h.owed(t + Duration::from_secs(120)), Duration::ZERO);
        // At the share for an hour: never a wait.
        let h = HostTime::new(50);
        for i in 0..36_000u32 {
            let now = t + ms(100) * i;
            h.charge(now, ms(50));
            assert_eq!(h.owed(now), Duration::ZERO, "{i}");
        }
        // Three quarters: a wait after the burst.
        let h = HostTime::new(50);
        let first = (0..36_000u32).find(|i| {
            let now = t + ms(100) * *i;
            h.charge(now, ms(75));
            !h.owed(now).is_zero()
        });
        assert_eq!(first, Some(398), "10 s at 25 ms per 100 ms");
        assert!(h.line().contains("waited 0 time(s)"), "{}", h.line());
        let h = HostTime::new(0);
        h.charge(t, Duration::from_secs(3600));
        assert_eq!(h.owed(t), Duration::ZERO, "off");
    }

    /// Hangs below the number in a minute do nothing, the last one pauses graphics work, the
    /// pause ends by itself, repeats grow, and an hour without a hang forgets them.
    #[test]
    fn hung_groups_pause_graphics_work_for_a_time() {
        let s = |n: u64| Duration::from_secs(n);
        let t = Instant::now();
        let mut k = Strikes::new(2);
        assert_eq!(k.strike(t), None, "one hang");
        assert!(!k.paused(t));
        assert_eq!(k.strike(t + STRIKE_WINDOW), None, "the first one is a minute old");
        let t1 = t + STRIKE_WINDOW + s(59);
        assert_eq!(k.strike(t1), Some(STRIKE_PAUSE), "two within a minute");
        assert!(k.paused(t1) && k.paused(t1 + STRIKE_PAUSE - s(1)));
        assert!(!k.paused(t1 + STRIKE_PAUSE), "over");
        // The next pair: twice as long, up to the longest.
        let mut now = t1 + STRIKE_PAUSE;
        for want in [120, 240, 480, 900, 900] {
            assert_eq!(k.strike(now), None);
            assert_eq!(k.strike(now), Some(s(want)));
            now += s(want);
            assert!(!k.paused(now));
        }
        now += STRIKE_FORGOTTEN;
        assert_eq!(k.strike(now), None);
        assert_eq!(k.strike(now), Some(STRIKE_PAUSE), "forgotten");
        assert_eq!((k.count, k.pauses), (15, 7));
        // Far apart: the fifth within an hour pauses, and one that is an hour old does not count.
        let mut k = Strikes::new(2);
        for i in 0..4 {
            assert_eq!(k.strike(t + (STRIKE_WINDOW + s(1)) * i), None, "{i}");
        }
        assert_eq!(k.strike(t + STRIKE_FORGOTTEN), None, "the first one is an hour old");
        assert_eq!(k.strike(t + STRIKE_FORGOTTEN + s(60)), Some(STRIKE_PAUSE));
        assert_eq!(k.strike(t + STRIKE_FORGOTTEN + s(200)), None, "the count starts again");
        let mut k = Strikes::new(8);
        assert!((0..7).all(|_| k.strike(t).is_none()) && k.strike(t).is_some(), "a larger number of its own");
        let mut k = Strikes::new(0);
        assert!(!k.on() && (0..100).all(|_| k.strike(t).is_none()) && !k.paused(t));
    }

    /// During a pause new graphics groups and channels are refused, other work is not.
    #[test]
    fn a_pause_refuses_graphics_objects_only() {
        let l = HostLimits::default();
        let now = Instant::now();
        assert_eq!(l.admit(GR_GROUP, &[]), Ok(()));
        for _ in 0..STRIKES {
            l.strikes.borrow_mut().strike(now);
        }
        assert_eq!((l.admit(GR_GROUP, &[]), l.admit(GR_CHANNEL, &[])), (Err(NO_MEMORY), Err(NO_MEMORY)));
        for what in ["shadow-tsg", "shadow-channel", "shadow-vaspace", "shadow-engine"] {
            assert_eq!(l.admit(what, &[]), Ok(()), "{what}");
        }
        assert_eq!(l.refused(), 2);
        // The pause of a hang long ago is over.
        *l.strikes.borrow_mut() = Strikes::new(1);
        if let Some(past) = now.checked_sub(STRIKE_PAUSE) {
            assert!(l.strikes.borrow_mut().strike(past).is_some());
            assert_eq!(l.admit(GR_GROUP, &[]), Ok(()));
        }
        assert!(l.line().contains("2 object(s) refused"), "{}", l.line());
    }
}
