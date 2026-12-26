// SPDX-License-Identifier: MIT
//! `CARAXES_GSP_PAGE=1`: the GSP falcon's first BAR0 page (0x110000) as memory the guest only
//! reads.
//!
//! For every message to the GSP a 615 driver stores two registers of this page (`QUEUE_HEAD`,
//! `MSGQ_TAIL`) and reads two (`DEBUGINFO`, `MSGQ_HEAD`), each once a trap. The reads need none:
//! the page holds what a trapped read would answer. Every store still traps, so the model sees
//! all of them in order and refreshes the page before the guest goes on.
//!
//! What changes without a store, the queue pointers and SWGEN0 of a message sent unasked, is
//! written where the model changes it ([`GspPage::set`], `BootModel::publish_gsp`): the pointer
//! after the message it announces, SWGEN0 before its interrupt.
//!
//! **Not covered:** a read of a falcon data port (`IMEMD`, `DMEMD`) advances the port, memory
//! does not. The words read 0, and a guest that sets a port up for reading is named in the log.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use crate::falcon::{BLOCK_SIZE, DMEMC0, ENGINE, IMEMC0};
use crate::intr_page::{IntrPage, Mapping, PAGE};

pub const GSP_PAGE_ENV: &str = "CARAXES_GSP_PAGE";

/// `AINCR`: a read of the data port advances it.
const PORT_AINCR: u32 = 1 << 25;
/// The end of the falcon's data ports in its block.
const PORTS_END: u64 = 0x200;
/// The queues' registers in the block.
const QUEUES: std::ops::Range<u64> = 0xC00..0xD00;
/// The falcon's registers whose value follows from a store to another one.
const CORE: u64 = 0x140;

/// Which words a store may have changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Touched {
    /// None of the page.
    Nothing,
    /// The stored one, and what [`crate::boot::BootModel::publish_gsp`] writes.
    Word,
    /// The core registers and the ports' addresses too.
    Core,
    /// Any: a reset, or another block's store that the GSP follows.
    All,
}

pub struct GspPage {
    base: u64,
    map: Arc<Mapping>,
    port_reads: AtomicBool,
    pub full: AtomicU64,
}

/// `CARAXES_GSP_PAGE`: off unless 1.
pub fn requested() -> Result<bool, String> {
    match std::env::var(GSP_PAGE_ENV) {
        Err(std::env::VarError::NotPresent) => Ok(false),
        Ok(v) if v == "0" => Ok(false),
        Ok(v) if v == "1" => Ok(true),
        other => Err(format!("{GSP_PAGE_ENV}={other:?}: expected 0 or 1")),
    }
}

/// Whether `rel` is a data port of the falcon.
fn data_port(rel: u64) -> bool {
    match rel {
        r if (IMEMC0..IMEMC0 + 64).contains(&r) => r % 16 == 4,
        r if (DMEMC0..DMEMC0 + 64).contains(&r) => r % 8 == 4,
        _ => false,
    }
}

impl GspPage {
    /// The page of the falcon at BAR0 `base`.
    pub fn create(intr: &Arc<IntrPage>, base: u64) -> Result<Arc<Self>, String> {
        Ok(Arc::new(GspPage {
            base,
            map: intr.map_ro_page(base)?,
            port_reads: AtomicBool::new(false),
            full: AtomicU64::new(0),
        }))
    }

    pub fn area(&self) -> (u64, u64) {
        (self.base, PAGE)
    }

    pub fn covers(&self, off: u64) -> bool {
        (self.base..self.base + PAGE).contains(&off)
    }

    /// The register at BAR0 `off` reads `v` from now on; all the model did before is visible to
    /// whoever reads it.
    pub fn set(&self, off: u64, v: u32) {
        self.map.word(off - self.base).store(v, Ordering::Release);
    }

    pub fn get(&self, off: u64) -> u32 {
        self.map.word(off - self.base).load(Ordering::Acquire)
    }

    pub fn clear(&self) {
        for rel in (0..PAGE).step_by(4) {
            self.map.word(rel).store(0, Ordering::Release);
        }
    }

    /// What a store of `v` at BAR0 `off` may have changed. `foreign`: a store outside the page
    /// that the GSP's model can follow (SEC2's falcon runs the booter, `NV_PMC_ENABLE` resets).
    pub fn touched(&self, off: u64, v: Option<u32>, foreign: impl Fn(u64) -> bool) -> Touched {
        if !self.covers(off) {
            let rel = off % BLOCK_SIZE;
            let ports = (IMEMC0..PORTS_END).contains(&rel);
            return if foreign(off) && !ports { Touched::All } else { Touched::Nothing };
        }
        let rel = off - self.base;
        if (IMEMC0..PORTS_END).contains(&rel) && !data_port(rel) && v.is_none_or(|v| v & PORT_AINCR != 0) && !self.port_reads.swap(true, Ordering::Relaxed) {
            log::warn!("the guest set up a read of the GSP falcon's memory (BAR0 {off:#x}); the port reads 0 with {GSP_PAGE_ENV}=1");
        }
        match rel {
            r if r & !3 == ENGINE => Touched::All,
            r if QUEUES.contains(&r) => Touched::Word,
            _ => Touched::Core,
        }
    }

    /// Write the words `t` names, from what the model answers.
    pub fn refresh(&self, t: Touched, stored: u64, mut read: impl FnMut(u64) -> u32) {
        let mut put = |rel: u64| {
            if !data_port(rel) {
                self.set(self.base + rel, read(self.base + rel));
            }
        };
        match t {
            Touched::Nothing => {}
            Touched::Word => put((stored - self.base) & !3),
            Touched::Core => {
                put((stored - self.base) & !3);
                (0..CORE).chain(IMEMC0..PORTS_END).step_by(4).for_each(put);
            }
            Touched::All => {
                self.full.fetch_add(1, Ordering::Relaxed);
                (0..PAGE).step_by(4).for_each(put);
            }
        }
    }
}
