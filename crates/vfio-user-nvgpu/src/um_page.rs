// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! The usermode page as memory, with host execution (llm/design/vfio/intr-page.md §12.2).
//!
//! BAR0 page 0xBB0000 of TU106 holds the usermode window the guest maps into its clients
//! (class VOLTA_USERMODE_A): `NV_VIRTUAL_FUNCTION_TIME_0/1` (0xBB0080/84), the PTIMER
//! nanoseconds the GL/Vulkan stack reads (about 925 reads per second under Mutter, series
//! D to I), and `NOTIFY_CHANNEL_PENDING` (0xBB0090), the doorbell. The page cannot be split,
//! so the whole page is a sparse area of the interrupt page's memfd and the
//! reactor owns it:
//!
//! - The clock: the reactor stores TIME_0 and TIME_1 as one aligned 64-bit store, at most
//!   once per [`TIME_EVERY`] ([`UmPage::publish_bounded`]: a spinning reactor would otherwise
//!   store every iteration and bounce the cache line with every guest reader). The guest reads TIME_1, TIME_0, TIME_1 and
//!   retries while TIME_1 changed (`ptimerReadTimer`, the GPU's own protocol); two 32-bit
//!   stores would let it see a torn pair at a TIME_0 wrap (4.3 s apart), the one 64-bit
//!   store cannot. While the reactor sleeps or runs a blocking driver callback,
//!   the clock stands. The 1 ms sleep bound does not bound device-lock waits,
//!   callback execution or host scheduling delay.
//! - The doorbell: a guest write lands in memory. The reactor takes the word
//!   ([`UmPage::take_doorbell`]: compare-and-swap to [`SENTINEL`]) and rings the channel its
//!   value names at once, as a trapped write of that value would (boot.rs
//!   `doorbell_from_page`): O(1) on the critical path, not a read of every channel's GPPut.
//!   The value is still only a hint: of several writes before the reactor looks only the last
//!   is left. So at most [`FOLLOW_UP`] later the reactor compares GPGet with GPPut of the
//!   channels in use (early.rs `ByToken::scan`) and rings each that is behind. No exit orders
//!   the guest's GPPut and its doorbell, so the last doorbell is rung once more [`AGAIN`]
//!   later. A watchdog reads GPPut of every channel the device knows each [`WATCHDOG`] (ctrl.rs
//!   `doorbell_pending`): for the channels without a token, and for a doorbell the swap could
//!   not tell apart (the guest storing the sentinel itself). Both count what they find.
//!
//! Fail closed: the three registers must share the page with TIME_0/TIME_1 as one aligned
//! qword, no other register model may answer in the page (`UmPage::check`), and the
//! page needs the interrupt page (its memfd and reactor) and the boot model. A store to
//! TIME_0/1 is overwritten at the next publish and counted as an inconsistency.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::intr_page::{IntrPage, Mapping, PAGE};

/// The doorbell word between guest writes: no `NV_CTRL_VF_DOORBELL` value (VECTOR 11:0,
/// RUNLIST_ID 22:16, tu102/dev_ctrl.h:36-37) and no pool token (tokens.rs) has all bits
/// set.
pub const SENTINEL: u32 = u32::MAX;
/// The watchdog scan's period.
pub const WATCHDOG: Duration = Duration::from_millis(10);
/// A doorbell written over another before the reactor took it is lost. The scan that finds its
/// channel runs this long after the first doorbell since the last scan when the reactor looked
/// at the word all the time,
pub const FOLLOW_UP: Duration = Duration::from_millis(1);
/// and this long after a doorbell taken when it had not looked for [`LOOKED_AWAY`].
pub const FOLLOW_UP_SOON: Duration = Duration::from_micros(50);
pub const LOOKED_AWAY: Duration = Duration::from_micros(3);
/// Once the reactor has served a doorbell itself, it looks at once at the channels rung this
/// lately, and again as long as it finds one, at most this often. The scan finds the others.
pub const BESIDE: Duration = Duration::from_millis(2);
pub const BESIDE_ROUNDS: usize = 4;
/// The guest stores GPPut through a write-combined mapping of the card and then the doorbell to
/// memory. No exit orders the two, so the reactor can see the doorbell before GPPut is on the
/// card, which then finds nothing to do. So the last doorbell is rung once more this much later.
///
/// From then on it looks for doorbells written over each other (early.rs `ByToken::beside`), each
/// time after twice the wait, until [`FOLLOW_UP`].
pub const AGAIN: Duration = Duration::from_micros(1);
/// Nothing wakes a sleeping reactor when the guest stores a doorbell. So for this long after
/// the last one it looks each [`NEAR`], and only then once per millisecond.
pub const STAY_NEAR: Duration = Duration::from_millis(10);
pub const NEAR: Duration = Duration::from_micros(30);
/// A channel not rung for this long is left to the watchdog.
pub const IN_USE: Duration = Duration::from_millis(100);
/// The card's timer is read this often; between two reads the host's clock carries it on. A read
/// is several uncached loads, which a doorbell would wait for.
pub const CARD_READ_EVERY: Duration = Duration::from_millis(1);
/// Minimum spacing between publications; this does not bound clock freshness.
pub const TIME_EVERY: Duration = Duration::from_micros(1);

