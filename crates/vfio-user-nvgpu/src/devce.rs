// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! The software CE's data movement on a device-owned host copy engine
//! (llm/research/device-ce-2026-09-29.md).
//!
//! The software executor (channel.rs) keeps decoding the guest's copy-engine pushes in order
//! and validating every piece against the VM's own memory. For a large transfer it hands
//! the bytes to a host copy engine the device owns, instead of writing them through the BAR1
//! windows at 250 MB/s (run P32: the Windows KMD's paging channel cleared 19.7 GiB in 75 s of
//! CPU). The engine's channel follows the invalidator's pattern (invalidate.rs): a COPY TSG on
//! the device's own host client, an externally-owned VA space whose page tables the device
//! writes into its private pages at the top of the reservation. That VA space maps the
//! guest's FB below the carve-out and the guest's registered RAM and nothing else, so no
//! transfer can leave the VM by construction; no guest method reaches the host, and the
//! channel is not privileged.
//!
//! One push is outstanding at a time. The software CE waits for a short one at once, up to
//! [`INLINE`]. For any other the `ce-slices` clock of main.rs watches the push's semaphore
//! ([`wait_done`]) without the device lock and then continues the channel through the held
//! replay, so the guest's invalidates and doorbells do not wait for a fill. A push not done in
//! [`TIMEOUT`] disables the engine for good: the transfer is redone on the CPU. A push ends with
//! its semaphore ([`Pushes`]), not with a look of the channel it is for: that channel may be gone.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nvrm_abi::sys;
use nvrm_client::mem::CpuMap;

use crate::fb::{FakeFb, Target};
use crate::hostmem::HostMemory;
use crate::ver::common as v;

/// The device CE as the FB store holds it (shared with the mirror, which frees it).
pub type SharedEngine = Arc<Mutex<dyn Engine + Send>>;

/// Transfers of at least this many bytes go to the device CE; smaller ones (page tables,
/// semaphores) stay on the CPU, where the FB store's watches see every byte.
pub const MIN_BYTES: u64 = 8 << 10;
/// So long the software CE waits, under the device lock, for a push of at most
/// [`INLINE_BYTES`]. 2 MiB between RAM and VRAM take about 200 us, a fill of 64 MiB 1.4 ms.
pub const INLINE: Duration = Duration::from_micros(40);
pub const INLINE_BYTES: u64 = 256 << 10;
/// [`wait_done`] looks away from other work of its thread for at most this long.
const LOOK: Duration = Duration::from_millis(1);
/// A push not done in this time disables the engine (a fault or a hang of its channel).
pub const TIMEOUT: Duration = Duration::from_secs(2);
/// At most this many copy or fill operations in one push. A longer transfer goes in parts
/// (channel.rs `CeState::device_at`).
pub const MAX_OPS: usize = 448;
/// What the plan of a transfer with more pieces than one push takes says first.
pub const TOO_MANY: &str = "more pieces than one push takes";
/// The longest single operation (the CE's LINE_LENGTH_IN is 32 bits).
const MAX_OP_BYTES: u64 = 1 << 30;

/// Where the engine sees the guest's memory: guest FB `[guest_base, guest_base + len)` at
/// device VA `dva`, and the RAM. Nothing else is mapped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Window {
    pub guest_base: u64,
    pub len: u64,
    pub dva: u64,
    /// The same FB a second time, compressible: how the guest's pages of such a kind are read
    /// and written (compslice.rs). `None`: the VM does not compress.
    pub packed: Option<u64>,
    pub ram: Arc<[Ram]>,
}

/// A piece of the guest's registered RAM, `[iova, iova + len)` for the host's card, at device VA
/// `dva`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ram {
    pub iova: u64,
    pub len: u64,
    pub dva: u64,
}

/// The host IOVA of `len` bytes of guest RAM at the guest's DMA address (guestmem.rs
/// `host_iova`).
pub type Iova<'a> = &'a dyn Fn(u64, u64) -> Option<u64>;

impl Window {
    /// The window for FB the guest maps with a compressible kind (`packed`) or without.
    pub fn view(&self, packed: bool) -> Self {
        Window { dva: self.packed.filter(|_| packed).unwrap_or(self.dva), ..self.clone() }
    }

    /// The device VA of guest FB `[pa, pa + len)`, when all of it lies in the window.
    pub fn dva(&self, pa: u64, len: u64) -> Option<u64> {
        let off = pa.checked_sub(self.guest_base)?;
        (len > 0 && off.checked_add(len)? <= self.len).then(|| self.dva + off)
    }

    /// The device VA of guest RAM at host IOVA `[iova, iova + len)`, when it lies in one piece.
    pub fn ram_dva(&self, iova: u64, len: u64) -> Option<u64> {
        self.ram.iter().find_map(|r| {
            let off = iova.checked_sub(r.iova)?;
            (len > 0 && off.checked_add(len)? <= r.len).then(|| r.dva + off)
        })
    }
}

/// A constant-remap fill's element (the guest's `SET_REMAP_*`, clc5b5.h).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Remap {
    pub const_a: u32,
    pub const_b: u32,
    pub components: u32,
}

/// One device-CE operation on device VAs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    Copy {
        src: u64,
        dst: u64,
        len: u64,
        /// It may run beside the ones before it in the push, as the launch's own
        /// DATA_TRANSFER_TYPE says or as a part of the same launch.
        pipelined: bool,
    },
    Fill {
        dst: u64,
        elements: u64,
        remap: Remap,
    },
}

/// The running push as [`wait_done`] sees it: the semaphore's page in the private pages, and
/// the value that ends the wait. One device per process.
static RUNNING: Mutex<Option<(Page, u32)>> = Mutex::new(None);
type Page = crate::hostmem::Window;

fn running() -> std::sync::MutexGuard<'static, Option<(Page, u32)>> {
    RUNNING.lock().unwrap_or_else(|e| e.into_inner())
}

/// Wait, without the device lock, until no push runs, until `other` work came up, or for
/// `LOOK`. The pauses grow with the wait, so the end is seen within a sixteenth of it.
pub fn wait_done(other: impl Fn() -> bool) {
    // The lock is held for one read only: `DeviceCe::free` unmaps the page under it.
    wait_for(other, || running().as_ref().is_none_or(|(page, seq)| semaphore(page) == *seq));
}

fn semaphore(page: &Page) -> u32 {
    let mut now = [0u8; 4];
    page.read(page.offset, &mut now);
    u32::from_le_bytes(now)
}

/// Whether the semaphore says push `seq` is done, or nothing can be read.
fn semaphore_at(seq: u32) -> bool {
    running().as_ref().is_none_or(|(page, _)| semaphore(page) == seq)
}

fn wait_for(other: impl Fn() -> bool, done: impl Fn() -> bool) {
    let start = Instant::now();
    loop {
        let done = done();
        let waited = start.elapsed();
        if done || waited >= LOOK || other() {
            return;
        }
        if waited < Duration::from_micros(64) {
            crate::nap::while_idle(&std::sync::atomic::AtomicU32::new(0), 0);
        } else {
            std::thread::sleep(waited / 16);
        }
    }
}

