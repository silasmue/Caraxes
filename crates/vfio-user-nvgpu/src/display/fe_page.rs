// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! The display front-end interrupt page (`--display` with host execution): BAR0 page 0x611000
//! as memory the guest only reads.
//!
//! The page holds the display's interrupt status (disp/v03_00/dev_disp.h:217-286):
//! `FE_EVT_STAT_HEAD_TIMING(h)`, `FE_EVT_STAT_AWAKEN_WIN/OTHER`, `FE_RM_INTR_STAT_HEAD_TIMING(h)`,
//! `FE_RM_INTR_STAT_CTRL_DISP`, `FE_RM_INTR_EN_HEAD_TIMING(h)` and `FE_RM_INTR_DISPATCH`.
//! The status lives here ([`FeIrq`], under the page's own lock, not the device's); the
//! display engine (engine.rs) sets bits through [`FePage::update`] from the server thread
//! and the display clock thread. Every guest write traps and applies synchronously
//! ([`FePage::write`]), so an acknowledgement that writes back the value it read is seen.
//! Current-engine ownership protects reset. The page lies in a file that cannot be mapped
//! writable (intr_page.rs `map_ro_page`), beside every window channel's page
//! (ro_chan_page.rs).

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use super::engine::{
    CTRL_DISP_AWAKEN, FE_EVT_STAT_AWAKEN_OTHER, FE_EVT_STAT_AWAKEN_WIN, FE_EVT_STAT_HEAD_TIMING,
    FE_RM_INTR_DISPATCH, FE_RM_INTR_EN_HEAD_TIMING, FE_RM_INTR_STAT_CTRL_DISP,
    FE_RM_INTR_STAT_HEAD_TIMING, LAST_DATA, MAX_HEADS,
};
use crate::intr_page::{IntrPage, Mapping, PAGE};

/// The page (`NV_PDISP_FE_*` interrupt registers, dev_disp.h:217-286).
pub const FE_PAGE: u64 = 0x0061_1000;
/// `FE_EVT_STAT_AWAKEN_OTHER_CORE` 0:0.
pub const AWAKEN_CORE: u32 = 1;

/// The display's interrupt status, as the trapped path models it (engine.rs).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FeIrq {
    /// Heads that exist (`DISPATCH` covers these).
    pub heads: usize,
    /// `FE_EVT_STAT_HEAD_TIMING(h)`.
    pub evt: [u32; MAX_HEADS],
    /// `FE_RM_INTR_EN_HEAD_TIMING(h)`.
    pub en: [u32; MAX_HEADS],
    /// `FE_EVT_STAT_AWAKEN_WIN`: every window awaken not yet acknowledged.
    pub awaken_win: u32,
    /// `FE_EVT_STAT_AWAKEN_OTHER`.
    pub awaken_other: u32,
}

impl FeIrq {
    pub fn new(heads: usize) -> Self {
        FeIrq {
            heads: heads.min(MAX_HEADS),
            ..Default::default()
        }
    }

    /// `FE_RM_INTR_STAT_HEAD_TIMING(h)`.
    pub fn rm_stat(&self, h: usize) -> u32 {
        self.evt[h] & self.en[h]
    }

    /// `FE_RM_INTR_DISPATCH`: a head whose enabled status is pending.
    pub fn dispatch(&self) -> u32 {
        (0..self.heads)
            .filter(|&h| self.rm_stat(h) != 0)
            .fold(0, |m, h| m | 1 << h)
    }

    /// `FE_RM_INTR_STAT_CTRL_DISP` of the trapped path.
    pub fn ctrl_disp(&self) -> u32 {
        if self.awaken_win | self.awaken_other != 0 {
            CTRL_DISP_AWAKEN
        } else {
            0
        }
    }

    /// Whether the display interrupt line is asserted.
    pub fn pending(&self) -> bool {
        self.dispatch() != 0 || self.ctrl_disp() != 0
    }
}

// The watched words, details before summaries: the device writes them in this order, so
// a guest that reads a summary set also reads its details set (x86 keeps stores in
// order, and loads too).
const W_EVT: usize = 0;
const W_AWAKEN_WIN: usize = MAX_HEADS;
const W_AWAKEN_OTHER: usize = W_AWAKEN_WIN + 1;
const W_EN: usize = W_AWAKEN_OTHER + 1;
const W_STAT: usize = W_EN + MAX_HEADS;
const W_CTRL: usize = W_STAT + MAX_HEADS;
const W_DISPATCH: usize = W_CTRL + 1;
const WATCHED: usize = W_DISPATCH + 1;

