// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! Whole VRAM pages read into the device's own RAM by a host copy engine
//! (llm/design/vfio/bar1-pool.md §19).
//!
//! The CPU reads VRAM through BAR1 at about 55 MB/s: 76 µs for one page. Before a doorbell
//! the device compares every replica page the rung channel sees with what it last saw
//! (bar1pool.rs `merge_to_home`), and a Windows guest under 3DMark has dozens of them. This
//! engine copies them all in one push and the CPU compares in RAM.
//!
//! The channel is the device's own: a COPY TSG on its host client, not privileged, physical
//! mode denied, on a VA space the host RM manages. That VA space maps the VM's own VRAM slice
//! and one buffer of the device's RAM, which holds the ring, the pushbuffer, the semaphore
//! and the pages read. No guest method and no guest address reaches it; the push
//! only ever copies from the slice into that buffer.
//!
//! A read waits at most as long as the CPU would have needed for the same pages. After that
//! the caller reads them itself, and the engine refuses new reads until the late push is
//! done. A push not done in [`TIMEOUT`] switches the engine off for good.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nvrm_abi::nvgpu::nvos46_flags;
use nvrm_abi::sys;
use nvrm_client::mem::CpuMap;

use crate::devce::{hdr, status_name};
use crate::hostmem::{DevicePage, HostMemory, HostUserd};
use crate::ver::common as v;

/// A reader as the FB store holds it (shared with the mirror, which frees it).
pub type SharedReader = Arc<Mutex<dyn PageReader + Send>>;

const PAGE: u64 = 4096;
/// The most pages of one [`PageReader::read`]: the size of the engine's buffer.
pub const MAX_PAGES: usize = 512;
/// What the CPU needs for one page through BAR1; the longest wait for a push follows it.
pub const CPU_PAGE: Duration = Duration::from_micros(76);
/// The shortest limit of a wait: another channel of the same engine may run first.
const MIN_WAIT: Duration = Duration::from_micros(500);
/// A push not done in this time switches the engine off (a fault or a hang of its channel).
pub const TIMEOUT: Duration = Duration::from_secs(2);

/// Reads whole VRAM pages into RAM ([`CopyReader`]; a double in the tests).
pub trait PageReader {
    /// Read the 4 KiB pages at the FB addresses `pas` (at most [`MAX_PAGES`]) and give each to
    /// `seen` with its index. `false`: nothing was read and the caller reads them itself.
    fn read(&mut self, pas: &[u64], seen: &mut dyn FnMut(usize, &[u8])) -> bool;
}

// The buffer's pages.
const GPFIFO: u64 = 0;
const SEMAPHORE: u64 = PAGE;
const PUSHBUF: u64 = 2 * PAGE;
const PUSHBUF_LEN: u64 = 8 * PAGE;
const STAGE: u64 = PUSHBUF + PUSHBUF_LEN;
const BUFFER: u64 = STAGE + MAX_PAGES as u64 * PAGE;
const GPFIFO_ENTRIES: u32 = 512;
const USERD_GP_GET: u64 = 0x88;
const USERD_GP_PUT: u64 = 0x8C;

/// Where the VA space maps the buffer and the VRAM slice: above the range the host RM keeps
/// for itself (512 MiB at 4 GiB, `SPLIT_VAS_SERVER_RM_MANAGED_VA_START`).
const BUFFER_VA: u64 = 2 << 32;
const VRAM_VA: u64 = 16 << 32;

// clc5b5.h (TURING_DMA_COPY_A).
const SET_SEMAPHORE_A: u32 = 0x240;
const LAUNCH_DMA: u32 = 0x300;
const OFFSET_IN_UPPER: u32 = 0x400;
const PITCH_IN: u32 = 0x410;
const LAUNCH_PIPELINED: u32 = 1;
const LAUNCH_NON_PIPELINED: u32 = 2;
const LAUNCH_FLUSH: u32 = 1 << 2;
const LAUNCH_SEM_ONE_WORD: u32 = 1 << 3;
const LAUNCH_PITCH: u32 = 3 << 7;