/// The state of a submitted push.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Poll {
    Done,
    Pending,
    Failed(String),
}

/// The push on the engine, and the last one that is done.
#[derive(Default)]
pub struct Pushes {
    last: u32,
    done: u32,
    running: Option<Running>,
    /// Done, and its channel has not looked yet: the push, the channel, since when.
    unasked: Vec<(u32, u32, Instant)>,
    busy: Duration,
}

/// A channel that exists and may run looks at its push every millisecond.
const FORGOTTEN: Duration = Duration::from_millis(500);

struct Running {
    seq: u32,
    since: Instant,
    /// The guest channel it is for, and the FB ranges it writes.
    chid: u32,
    /// That channel is gone, nobody asks for the push.
    gone: bool,
    ranges: Vec<(u64, u64)>,
}

impl Pushes {
    /// Whether push `seq` still runs, as far as anybody has looked.
    fn runs(&self, seq: u32) -> bool {
        self.running.as_ref().is_some_and(|r| r.seq == seq)
    }

    /// The channel of push `seq` has looked.
    fn asked(&mut self, seq: u32) {
        self.unasked.retain(|u| u.0 != seq);
    }

    /// The channel of push `seq` is gone.
    fn gone(&mut self, seq: u32) {
        self.asked(seq);
        if let Some(r) = self.running.as_mut().filter(|r| r.seq == seq) {
            r.gone = true;
        }
    }

    fn report_forgotten(&mut self) {
        self.unasked.retain(|&(seq, chid, since)| {
            let young = since.elapsed() < FORGOTTEN;
            if !young {
                eprintln!("vfio-user-nvgpu: device CE: push {seq} is done, but chid {chid} has not asked for {} ms", since.elapsed().as_millis());
            }
            young
        });
    }
}

/// A host engine that runs device-CE pushes ([`DeviceCe`]; a test double in the tests). One push
/// at a time; whoever looks next ends it once it is done.
pub trait Engine {
    fn window(&self) -> Window;
    fn pushes(&mut self) -> &mut Pushes;
    /// Hand push `seq` with `ops` to the engine.
    fn start(&mut self, fb: &mut FakeFb, seq: u32, ops: &[Op]) -> Result<(), String>;
    /// Whether the engine has done push `seq`, the running one.
    fn finished(&mut self, fb: &mut FakeFb, seq: u32) -> bool;
    /// Why the engine is off for good (a failed push, freed), if it is.
    fn off(&self) -> Option<String>;
    fn turn_off(&mut self, why: String);
    /// What the log says about push `seq`, not done in time.
    fn stuck(&mut self, _fb: &mut FakeFb, seq: u32) -> String {
        format!("push {seq} not done in {} s", self.timeout().as_secs())
    }
    fn timeout(&self) -> Duration {
        TIMEOUT
    }
    /// How long to wait at once for a push of `bytes`.
    fn inline(&self, _bytes: u64) -> Duration {
        Duration::ZERO
    }

    /// Submit `ops` for channel `chid`, which write the FB `ranges`; the push's sequence number.
    /// Refused while another push runs, after a failure, or once freed.
    fn submit(&mut self, fb: &mut FakeFb, ops: &[Op], chid: u32, ranges: Vec<(u64, u64)>) -> Result<u32, String> {
        if self.busy(fb) {
            return Err("device CE busy".into());
        }
        if let Some(why) = self.off() {
            return Err(format!("device CE off: {why}"));
        }
        let seq = self.pushes().last.wrapping_add(1).max(1);
        self.start(fb, seq, ops)?;
        let p = self.pushes();
        p.last = seq;
        p.running = Some(Running { seq, since: Instant::now(), chid, gone: false, ranges });
        Ok(seq)
    }

    /// Whether a push still runs: one that is done, or was not in time, ends here.
    fn busy(&mut self, fb: &mut FakeFb) -> bool {
        let Some(seq) = self.pushes().running.as_ref().map(|r| r.seq) else {
            return false;
        };
        let done = self.finished(fb, seq);
        let limit = self.timeout();
        let p = self.pushes();
        let Some(r) = p.running.take_if(|r| done || r.since.elapsed() >= limit) else {
            return true;
        };
        for &(pa, len) in &r.ranges {
            fb.note_range_changed(pa, len);
        }
        if done {
            p.done = seq;
            p.busy += r.since.elapsed();
            if !r.gone {
                p.unasked.push((seq, r.chid, Instant::now()));
            }
            p.report_forgotten();
        } else {
            let why = self.stuck(fb, seq);
            eprintln!("vfio-user-nvgpu: device CE: {why}");
            self.turn_off(why);
        }
        false
    }

    fn poll(&mut self, fb: &mut FakeFb, seq: u32) -> Poll {
        self.busy(fb);
        let p = self.pushes();
        p.asked(seq);
        if p.runs(seq) {
            Poll::Pending
        } else if p.done != 0 && p.done.wrapping_sub(seq) as i32 >= 0 {
            Poll::Done
        } else {
            Poll::Failed(self.off().unwrap_or_else(|| format!("device CE push {seq} is not running")))
        }
    }

    /// The channel push `seq` is for goes away: wait until the engine no longer writes for it.
    fn drain(&mut self, seq: u32) {
        let t = Instant::now();
        while self.pushes().runs(seq) && !semaphore_at(seq) && t.elapsed() < TIMEOUT {
            std::thread::sleep(Duration::from_micros(20));
        }
        self.pushes().gone(seq);
        if t.elapsed() > Duration::from_millis(10) {
            eprintln!("vfio-user-nvgpu: device CE: the channel of push {seq} was freed while it ran, {} us waited", t.elapsed().as_micros());
        }
    }
}

/// `pieces` merged where they are contiguous.
fn runs(pieces: &[(Target, usize)]) -> Vec<(Target, u64)> {
    let mut out: Vec<(Target, u64)> = Vec::new();
    for &(t, n) in pieces {
        match (out.last_mut(), t) {
            (Some((Target::Fb(a), l)), Target::Fb(pa)) if *a + *l == pa => *l += n as u64,
            (Some((Target::Sys(a), l)), Target::Sys(pa)) if *a + *l == pa => *l += n as u64,
            _ => out.push((t, n as u64)),
        }
    }
    out
}

/// How many runs (`runs`) the pieces so far make: no plan of them has more operations than
/// its source and its target have runs together.
#[derive(Clone, Copy, Default)]
pub struct RunCount {
    pub runs: usize,
    end: Option<(bool, u64)>,
}

impl RunCount {
    pub fn add(&mut self, pieces: &[(Target, usize)]) {
        for &(t, n) in pieces {
            let (vram, at) = match t {
                Target::Fb(a) => (true, a),
                Target::Sys(a) => (false, a),
                _ => {
                    (self.runs, self.end) = (self.runs + 1, None);
                    continue;
                }
            };
            self.runs += usize::from(self.end != Some((vram, at)));
            self.end = Some((vram, at + n as u64));
        }
    }
}