/// Where the words are.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    pub base: u64,
    pub time_0: u64,
    pub doorbell: u64,
}

impl Layout {
    /// From the chip's registers; refused unless TIME_0/TIME_1 form one aligned qword and
    /// the doorbell shares their page.
    pub fn of(r: &crate::chip::Registers) -> Result<Self, String> {
        let base = r.usermode_doorbell & !(PAGE - 1);
        if r.usermode_time_0 % 8 != 0 || r.usermode_time_1 != r.usermode_time_0 + 4 {
            return Err(format!(
                "TIME_0 {:#x} and TIME_1 {:#x} are not one aligned qword",
                r.usermode_time_0, r.usermode_time_1
            ));
        }
        if r.usermode_time_0 & !(PAGE - 1) != base {
            return Err(format!(
                "TIME_0 {:#x} and the doorbell {:#x} do not share one page",
                r.usermode_time_0, r.usermode_doorbell
            ));
        }
        Ok(Layout {
            base,
            time_0: r.usermode_time_0,
            doorbell: r.usermode_doorbell,
        })
    }

    /// Every register model answering a dword of the page must be one of the three words.
    pub fn check(&self, owns: &dyn Fn(u64) -> bool) -> Result<(), String> {
        for off in (self.base..self.base + PAGE).step_by(4) {
            let ours = off == self.time_0 || off == self.time_0 + 4 || off == self.doorbell;
            if owns(off) && !ours {
                return Err(format!(
                    "BAR0 {off:#x} has a register model the usermode page does not take over"
                ));
            }
        }
        Ok(())
    }
}

#[derive(Default, Debug)]
pub struct Stats {
    pub publishes: AtomicU64,
    /// Doorbell words taken by the reactor.
    pub doorbells: AtomicU64,
    /// Scans run for them and channels they rang.
    pub scans: AtomicU64,
    pub rung: AtomicU64,
    /// From the doorbell word's change being seen to the scan done, microseconds.
    pub scan_us_sum: AtomicU64,
    pub scan_us_max: AtomicU64,
    /// Watchdog scans, and channels they found pending (a doorbell nobody saw).
    pub watchdog_scans: AtomicU64,
    pub watchdog_rung: AtomicU64,
    /// Follow-up scans after a doorbell, and channels they found pending (a doorbell write
    /// the hint did not name).
    /// Channels rung right after another one, whose doorbells were written over ([`BESIDE`]).
    pub beside: AtomicU64,
    pub follow_ups: AtomicU64,
    pub follow_up_rung: AtomicU64,
    /// Guest stores to TIME_0/1 (overwritten) and of the sentinel to the doorbell.
    pub time_stores: AtomicU64,
    pub sentinel_stores: AtomicU64,
}

pub struct UmPage {
    layout: Layout,
    map: Mapping,
    start: Instant,
    clock: Option<crate::gpuclock::GpuClock>,
    pub stats: Stats,
    last_watchdog: std::sync::Mutex<Instant>,
    /// When the follow-up scan is due (`None`: none owed), and the reactor's last look.
    follow_up: std::sync::Mutex<(Option<Instant>, Instant)>,
    /// The last doorbell until it was rung once more, how long after the last look the next one
    /// comes, and when that is.
    again: std::sync::Mutex<Option<(Option<u32>, Duration, Instant)>>,
    /// The last read of the card's timer (nanoseconds) and when it was over.
    card: std::sync::Mutex<Option<(u64, Instant)>>,
    /// Nanoseconds since `start` of the last clock publish (the bound's reference).
    last_publish_ns: AtomicU64,
}