const CMD_GPFIFO_SCHEDULE: u32 = 0xA06F_0103;
const CMD_GET_WORK_SUBMIT_TOKEN: u32 = 0xC36F_0108;
const DOORBELL_OFFSET: usize = 0x90;
/// `NVOS04_FLAGS_CHANNEL_DENY_PHYSICAL_MODE_CE` (nvos.h, bit 7).
const DENY_PHYSICAL_MODE_CE: u32 = 1 << 7;

/// The push that copies the pages at the device VAs `src` one after the other to `dst` and
/// then writes `seq` to `sem`. Neighbouring pages go in one operation. Only the last
/// operation waits for the ones before it, and it flushes them to RAM before the semaphore.
fn push_words(copy_class: u32, src: &[u64], dst: u64, sem: u64, seq: u32) -> Vec<u32> {
    let mut runs: Vec<(u64, u64, u32)> = Vec::new();
    for (i, &s) in src.iter().enumerate() {
        match runs.last_mut() {
            Some((from, _, n)) if *from + u64::from(*n) == s => *n += PAGE as u32,
            _ => runs.push((s, dst + i as u64 * PAGE, PAGE as u32)),
        }
    }
    let mut p = vec![hdr(0, 1), copy_class];
    p.extend([hdr(SET_SEMAPHORE_A, 3), (sem >> 32) as u32, sem as u32, seq]);
    let mut len_set = 0;
    for (i, &(from, to, len)) in runs.iter().enumerate() {
        if len != len_set {
            p.extend([hdr(PITCH_IN, 4), len, len, len, 1]);
            len_set = len;
        }
        p.extend([
            hdr(OFFSET_IN_UPPER, 4),
            (from >> 32) as u32,
            from as u32,
            (to >> 32) as u32,
            to as u32,
        ]);
        let how = if i + 1 == runs.len() {
            LAUNCH_NON_PIPELINED | LAUNCH_FLUSH | LAUNCH_SEM_ONE_WORD
        } else {
            LAUNCH_PIPELINED
        };
        p.extend([hdr(LAUNCH_DMA, 1), LAUNCH_PITCH | how]);
    }
    p
}

/// The most words of a push: every page a run of its own, one length for all of them.
const MAX_PUSH_WORDS: usize = 2 + 4 + 5 + 7 * MAX_PAGES;
const _: () = assert!((MAX_PUSH_WORDS + 5 * MAX_PAGES) * 4 <= PUSHBUF_LEN as usize);

/// The device's own copy engine for reads.
pub struct CopyReader {
    /// The VM's slice: FB `[base, base + len)` at [`VRAM_VA`].
    base: u64,
    len: u64,
    copy_class: u32,
    /// Host objects, in the order they were made.
    objects: Vec<(&'static str, u32)>,
    buffer: Option<DevicePage>,
    userd: Option<HostUserd>,
    doorbell: Option<CpuMap>,
    token: u32,
    gp_put: u32,
    seq: u32,
    /// The push that is still running after its wait ran out.
    late: Option<Instant>,
    off: Option<String>,
    reads: u64,
    pages: u64,
    busy_us: u64,
    max_us: u64,
    waits_out: u64,
    refused: u64,
}

// SAFETY: the doorbell mapping is an MMIO pointer only used under the Mutex this engine lives
// in; nothing about it is tied to the creating thread.
unsafe impl Send for CopyReader {}

fn as_bytes<T>(p: &mut T) -> &mut [u8] {
    // SAFETY: plain-data RM parameter structs viewed as bytes for the raw escape.
    unsafe { std::slice::from_raw_parts_mut(p as *mut T as *mut u8, std::mem::size_of::<T>()) }
}

impl CopyReader {
    /// Build the engine over the VM's VRAM slice: the RM memory object `slice`, whose offset
    /// 0 is the FB address `base`, `len` bytes. Returns it with its line for the log.
    pub fn new(
        hm: &mut HostMemory,
        slice: u32,
        (base, len): (u64, u64),
        gpfifo_class: u32,
        copy_class: u32,
    ) -> Result<(Self, String), String> {
        let mut r = CopyReader {
            base,
            len,
            copy_class,
            objects: Vec::new(),
            buffer: None,
            userd: None,
            doorbell: None,
            token: 0,
            gp_put: 0,
            seq: 0,
            late: None,
            off: None,
            reads: 0,
            pages: 0,
            busy_us: 0,
            max_us: 0,
            waits_out: 0,
            refused: 0,
        };
        match r.build(hm, slice, gpfifo_class) {
            Ok(line) => Ok((r, line)),
            Err(e) => {
                let freed = r.free(hm);
                Err(format!("{e}; {freed}"))
            }
        }
    }