/// The device VA of `len` bytes at `off` of a run, checked against the window and the store.
fn run_dva(w: &Window, fb: &FakeFb, iova: Iova, run: Target, off: u64, len: u64) -> Result<u64, String> {
    let pa = match run {
        Target::Fb(pa) => pa + off,
        Target::Sys(a) => {
            let at = iova(a + off, len).ok_or("guest RAM that is not registered")?;
            return w.ram_dva(at, len).ok_or_else(|| "guest RAM outside the device CE window".into());
        }
        _ => return Err("no memory there".into()),
    };
    let dva = w.dva(pa, len).ok_or_else(|| {
        format!(
            "FB [{pa:#x}, {:#x}) outside the device CE window [{:#x}, {:#x})",
            pa.saturating_add(len),
            w.guest_base,
            w.guest_base + w.len
        )
    })?;
    if !fb.plain_vram(pa, len) {
        return Err(format!(
            "FB [{pa:#x}, {:#x}) is not plain VRAM (BAR2 memfd or BAR1 pool page)",
            pa + len
        ));
    }
    Ok(dva)
}

/// The operations of a copy of `src` to `dst` (the rows' pieces, equal total length), or
/// why it stays on the CPU. Nothing reaches the host for a refused plan. `ws` and `wd` are the
/// window as the source and the destination use it ([`Window::view`]). `pipelined`: whether the
/// copy may run beside what is before it. Its own parts run beside each other, unless it
/// overlaps itself.
pub fn plan_copy(
    ws: &Window,
    wd: &Window,
    fb: &FakeFb,
    iova: Iova,
    src: &[(Target, usize)],
    dst: &[(Target, usize)],
    pipelined: bool,
) -> Result<Vec<Op>, String> {
    let (s, d) = (runs(src), runs(dst));
    let (mut si, mut so, mut di, mut doff) = (0usize, 0u64, 0usize, 0u64);
    let mut ops = Vec::new();
    while si < s.len() && di < d.len() {
        let n = (s[si].1 - so).min(d[di].1 - doff).min(MAX_OP_BYTES);
        let src = run_dva(ws, fb, iova, s[si].0, so, n)?;
        let dst = run_dva(wd, fb, iova, d[di].0, doff, n)?;
        ops.push(Op::Copy { src, dst, len: n, pipelined: pipelined || !ops.is_empty() });
        so += n;
        doff += n;
        if so == s[si].1 {
            si += 1;
            so = 0;
        }
        if doff == d[di].1 {
            di += 1;
            doff = 0;
        }
        if ops.len() > MAX_OPS {
            return Err(TOO_MANY.into());
        }
    }
    if si != s.len() || di != d.len() {
        return Err("source and destination lengths differ".into());
    }
    let (mut from, mut to) = ((u64::MAX, 0), (u64::MAX, 0));
    for op in &ops {
        if let Op::Copy { src, dst, len, .. } = *op {
            from = (from.0.min(src), from.1.max(src + len));
            to = (to.0.min(dst), to.1.max(dst + len));
        }
    }
    if from.0 < to.1 && to.0 < from.1 {
        for op in &mut ops {
            if let Op::Copy { pipelined, .. } = op {
                *pipelined = false;
            }
        }
    }
    Ok(ops)
}

/// Add `op` to a push. A pipelined copy that goes on where the last one ends becomes part of it.
pub fn append(ops: &mut Vec<Op>, op: Op) {
    if let (Some(Op::Copy { src: s, dst: d, len: l, .. }), Op::Copy { src, dst, len, pipelined: true }) = (ops.last_mut(), op) {
        if *s + *l == src && *d + *l == dst && *l + len <= MAX_OP_BYTES {
            *l += len;
            return;
        }
    }
    ops.push(op);
}

/// The operations of a constant-remap fill of `dst` with elements of `elem_len` bytes, or
/// why it stays on the CPU (a run that splits an element: the engine fills whole ones).
pub fn plan_fill(
    w: &Window,
    fb: &FakeFb,
    iova: Iova,
    dst: &[(Target, usize)],
    elem_len: u64,
    remap: Remap,
) -> Result<Vec<Op>, String> {
    let mut ops = Vec::new();
    for (run, len) in runs(dst) {
        if elem_len == 0 || len % elem_len != 0 {
            return Err(format!(
                "a run of {len} bytes splits a {elem_len}-byte element"
            ));
        }
        let mut done = 0;
        while done < len {
            let n = (len - done).min(MAX_OP_BYTES / elem_len * elem_len);
            let dst = run_dva(w, fb, iova, run, done, n)?;
            ops.push(Op::Fill {
                dst,
                elements: n / elem_len,
                remap,
            });
            done += n;
            if ops.len() > MAX_OPS {
                return Err(TOO_MANY.into());
            }
        }
    }
    Ok(ops)
}

// clc5b5.h (TURING_DMA_COPY_A).
const SET_SEMAPHORE_A: u32 = 0x240;
const LAUNCH_DMA: u32 = 0x300;
const OFFSET_IN_UPPER: u32 = 0x400;
const PITCH_IN: u32 = 0x410;
const SET_REMAP_CONST_A: u32 = 0x700;
const LAUNCH_PIPELINED: u32 = 1;
const LAUNCH_NON_PIPELINED: u32 = 2;
const LAUNCH_FLUSH: u32 = 1 << 2;
const LAUNCH_SEM_ONE_WORD: u32 = 1 << 3;
const LAUNCH_SRC_PITCH: u32 = 1 << 7;
const LAUNCH_DST_PITCH: u32 = 1 << 8;
const LAUNCH_REMAP: u32 = 1 << 10;
/// The subchannel the device binds its copy object to.
const SUBCH: u32 = 4;

pub(crate) fn hdr(method: u32, count: u32) -> u32 {
    (1 << 29) | (count << 16) | (SUBCH << 13) | (method >> 2)
}

/// The push of `ops` ending in a one-word semaphore release of `seq` at `sem_va`.
///
/// Pipelined copies run beside each other, as in nvidia-uvm's own pushes (`uvm_maxwell_ce.c`).
/// The last one is never pipelined: it waits for the others, and the flush and the semaphore
/// come after it. The parts of a fill are pipelined, for a push has at most one fill.
pub fn push_words(ops: &[Op], copy_class: u32, sem_va: u64, seq: u32) -> Vec<u32> {
    let mut p = vec![hdr(0, 1), copy_class];
    let mut line = None;
    for (i, op) in ops.iter().enumerate() {
        let last = i + 1 == ops.len();
        let beside = i != 0 && !last && matches!(op, Op::Copy { pipelined: true, .. } | Op::Fill { .. });
        let (src, dst, len, fill) = match *op {
            Op::Copy { src, dst, len, .. } => (src, dst, len as u32, None),
            Op::Fill {
                dst,
                elements,
                remap,
            } => (0, dst, elements as u32, Some(remap)),
        };
        p.extend([
            hdr(OFFSET_IN_UPPER, 4),
            (src >> 32) as u32,
            src as u32,
            (dst >> 32) as u32,
            dst as u32,
        ]);
        if line.replace(len) != Some(len) {
            p.extend([hdr(PITCH_IN, 4), len, len, len, 1]);
        }
        let mut launch = LAUNCH_SRC_PITCH | LAUNCH_DST_PITCH | if beside { LAUNCH_PIPELINED } else { LAUNCH_NON_PIPELINED };
        if let Some(r) = fill {
            p.extend([
                hdr(SET_REMAP_CONST_A, 3),
                r.const_a,
                r.const_b,
                r.components,
            ]);
            launch |= LAUNCH_REMAP;
        }
        if last {
            p.extend([
                hdr(SET_SEMAPHORE_A, 3),
                (sem_va >> 32) as u32,
                sem_va as u32,
                seq,
            ]);
            launch |= LAUNCH_FLUSH | LAUNCH_SEM_ONE_WORD;
        }
        p.extend([hdr(LAUNCH_DMA, 1), launch]);
    }
    p
}