/// BAR0 offset of watched word `i`.
fn watched_offset(i: usize) -> u64 {
    match i {
        i if i < W_AWAKEN_WIN => FE_EVT_STAT_HEAD_TIMING + 4 * (i - W_EVT) as u64,
        W_AWAKEN_WIN => FE_EVT_STAT_AWAKEN_WIN,
        W_AWAKEN_OTHER => FE_EVT_STAT_AWAKEN_OTHER,
        i if i < W_STAT => FE_RM_INTR_EN_HEAD_TIMING + 4 * (i - W_EN) as u64,
        i if i < W_CTRL => FE_RM_INTR_STAT_HEAD_TIMING + 4 * (i - W_STAT) as u64,
        W_CTRL => FE_RM_INTR_STAT_CTRL_DISP,
        _ => FE_RM_INTR_DISPATCH,
    }
}

struct State {
    irq: FeIrq,
    /// A store to a read-only status register was logged.
    logged: bool,
    notes: Vec<String>,
}

/// Counters for the exit summary.
#[derive(Default)]
pub struct Stats {
    pub evt_acks: AtomicU64,
    pub en_stores: AtomicU64,
    pub raises: AtomicU64,
    /// Trapped accesses of the page served without the device mutex (device.rs `Routes`).
    pub routed: AtomicU64,
    /// Stores to `DISPATCH`, `RM_INTR_STAT` and `STAT_CTRL_DISP`, which are ignored.
    pub read_only_stores: AtomicU64,
    /// From the display clock's raise to the guest's EVT_STAT ack: the whole delivery (MSI,
    /// vCPU, handler), llm/design/vfio/intr-page.md §11.4.
    pub service: Mutex<super::engine::Hist>,
}

fn bump(a: &AtomicU64) {
    a.fetch_add(1, Ordering::Relaxed);
}

type Raise = Box<dyn Fn() + Send + Sync>;

/// The page, the display's interrupt status and the counters.
pub struct FePage {
    map: Arc<Mapping>,
    state: Mutex<State>,
    /// Raises the display vector (the display clock's `Ticker::raise`; tests count).
    raise: Raise,
    pub stats: Stats,
}

impl FePage {
    /// Map [`FE_PAGE`] from the file of the interrupt page's read-only pages; raises go
    /// through the display clock (engine.rs `Ticker::raise`).
    pub fn create(intr: &IntrPage) -> Result<Arc<Self>, String> {
        Self::create_with(intr, Box::new(|| super::engine::ticker().raise()))
    }

    pub fn create_with(intr: &IntrPage, raise: Raise) -> Result<Arc<Self>, String> {
        let page = FePage {
            map: intr.map_ro_page(FE_PAGE)?,
            state: Mutex::new(State {
                irq: FeIrq::default(),
                logged: false,
                notes: Vec::new(),
            }),
            raise,
            stats: Stats::default(),
        };
        page.attach(FeIrq::default());
        Ok(Arc::new(page))
    }

    pub fn covers_range(&self, off: u64, len: usize) -> bool {
        len > 0 && off >= FE_PAGE
            && off.checked_add(len as u64).is_some_and(|end| end <= FE_PAGE + PAGE)
    }

    /// The sparse area of region 0: (offset, size).
    pub fn area(&self) -> (u64, u64) {
        (FE_PAGE, PAGE)
    }

    /// Whether BAR0 offset `off` lies in the page.
    pub fn covers(&self, off: u64) -> bool {
        (FE_PAGE..FE_PAGE + PAGE).contains(&off)
    }