    fn build(&mut self, hm: &mut HostMemory, slice: u32, gpfifo_class: u32) -> Result<String, String> {
        const HUGE: u64 = 2 << 20;
        if self.len == 0 || self.len % HUGE != 0 {
            return Err(format!("a slice of {:#x} bytes is no multiple of 2 MiB", self.len));
        }
        let failed = |what: &str, st: u32| format!("{what}: {}", status_name(st));
        let device = hm.device();
        let (buf_obj, buffer) = hm
            .device_pages_object("pageread-buffer", BUFFER as usize)
            .map_err(|e| format!("buffer: {e:#}"))?;
        self.objects.push(("buffer", buf_obj));
        self.buffer = Some(buffer);
        let mut vp = sys::NV_VASPACE_ALLOCATION_PARAMETERS::default();
        let vas = hm
            .alloc_object(device, sys::FERMI_VASPACE_A, as_bytes(&mut vp), "pageread-vaspace")
            .map_err(|st| failed("FERMI_VASPACE_A", st))?;
        self.objects.push(("vaspace", vas));
        for (what, mem, va, len, page, flag, snoop) in [
            ("buffer map", buf_obj, BUFFER_VA, BUFFER, PAGE, nvos46_flags::PAGE_SIZE_4KB, true),
            ("VRAM map", slice, VRAM_VA, self.len, HUGE, nvos46_flags::PAGE_SIZE_HUGE, false),
        ] {
            let virt = hm
                .alloc_virtual_fixed(vas, va, len, Some(page), false)
                .map_err(|st| failed(what, st))?;
            self.objects.push((what, virt));
            let st = hm.map_dma_fixed(virt, mem, 0, len, va, flag, snoop, None, false, false);
            if st != sys::NV_OK {
                return Err(failed(what, st));
            }
        }
        // The engine type the fewest mirrored channels use.
        let engine = v::lookup(v::NV2080_ENGINE_TYPES, "COPY4").unwrap_or(0x0D);
        let mut tp = crate::hostabi::current().tsg_params(vas, engine);
        let tsg = hm
            .alloc_object(device, sys::KEPLER_CHANNEL_GROUP_A, &mut tp, "pageread-tsg")
            .map_err(|st| failed("KEPLER_CHANNEL_GROUP_A", st))?;
        self.objects.push(("tsg", tsg));
        let mut cp = crate::hostabi::ChannelAllocParams {
            gpFifoOffset: BUFFER_VA + GPFIFO,
            gpFifoEntries: GPFIFO_ENTRIES,
            flags: DENY_PHYSICAL_MODE_CE,
            ..Default::default()
        };
        // In video memory: the RM refuses a channel whose USERD is in this buffer.
        let userd = hm.alloc_host_userd(gpfifo_class).map_err(|st| failed("USERD", st))?;
        userd.write_u32(USERD_GP_GET, 0);
        userd.write_u32(USERD_GP_PUT, 0);
        userd.flush();
        cp.hUserdMemory[0] = userd.handle();
        self.userd = Some(userd);
        let channel = hm
            .alloc_object(tsg, gpfifo_class, as_bytes(&mut cp), "pageread-channel")
            .map_err(|st| failed("channel", st))?;
        self.objects.push(("channel", channel));
        let mut ce = [0u8; 8];
        ce[0..4].copy_from_slice(&1u32.to_le_bytes());
        ce[4..8].copy_from_slice(&engine.to_le_bytes());
        hm.alloc_object(channel, self.copy_class, &mut ce, "pageread-ce")
            .map_err(|st| failed("copy engine", st))?;
        let mut sched = [1u8, 0, 0];
        let st = hm.control(channel, CMD_GPFIFO_SCHEDULE, &mut sched);
        if st != sys::NV_OK {
            return Err(failed("GPFIFO_SCHEDULE", st));
        }
        let mut tok = [0u8; 4];
        let st = hm.control(channel, CMD_GET_WORK_SUBMIT_TOKEN, &mut tok);
        if st != sys::NV_OK {
            return Err(failed("GET_WORK_SUBMIT_TOKEN", st));
        }
        self.token = u32::from_le_bytes(tok);
        let (h, map) = hm.map_doorbell().map_err(|e| format!("doorbell: {e:#}"))?;
        self.objects.push(("doorbell", h));
        self.doorbell = Some(map);
        Ok(format!(
            "page reader: channel {channel:#x} (TSG {tsg:#x} on COPY4, user level, no physical mode; VA space {vas:#x}): FB [{:#x}, {:#x}) and {} KiB of the device's RAM mapped, nothing else; token {:#x} (host chid {}) [host]",
            self.base,
            self.base + self.len,
            BUFFER >> 10,
            self.token,
            self.token & 0xFFF
        ))
    }