/// The engine's private pages, below the invalidator's (the top 256 KiB of the reservation).
pub const PRIVATE_AT: u64 = 2 * crate::invalidate::CARVE_OUT;
const PD3: u64 = 0x0000;
const PD2: u64 = 0x1000;
const PD1: u64 = 0x2000;
const PD0_RING: u64 = 0x3000;
const PT_RING: u64 = 0x4000;
const GPFIFO: u64 = 0x5000;
const SEMAPHORE: u64 = 0x6000;
const USERD: u64 = 0x7000;
const PUSHBUF: u64 = 0x8000;
const PUSHBUF_PAGES: u64 = 8;
/// The PD0 pages of the window: 2 MiB PTEs, 512 MiB each. The FB takes the first, up to 16 GiB,
/// with compression as many again (up to 8 GiB of FB), the RAM the rest.
const PD0_WINDOW: u64 = 0x10000;
const PD0_PAGES: u64 = 48;
const PD0_FB_PAGES: u64 = 32;
const _: () = assert!(PD0_WINDOW + PD0_PAGES * 0x1000 <= crate::invalidate::CARVE_OUT);
const GPFIFO_VA: u64 = 0x20_0000;
const SEMAPHORE_VA: u64 = 0x20_1000;
const PUSHBUF_VA: u64 = 0x20_2000;
/// The FB window's device VA (PD1 entry 8 of PD2 entry 0).
const WINDOW_VA: u64 = 1 << 32;
const HUGE: u64 = 2 << 20;
const GPFIFO_ENTRIES: u32 = 512;
const KIND_GENERIC: u64 = 0x06;
const VAS_IS_EXTERNALLY_OWNED: u32 = 1 << 3;
const SETPD_ALL_CHANNELS: u32 = 1 << 3;
const CMD_GPFIFO_SCHEDULE: u32 = 0xA06F_0103;
const CMD_GET_WORK_SUBMIT_TOKEN: u32 = 0xC36F_0108;
const DOORBELL_OFFSET: usize = 0x90;
const USERD_GP_GET: u64 = 0x88;
const USERD_GP_PUT: u64 = 0x8C;
const NV_ERR_INVALID_ADDRESS: u32 = 0x1E;

fn pde_vid(pa: u64) -> u64 {
    (1 << 1) | ((pa >> 12) << 8)
}

fn pte_vid(pa: u64) -> u64 {
    1 | ((pa >> 12) << 8) | (KIND_GENERIC << 56)
}

/// A 2 MiB page of a compressible kind with the comptag line of its first 64 KiB, as the host RM
/// writes one (compslice.rs).
fn pte_packed(pa: u64) -> u64 {
    use crate::compslice as c;
    1 | (pa >> 12) << 8 | u64::from(c::comptag_line(pa)) << 36 | u64::from(c::KIND_COMPRESSED) << 56
}

/// Coherent system memory, not kept in the card's L2.
fn pte_sys(iova: u64) -> u64 {
    pte_vid(iova) | 2 << 1 | 1 << 3
}

pub(crate) fn status_name(st: u32) -> String {
    match nvrm_abi::status_name(st) {
        Some(n) => format!("{st:#x} {n}"),
        None => format!("{st:#x}"),
    }
}

fn as_bytes<T>(p: &mut T) -> &mut [u8] {
    // SAFETY: plain-data RM parameter structs viewed as bytes for the raw escape.
    unsafe { std::slice::from_raw_parts_mut(p as *mut T as *mut u8, std::mem::size_of::<T>()) }
}

/// Whether a card with this channel class needs no read of VRAM between the CPU's stores to VRAM
/// and the doorbell behind them. The stores and the doorbell are posted writes to one card and
/// stay in order. NVIDIA's drivers read VRAM back before a doorbell only when the GPPut is in
/// system memory (nvidia-uvm, `uvm_hal_turing_host_write_gpu_put`) and on Hopper and Blackwell
/// (`kbusFlushPcieForBar0Doorbell`). Only Turing is tried here.
pub fn in_order(gpfifo_class: u32) -> bool {
    gpfifo_class == 0xC46F
}

/// The device's own host copy engine.
pub struct DeviceCe {
    /// The private pages, in guest FB coordinates (the store's) and host VRAM (the GMMU's).
    at: u64,
    at_host: u64,
    window: Window,
    copy_class: u32,
    vas: u32,
    tsg: u32,
    channel: u32,
    token: u32,
    doorbell: Option<(u32, CpuMap)>,
    gp_put: u32,
    /// The card has a push's words when it reads the GPPut behind them ([`in_order`]).
    in_order: bool,
    state: Pushes,
    off: Option<String>,
    pub pushes: u64,
    pub ops: u64,
    pub bytes: u64,
}

// SAFETY: the doorbell mapping is an MMIO pointer the device only uses under its own lock
// (the Mutex this engine lives in); nothing about it is tied to the creating thread.
unsafe impl Send for DeviceCe {}