/// TIME_0 NSEC 31:5, TIME_1 NSEC 28:0 (uvm.rs `VfRegs::read32`), as the qword at TIME_0.
pub fn time_qword(ns: u64) -> u64 {
    u64::from(ns as u32 & !0x1F) | (u64::from((ns >> 32) as u32 & 0x1FFF_FFFF) << 32)
}

impl UmPage {
    /// Map the page from the interrupt page's memfd. `start` is the device clock's epoch
    /// (channel.rs `Registry::now_ns`), so the page shows the time the trapped path showed.
    pub fn create(intr: &IntrPage, layout: Layout, start: Instant) -> Result<Arc<Self>, String> {
        let map = intr.map_page(layout.base)?;
        let p = UmPage {
            layout,
            map,
            start,
            clock: None,
            stats: Stats::default(),
            last_watchdog: std::sync::Mutex::new(Instant::now()),
            follow_up: std::sync::Mutex::new((None, Instant::now())),
            again: std::sync::Mutex::new(None),
            card: std::sync::Mutex::new(None),
            last_publish_ns: AtomicU64::new(0),
        };
        p.reset();
        Ok(Arc::new(p))
    }

    /// A page on the selected GPU clock; publication throttling keeps its own
    /// monotonic Instant epoch and never subtracts physical GPU timestamps.
    pub fn create_with_clock(intr: &IntrPage, layout: Layout, clock: crate::gpuclock::GpuClock) -> Result<Arc<Self>, String> {
        let mut page = Self::create(intr, layout, Instant::now())?;
        let p = Arc::get_mut(&mut page).expect("new private page");
        p.clock = Some(clock);
        p.reset();
        Ok(page)
    }

    pub fn area(&self) -> (u64, u64) {
        (self.layout.base, PAGE)
    }

    pub fn covers(&self, off: u64) -> bool {
        (self.layout.base..self.layout.base + PAGE).contains(&off)
    }

    fn word(&self, off: u64) -> &AtomicU32 {
        self.map.word((off & !3) - self.layout.base)
    }

    fn time(&self) -> &AtomicU64 {
        self.map.qword(self.layout.time_0 - self.layout.base)
    }

    pub fn reset(&self) {
        for off in (0..PAGE).step_by(4) {
            self.map.word(off).store(0, Ordering::Relaxed);
        }
        self.word(self.layout.doorbell)
            .store(SENTINEL, Ordering::Relaxed);
        self.publish_time(Instant::now());
        std::sync::atomic::fence(Ordering::SeqCst);
    }

    /// Store the clock at `now` as one qword. A guest store to either word is found here
    /// (the page held something other than the last publish) and counted.
    pub fn publish_time(&self, now: Instant) {
        let ns = self.clock.as_ref().map_or_else(
            || now.saturating_duration_since(self.start).as_nanos() as u64, |clock| self.card_ns(clock, now));
        let v = time_qword(ns);
        let t = self.time();
        let last = self.stats.publishes.load(Ordering::Relaxed);
        let old = t.swap(v, Ordering::Release);
        // A value above the new one (the clock never goes back) or with the low five
        // bits set was not ours.
        if last > 0 && (old > v || old & 0x1F != 0) {
            self.stats.time_stores.fetch_add(1, Ordering::Relaxed);
        }
        self.stats.publishes.fetch_add(1, Ordering::Relaxed);
    }

    /// The card's time at `now`: its last read carried on by the host's clock, at most
    /// [`CARD_READ_EVERY`] long. Never ahead of the card but for the two clocks' drift in that
    /// time (parts per million), and never back by it.
    fn card_ns(&self, clock: &crate::gpuclock::GpuClock, now: Instant) -> u64 {
        let mut card = self.card.lock().unwrap_or_else(|p| p.into_inner());
        let carried = card.map(|(ns, at)| (ns + now.saturating_duration_since(at).as_nanos() as u64, at));
        if let Some((ns, _)) = carried.filter(|(_, at)| now.saturating_duration_since(*at) < CARD_READ_EVERY) {
            return ns;
        }
        let read = clock.now_ns();
        let ns = match carried {
            Some((ns, _)) if ns > read && ns - read < CARD_READ_EVERY.as_nanos() as u64 => ns,
            _ => read,
        };
        *card = Some((ns, Instant::now()));
        ns
    }