    /// Free the host objects; the engine refuses every read afterwards.
    pub fn free(&mut self, hm: &mut HostMemory) -> String {
        if self.off.is_none() {
            self.off = Some("freed".into());
        }
        self.doorbell = None;
        let mut refused = Vec::new();
        while let Some((what, h)) = self.objects.pop() {
            if let Err(st) = hm.free_object(h) {
                refused.push(format!("{what} {h:#x}: {}", status_name(st)));
            }
        }
        if let Some(Err(st)) = self.userd.take().map(|u| hm.free_host_userd(u)) {
            refused.push(format!("USERD: {}", status_name(st)));
        }
        // The channel is gone (or the RM still holds the pages by their page array).
        self.buffer = None;
        format!(
            "page reader freed; {}",
            if refused.is_empty() { "all NV_OK".into() } else { refused.join(", ") }
        )
    }

    /// The exit-summary line.
    pub fn summary(&self) -> String {
        format!(
            "page reader: {} read(s) of {} page(s) in {} ms (max {} us), {} wait(s) ran out, {} read(s) refused{}",
            self.reads,
            self.pages,
            self.busy_us / 1000,
            self.max_us,
            self.waits_out,
            self.refused,
            self.off.as_ref().map_or(String::new(), |w| format!("; off: {w}"))
        )
    }

    /// Whether a push may start: none is running. A late one that is still not done after
    /// [`TIMEOUT`] switches the engine off.
    fn idle(&mut self) -> bool {
        if self.off.is_some() {
            return false;
        }
        let (Some(since), Some(b)) = (self.late, self.buffer.as_ref()) else {
            return true;
        };
        if b.read_u32(SEMAPHORE) == self.seq {
            self.late = None;
            return true;
        }
        if since.elapsed() >= TIMEOUT {
            let why = format!(
                "push {} not done in {} s (GPGet {} GPPut {}, host chid {}); the CPU reads the pages",
                self.seq,
                TIMEOUT.as_secs(),
                self.userd.as_ref().map_or(0, |u| u.read_u32(USERD_GP_GET)),
                self.gp_put,
                self.token & 0xFFF
            );
            crate::guest_log!("ERROR: page reader off: {why}");
            self.off = Some(why);
        }
        false
    }