impl DeviceCe {
    /// Build the engine: its page tables and ring in the private pages below the
    /// invalidator's, mapping the guest's usable FB `[guest.0, usable_end)` (host VRAM
    /// `[host.0, ...)`) at `WINDOW_VA`, and once more compressible when the VM may compress
    /// (`compression`); `reservation` is the host handle of the VRAM.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        hm: &mut HostMemory,
        fb: &mut FakeFb,
        guest: (u64, u64),
        usable_end: u64,
        host: (u64, u64),
        reservation: u32,
        gpfifo_class: u32,
        copy_class: u32,
        compression: bool,
    ) -> Result<(Self, Vec<String>), String> {
        let (g0, g1) = guest;
        let (h0, h1) = host;
        if g1 - g0 != h1 - h0 || g1 - g0 <= crate::fb::CARVE_OUT {
            return Err("guest and host reservations differ in size or have no usable part".into());
        }
        // The window maps the guest's usable FB only: not the owned-GFXP slots, the BAR1 pool
        // or the carve-out above it (fb.rs `FbLayout::usable`).
        if usable_end <= g0 || usable_end > g1 - crate::fb::CARVE_OUT {
            return Err(format!(
                "usable end {usable_end:#x} outside [{g0:#x}, {:#x})",
                g1 - crate::fb::CARVE_OUT
            ));
        }
        let len = usable_end - g0;
        if len % (2 << 20) != 0 || len > PD0_FB_PAGES * (512 << 20) {
            return Err(format!(
                "usable FB of {len:#x} bytes: not 2 MiB aligned or above 16 GiB"
            ));
        }
        let at = g1 - PRIVATE_AT;
        let at_host = h1 - PRIVATE_AT;
        let to_host = |g: u64| at_host + (g - at);
        let pages = PD0_WINDOW + PD0_PAGES * 0x1000;
        for off in (0..pages).step_by(0x1000) {
            if !fb.write(at + off, &[0u8; 4096]) {
                return Err(format!("private page {:#x} not writable", at + off));
            }
        }
        let w64 = |fb: &mut FakeFb, pa: u64, val: u64| fb.write(pa, &val.to_le_bytes());
        w64(fb, at + PD3, pde_vid(to_host(at + PD2)));
        w64(fb, at + PD2, pde_vid(to_host(at + PD1)));
        // PD1 entry 0: the ring's PD0; entries 8.. : the FB window's PD0 pages.
        w64(fb, at + PD1, pde_vid(to_host(at + PD0_RING)));
        w64(fb, at + PD0_RING + 16 + 8, pde_vid(to_host(at + PT_RING)));
        w64(fb, at + PT_RING, pte_vid(to_host(at + GPFIFO)));
        w64(fb, at + PT_RING + 8, pte_vid(to_host(at + SEMAPHORE)));
        for k in 0..PUSHBUF_PAGES {
            w64(
                fb,
                at + PT_RING + 16 + 8 * k,
                pte_vid(to_host(at + PUSHBUF + 0x1000 * k)),
            );
        }
        let first_pd1 = WINDOW_VA >> 29;
        // Behind the FB's PD0 pages the same again for the compressible view.
        let fb_pd0 = len.div_ceil(512 << 20);
        let packed = (compression && 2 * fb_pd0 <= PD0_FB_PAGES).then_some(fb_pd0);
        let views = [(0, pte_vid as fn(u64) -> u64)].into_iter().chain(packed.map(|at| (at, pte_packed as _)));
        for (view, pte) in views {
            for off in (0..len).step_by(2 << 20) {
                let (pd0, slot) = (view + (off >> 29), (off >> 21) & 0xFF);
                if slot == 0 {
                    w64(
                        fb,
                        at + PD1 + 8 * (first_pd1 + pd0),
                        pde_vid(to_host(at + PD0_WINDOW + 0x1000 * pd0)),
                    );
                }
                // The 2 MiB page: the dual PDE's low qword is a PTE.
                w64(fb, at + PD0_WINDOW + 0x1000 * pd0 + 16 * slot, pte(h0 + off));
            }
        }
        fb.flush();

        let device = hm.device();
        let mut vp = sys::NV_VASPACE_ALLOCATION_PARAMETERS {
            flags: VAS_IS_EXTERNALLY_OWNED,
            vaSize: 1 << 40,
            bigPageSize: 64 * 1024,
            ..Default::default()
        };
        let vas = hm
            .alloc_object(
                device,
                sys::FERMI_VASPACE_A,
                as_bytes(&mut vp),
                "devce-vaspace",
            )
            .map_err(|st| format!("device CE FERMI_VASPACE_A: {}", status_name(st)))?;
        let mut sp = [0u8; 32];
        sp[0..8].copy_from_slice(&to_host(at + PD3).to_le_bytes());
        sp[8..12].copy_from_slice(&1u32.to_le_bytes());
        sp[12..16].copy_from_slice(&SETPD_ALL_CHANNELS.to_le_bytes());
        sp[16..20].copy_from_slice(&vas.to_le_bytes());
        sp[24..28].copy_from_slice(&1u32.to_le_bytes());
        let st = hm
            .control_admin(device, v::CMD_DMA_SET_PAGE_DIRECTORY, &mut sp)
            .map_err(|e| format!("device CE DMA_SET_PAGE_DIRECTORY: {e:#}"))?;
        if st != sys::NV_OK {
            let _ = hm.free_object(vas);
            return Err(format!(
                "device CE DMA_SET_PAGE_DIRECTORY: {}",
                status_name(st)
            ));
        }
        let engine_type = v::lookup(v::NV2080_ENGINE_TYPES, "COPY2").unwrap_or(0x0B);
        let mut tp = crate::hostabi::current().tsg_params(vas, engine_type);
        let tsg = match hm.alloc_object(device, sys::KEPLER_CHANNEL_GROUP_A, &mut tp, "devce-tsg") {
            Ok(h) => h,
            Err(st) => {
                let _ = hm.free_object(vas);
                return Err(format!(
                    "device CE KEPLER_CHANNEL_GROUP_A: {}",
                    status_name(st)
                ));
            }
        };
        let mut cp = crate::hostabi::ChannelAllocParams {
            gpFifoOffset: GPFIFO_VA,
            gpFifoEntries: GPFIFO_ENTRIES,
            ..Default::default()
        };
        cp.hUserdMemory[0] = reservation;
        cp.userdOffset[0] = to_host(at + USERD) - h0;
        // A user-level channel: the device's copies are VA-mode, no privileged method.
        let mut channel = Err(NV_ERR_INVALID_ADDRESS);
        for _ in 0..4 {
            channel = hm.alloc_object(tsg, gpfifo_class, as_bytes(&mut cp), "devce-channel");
            if !matches!(channel, Err(NV_ERR_INVALID_ADDRESS)) {
                break;
            }
            fb.flush();
        }
        let channel = match channel {
            Ok(h) => h,
            Err(st) => {
                let _ = hm.free_object(tsg);
                let _ = hm.free_object(vas);
                return Err(format!(
                    "device CE TURING_CHANNEL_GPFIFO_A: {}",
                    status_name(st)
                ));
            }
        };
        let fail = |hm: &mut HostMemory, what: String| {
            let _ = hm.free_object(channel);
            let _ = hm.free_object(tsg);
            let _ = hm.free_object(vas);
            Err(what)
        };
        let mut ce = [0u8; 8];
        ce[0..4].copy_from_slice(&1u32.to_le_bytes());
        ce[4..8].copy_from_slice(&engine_type.to_le_bytes());
        if let Err(st) = hm.alloc_object(channel, copy_class, &mut ce, "devce-ce") {
            return fail(
                hm,
                format!("device CE TURING_DMA_COPY_A: {}", status_name(st)),
            );
        }
        let mut sched = [1u8, 0, 0];
        let st = hm.control(channel, CMD_GPFIFO_SCHEDULE, &mut sched);
        if st != sys::NV_OK {
            return fail(
                hm,
                format!("device CE GPFIFO_SCHEDULE: {}", status_name(st)),
            );
        }
        let mut tok = [0u8; 4];
        let st = hm.control(channel, CMD_GET_WORK_SUBMIT_TOKEN, &mut tok);
        if st != sys::NV_OK {
            return fail(
                hm,
                format!("device CE GET_WORK_SUBMIT_TOKEN: {}", status_name(st)),
            );
        }
        let token = u32::from_le_bytes(tok);
        let doorbell = match hm.map_doorbell() {
            Ok(d) => d,
            Err(e) => return fail(hm, format!("device CE doorbell: {e:#}")),
        };
        fb.write(at + USERD + USERD_GP_GET, &0u32.to_le_bytes());
        fb.write(at + USERD + USERD_GP_PUT, &0u32.to_le_bytes());
        fb.write(at + SEMAPHORE, &0u32.to_le_bytes());
        fb.flush();
        // Without the mapping `wait_done` returns at once, and the clock polls under the lock.
        *running() = hm.map_reservation(at + SEMAPHORE - g0, 0x1000).ok().map(|w| (w, 0));
        let window = Window {
            guest_base: g0,
            len,
            dva: WINDOW_VA,
            packed: packed.map(|at| WINDOW_VA + (at << 29)),
            ram: Arc::new([]),
        };
        let notes = vec![format!(
            "device CE: channel {channel:#x} (TSG {tsg:#x} on COPY2, user level; VA space {vas:#x} rooted in the private pages [{at:#x}, {:#x})): guest FB [{g0:#x}, {:#x}) at device VA {WINDOW_VA:#x} (host VRAM [{h0:#x}, {:#x}), 2 MiB PTEs, kind 0x06); token {token:#x} (host chid {}) [host]",
            at + PRIVATE_AT / 2,
            g0 + len,
            h0 + len,
            token & 0xFFF
        )];
        Ok((
            DeviceCe {
                at,
                at_host,
                window,
                copy_class,
                vas,
                tsg,
                channel,
                token,
                doorbell: Some(doorbell),
                gp_put: 0,
                in_order: in_order(gpfifo_class),
                state: Pushes::default(),
                off: None,
                pushes: 0,
                ops: 0,
                bytes: 0,
            },
            notes,
        ))
    }

    /// Map the guest's RAM, `(host IOVA, bytes)`, once: whole 2 MiB pages, as far as the tables
    /// reach. The rest stays with the CPU.
    pub fn map_ram(&mut self, fb: &mut FakeFb, pieces: &[(u64, u64)]) -> String {
        let first = self.window.len.div_ceil(512 << 20) * if self.window.packed.is_some() { 2 } else { 1 };
        let (ram, slots) = ram_window(pieces, first);
        let to_host = |g: u64| self.at_host + (g - self.at);
        for (slot, iova) in &slots {
            let (pd0, i) = (slot >> 8, slot & 0xFF);
            let table = self.at + PD0_WINDOW + 0x1000 * pd0;
            if i == 0 {
                let e = self.at + PD1 + 8 * ((WINDOW_VA >> 29) + pd0);
                fb.write(e, &pde_vid(to_host(table)).to_le_bytes());
            }
            fb.write(table + 16 * i, &pte_sys(*iova).to_le_bytes());
        }
        fb.flush();
        self.window.ram = ram.into();
        format!("device CE: {} MiB of guest RAM mapped in {} piece(s) [host]", slots.len() * 2, self.window.ram.len())
    }

    /// Free the host objects; the engine refuses every push afterwards.
    pub fn free(&mut self, hm: &mut HostMemory) -> String {
        self.off = Some("freed".into());
        drop(running().take());
        let Some((h, map)) = self.doorbell.take() else {
            return "device CE already freed".into();
        };
        drop(map);
        let mut r = Vec::new();
        for (what, handle) in [
            ("channel", self.channel),
            ("tsg", self.tsg),
            ("vaspace", self.vas),
            ("doorbell", h),
        ] {
            if let Err(st) = hm.free_object(handle) {
                r.push(format!("{what} {handle:#x}: {}", status_name(st)));
            }
        }
        format!(
            "device CE freed after {} push(es), {} op(s), {} MiB, {} ms busy; {}",
            self.pushes,
            self.ops,
            self.bytes >> 20,
            self.state.busy.as_millis(),
            if r.is_empty() {
                "all NV_OK".into()
            } else {
                r.join(", ")
            }
        )
    }

    /// The exit-summary line.
    pub fn summary(&self) -> String {
        format!(
            "device CE: {} push(es), {} op(s), {} MiB moved, {} ms busy{}",
            self.pushes,
            self.ops,
            self.bytes >> 20,
            self.state.busy.as_millis(),
            self.off
                .as_ref()
                .map_or(String::new(), |w| format!("; off: {w}"))
        )
    }
}