    /// [`Self::publish_time`] unless the last publish is younger than [`TIME_EVERY`].
    /// Returns whether it published.
    pub fn publish_bounded(&self, now: Instant) -> bool {
        let ns = now.saturating_duration_since(self.start).as_nanos() as u64;
        let last = self.last_publish_ns.load(Ordering::Relaxed);
        if last != 0 && ns.saturating_sub(last) < TIME_EVERY.as_nanos() as u64 {
            return false;
        }
        self.last_publish_ns.store(ns.max(1), Ordering::Relaxed);
        self.publish_time(now);
        true
    }

    /// A trapped read (a client that did not map the page): the clock as of now.
    pub fn read32(&self, off: u64) -> u32 {
        if off & !7 == self.layout.time_0 {
            self.publish_time(Instant::now());
        }
        self.word(off).load(Ordering::Acquire)
    }

    /// A trapped write: stored as the guest would store it, found by the next scan.
    pub fn write(&self, off: u64, data: &[u8]) {
        // Past the page's end nothing is stored.
        for (i, &b) in data.iter().take((PAGE - off % PAGE) as usize).enumerate() {
            let o = off + i as u64;
            let shift = (o & 3) * 8;
            let w = self.word(o);
            let mut cur = w.load(Ordering::Acquire);
            loop {
                let new = (cur & !(0xFF << shift)) | (u32::from(b) << shift);
                match w.compare_exchange(cur, new, Ordering::AcqRel, Ordering::Acquire) {
                    Ok(_) => break,
                    Err(c) => cur = c,
                }
            }
        }
        if off & !7 == self.layout.time_0 {
            self.stats.time_stores.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Take a doorbell the guest wrote since the last take: its value, the word back at
    /// [`SENTINEL`]. The scan that follows must run after this returns.
    pub fn take_doorbell(&self) -> Option<u32> {
        let w = self.word(self.layout.doorbell);
        let mut v = w.load(Ordering::Acquire);
        while v != SENTINEL {
            match w.compare_exchange(v, SENTINEL, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => {
                    self.stats.doorbells.fetch_add(1, Ordering::Relaxed);
                    return Some(v);
                }
                // The guest wrote again meanwhile: take the newer value.
                Err(c) => v = c,
            }
        }
        None
    }

    /// The doorbell word and what it holds while no ring is in it.
    pub fn watched(&self) -> (&AtomicU32, u32) {
        (self.word(self.layout.doorbell), SENTINEL)
    }

    /// Whether the watchdog's period ran out (and restart it).
    fn watchdog_due(&self, now: Instant) -> bool {
        let mut last = self.last_watchdog.lock().unwrap_or_else(|p| p.into_inner());
        if now.saturating_duration_since(*last) >= WATCHDOG {
            *last = now;
            true
        } else {
            false
        }
    }

    pub fn summary(&self) -> String {
        let s = &self.stats;
        let l = |a: &AtomicU64| a.load(Ordering::Relaxed);
        let mut odd = Vec::new();
        if l(&s.time_stores) > 0 {
            odd.push(format!(
                "{} guest store(s) to TIME_0/1 overwritten",
                l(&s.time_stores)
            ));
        }
        if l(&s.sentinel_stores) > 0 {
            odd.push(format!(
                "{} doorbell(s) found only by the watchdog",
                l(&s.sentinel_stores)
            ));
        }
        let scans = l(&s.scans);
        format!(
            "usermode page: BAR0 [{:#x}, {:#x}); {} clock publish(es); {} doorbell word(s) taken, {} ring(s) of the hinted channel ({} rung), ring mean {} us, max {} us; {} more channel(s) rung beside them; follow-up scans: {} ({} channel(s) a hint did not name); watchdog: {} scan(s), {} channel(s) found pending without a doorbell seen; inconsistencies: {}\n",
            self.layout.base,
            self.layout.base + PAGE,
            l(&s.publishes),
            l(&s.doorbells),
            scans,
            l(&s.rung),
            l(&s.scan_us_sum).checked_div(scans).unwrap_or(0),
            l(&s.scan_us_max),
            l(&s.beside),
            l(&s.follow_ups),
            l(&s.follow_up_rung),
            l(&s.watchdog_scans),
            l(&s.watchdog_rung),
            if odd.is_empty() { "none".into() } else { odd.join(", ") }
        )
    }
}

/// What the reactor asks of the device (main.rs).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ask {
    /// Ring the channel this doorbell value names.
    Ring(u32),
    /// Ring it once more ([`AGAIN`]).
    Again(u32),
    /// Look for lost doorbells where that costs no more than a few reads of RAM.
    Look,
    /// Look for lost doorbells of the channels in use (early.rs `ByToken::scan`).
    Scan,
    /// Scan every channel and ring those pending.
    Watchdog,
}

impl Ask {
    /// The doorbell value, of a doorbell the guest wrote.
    pub fn token(self) -> Option<u32> {
        match self {
            Ask::Ring(v) => Some(v),
            _ => None,
        }
    }
}

/// Whether a doorbell the guest wrote is being served: the thread for page faults does not go
/// before it (main.rs).
pub static RINGING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Returns the number of channels rung.
pub type Driver = dyn Fn(Ask) -> usize + Send + Sync;

/// The reactor's side, every iteration: publish the clock (bounded), take a doorbell and
/// ring its hint, the follow-up scan when due, and the watchdog's scan. Returns whether a
/// doorbell was served (work).
pub fn poll(page: &UmPage, driver: &dyn Fn(Ask) -> usize) -> bool {
    poll_by(page, driver, Instant::now)
}

/// [`poll`] by the clock `time`.
fn poll_by(page: &UmPage, driver: &dyn Fn(Ask) -> usize, time: impl Fn() -> Instant) -> bool {
    let now = time();
    if let Some(v) = page.take_doorbell() {
        RINGING.store(true, Ordering::Release);
        let rung = driver(Ask::Ring(v)) as u64;
        RINGING.store(false, Ordering::Release);
        let done = time();
        let us = done.saturating_duration_since(now).as_micros() as u64;
        let s = &page.stats;
        s.scans.fetch_add(1, Ordering::Relaxed);
        s.rung.fetch_add(rung, Ordering::Relaxed);
        s.scan_us_sum.fetch_add(us, Ordering::Relaxed);
        s.scan_us_max.fetch_max(us, Ordering::Relaxed);
        // The writes this hint did not name are found by the follow-up scan.
        let mut f = page.follow_up.lock().unwrap_or_else(|p| p.into_inner());
        let away = now.saturating_duration_since(f.1) >= LOOKED_AWAY;
        let due = now + if away { FOLLOW_UP_SOON } else { FOLLOW_UP };
        *f = (Some(f.0.map_or(due, |d| d.min(due))), now);
        *page.again.lock().unwrap_or_else(|p| p.into_inner()) = Some((Some(v), AGAIN, done + AGAIN));
        return true;
    }
    let again = page.again.lock().unwrap_or_else(|p| p.into_inner()).take_if(|(.., at)| now >= *at);
    if let Some((v, wait, _)) = again {
        driver(v.map_or(Ask::Look, Ask::Again));
        if wait < FOLLOW_UP {
            *page.again.lock().unwrap_or_else(|p| p.into_inner()) = Some((None, 2 * wait, now + 2 * wait));
        }
    }
    page.publish_bounded(now);
    let follow = {
        let mut f = page.follow_up.lock().unwrap_or_else(|p| p.into_inner());
        f.1 = now;
        f.0.take_if(|at| now >= *at).is_some()
    };
    if follow {
        let rung = driver(Ask::Scan) as u64;
        page.stats.follow_ups.fetch_add(1, Ordering::Relaxed);
        page.stats.follow_up_rung.fetch_add(rung, Ordering::Relaxed);
        // The scan itself is no time looked away: one that made a doorbell wait would call for
        // the next one at once, and so on.
        page.follow_up.lock().unwrap_or_else(|p| p.into_inner()).1 = time();
        return rung > 0;
    }
    if page.watchdog_due(now) {
        let rung = driver(Ask::Watchdog) as u64;
        page.stats.watchdog_scans.fetch_add(1, Ordering::Relaxed);
        if rung > 0 {
            page.stats.watchdog_rung.fetch_add(rung, Ordering::Relaxed);
            page.stats.sentinel_stores.fetch_add(1, Ordering::Relaxed);
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::intr::IntrShared;

    fn intr() -> Arc<IntrPage> {
        let chip = crate::fixture::rtx2070().chip;
        let d = chip.data();
        IntrPage::create(
            16 << 20,
            d.registers.intr_tree,
            d.identity,
            IntrShared::new(),
            crate::intr_page::Config::default(),
        )
        .unwrap()
    }

    fn layout() -> Layout {
        Layout::of(&crate::fixture::rtx2070().chip.data().registers).unwrap()
    }

    /// TU106: the page is 0xBB0000 with TIME at 0x80 and the doorbell at 0x90; the boot
    /// model owns nothing else in it; a qword that is not aligned is refused.
    #[test]
    fn tu106_layout_and_check() {
        let l = layout();
        assert_eq!(
            l,
            Layout {
                base: 0xBB_0000,
                time_0: 0xBB_0080,
                doorbell: 0xBB_0090
            }
        );
        let p = UmPage::create(&intr(), l, Instant::now()).unwrap();
        let f = crate::fixture::rtx2070();
        let model = crate::boot::BootModel::new(
            f.chip,
            crate::fb::FbLayout::plain(4 << 30),
            f.identity(4 << 30),
        );
        assert_eq!(l.check(&|off| model.owns_register(off)), Ok(()));
        assert!(l.check(&|off| off == 0xBB_0100).is_err());
        let mut r = f.chip.data().registers;
        r.usermode_time_0 = 0xBB_0084;
        r.usermode_time_1 = 0xBB_0088;
        assert!(Layout::of(&r).is_err());
        assert_eq!(p.area(), (0xBB_0000, PAGE));
    }

    /// The clock: one qword, the trapped model's format, never back; the trapped read
    /// shows the time of now.
    #[test]
    fn the_clock_is_one_qword_and_never_goes_back() {
        assert_eq!(time_qword(0x1_2345_6789), 0x1_2345_6780);
        assert_eq!(time_qword(0xFFFF_FFFF_FFFF_FFFF), 0x1FFF_FFFF_FFFF_FFE0);
        let start = Instant::now() - Duration::from_secs(5);
        let p = UmPage::create(&intr(), layout(), start).unwrap();
        let a = p.time().load(Ordering::Acquire);
        // Five seconds past the epoch: TIME_1 is 1 (the low word wrapped once).
        assert_eq!(a >> 32, 1);
        std::thread::sleep(Duration::from_millis(2));
        let lo = p.read32(0xBB_0080);
        let hi = p.read32(0xBB_0084);
        let b = (u64::from(hi) << 32) | u64::from(lo);
        assert!(b > a && b & 0x1F == 0);
        assert!(p.summary().contains("inconsistencies: none"));
        // A guest store to TIME is overwritten and counted.
        p.write(0xBB_0080, &7u32.to_le_bytes());
        p.publish_time(Instant::now());
        assert_eq!(p.read32(0xBB_0080) & 0x1F, 0);
        assert!(p
            .summary()
            .contains("guest store(s) to TIME_0/1 overwritten"));
    }

    /// The doorbell: any number of writes before a take is one take, the value is only
    /// the last one and rings its channel at once, the same value twice after a take is a
    /// new doorbell; the follow-up scan [`FOLLOW_UP`] later finds what the hint did not
    /// name; a channel the watchdog finds pending is counted.
    #[test]
    fn a_doorbell_rings_its_hint_and_the_follow_up_scan_finds_the_rest() {
        let p = UmPage::create(&intr(), layout(), Instant::now()).unwrap();
        let calls = std::sync::Mutex::new(Vec::new());
        let driver = |v: Ask| {
            calls.lock().unwrap().push(v);
            2usize
        };
        // A clock of its own: on a busy host more than FOLLOW_UP passes between two lines.
        let now = std::cell::Cell::new(Instant::now());
        let later = |d: Duration| now.set(now.get() + d);
        let look = || poll_by(&p, &driver, || now.get());
        assert!(!look());
        p.write(0xBB_0090, &5u32.to_le_bytes());
        p.write(0xBB_0090, &7u32.to_le_bytes());
        assert!(look());
        assert_eq!(calls.lock().unwrap().as_slice(), &[Ask::Ring(7)]);
        assert_eq!(p.read32(0xBB_0090), SENTINEL);
        let due = p.follow_up.lock().unwrap().0;
        // The same value again is seen: the take left the sentinel.
        p.write(0xBB_0090, &7u32.to_le_bytes());
        assert!(look());
        assert_eq!(calls.lock().unwrap().len(), 2);
        assert_eq!(p.stats.doorbells.load(Ordering::Relaxed), 2);
        assert_eq!(p.stats.rung.load(Ordering::Relaxed), 4);
        // The follow-up scan: FOLLOW_UP after the first doorbell, however many follow; soon
        // after one that waited while the reactor looked away.
        assert_eq!(p.follow_up.lock().unwrap().0, due);
        later(LOOKED_AWAY);
        p.write(0xBB_0090, &7u32.to_le_bytes());
        assert!(look());
        assert!(p.follow_up.lock().unwrap().0 < due);
        calls.lock().unwrap().pop();
        later(FOLLOW_UP);
        assert!(look());
        assert_eq!(calls.lock().unwrap().as_slice(), &[Ask::Ring(7), Ask::Ring(7), Ask::Again(7), Ask::Scan]);
        assert_eq!(p.stats.follow_up_rung.load(Ordering::Relaxed), 2);
        look();
        assert_eq!(calls.lock().unwrap().len(), 4);
        // The last doorbell is rung once more AGAIN later, only once.
        p.write(0xBB_0090, &9u32.to_le_bytes());
        assert!(look());
        later(AGAIN);
        look();
        look();
        assert_eq!(calls.lock().unwrap()[4..], [Ask::Ring(9), Ask::Again(9)]);
        // The watchdog: a scan after its period with nothing taken; a channel it finds
        // pending is a doorbell nobody saw.
        *p.last_watchdog.lock().unwrap() = now.get() - WATCHDOG;
        assert!(look());
        assert_eq!(calls.lock().unwrap().last(), Some(&Ask::Watchdog));
        assert_eq!(p.stats.watchdog_rung.load(Ordering::Relaxed), 2);
        assert!(p
            .summary()
            .contains("1 doorbell(s) found only by the watchdog"));
        // After the second ring it looks for others, after twice the wait each time.
        p.write(0xBB_0090, &9u32.to_le_bytes());
        assert!(look());
        later(AGAIN);
        look();
        let looks = || calls.lock().unwrap().iter().filter(|c| **c == Ask::Look).count();
        let before = looks();
        for n in 1..=10 {
            later(AGAIN);
            look();
            assert_eq!(looks() - before, usize::from(n >= 2) + usize::from(n >= 6), "after {n} us");
        }
        for _ in 0..20 {
            later(FOLLOW_UP);
            look();
        }
        assert_eq!(looks() - before, 10, "2 us to 1024 us");
    }

    /// The clock's bound: a publish younger than TIME_EVERY is skipped, an older one not.
    #[test]
    fn the_clock_is_published_at_most_once_per_bound() {
        let p = UmPage::create(&intr(), layout(), Instant::now()).unwrap();
        let t = Instant::now() + Duration::from_millis(1);
        assert!(p.publish_bounded(t));
        assert!(!p.publish_bounded(t + TIME_EVERY / 2));
        assert!(p.publish_bounded(t + TIME_EVERY * 2));
        assert!(p.summary().contains("inconsistencies: none"));
    }
    #[test]
    fn selected_gpu_clock_publication_throttle_uses_monotonic_interval() {
        let (clock, value) = crate::gpuclock::GpuClock::for_test(1_791_558_986_000_000_000);
        let p = UmPage::create_with_clock(&intr(), layout(), clock).unwrap();
        assert_eq!(p.time().load(Ordering::Acquire), time_qword(1_791_558_986_000_000_000));
        let now = Instant::now();
        assert!(p.publish_bounded(now));
        value.store(0x20, Ordering::Relaxed); // native timer wraps/resets, interval does not
        assert!(!p.publish_bounded(now + TIME_EVERY / 2));
        // Carried on by the host's clock until the card is read again, then the card's word.
        assert!(p.publish_bounded(now + TIME_EVERY));
        assert!(p.time().load(Ordering::Acquire) >= time_qword(1_791_558_986_000_000_000));
        assert!(p.publish_bounded(now + CARD_READ_EVERY * 2));
        assert_eq!(p.time().load(Ordering::Acquire), 0x20);
        // A card behind the carried time by less than a read's period holds the clock.
        let held = Instant::now() + CARD_READ_EVERY * 4;
        value.store(1_791_558_986_000_000_000, Ordering::Relaxed);
        p.publish_time(held);
        *p.card.lock().unwrap() = Some((1_791_558_986_000_900_000, held));
        value.store(1_791_558_986_001_800_000, Ordering::Relaxed);
        p.publish_time(held + CARD_READ_EVERY);
        assert_eq!(p.time().load(Ordering::Acquire), time_qword(1_791_558_986_001_900_000));
    }

}