    /// The device VAs of the pages `pas`; `None` when one is not in the slice.
    fn sources(&self, pas: &[u64]) -> Option<Vec<u64>> {
        pas.iter()
            .map(|&pa| {
                let off = pa.checked_sub(self.base)?;
                (off % PAGE == 0 && off < self.len).then(|| VRAM_VA + off)
            })
            .collect()
    }
}

impl PageReader for CopyReader {
    fn read(&mut self, pas: &[u64], seen: &mut dyn FnMut(usize, &[u8])) -> bool {
        if pas.is_empty() || pas.len() > MAX_PAGES || !self.idle() {
            self.refused += 1;
            return false;
        }
        let Some(src) = self.sources(pas) else {
            self.refused += 1;
            return false;
        };
        let (Some(b), Some(userd), Some(doorbell)) =
            (self.buffer.as_ref(), self.userd.as_ref(), self.doorbell.as_ref())
        else {
            return false;
        };
        let t0 = Instant::now();
        self.seq = self.seq.wrapping_add(1).max(1);
        let words = push_words(self.copy_class, &src, BUFFER_VA + STAGE, BUFFER_VA + SEMAPHORE, self.seq);
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        b.write(PUSHBUF, &bytes);
        let va = BUFFER_VA + PUSHBUF;
        let entry = va | (words.len() as u64) << 42;
        b.write(GPFIFO + 8 * u64::from(self.gp_put), &entry.to_le_bytes());
        self.gp_put = (self.gp_put + 1) % GPFIFO_ENTRIES;
        // Ring and push are in RAM before the new put, and that on the card before the
        // doorbell.
        std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
        userd.write_u32(USERD_GP_PUT, self.gp_put);
        userd.flush();
        doorbell.write_u32(DOORBELL_OFFSET, self.token);
        let limit = (CPU_PAGE * pas.len() as u32).max(MIN_WAIT);
        while b.read_u32(SEMAPHORE) != self.seq {
            if t0.elapsed() >= limit {
                self.waits_out += 1;
                self.late = Some(t0);
                return false;
            }
            std::hint::spin_loop();
        }
        for i in 0..pas.len() {
            seen(i, b.bytes(STAGE + i as u64 * PAGE, PAGE as usize));
        }
        let us = t0.elapsed().as_micros() as u64;
        self.reads += 1;
        self.pages += pas.len() as u64;
        self.busy_us += us;
        self.max_us = self.max_us.max(us);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Decode a push: `(from, to, len, launch)` per launch, and the semaphore.
    #[allow(clippy::type_complexity)]
    fn decode(words: &[u32]) -> (Vec<(u64, u64, u32, u32)>, (u64, u32)) {
        let mut m = std::collections::HashMap::new();
        let (mut ops, mut i) = (Vec::new(), 0);
        while i < words.len() {
            let (n, first) = ((words[i] >> 16) & 0x1FFF, (words[i] & 0xFFF) << 2);
            for k in 0..n {
                m.insert(first + 4 * k, words[i + 1 + k as usize]);
            }
            i += 1 + n as usize;
            if first == LAUNCH_DMA {
                let at = |a: u32| u64::from(m[&a]) << 32 | u64::from(m[&(a + 4)]);
                ops.push((at(0x400), at(0x408), m[&0x418], m[&LAUNCH_DMA]));
            }
        }
        (ops, (u64::from(m[&0x240]) << 32 | u64::from(m[&0x244]), m[&0x248]))
    }

    #[test]
    fn a_push_joins_neighbours_and_only_its_end_waits_and_signals() {
        let a = 0x3_0000_0000;
        let w = push_words(0xC5B5, &[a, a + PAGE, a + 8 * PAGE, a + 4 * PAGE], 0x1_0000_0000, 0x1_2345_6000, 7);
        let (ops, sem) = decode(&w);
        assert_eq!(sem, (0x1_2345_6000, 7));
        let end = LAUNCH_PITCH | LAUNCH_NON_PIPELINED | LAUNCH_FLUSH | LAUNCH_SEM_ONE_WORD;
        assert_eq!(
            ops,
            vec![
                (a, 0x1_0000_0000, 2 * PAGE as u32, LAUNCH_PITCH | LAUNCH_PIPELINED),
                (a + 8 * PAGE, 0x1_0000_2000, PAGE as u32, LAUNCH_PITCH | LAUNCH_PIPELINED),
                (a + 4 * PAGE, 0x1_0000_3000, PAGE as u32, end),
            ]
        );
    }

    #[test]
    fn the_longest_push_fits_its_buffer() {
        // Runs of one and of two pages in turn: every operation sets its length again.
        let mut src = Vec::new();
        let mut at = 0;
        while src.len() < MAX_PAGES {
            src.push(at);
            if src.len() % 3 == 2 {
                at += PAGE;
                src.push(at);
            }
            at += 16 * PAGE;
        }
        src.truncate(MAX_PAGES);
        for s in [src, (0..MAX_PAGES as u64).map(|i| i * 2 * PAGE).collect::<Vec<_>>()] {
            let w = push_words(0xC5B5, &s, 0, 0, 1);
            assert!(w.len() * 4 <= PUSHBUF_LEN as usize, "{} words", w.len());
        }
    }
}