impl Engine for DeviceCe {
    fn window(&self) -> Window {
        self.window.clone()
    }

    fn pushes(&mut self) -> &mut Pushes {
        &mut self.state
    }

    fn start(&mut self, fb: &mut FakeFb, seq: u32, ops: &[Op]) -> Result<(), String> {
        if ops.is_empty() || ops.len() > MAX_OPS {
            return Err(format!("{} operations (1..={MAX_OPS})", ops.len()));
        }
        let owed = fb.owes();
        let words = push_words(ops, self.copy_class, SEMAPHORE_VA, seq);
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        if bytes.len() as u64 > PUSHBUF_PAGES * 0x1000 || !fb.post(self.at + PUSHBUF, &bytes) {
            return Err("device CE push does not fit its pushbuffer".into());
        }
        let e0 = (PUSHBUF_VA as u32) & !3;
        let e1 = ((PUSHBUF_VA >> 32) as u32 & 0xFF) | ((words.len() as u32) << 10);
        let idx = u64::from(self.gp_put % GPFIFO_ENTRIES);
        fb.post(self.at + GPFIFO + 8 * idx, &e0.to_le_bytes());
        fb.post(self.at + GPFIFO + 8 * idx + 4, &e1.to_le_bytes());
        self.gp_put = (self.gp_put + 1) % GPFIFO_ENTRIES;
        if self.in_order {
            fb.order(true);
        }
        fb.post(self.at + USERD + USERD_GP_PUT, &self.gp_put.to_le_bytes());
        if self.in_order {
            fb.order(owed);
        } else {
            fb.flush();
        }
        let Some((_, map)) = self.doorbell.as_ref() else {
            return Err("device CE freed".into());
        };
        if let Some((_, watched)) = running().as_mut() {
            *watched = seq;
        }
        map.write_u32(DOORBELL_OFFSET, self.token);
        self.pushes += 1;
        self.ops += ops.len() as u64;
        let bytes = ops
            .iter()
            .map(|o| match *o {
                Op::Copy { len, .. } => len,
                Op::Fill {
                    elements, remap, ..
                } => {
                    elements
                        * ((((remap.components >> 16) & 3) + 1)
                            * (((remap.components >> 24) & 3) + 1)) as u64
                }
            })
            .sum::<u64>();
        self.bytes += bytes;
        crate::flight::note("ce submit", bytes, self.pushes);
        Ok(())
    }

    fn finished(&mut self, fb: &mut FakeFb, seq: u32) -> bool {
        let mut sem = [0u8; 4];
        fb.read(self.at + SEMAPHORE, &mut sem);
        let done = u32::from_le_bytes(sem) == seq;
        if done {
            crate::flight::note("ce done", seq.into(), 0);
        }
        done
    }