    /// The start-up check: `engine(off)` says whether the display engine models the dword
    /// (engine.rs `Engine::handles`), `other(off)` whether any other model does (the boot
    /// model's registers, the display's other pages). The engine must model exactly the
    /// watched words of the page, and nothing else may model any word of it: the rest of
    /// the page is latched memory, as the trapped path latches it.
    pub fn check(engine: &dyn Fn(u64) -> bool, other: &dyn Fn(u64) -> bool) -> Result<(), String> {
        for off in (FE_PAGE..FE_PAGE + PAGE).step_by(4) {
            let watched = (0..WATCHED).any(|i| watched_offset(i) == off);
            if engine(off) != watched {
                return Err(format!(
                    "BAR0 {off:#x}: the display engine {} it, the display page {}",
                    if engine(off) {
                        "models"
                    } else {
                        "does not model"
                    },
                    if watched { "watches it" } else { "does not" }
                ));
            }
            if other(off) {
                return Err(format!(
                    "BAR0 {off:#x} has a register model outside the display engine and lies in the display page"
                ));
            }
        }
        Ok(())
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn word(&self, off: u64) -> &AtomicU32 {
        self.map.word((off & !3) - FE_PAGE)
    }

    fn watched(&self, i: usize) -> &AtomicU32 {
        self.word(watched_offset(i))
    }

    /// A new display engine takes the page (start, device reset): its status becomes the
    /// page's, the page is zeroed and shows it.
    pub fn attach(&self, irq: FeIrq) {
        let mut st = self.lock();
        st.irq = irq;
        for off in (0..PAGE).step_by(4) {
            self.map.word(off).store(0, Ordering::Relaxed);
        }
        self.publish(&st);
        std::sync::atomic::fence(Ordering::SeqCst);
    }

    /// The status as the page last applied it.
    pub fn irq(&self) -> FeIrq {
        self.lock().irq.clone()
    }

    /// A trapped read of the page (a client that did not map it): the memory.
    pub fn read32(&self, off: u64) -> u32 {
        if !self.covers(off & !3) { return 0; }
        self.word(off).load(Ordering::Acquire)
    }

    /// Apply a trapped write before the guest resumes, under the current-engine guard held
    /// by `Routes`. Publication completes before the reply and the raise; the callback runs
    /// after releasing the status.
    ///
    /// Only the page's status changes here, under the page's own lock: no FB, BAR1 or guest
    /// memory is touched, so the write needs neither the device mutex nor the BAR1 pool's
    /// poll (device.rs `Routes`, llm/research/vblank-path-2026-09-29.md).
    pub fn write(&self, off: u64, data: &[u8]) {
        if !self.covers_range(off, data.len()) { return; }
        let raise = {
            let mut st = self.lock();
            let mut signal = false;
            let mut i = 0;
            while i < data.len() {
                let o = off + i as u64;
                let byte = (o & 3) as usize;
                let n = (4 - byte).min(data.len() - i);
                let mut value = 0u32;
                let mut mask = 0u32;
                for j in 0..n {
                    value |= u32::from(data[i + j]) << ((byte + j) * 8);
                    mask |= 0xff << ((byte + j) * 8);
                }
                match (0..WATCHED).find(|&w| watched_offset(w) == o & !3) {
                    Some(w) if w < W_AWAKEN_WIN => {
                        st.irq.evt[w] &= !value;
                        self.note_evt_ack();
                        signal = true;
                    }
                    Some(W_AWAKEN_WIN) => { st.irq.awaken_win &= !value; signal = true; }
                    Some(W_AWAKEN_OTHER) => { st.irq.awaken_other &= !value; signal = true; }
                    Some(w) if (W_EN..W_STAT).contains(&w) => {
                        let h = w - W_EN;
                        st.irq.en[h] = (st.irq.en[h] & !mask) | value;
                        super::engine::ticker().set_vblank(h, st.irq.en[h] & LAST_DATA != 0);
                        bump(&self.stats.en_stores);
                        signal = true;
                    }
                    Some(_) => { self.note_read_only_store(&mut st); signal = true; }
                    None => {
                        self.word(o).fetch_update(Ordering::AcqRel, Ordering::Acquire,
                            |old| Some((old & !mask) | value)).expect("unconditional lane update");
                    }
                }
                i += n;
            }
            self.publish(&st);
            signal && st.irq.pending()
        };
        if raise { self.raise_now(); }
    }

    /// A guest `EVT_STAT` ack: counted, and the delivery from the clock's raise to it
    /// (llm/design/vfio/intr-page.md §11.4) goes into the histogram, the device's own
    /// measure of the vblank handler's latency.
    fn note_evt_ack(&self) {
        bump(&self.stats.evt_acks);
        if let Some(t) = super::engine::ticker().take_raise_for_ack() {
            let us = super::engine::now_ns().saturating_sub(t) / 1000;
            self.stats
                .service
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .add(us);
        }
    }

    fn note_read_only_store(&self, st: &mut State) {
        bump(&self.stats.read_only_stores);
        if !std::mem::replace(&mut st.logged, true) {
            st.notes.push(
                "display page: a store to a read-only status register (DISPATCH, RM_INTR_STAT, STAT_CTRL_DISP; ignored) (logged once)".into(),
            );
        }
    }

    /// The display engine changes the status (engine.rs, server thread or display clock):
    /// `f`, then the page.
    pub fn update<R>(&self, f: impl FnOnce(&mut FeIrq) -> R) -> R {
        let mut st = self.lock();
        let result = f(&mut st.irq);
        self.publish(&st);
        result
    }

    fn raise_now(&self) {
        bump(&self.stats.raises);
        (self.raise)();
    }

    /// Ordinary Engine::read32 values, details before summaries and DISPATCH last.
    /// A mapped reader gets ordered publication, not an atomic multi-register snapshot.
    /// The guest cannot write this mapping: skip unchanged words to avoid dirtying all
    /// watched cache lines on each head ack, while reading the actual page so a stray
    /// change is repaired even when the model itself is unchanged.
    fn publish(&self, st: &State) -> usize {
        let mut changed = 0;
        for i in 0..WATCHED {
            let value = match i {
                i if i < W_AWAKEN_WIN => st.irq.evt[i - W_EVT],
                W_AWAKEN_WIN => st.irq.awaken_win,
                W_AWAKEN_OTHER => st.irq.awaken_other,
                i if i < W_STAT => st.irq.en[i - W_EN],
                i if i < W_CTRL => st.irq.rm_stat(i - W_STAT),
                W_CTRL => st.irq.ctrl_disp(),
                _ => st.irq.dispatch(),
            };
            if self.watched(i).load(Ordering::Relaxed) != value {
                self.watched(i).store(value, Ordering::Release);
                changed += 1;
            }
        }
        std::sync::atomic::fence(Ordering::SeqCst);
        changed
    }

    /// Lines for the trace (drained by the display clock's tick, device.rs).
    pub fn take_notes(&self) -> Vec<String> {
        std::mem::take(&mut self.lock().notes)
    }

    /// One line for the exit summary.
    pub fn summary(&self) -> String {
        let s = &self.stats;
        let l = |a: &AtomicU64| a.load(Ordering::Relaxed);
        format!(
            "display page: guest stores applied: {} EVT_STAT ack(s), {} RM_INTR_EN store(s); {} raise(s) after a store; {} trapped access(es) served without the device mutex; {} store(s) to a read-only status register\ndisplay page delivery: raise to the guest's EVT_STAT ack {}\n",
            l(&s.evt_acks),
            l(&s.en_stores),
            l(&s.raises),
            l(&s.routed),
            l(&s.read_only_stores),
            s.service.lock().unwrap_or_else(PoisonError::into_inner).describe(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::intr::IntrShared;
    use crate::intr_page::Config;

    fn page() -> (Arc<IntrPage>, Arc<FePage>, Arc<AtomicU64>) {
        let intr = IntrPage::create(
            16 << 20,
            0x00B8_1000,
            crate::fixture::rtx2070().chip.data().identity,
            IntrShared::new(),
            Config::default(),
        )
        .unwrap();
        let n = Arc::new(AtomicU64::new(0));
        let c = n.clone();
        let fe = FePage::create_with(
            &intr,
            Box::new(move || {
                c.fetch_add(1, Ordering::Relaxed);
            }),
        )
        .unwrap();
        fe.attach(FeIrq::new(4));
        (intr, fe, n)
    }

    #[test]
    fn exact_ro_narrow_writes_preserve_independent_causes_and_latched_lanes() {
        let (_intr, p, raised) = page();
        p.update(|irq| {
            irq.evt[0] = 0x8001_0203;
            irq.evt[1] = LAST_DATA;
            irq.en[0] = 0x8001_ffff;
            irq.en[1] = LAST_DATA;
            irq.awaken_win = 3;
            irq.awaken_other = AWAKEN_CORE | 2;
        });
        // A byte W1C clears only that supplied lane, including the ordinary bit 31.
        p.write(FE_EVT_STAT_HEAD_TIMING + 1, &[2]);
        assert_eq!(p.irq().evt[0], 0x8001_0003);
        p.write(FE_EVT_STAT_HEAD_TIMING + 3, &[0x80]);
        assert_eq!(p.irq().evt[0], 0x0001_0003);
        p.write(FE_RM_INTR_EN_HEAD_TIMING + 1, &[0x12]);
        assert_eq!(p.irq().en[0], 0x8001_12ff);
        p.write(FE_EVT_STAT_AWAKEN_OTHER, &AWAKEN_CORE.to_le_bytes());
        assert_eq!((p.irq().awaken_win, p.irq().awaken_other), (3, 2));
        p.write(FE_EVT_STAT_AWAKEN_WIN, &1u32.to_le_bytes());
        p.update(|irq| irq.awaken_win |= 4);
        p.write(FE_EVT_STAT_AWAKEN_WIN, &1u32.to_le_bytes());
        assert_eq!(p.irq().awaken_win, 6, "old echoes cannot acknowledge a new cause");
        let before = p.irq();
        p.write(FE_RM_INTR_DISPATCH, &u32::MAX.to_le_bytes());
        p.write(FE_RM_INTR_STAT_HEAD_TIMING, &u32::MAX.to_le_bytes());
        assert_eq!(p.irq(), before, "derived words are read-only");
        assert_eq!(p.read32(FE_RM_INTR_DISPATCH), 3);
        p.write(FE_PAGE + 0x21, &[0xaa, 0xbb, 0xcc, 0xdd]);
        assert_eq!(p.read32(FE_PAGE + 0x20), 0xccbb_aa00);
        assert_eq!(p.read32(FE_PAGE + 0x24), 0xdd);
        assert!(raised.load(Ordering::Relaxed) > 0);
        let before = p.irq();
        for (off, bytes) in [(FE_PAGE - 1, &[1, 2][..]), (FE_PAGE + PAGE - 1, &[3, 4][..]), (u64::MAX, &[5][..]), (FE_PAGE, &[][..])] {
            assert!(!p.covers_range(off, bytes.len()));
            p.write(off, bytes);
        }
        assert_eq!(p.irq(), before);
        assert_eq!(p.read32(FE_PAGE + PAGE - 4), 0);
        // A single transaction spanning adjacent head words applies every supplied lane.
        p.write(FE_EVT_STAT_HEAD_TIMING, &[3, 0, 1, 0, LAST_DATA as u8]);
        assert_eq!(p.irq().evt[0], 0);
        assert_eq!(p.irq().evt[1], 0);
        assert_eq!(p.read32(FE_RM_INTR_DISPATCH), 0);
    }

    #[test]
    fn a_changed_word_is_no_store_and_reset_clears_the_page() {
        let (_intr, p, raised) = page();
        p.update(|irq| { irq.evt[0] = LAST_DATA; irq.en[0] = LAST_DATA; irq.awaken_win = 5; });
        let before = p.irq();
        store(&p, FE_EVT_STAT_HEAD_TIMING, 0);
        store(&p, FE_EVT_STAT_AWAKEN_OTHER, AWAKEN_CORE);
        assert_eq!(p.irq(), before);
        assert_eq!(raised.load(Ordering::Relaxed), 0);
        p.update(|_| {});
        assert_eq!(load(&p, FE_EVT_STAT_HEAD_TIMING), LAST_DATA);
        assert_eq!(load(&p, FE_EVT_STAT_AWAKEN_OTHER), 0);
        assert_eq!(load(&p, FE_EVT_STAT_AWAKEN_WIN), 5);
        p.write(FE_PAGE + 0x20, &[0x55; 4]);
        p.attach(FeIrq::new(4));
        for off in (FE_PAGE..FE_PAGE + PAGE).step_by(4) { assert_eq!(p.read32(off), 0, "{off:#x}"); }
    }

    #[test]
    fn exact_ro_publication_is_complete_before_raise() {
        let intr = IntrPage::create(16 << 20, 0x00B8_1000, crate::fixture::rtx2070().chip.data().identity, IntrShared::new(), Config::default()).unwrap();
        let current = Arc::new(Mutex::new(None::<std::sync::Weak<FePage>>));
        let view = current.clone();
        let raised = Arc::new(AtomicU64::new(0));
        let calls = raised.clone();
        let p = FePage::create_with(&intr, Box::new(move || {
            let p = view.lock().unwrap().as_ref().unwrap().upgrade().unwrap();
            // irq() also proves the callback is outside FE state ownership.
            let irq = p.irq();
            for i in 0..MAX_HEADS {
                assert_eq!(p.read32(FE_EVT_STAT_HEAD_TIMING + 4 * i as u64), irq.evt[i]);
                assert_eq!(p.read32(FE_RM_INTR_EN_HEAD_TIMING + 4 * i as u64), irq.en[i]);
                assert_eq!(p.read32(FE_RM_INTR_STAT_HEAD_TIMING + 4 * i as u64), irq.rm_stat(i));
            }
            assert_eq!(p.read32(FE_EVT_STAT_AWAKEN_WIN), irq.awaken_win);
            assert_eq!(p.read32(FE_EVT_STAT_AWAKEN_OTHER), irq.awaken_other);
            assert_eq!(p.read32(FE_RM_INTR_STAT_CTRL_DISP), irq.ctrl_disp());
            assert_eq!(p.read32(FE_RM_INTR_DISPATCH), irq.dispatch());
            calls.fetch_add(1, Ordering::Relaxed);
        })).unwrap();
        *current.lock().unwrap() = Some(Arc::downgrade(&p));
        p.attach(FeIrq::new(4));
        p.update(|irq| { irq.evt[0] = LAST_DATA; irq.evt[1] = LAST_DATA; irq.awaken_win = 4; });
        p.write(FE_RM_INTR_EN_HEAD_TIMING, &LAST_DATA.to_le_bytes());
        p.write(FE_RM_INTR_EN_HEAD_TIMING + 4, &LAST_DATA.to_le_bytes());
        p.write(FE_EVT_STAT_HEAD_TIMING, &LAST_DATA.to_le_bytes());
        assert_eq!(raised.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn exact_ro_sparse_publication_keeps_full_image_and_reset() {
        let (_intr, p, _) = page();
        {
            let mut st = p.lock();
            st.irq.evt[0] = LAST_DATA;
            st.irq.en[0] = LAST_DATA;
            st.irq.awaken_win = 4;
            assert_eq!(p.publish(&st), 6);
            assert_eq!(p.publish(&st), 0, "unchanged status dirties no mapped words");
            p.word(FE_EVT_STAT_HEAD_TIMING).store(0, Ordering::Relaxed);
            assert_eq!(p.publish(&st), 1, "publication repairs the page itself");
        }
        for off in (FE_PAGE..FE_PAGE + PAGE).step_by(4) {
            let expected = match off {
                FE_EVT_STAT_HEAD_TIMING | FE_RM_INTR_EN_HEAD_TIMING
                | FE_RM_INTR_STAT_HEAD_TIMING => LAST_DATA,
                FE_RM_INTR_DISPATCH => 1,
                FE_RM_INTR_STAT_CTRL_DISP => CTRL_DISP_AWAKEN,
                FE_EVT_STAT_AWAKEN_WIN => 4,
                _ => 0,
            };
            assert_eq!(p.read32(off), expected, "BAR0 {off:#x}");
        }
        p.write(FE_EVT_STAT_HEAD_TIMING, &LAST_DATA.to_le_bytes());
        assert_eq!(p.read32(FE_EVT_STAT_HEAD_TIMING), 0);
        assert_eq!(p.read32(FE_RM_INTR_STAT_HEAD_TIMING), 0);
        assert_eq!(p.read32(FE_RM_INTR_DISPATCH), 0);
        p.attach(FeIrq::new(4));
        for off in (FE_PAGE..FE_PAGE + PAGE).step_by(4) {
            assert_eq!(p.read32(off), 0, "reset BAR0 {off:#x}");
        }
    }

    fn store(p: &FePage, off: u64, v: u32) {
        p.word(off).store(v, Ordering::Release);
    }

    fn load(p: &FePage, off: u64) -> u32 {
        p.word(off).load(Ordering::Acquire)
    }

    const H3: u64 = 12;

    /// `write` counts the acks and feeds the delivery histogram (the summary's `display page
    /// delivery` line, llm/research/vblank-path-2026-09-29.md).
    #[test]
    fn trapped_acks_feed_the_delivery_histograms() {
        let (_intr, fe, raises) = page();
        fe.update(|i| {
            i.en[3] = LAST_DATA;
            i.evt[3] = LAST_DATA;
            i.awaken_win = 0x40;
            i.awaken_other = AWAKEN_CORE;
        });
        // kdispServiceAwakenIntr, then the vblank's LAST_DATA reset: the level stays up
        // after each awaken ack (vblank pending), so each raises once.
        fe.write(FE_EVT_STAT_AWAKEN_WIN, &0x40u32.to_le_bytes());
        fe.write(FE_EVT_STAT_AWAKEN_OTHER, &AWAKEN_CORE.to_le_bytes());
        fe.write(FE_EVT_STAT_HEAD_TIMING + H3, &LAST_DATA.to_le_bytes());
        assert_eq!(raises.load(Ordering::Relaxed), 2);
        assert!(!fe.irq().pending());
        assert_eq!(fe.stats.evt_acks.load(Ordering::Relaxed), 1);
        assert!(fe.summary().contains("1 EVT_STAT ack(s)"));
    }

    #[test]
    fn trapped_enable_raises_an_already_pending_event() {
        let (_intr, fe, raises) = page();
        fe.update(|i| i.evt[0] = LAST_DATA);
        assert_eq!(fe.read32(FE_RM_INTR_DISPATCH), 0);
        assert_eq!(raises.load(Ordering::Relaxed), 0);
        fe.write(FE_RM_INTR_EN_HEAD_TIMING, &LAST_DATA.to_le_bytes());
        assert_eq!(fe.read32(FE_RM_INTR_DISPATCH), 1);
        assert_eq!(raises.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn trapped_partial_ack_preserves_unwritten_pending_bits() {
        let (_intr, fe, _) = page();
        fe.update(|i| {
            i.awaken_win = 0x1040;
            i.evt[3] = LAST_DATA | 0x100;
        });
        fe.write(FE_EVT_STAT_AWAKEN_WIN, &[0x40]);
        assert_eq!(fe.read32(FE_EVT_STAT_AWAKEN_WIN), 0x1000);
        fe.write(FE_EVT_STAT_HEAD_TIMING + H3, &[LAST_DATA as u8]);
        assert_eq!(fe.irq().evt[3], 0x100);
        assert_eq!(fe.read32(FE_EVT_STAT_HEAD_TIMING + H3), 0x100);
    }

    #[test]
    fn initial_page_and_the_area() {
        let (intr, fe, _) = page();
        for h in 0..MAX_HEADS as u64 {
            assert_eq!(load(&fe, FE_EVT_STAT_HEAD_TIMING + 4 * h), 0);
            assert_eq!(load(&fe, FE_RM_INTR_EN_HEAD_TIMING + 4 * h), 0);
            assert_eq!(load(&fe, FE_RM_INTR_STAT_HEAD_TIMING + 4 * h), 0);
        }
        assert_eq!(load(&fe, FE_EVT_STAT_AWAKEN_WIN), 0);
        assert_eq!(load(&fe, FE_EVT_STAT_AWAKEN_OTHER), 0);
        assert_eq!(load(&fe, FE_RM_INTR_STAT_CTRL_DISP), 0);
        assert_eq!(load(&fe, FE_RM_INTR_DISPATCH), 0);
        assert_eq!(fe.area(), (0x61_1000, 0x1000));
        assert!(fe.covers(0x61_1EC0) && !fe.covers(0x61_2000) && !fe.covers(0x61_0FFC));
        // The rest of the page is latched memory, as when trapped.
        fe.write(0x61_1D00, &0x1234u32.to_le_bytes());
        assert_eq!(fe.read32(0x61_1D00), 0x1234);
        // The interrupt page refuses a page it already covers or one outside BAR0.
        assert!(intr.map_page(0).is_err());
        assert!(intr.map_page(0x00B8_1000).is_err());
        assert!(intr.map_page(16 << 20).is_err());
        assert!(intr.map_page(0x61_1004).is_err());
    }

    /// TU106's engine models exactly the watched words of the page; nothing else there.
    #[test]
    fn tu106_page_check() {
        let f = crate::fixture::rtx2070();
        let boot = crate::boot::BootModel::new(
            f.chip,
            crate::fb::FbLayout::plain(4 << 30),
            f.identity(4 << 30),
        );
        FePage::check(&super::super::engine::Engine::handles, &|off| {
            boot.owns_register(off)
        })
        .unwrap();
        assert!(FePage::check(&|off| off == FE_RM_INTR_DISPATCH, &|_| false).is_err());
        assert!(
            FePage::check(&super::super::engine::Engine::handles, &|off| off
                == 0x61_1004)
            .is_err()
        );
    }
}