    fn stuck(&mut self, fb: &mut FakeFb, seq: u32) -> String {
        let mut get = [0u8; 4];
        fb.read(self.at + USERD + USERD_GP_GET, &mut get);
        format!(
            "push {seq} not done in {} s (GPGet {} GPPut {}, host chid {}); the software CE stays on the CPU",
            TIMEOUT.as_secs(),
            u32::from_le_bytes(get),
            self.gp_put,
            self.token & 0xFFF
        )
    }

    fn off(&self) -> Option<String> {
        self.off.clone()
    }

    fn turn_off(&mut self, why: String) {
        self.off = Some(why);
    }

    fn inline(&self, bytes: u64) -> Duration {
        if bytes <= INLINE_BYTES { INLINE } else { Duration::ZERO }
    }
}

impl DeviceCe {
    /// The host VRAM address of the private pages (for the notes).
    pub fn private_host(&self) -> u64 {
        self.at_host
    }
}

/// Where the RAM `pieces` go behind the FB's `first` PD0 pages: the window's pieces, and every
/// 2 MiB page as `(slot from the window's start, IOVA)`.
fn ram_window(pieces: &[(u64, u64)], first: u64) -> (Vec<Ram>, Vec<(u64, u64)>) {
    let (mut ram, mut slots) = (Vec::new(), Vec::new());
    let mut slot = first * 256;
    for &(iova, len) in pieces {
        let at = iova.next_multiple_of(HUGE);
        let end = (iova + len) & !(HUGE - 1);
        let n = (end.saturating_sub(at) / HUGE).min(PD0_PAGES * 256 - slot);
        if n > 0 {
            ram.push(Ram { iova: at, len: n * HUGE, dva: WINDOW_VA + slot * HUGE });
            slots.extend((0..n).map(|i| (slot + i, at + i * HUGE)));
            slot += n;
        }
    }
    (ram, slots)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The wait outside the device lock ends with the push, with other work, or after `LOOK`.
    #[test]
    fn the_wait_for_a_push_ends_three_ways() {
        let calls = std::cell::Cell::new(0);
        let third = || calls.replace(calls.get() + 1) == 2;
        wait_for(|| false, third);
        assert_eq!(calls.replace(0), 3);
        wait_for(third, || false);
        assert_eq!(calls.get(), 3);
        let t = Instant::now();
        wait_for(|| false, || false);
        assert!(t.elapsed() >= LOOK);
        // No device CE: nothing to wait for.
        wait_done(|| panic!("asked although nothing runs"));
    }

    fn window(ram: &[Ram]) -> Window {
        Window { guest_base: 0, len: 96 << 20, dva: WINDOW_VA, packed: None, ram: ram.into() }
    }

    /// The compressible view is the same memory at another device VA, by PTEs like the host's own:
    /// kind 0x09 and the comptag line of the page itself.
    #[test]
    fn the_compressible_view_maps_the_same_memory() {
        let w = Window { packed: Some(WINDOW_VA + (512 << 20)), ..window(&[]) };
        assert_eq!(w.view(false), w);
        assert_eq!(w.view(true).dva(0x20_0000, 64), Some(WINDOW_VA + (512 << 20) + 0x20_0000));
        assert_eq!(w.view(true).dva(96 << 20, 1), None, "the same end");
        assert_eq!(window(&[]).view(true), window(&[]), "no compression, one view");
        let (pa, pte) = (0x1_4a60_0000u64, pte_packed(0x1_4a60_0000));
        assert_eq!((pte & 0xFF, pte >> 56), (1, 0x09));
        assert_eq!((pte >> 8 & 0xF_FFFF_FFFF >> 8) << 12, pa);
        assert_eq!((pte >> 36 & 0xF_FFFF) as u32, crate::compslice::comptag_line(pa));
    }

    fn remap() -> Remap {
        // One 4-byte component, the constant A (the Windows scrubber's fill).
        Remap {
            const_a: 0xAABB_CCDD,
            const_b: 0,
            components: 0x0003_0004,
        }
    }

    /// Condition 1 of the review: the window maps only the guest's usable FB; a piece that
    /// crosses its edge (into the carve-out) or lies beyond it, or a piece of guest RAM, is
    /// refused before anything reaches the host.
    #[test]
    fn a_piece_crossing_the_window_edge_is_refused() {
        let fb = FakeFb::new(128 << 20);
        let (w, iova) = (window(&[]), |a: u64, _: u64| Some(a));
        let edge = w.guest_base + w.len;
        assert!(w.dva(edge - 0x1000, 0x1000).is_some());
        assert_eq!(w.dva(edge - 0x1000, 0x2000), None, "crosses the edge");
        assert_eq!(w.dva(edge, 0x1000), None, "beyond it");
        let crossing = [(Target::Fb(edge - 0x10000), 0x20000usize)];
        let e = plan_fill(&w, &fb, &iova, &crossing, 4, remap()).unwrap_err();
        assert!(e.contains("outside the device CE window"), "{e}");
        let inside = [(Target::Fb(0x10000), 0x10000usize)];
        assert!(plan_copy(&w, &w, &fb, &iova, &crossing, &[(Target::Fb(0x10000), 0x20000)], false).is_err());
        assert!(plan_copy(&w, &w, &fb, &iova, &inside, &[(Target::Sys(0x4000_0000), 0x10000)], false).is_err());
        assert!(plan_fill(&w, &fb, &iova, &[(Target::Sys(0x4000_0000), 0x10000)], 4, remap()).is_err());
    }

    /// The RAM lies behind the FB: whole 2 MiB pages of each piece, a page table for each 512 MiB,
    /// and no more than the tables hold.
    #[test]
    fn guest_ram_is_mapped_in_whole_large_pages() {
        let gib = 1u64 << 30;
        let (ram, slots) = ram_window(&[(0x7FFF_8000_0000, gib), (0x1000, 6 << 20), (0x5000, 0x1000)], 10);
        assert_eq!(ram[0], Ram { iova: 0x7FFF_8000_0000, len: gib, dva: WINDOW_VA + 5 * gib });
        assert_eq!(ram[1], Ram { iova: HUGE, len: 2 * HUGE, dva: WINDOW_VA + 6 * gib });
        assert_eq!(ram.len(), 2);
        assert_eq!((slots.len(), slots[0]), (512 + 2, (2560, 0x7FFF_8000_0000)));
        let (ram, slots) = ram_window(&[(0, 64 * gib)], 16);
        assert_eq!((ram[0].len, slots.last().unwrap().0), (16 * gib, PD0_PAGES * 256 - 1));
        assert_eq!(pte_sys(0x7FFF_8000_0000), 6 << 56 | 0x7_FFF8_0000 << 8 | 1 << 3 | 2 << 1 | 1);
    }

    /// Guest RAM goes through the host's address for it, and only where the window has it.
    #[test]
    fn a_copy_between_ram_and_vram_uses_the_hosts_addresses() {
        let fb = FakeFb::new(128 << 20);
        let w = window(&[Ram { iova: 0x7000_0000_0000, len: 4 << 20, dva: 0x9_0000_0000 }]);
        let iova = |a: u64, _: u64| Some(0x7000_0000_0000 + a);
        let ram = [(Target::Sys(0x3000), 0x1000usize), (Target::Sys(0x4000), 0x1000), (Target::Sys(0x8000), 0x2000)];
        let vram = [(Target::Fb(0x10_0000), 0x4000usize)];
        let ops = plan_copy(&w, &w, &fb, &iova, &vram, &ram, false).unwrap();
        let at = WINDOW_VA + 0x10_0000;
        assert_eq!(
            ops,
            [
                Op::Copy { src: at, dst: 0x9_0000_3000, len: 0x2000, pipelined: false },
                Op::Copy { src: at + 0x2000, dst: 0x9_0000_8000, len: 0x2000, pipelined: true },
            ]
        );
        assert!(plan_copy(&w, &w, &fb, &iova, &[(Target::Sys((4 << 20) - 0x1000), 0x4000)], &vram, false).is_err(), "over the end");
        assert!(plan_copy(&w, &w, &fb, &|_, _| None, &ram, &vram, false).is_err(), "not registered");
    }

    /// Pieces are merged where contiguous, a copy is split where either side breaks, a fill
    /// counts elements, and a run that splits an element stays on the CPU.
    #[test]
    fn plans_merge_split_and_count() {
        let fb = FakeFb::new(128 << 20);
        let (w, iova) = (window(&[]), |a: u64, _: u64| Some(a));
        let dst: Vec<(Target, usize)> = (0..16)
            .map(|k| (Target::Fb(0x100_0000 + 0x1000 * k), 0x1000))
            .collect();
        let ops = plan_fill(&w, &fb, &iova, &dst, 4, remap()).unwrap();
        assert_eq!(
            ops,
            vec![Op::Fill {
                dst: WINDOW_VA + 0x100_0000,
                elements: 0x4000,
                remap: remap()
            }]
        );
        let src = [
            (Target::Fb(0x200_0000), 0x3000usize),
            (Target::Fb(0x300_0000), 0x1000),
        ];
        let dst = [
            (Target::Fb(0x400_0000), 0x1000usize),
            (Target::Fb(0x500_0000), 0x3000),
        ];
        assert_eq!(
            plan_copy(&w, &w, &fb, &iova, &src, &dst, false).unwrap(),
            vec![
                Op::Copy {
                    src: WINDOW_VA + 0x200_0000,
                    dst: WINDOW_VA + 0x400_0000,
                    len: 0x1000,
                    pipelined: false
                },
                Op::Copy {
                    src: WINDOW_VA + 0x200_1000,
                    dst: WINDOW_VA + 0x500_0000,
                    len: 0x2000,
                    pipelined: true
                },
                Op::Copy {
                    src: WINDOW_VA + 0x300_0000,
                    dst: WINDOW_VA + 0x500_2000,
                    len: 0x1000,
                    pipelined: true
                },
            ]
        );
        assert!(plan_fill(&w, &fb, &iova, &[(Target::Fb(0), 0x1000)], 3, remap()).is_err());
    }

    /// Only what stands between the first and the last operation and says so runs beside the one
    /// before it. A copy that overlaps itself runs in order. What goes on where the last copy
    /// ends becomes part of it, a copy that waits for the ones before it does not.
    #[test]
    fn pipelined_copies_and_the_last_that_waits() {
        let copy = |at: u64, len: u64, pipelined: bool| Op::Copy { src: at, dst: 0x9_0000_0000 + at, len, pipelined };
        let mut ops = Vec::new();
        for op in [copy(0, 0x1000, true), copy(0x1000, 0x1000, true), copy(0x3000, 0x1000, true), copy(0x4000, 0x1000, false), copy(0x8000, 0x1000, true)] {
            append(&mut ops, op);
        }
        assert_eq!(ops, [copy(0, 0x2000, true), copy(0x3000, 0x1000, true), copy(0x4000, 0x1000, false), copy(0x8000, 0x1000, true)]);
        let p = push_words(&ops, 0xC5B5, SEMAPHORE_VA, 7);
        let after = |m: u32| p.windows(2).filter(|w| w[0] == m).map(|w| w[1]).collect::<Vec<_>>();
        assert_eq!(after(hdr(LAUNCH_DMA, 1)), [0x182, 0x181, 0x182, 0x182 | LAUNCH_FLUSH | LAUNCH_SEM_ONE_WORD]);
        assert_eq!(after(hdr(PITCH_IN, 4)), [0x2000, 0x1000], "only where the length changes");

        let fb = FakeFb::new(128 << 20);
        let (w, iova) = (window(&[]), |a: u64, _: u64| Some(a));
        let apart = [(Target::Fb(0x200_0000), 0x1000usize), (Target::Fb(0x210_0000), 0x1000)];
        let onto_itself = [(Target::Fb(0x210_0000), 0x2000usize)];
        let ops = plan_copy(&w, &w, &fb, &iova, &apart, &onto_itself, true).unwrap();
        assert!(ops.len() == 2 && ops.iter().all(|o| matches!(o, Op::Copy { pipelined: false, .. })), "{ops:?}");
    }

    /// The push: SET_OBJECT, per operation offsets, pitch/line and (fill) the remap, and
    /// only the last launch releases the semaphore after a flush.
    #[test]
    fn the_push_encodes_the_operations() {
        let ops = [
            Op::Copy {
                src: 0x1_0000_1000,
                dst: 0x1_0000_2000,
                len: 0x1000,
                pipelined: true,
            },
            Op::Fill {
                dst: 0x1_0000_3000,
                elements: 16,
                remap: remap(),
            },
        ];
        let p = push_words(&ops, 0xC5B5, SEMAPHORE_VA, 7);
        assert_eq!(&p[..2], &[hdr(0, 1), 0xC5B5]);
        assert_eq!(&p[2..7], &[hdr(OFFSET_IN_UPPER, 4), 1, 0x1000, 1, 0x2000]);
        assert_eq!(&p[7..12], &[hdr(PITCH_IN, 4), 0x1000, 0x1000, 0x1000, 1]);
        assert_eq!(&p[12..14], &[hdr(LAUNCH_DMA, 1), 0x182]);
        let launches: Vec<u32> = p
            .windows(2)
            .filter(|w| w[0] == hdr(LAUNCH_DMA, 1))
            .map(|w| w[1])
            .collect();
        assert_eq!(
            launches,
            vec![
                0x182,
                0x182 | LAUNCH_REMAP | LAUNCH_FLUSH | LAUNCH_SEM_ONE_WORD
            ]
        );
        let sem = p
            .windows(4)
            .find(|w| w[0] == hdr(SET_SEMAPHORE_A, 3))
            .unwrap();
        assert_eq!(sem, &[hdr(SET_SEMAPHORE_A, 3), 0, SEMAPHORE_VA as u32, 7]);
        // The software CE's own decoder reads the same launch fields.
        let v = launches[1];
        assert_eq!(
            (v & 3, (v >> 3) & 3, (v >> 10) & 1, (v >> 12) & 3),
            (2, 1, 1, 0)
        );
        assert!(MAX_OPS * 16 * 4 <= (PUSHBUF_PAGES * 0x1000) as usize);
    }
}
