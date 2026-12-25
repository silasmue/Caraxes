// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! Host memory the device process holds for its VM (E5b part 1,
//! docs/caraxes/memory-model.md): the fixed-address VRAM reservation (decision D11,
//! docs/caraxes/host-facts.md §3) and guest RAM registered as OS descriptors in 1 GiB
//! chunks, whose IOVAs form the guest DMA table (D13, docs/caraxes/sysmem-iova.md §4).
//!
//! Its own host RM client, next to the forwarding client of `hostrm.rs`, in the same
//! process (D10: one device process per VM, which the host's `nvidia-smi` shows as the
//! owner of the reservation, P6). Everything is freed by [`HostMemory::shutdown`], which
//! the device calls when the client disconnects and the signal thread calls on
//! SIGTERM/SIGINT/SIGHUP; if the process dies anyway, closing `/dev/nvidiactl` frees the
//! client with every object under it and unpins the pages.
//!
//! RM escapes plus a private read-only usermode timer lease for host execution;
//! no physical mapping is offered to the guest. The one privileged
//! control, `GET_SURFACE_PHYS_ATTR`, runs inside [`Privilege::with_admin`].

use std::os::fd::AsRawFd;
use std::time::Instant;

use anyhow::{bail, Context, Result};
use nvrm_abi::nvgpu::{nvos02_flags, nvos32_attr, nvos33_flags, Nvos02WithFd, Nvos33WithFd};
use nvrm_abi::{sys, NvDevice};
use nvrm_client::mem::CpuMap;
use nvrm_client::RmClient;

use crate::dmamap::DmaRange;
use crate::limits::host_call;
use crate::privilege::Privilege;
use crate::ver::common as v;

/// `NV_ESC_RM_GET_EVENT_DATA` (kernel-open/common/inc/nv_escape.h): drain the OS-event
/// records queued on an event ctl fd (`NVOS41_PARAMETERS`).
const NV_ESC_RM_GET_EVENT_DATA: u32 = 0x52;

/// A CPU window onto part of the VRAM reservation, mapped through the host's BAR1
/// (E5b part 2, docs/caraxes/execution.md): `RM_MAP_MEMORY` of the reservation on a
/// fresh `/dev/nvidia0` fd registered to the client, then `mmap` of that fd
/// (host-exec.rs `map_window`; nvrm-client `map_doorbell`). Write-combined: a write is
/// only in VRAM once a read of the window came back, which [`Window::write`] does.
pub struct Window {
    /// What keeps the mapping's descriptor open: the `/dev/nvidia0` mapping fd of an
    /// `RM_MAP_MEMORY` window, or the dma-buf of [`Bar1Export::map_self`].
    _fd: Box<dyn std::any::Any>,
    /// What `RM_UNMAP_MEMORY` needs to release the BAR1 mapping when the window goes:
    /// a duplicate of the client's ctl FD, hClient, hDevice, hMemory and the linear
    /// address RM returned. Closing the mapping FD alone does not release it (P20: every
    /// evicted window leaked host BAR1 until the client died, which exhausted the
    /// desktop's BAR1 with two devices).
    unmap: Option<(NvDevice, u32, u32, u32, sys::NvP64)>,
    ptr: *mut u8,
    /// Offset of the window inside the reservation, and its length.
    pub offset: u64,
    pub len: usize,
}

/// Pages of the device's own memory under an `NV01_MEMORY_SYSTEM_OS_DESCRIPTOR`
/// ([`HostMemory::device_page_object`]): the error notifier of a host mirror channel whose
/// guest notifier the host cannot reach (one in guest VRAM). Without it the host RM's RC
/// of that channel fails to write any notifier ("krcErrorWriteNotifier ... Requested
/// object not found", 2026-09-28) and the guest learns of the RC only by a fence timeout.
/// The device reads the page (boot.rs `scan_channel_errors`). Also the buffer of the page
/// reader (pageread.rs), [`HostMemory::device_pages_object`]. Unmapped on drop; the RM pins
/// the pages by their page array, so a drop after a failed descriptor free is safe.
pub struct DevicePage {
    ptr: *mut u8,
    len: usize,
}

// SAFETY: the pages are this value's own anonymous mapping, shared with the GPU only.
unsafe impl Send for DevicePage {}
unsafe impl Sync for DevicePage {}

impl DevicePage {
    const LEN: usize = 4096;

    /// The first `out.len()` bytes of the page.
    pub fn read(&self, out: &mut [u8]) {
        for (i, b) in out.iter_mut().take(self.len).enumerate() {
            // SAFETY: `i < len`, inside the live mapping.
            *b = unsafe { std::ptr::read_volatile(self.ptr.add(i)) };
        }
    }

    fn at(&self, off: u64, len: usize) -> *mut u8 {
        let end = usize::try_from(off).ok().and_then(|o| o.checked_add(len));
        assert!(end.is_some_and(|e| e <= self.len), "{off:#x} (+{len:#x}) outside {:#x} bytes", self.len);
        // SAFETY: inside the live mapping, checked above.
        unsafe { self.ptr.add(off as usize) }
    }

    /// The aligned dword at `off`, which the GPU may write at any time.
    pub fn read_u32(&self, off: u64) -> u32 {
        assert_eq!(off % 4, 0);
        // SAFETY: `at` checked the range; aligned.
        unsafe { std::ptr::read_volatile(self.at(off, 4).cast()) }
    }

    /// Store the aligned dword at `off`, which the GPU may read at any time.
    pub fn write_u32(&self, off: u64, value: u32) {
        assert_eq!(off % 4, 0);
        // SAFETY: `at` checked the range; aligned.
        unsafe { std::ptr::write_volatile(self.at(off, 4).cast(), value) }
    }

    /// Store `data` at `off`. The GPU must not read there meanwhile.
    pub fn write(&self, off: u64, data: &[u8]) {
        // SAFETY: `at` checked the range; `data` is another allocation.
        unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), self.at(off, data.len()), data.len()) }
    }

    /// The bytes `[off, off + len)`. Nothing writes there while the borrow lives: the caller
    /// saw the GPU's last write to them complete and starts none.
    pub fn bytes(&self, off: u64, len: usize) -> &[u8] {
        // SAFETY: `at` checked the range; not written per the caller's contract.
        unsafe { std::slice::from_raw_parts(self.at(off, len), len) }
    }
}

impl Drop for DevicePage {
    fn drop(&mut self) {
        // SAFETY: the mapping made in `device_pages_object`, unmapped once.
        unsafe { libc::munmap(self.ptr.cast(), self.len) };
    }
}

/// One private host USERD page in vidmem. Its fields stay private so the mapping cannot
/// be separated from the allocation handle; consume it with [`HostMemory::free_host_userd`],
/// which drops the BAR1 window before freeing the RM object.
pub struct HostUserd {
    handle: u32,
    gpu_addr: u64,
    window: Window,
}

impl HostUserd {
    /// A USERD over `page` (a leaked host page standing in for the vidmem window), for tests.
    #[cfg(test)]
    pub(crate) fn for_test(page: &'static mut [u8; 4096]) -> Self {
        HostUserd {
            handle: 0,
            gpu_addr: 0,
            window: Window {
                _fd: Box::new(()),
                unmap: None,
                ptr: page.as_mut_ptr(),
                offset: 0,
                len: 4096,
            },
        }
    }

    pub fn handle(&self) -> u32 {
        self.handle
    }

    pub fn gpu_addr(&self) -> u64 {
        self.gpu_addr
    }

    pub fn read_u32(&self, offset: u64) -> u32 {
        let mut data = [0; 4];
        self.window.read(offset, &mut data);
        u32::from_le_bytes(data)
    }

    pub fn write_u32(&self, offset: u64, value: u32) {
        self.window.write(offset, &value.to_le_bytes());
    }

    pub fn flush(&self) {
        self.window.flush();
    }
}

fn valid_host_userd(addr: u64, size: u64, contiguous: bool) -> bool {
    const USERD_ALIGN: u64 = 512;
    const USERD_LIMIT: u64 = 1 << 40;
    contiguous
        && size == 4096
        && addr % USERD_ALIGN == 0
        && addr.checked_add(size).is_some_and(|end| end <= USERD_LIMIT)
}

// SAFETY: the mapping is owned by the window; the raw pointer carries no thread affinity.
unsafe impl Send for Window {}
// SAFETY: through `&Window` only `read`, `write` and `flush` touch the mapping: bounds-checked
// volatile loads and stores of at most 16 bytes to device memory (VRAM behind BAR1) that the
// GPU and other mappings of the same pages access concurrently anyway, and an sfence. The
// descriptor and the unmap cookie are used only at drop (`&mut`). A window shared between
// threads (the display core's record windows, fb.rs `SharedWindow`) is thus as safe to use
// from two threads as the device memory under it is from the CPU and the GPU.
unsafe impl Sync for Window {}

impl Window {
    /// Whether `[pa, pa + len)` of the reservation (reservation offsets) lies in the window.
    pub fn covers(&self, off: u64, len: usize) -> bool {
        off.checked_sub(self.offset).is_some_and(|at| {
            at <= self.len as u64 && len as u64 <= self.len as u64 - at
        })
    }

    pub fn read(&self, off: u64, buf: &mut [u8]) {
        assert!(
            self.covers(off, buf.len()),
            "BAR1 read at reservation offset {off:#x} (+{:#x}) is outside window {:#x} (+{:#x})",
            buf.len(),
            self.offset,
            self.len
        );
        let at = (off - self.offset) as usize;
        // SAFETY: bounds checked against the mapping; volatile because it is device memory.
        // BAR1 reads are uncached PCIe reads, one bus round trip each: read aligned
        // qwords where possible (a byte loop made the shadow VAS's guest-root walk take
        // ~250 ms per GR doorbell, d-gr-launch7), bytes only at unaligned edges.
        unsafe {
            let mut i = 0;
            // Bulk reads (whole table pages, the shadow walk): streaming 16-byte loads
            // (`movntdqa`) fetch full lines from the write-combined BAR1 mapping instead of
            // one bus round trip per qword (docs/caraxes/mapping.md §1).
            if buf.len() >= 64 && (at % 16) == 0 && std::is_x86_feature_detected!("sse4.1") {
                i = stream_read(self.ptr.add(at), buf);
            }
            while i < buf.len() {
                if (at + i) % 8 == 0 && buf.len() - i >= 8 {
                    let q = std::ptr::read_volatile(self.ptr.add(at + i) as *const u64);
                    buf[i..i + 8].copy_from_slice(&q.to_le_bytes());
                    i += 8;
                } else if (at + i) % 4 == 0 && buf.len() - i >= 4 {
                    let d = std::ptr::read_volatile(self.ptr.add(at + i) as *const u32);
                    buf[i..i + 4].copy_from_slice(&d.to_le_bytes());
                    i += 4;
                } else {
                    buf[i] = std::ptr::read_volatile(self.ptr.add(at + i));
                    i += 1;
                }
            }
        }
    }

    /// The dwords at `offs`: loads right behind each other, of which the CPU has several under
    /// way at a time.
    pub fn read_dwords(&self, offs: &[u64], out: &mut [u32]) {
        assert!(offs.iter().all(|&o| o % 4 == 0 && self.covers(o, 4)));
        for (o, d) in offs.iter().zip(out) {
            // SAFETY: bounds and alignment checked above; volatile as in read.
            *d = unsafe { std::ptr::read_volatile(self.ptr.add((o - self.offset) as usize) as *const u32) };
        }
    }

    /// The stores of [`Self::write`] at `at` bytes into the window, without its read-back.
    fn store(&self, at: usize, data: &[u8]) {
        assert!(at <= self.len && data.len() <= self.len - at);
        // SAFETY: as in read; dword stores where aligned keep register-sized writes
        // (USERD GPPut, page-table entries) atomic on the bus.
        unsafe {
            let mut i = 0;
            while i < data.len() {
                if (at + i) % 4 == 0 && data.len() - i >= 4 {
                    let w = u32::from_le_bytes([data[i], data[i + 1], data[i + 2], data[i + 3]]);
                    std::ptr::write_volatile(self.ptr.add(at + i) as *mut u32, w);
                    i += 4;
                } else {
                    std::ptr::write_volatile(self.ptr.add(at + i), data[i]);
                    i += 1;
                }
            }
        }
    }

    /// [`Self::write`] of the bytes of `data` that `mask` marks, with one read-back behind the
    /// last of them: the read is a bus round trip of about a microsecond, and a page-table
    /// update has hundreds of runs. The fence drains the write-combining buffers of every
    /// line stored to, the read then follows them on the bus.
    pub fn write_masked(&self, off: u64, data: &[u8], mask: &[bool]) {
        assert!(
            self.covers(off, data.len()) && mask.len() == data.len(),
            "BAR1 write at reservation offset {off:#x} (+{:#x}, mask {:#x}) is outside window {:#x} (+{:#x})",
            data.len(),
            mask.len(),
            self.offset,
            self.len
        );
        let at = (off - self.offset) as usize;
        let mut last = None;
        for (a, b) in crate::fb::marked_runs(mask) {
            self.store(at + a, &data[a..b]);
            last = Some(at + b - 1);
        }
        if let Some(last) = last {
            // SAFETY: SSE is part of x86-64; `last` lies in the window, as in read.
            unsafe {
                std::arch::x86_64::_mm_sfence();
                std::ptr::read_volatile(self.ptr.add(last));
            }
        }
    }

    /// Store `data` at reservation offset `off`, without a read-back: [`Self::flush`] brings
    /// the stores since the last one to the card.
    pub fn post(&self, off: u64, data: &[u8]) {
        assert!(
            self.covers(off, data.len()),
            "BAR1 write at reservation offset {off:#x} (+{:#x}) is outside window {:#x} (+{:#x})",
            data.len(),
            self.offset,
            self.len
        );
        self.store((off - self.offset) as usize, data);
    }

    /// Store `data`. The BAR1 mapping is write-combined, so the store only reaches VRAM
    /// when the WC buffer drains; [`Window::flush`] forces that before the GPU is told to
    /// read (the host doorbell, a TLB invalidate). A per-write read-back keeps the common
    /// read-after-write of the software executor coherent.
    pub fn write(&self, off: u64, data: &[u8]) {
        assert!(
            self.covers(off, data.len()),
            "BAR1 write at reservation offset {off:#x} (+{:#x}) is outside window {:#x} (+{:#x})",
            data.len(),
            self.offset,
            self.len
        );
        let at = (off - self.offset) as usize;
        self.store(at, data);
        // SAFETY: as in read.
        unsafe {
            if !data.is_empty() {
                std::ptr::read_volatile(self.ptr.add(at + data.len() - 1));
            }
        }
    }

    /// Zero `[off, off + len)` (reservation offsets) with bulk stores, then drain the
    /// write-combining buffers and read the last byte back, so the zeros are in VRAM when
    /// this returns (the slice clear of D16b, `HostMemory::clear_slice`).
    pub fn fill_zero(&self, off: u64, len: usize) {
        assert!(
            self.covers(off, len),
            "BAR1 fill at reservation offset {off:#x} (+{len:#x}) is outside window {:#x} (+{:#x})",
            self.offset,
            self.len
        );
        if len == 0 {
            return;
        }
        let at = (off - self.offset) as usize;
        // SAFETY: bounds checked against the mapping; the pointer came from mmap, so the
        // stores are not elided; the read-back is inside the range just written.
        unsafe {
            std::ptr::write_bytes(self.ptr.add(at), 0, len);
            std::arch::x86_64::_mm_sfence();
            std::ptr::read_volatile(self.ptr.add(at + len - 1));
        }
    }

    /// Drain the write-combining buffers of this window to VRAM: an `sfence` orders the
    /// WC stores, then a read of the first line forces the buffer to evict. Called before
    /// the GPU is pointed at anything the guest wrote here (host-exec.md: a not-yet-flushed
    /// BAR1 write surfaces to the physical engine as stale VRAM = a PBENTRY/INVALID_ADDRESS
    /// fault microseconds after the doorbell).
    pub fn flush(&self) {
        // SAFETY: sfence has no operands; the read is inside the mapping.
        unsafe {
            std::arch::x86_64::_mm_sfence();
            if self.len > 0 {
                std::ptr::read_volatile(self.ptr);
            }
        }
    }
}

/// Copy the 16-byte-aligned prefix of `buf.len()` bytes from `src` with streaming loads;
/// returns the bytes copied (a multiple of 16).
///
/// # Safety
/// `src..src + buf.len()` must be a readable mapping, `src` 16-byte aligned, and the CPU
/// must have SSE4.1.
#[target_feature(enable = "sse4.1")]
unsafe fn stream_read(src: *const u8, buf: &mut [u8]) -> usize {
    use std::arch::x86_64::{__m128i, _mm_storeu_si128, _mm_stream_load_si128};
    let n = buf.len() & !15;
    let mut i = 0;
    while i < n {
        // SAFETY: inside the mapping and aligned per the caller; the store goes to `buf`.
        unsafe {
            let v = _mm_stream_load_si128(src.add(i) as *const __m128i);
            _mm_storeu_si128(buf.as_mut_ptr().add(i) as *mut __m128i, v);
        }
        i += 16;
    }
    n
}

impl Drop for Window {
    fn drop(&mut self) {
        // SAFETY: our own mapping.
        unsafe { libc::munmap(self.ptr.cast(), self.len) };
        // Release the RM mapping (and its BAR1 space), then the FD closes with `_fd`.
        if let Some((ctl, root, device, memory, linear)) = self.unmap.take() {
            let mut p = sys::NVOS34_PARAMETERS::default();
            p.hClient = root;
            p.hDevice = device;
            p.hMemory = memory;
            p.pLinearAddress = linear;
            p.flags = 0;
            // SAFETY: NVOS34 is this escape's ABI; plain data, no host pointers besides
            // the RM cookie it returned for this mapping.
            let r = host_call(|| unsafe { ctl.ioctl_raw(sys::NV_ESC_RM_UNMAP_MEMORY, &mut p) });
            if r.is_err() || p.status as u32 != sys::NV_OK {
                eprintln!(
                    "vfio-user-nvgpu: ERROR: fb: RM_UNMAP_MEMORY of the BAR1 window at reservation offset {:#x} (+{:#x}): {:?} status {:#x}",
                    self.offset, self.len, r.err(), p.status as u32
                );
            }
        }
    }
}

#[cfg(test)]
mod window_bounds_tests {
    use super::*;

    fn window() -> std::mem::ManuallyDrop<Window> {
        std::mem::ManuallyDrop::new(Window {
            _fd: Box::new(()),
            unmap: None,
            ptr: std::ptr::NonNull::<u8>::dangling().as_ptr(),
            offset: 0x1000,
            len: 16,
        })
    }

    /// The marked bytes and nothing else, at every alignment, up to the window's last byte.
    #[test]
    fn a_masked_store_writes_the_marked_bytes_only() {
        let mut mem = vec![0u8; 256];
        let w = std::mem::ManuallyDrop::new(Window {
            _fd: Box::new(()),
            unmap: None,
            ptr: mem.as_mut_ptr(),
            offset: 0x1000,
            len: mem.len(),
        });
        let data: Vec<u8> = (0..=255).map(|i: u8| i ^ 0x5A).collect();
        for (at, n, every) in [(0usize, 256usize, 1usize), (0, 256, 3), (5, 251, 2), (17, 100, 7), (255, 1, 1), (8, 0, 1)] {
            w.write(0x1000, &[0xEE; 256]);
            let mask: Vec<bool> = (0..n).map(|i| i % 8 < 4 || i % every == 0).collect();
            w.write_masked(0x1000 + at as u64, &data[..n], &mask);
            let mut got = [0u8; 256];
            w.read(0x1000, &mut got);
            for (i, g) in got.iter().enumerate() {
                let marked = i >= at && i < at + n && mask[i - at];
                assert_eq!(*g, if marked { data[i - at] } else { 0xEE }, "byte {i} of {at}+{n}");
            }
        }
        w.write(0x1000, &[0xEE; 256]);
        w.write_masked(0x1000, &data, &[false; 256]);
        assert!(mem.iter().all(|b| *b == 0xEE));
    }

    #[test]
    #[should_panic(expected = "is outside window")]
    fn a_masked_store_outside_the_window_is_refused() {
        window().write_masked(0x1008, &[0; 16], &[false; 16]);
    }

    #[test]
    fn covers_rejects_ranges_that_wrap_or_leave_the_mapping() {
        let w = window();
        assert!(w.covers(0x1000, 16));
        assert!(w.covers(0x1010, 0));
        assert!(!w.covers(0x0fff, 1));
        assert!(!w.covers(0x1008, usize::MAX));
        assert!(!w.covers(0x1010, 1));
    }

    #[test]
    fn host_userd_requires_one_aligned_page_below_40_bits() {
        assert!(valid_host_userd(0x1234_5600, 4096, true));
        assert!(valid_host_userd((1 << 40) - 4096, 4096, true));
        assert!(!valid_host_userd(0x1234_5601, 4096, true));
        assert!(!valid_host_userd((1 << 40) - 3584, 4096, true));
        assert!(!valid_host_userd(0x1234_5600, 8192, true));
        assert!(!valid_host_userd(0x1234_5600, 4096, false));
    }

    #[test]
    #[should_panic(expected = "BAR1 read")]
    fn an_out_of_bounds_read_panics_before_touching_the_mapping() {
        window().read(0x0fff, &mut [0]);
    }

    #[test]
    #[should_panic(expected = "BAR1 write")]
    fn an_out_of_bounds_write_panics_before_touching_the_mapping() {
        window().write(0x1010, &[1]);
    }
}

/// `RM_MAP_MEMORY` of `len` bytes of the memory object `handle` at `offset` on a fresh
/// `/dev/nvidia0` fd registered to `ctl`, then `mmap` of that fd: a BAR1 window.
fn map_window(
    ctl: &NvDevice,
    gpu: &NvDevice,
    root: u32,
    device: u32,
    handle: u32,
    offset: u64,
    len: usize,
) -> Result<Window, Status> {
    let target = gpu.open_for_mapping(ctl).map_err(|_| 0xFFFF_FFFFu32)?;
    let mut params = sys::NVOS33_PARAMETERS::default();
    params.hClient = root;
    params.hDevice = device;
    params.hMemory = handle;
    params.offset = offset;
    params.length = len as u64;
    params.pLinearAddress = 0usize as sys::NvP64;
    params.flags = nvos33_flags::ACCESS.set(nvos33_flags::ACCESS_READ_WRITE);
    let mut p = Nvos33WithFd::new(params, target.as_raw_fd());
    // SAFETY: NVOS33-with-fd is this escape's ABI; the context lands on `target`.
    if host_call(|| unsafe { ctl.ioctl_raw(sys::NV_ESC_RM_MAP_MEMORY, &mut p) }).is_err() {
        return Err(0xFFFF_FFFF);
    }
    if p.params.status as u32 != sys::NV_OK {
        return Err(p.params.status as u32);
    }
    // SAFETY: RM installed the mapping context on `target`; offset 0 by RM's rule.
    let ptr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            target.as_raw_fd(),
            0,
        )
    };
    if ptr == libc::MAP_FAILED {
        return Err(0xFFFF_FFFF);
    }
    let linear = p.params.pLinearAddress;
    Ok(Window {
        _fd: Box::new(target),
        unmap: ctl
            .try_clone()
            .ok()
            .map(|c| (c, root, device, handle, linear)),
        ptr: ptr.cast(),
        offset,
        len,
    })
}

/// BAR1 windows of the reservation without the `HostMemory` lock
/// ([`HostMemory::reservation_mapper`]). Only maps; the reservation outlives it because
/// the device frees the reservation after the FB store (and the client's fd close frees
/// every mapping anyway).
pub struct ReservationMapper {
    ctl: NvDevice,
    gpu: NvDevice,
    root: u32,
    device: u32,
    subdevice: u32,
    handle: u32,
    /// The host BAR1 floor (hostfloor.rs `HostGuard::bar1_from_env`): every window is
    /// admitted against the host's free BAR1 first.
    bar1: crate::hostfloor::HostGuard,
}

impl ReservationMapper {
    /// A BAR1 window of `len` bytes at reservation offset `offset`, admitted by the host
    /// BAR1 floor first (`NV_ERR_NO_MEMORY` when refused, no RM call).
    pub fn map(&self, offset: u64, len: usize) -> Result<Window, Status> {
        self.bar1
            .admit("BAR1 window", len as u64, Instant::now(), || self.bar1_free())?;
        let r = map_window(&self.ctl, &self.gpu, self.root, self.device, self.handle, offset, len);
        if let Err(st) = r {
            self.bar1.note_status("BAR1 window", st, Instant::now());
            self.bar1.credit(len as u64);
        }
        r
    }

    /// A window of `len` bytes was unmapped: its BAR1 is free again.
    pub fn released(&self, len: usize) {
        self.bar1.credit(len as u64);
    }

    /// The host BAR1 guard's counters.
    pub fn bar1_guard(&self) -> &crate::hostfloor::HostGuard {
        &self.bar1
    }

    /// The host's free BAR1 in bytes: `FB_GET_INFO_V2` `BAR1_AVAIL_SIZE` (read-only, one
    /// control; the figure nvidia-smi shows as BAR1 free).
    fn bar1_free(&self) -> Option<u64> {
        let mut p = sys::NV2080_CTRL_FB_GET_INFO_V2_PARAMS::default();
        p.fbInfoListSize = 1;
        p.fbInfoList[0].index = FB_INFO_BAR1_AVAIL_SIZE;
        let mut c = sys::NVOS54_PARAMETERS::default();
        c.hClient = self.root;
        c.hObject = self.subdevice;
        c.cmd = v::CMD_FB_GET_INFO_V2;
        c.params = &mut p as *mut _ as usize as sys::NvP64;
        c.paramsSize = std::mem::size_of::<sys::NV2080_CTRL_FB_GET_INFO_V2_PARAMS>() as u32;
        // SAFETY: NVOS54 is the escape ABI; `p` is this control's typed parameter block.
        match unsafe { self.ctl.ioctl_raw(sys::NV_ESC_RM_CONTROL, &mut c) } {
            Ok(()) if c.status as u32 == sys::NV_OK => Some(p.fbInfoList[0].data as u64 * KIB),
            _ => None,
        }
    }
}

/// P21 (docs/caraxes/bar1-passthrough.md): a dma-buf of one piece of the reservation,
/// exported with mmap allowed, which the device hands to the VMM as the mmap descriptor
/// of the guest's BAR1 region. Why a dma-buf and not the `RM_MAP_MEMORY` fd of
/// [`Window`]: its mmap accepts a non-zero page offset (nv-dmabuf.c `nv_dma_buf_mmap`),
/// and it holds a duplicate of the reservation handle and its host BAR1 mapping for as
/// long as the VMM keeps the descriptor or a mapping of it (`nv_dma_buf_vma_open` /
/// `_release`), so the host can never hand that BAR1 range or that VRAM to anyone else
/// while the guest can still reach it, even when this process dies first. An
/// `RM_MAP_MEMORY` mapping is released with its client regardless of other processes'
/// mappings (`nv_free_user_mapping` is empty, nv-usermap.c).
pub struct Bar1Export {
    fd: std::os::fd::OwnedFd,
    /// FB address of the first byte, and the length.
    pub fb: u64,
    pub len: u64,
}

impl Bar1Export {
    /// The dma-buf descriptor, for the region table (`ServerRegion::mmap_fd`).
    pub fn raw_fd(&self) -> std::os::fd::RawFd {
        self.fd.as_raw_fd()
    }

    /// The device's own CPU mapping of the exported range, as a window at reservation
    /// offset `fb - reservation_base` (docs/caraxes/bar1-pool.md §12). `nv_dma_buf_mmap`
    /// maps the host BAR1 range the dma-buf already holds (`nv_dma_buf_get_phys_addresses`
    /// is refcounted), so this costs no host BAR1 beyond the export, and no RM call per
    /// access: the BAR1 pool's copies and merges then never map or evict one of the FB
    /// store's windows. The mapping has no `RM_UNMAP_MEMORY`; it goes with the munmap.
    pub fn map_self(&self, reservation_base: u64) -> Result<Window> {
        let fd = self.fd.try_clone().context("dup the dma-buf")?;
        let len = self.len as usize;
        // SAFETY: a fresh shared mapping of the dma-buf at offset 0 over its whole length.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            bail!("mmap of the dma-buf: {}", std::io::Error::last_os_error());
        }
        Ok(Window {
            _fd: Box::new(fd),
            unmap: None,
            ptr: ptr.cast(),
            offset: self.fb - reservation_base,
            len,
        })
    }
}

/// `NV_ESC_EXPORT_TO_DMABUF_FD` of `[offset, offset + len)` of the memory object
/// `handle` of client `root`, one object, mmap allowed (nv-dmabuf.c `nv_dma_buf_export`,
/// osapi.c `RmDmabufVerifyMemHandle`: vidmem, OS-page aligned, inside the object).
fn export_dmabuf(
    gpu: &NvDevice,
    root: u32,
    handle: u32,
    offset: u64,
    len: u64,
) -> Result<std::os::fd::OwnedFd> {
    use std::os::fd::FromRawFd;
    let mut p = sys::nv_ioctl_export_to_dma_buf_fd {
        fd: -1,
        hClient: root,
        totalObjects: 1,
        numObjects: 1,
        index: 0,
        totalSize: len,
        mappingType: 0, // NV_DMABUF_EXPORT_MAPPING_TYPE_DEFAULT
        bAllowMmap: 1,
        ..Default::default()
    };
    p.handles[0] = handle;
    p.offsets[0] = offset;
    p.sizes[0] = len;
    // SAFETY: the escape's own parameter struct (nv-ioctl.h), plain data.
    unsafe { gpu.ioctl_raw(sys::NV_ESC_EXPORT_TO_DMABUF_FD, &mut p) }
        .map_err(|e| anyhow::anyhow!("NV_ESC_EXPORT_TO_DMABUF_FD: {e}"))?;
    if p.status != sys::NV_OK || p.fd < 0 {
        bail!("NV_ESC_EXPORT_TO_DMABUF_FD: status {:#x}, fd {}", p.status, p.fd);
    }
    // SAFETY: the driver installed a new descriptor for us (dma_buf_fd, nv-dmabuf.c).
    Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(p.fd) })
}

/// One host OS event: a private ctl fd the event is bound to (`allocate_os_event`,
/// osapi.c:598-635: the event lives on the file the escape was issued on, `fd` is an id),
/// the `NV01_EVENT_OS_EVENT` object and the notifier it is armed on.
pub struct OsEvent {
    pub ctl: NvDevice,
    pub id: u32,
    pub handle: u32,
    pub notifier: u32,
    /// How its notifier was armed.
    pub armed: Armed,
}

/// `NV2080_CTRL_EVENT_SET_NOTIFICATION_ACTION_DISABLE` and `_REPEAT` (ctrl2080event.h).
pub const NOTIFICATION_DISABLE: u32 = 0;
pub const NOTIFICATION_REPEAT: u32 = 2;

/// Arm a subdevice notifier to repeat through `set` (`NV2080_CTRL_CMD_EVENT_SET_NOTIFICATION`
/// with an action, returning the RM status). The subdevice takes an active action only from
/// DISABLE (subdevice_ctrl_event_kernel.c, NV_ERR_INVALID_STATE otherwise) and keeps it past
/// the event, so a notifier still armed by an earlier mirror of the client is disabled and
/// armed again. The error names every status.
pub fn arm_notification(mut set: impl FnMut(u32) -> u32) -> Result<Armed, String> {
    let st = set(NOTIFICATION_REPEAT);
    if st == sys::NV_OK {
        return Ok(Armed::Fresh);
    }
    if st != sys::NV_ERR_INVALID_STATE as u32 {
        return Err(format!("REPEAT status {st:#x}"));
    }
    let off = set(NOTIFICATION_DISABLE);
    let again = set(NOTIFICATION_REPEAT);
    if again == sys::NV_OK {
        Ok(Armed::Rearmed(st))
    } else {
        Err(format!(
            "REPEAT status {st:#x} (still armed), DISABLE status {off:#x}, REPEAT again status {again:#x}"
        ))
    }
}

/// How [`HostMemory::os_event`] armed the notifier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Armed {
    /// From DISABLE, as on a fresh subdevice.
    Fresh,
    /// The subdevice still had it armed (an earlier mirror of this client, before a
    /// function-level reset; the RM status of the refused REPEAT): disabled and armed again.
    Rearmed(u32),
}

impl OsEvent {
    /// Drain the records queued on the event fd (`NV_ESC_RM_GET_EVENT_DATA`); returns
    /// `(hObject, notifyIndex, info32, info16)` per record.
    pub fn drain(&self) -> Vec<(u32, u32, u32, u16)> {
        let mut out = Vec::new();
        for _ in 0..64 {
            let mut ev = sys::NvUnixEvent::default();
            let mut p = sys::NVOS41_PARAMETERS::default();
            p.pEvent = &mut ev as *mut _ as usize as sys::NvP64;
            // SAFETY: NVOS41 with a pointer to one NvUnixEvent record.
            if unsafe { self.ctl.ioctl_raw(NV_ESC_RM_GET_EVENT_DATA, &mut p) }.is_err()
                || p.status as u32 != sys::NV_OK
            {
                break;
            }
            out.push((ev.hObject, ev.NotifyIndex, ev.info32, ev.info16));
            if p.MoreEvents == 0 {
                break;
            }
        }
        out
    }
}

/// The status of an RM call made after the teardown (`NV_ERR_INVALID_STATE`): answered
/// without an ioctl.
pub const CLOSED: Status = 0x40;
/// The status of a sparse object the RM made larger than asked ([`HostMemory::alloc_sparse_fixed`]):
/// no RM status code, the object is already freed again.
pub const SPARSE_MISFIT: Status = 0xFFFF_FFFD;
const KIB: u64 = 1 << 10;
const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;
const HUGE: u64 = 2 * MIB;
/// Free host VRAM the reservation must leave (host-facts.md §3, rule 2).
pub const VRAM_HEADROOM: u64 = GIB;
/// Host RAM that pinning guest RAM must leave available.
pub const RAM_FLOOR: u64 = 4 * GIB;
/// Guest RAM is registered in chunks of this size, aligned in guest physical space
/// (sysmem-iova.md §4 item 1: one descriptor, one IOVA range, size-aligned).
pub const CHUNK: u64 = GIB;
/// Where each chunk's IOVA is read besides offset 0 and the last page.
const SAMPLE_STEP: u64 = 128 * MIB;
/// The P20 pattern record's two magic words (caraxes/tools/p20-patprobe.c).
const P20_MAGIC: (u32, u32) = (0xCA7A_5E5A, 0x50A7_7E2D);
/// Sampling of [`HostMemory::scan_reservation`]: one 2 MiB BAR1 window every 16 MiB, of
/// which the first 64 KiB are read.
const SCAN_STEP: u64 = 16 * MIB;
const SCAN_READ: usize = 64 * 1024;

/// Count, in `buf`, the 16-byte-aligned P20 pattern records and the non-zero dwords.
pub fn count_pattern(buf: &[u8]) -> (u64, u64) {
    let (mut records, mut nonzero) = (0u64, 0u64);
    for (i, w) in buf.chunks_exact(4).enumerate() {
        let d = u32::from_le_bytes([w[0], w[1], w[2], w[3]]);
        if d != 0 {
            nonzero += 1;
        }
        if i % 4 == 0 && d == P20_MAGIC.0 && buf.len() >= i * 4 + 8 {
            let e = u32::from_le_bytes(buf[i * 4 + 4..i * 4 + 8].try_into().unwrap());
            if e == P20_MAGIC.1 {
                records += 1;
            }
        }
    }
    (records, nonzero)
}

/// `=0`: an uncompressed slot is not cleared by the device ([`HostMemory::clear_slice`]).
pub const SLOT_CLEAR_ENV: &str = "CARAXES_SLOT_CLEAR";

fn slot_clear(set: Option<&str>) -> bool {
    set != Some("0")
}

/// The host driver's options, readable by everyone.
const HOST_PARAMS: &str = "/proc/driver/nvidia/params";

/// Whether the host driver scrubs the VRAM it frees, by its options (`text`): what this VM's
/// channels had in the host's own buffers goes back to the host's heap at their free, and
/// from there to the desktop or another VM. `Err` with `RMDisableScrubOnFree` set
/// (`NV_REG_STR_RM_DISABLE_SCRUB_ON_FREE`, nvrm_registry.h); a warning line for a registry
/// file, whose content the options do not show.
fn host_scrubs(text: &str) -> Result<Option<String>, String> {
    let value = |name: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(name)?.strip_prefix(':'))
            .map_or("", |v| v.trim().trim_matches('"'))
    };
    for option in ["RegistryDwords", "RegistryDwordsPerDevice"] {
        for entry in value(option).split([';', ',']) {
            let Some((key, v)) = entry.split_once('=') else { continue };
            let v = v.trim();
            let zero = v.trim_start_matches("0x").trim_start_matches("0X").bytes().all(|b| b == b'0');
            if key.trim().eq_ignore_ascii_case("RMDisableScrubOnFree") && !zero {
                return Err(format!(
                    "the host driver runs with {}={v} ({option}): freed VRAM keeps its content for the next owner; remove the option",
                    key.trim()
                ));
            }
        }
    }
    Ok(Some(value("RegistryBinaryFilePerDevice")).filter(|v| !v.is_empty()).map(|v| {
        format!("WARNING the host driver has a registry file per device ({v}); whether it turns off the scrub of freed VRAM is not visible here")
    }))
}

/// The BAR1 windows of the slice clear (`HostMemory::clear_slice`):
/// `[0, size)` in back-to-back pieces of at most `step` bytes, every byte once.
fn clear_windows(size: u64, step: u64) -> impl Iterator<Item = (u64, usize)> {
    let step = step.max(HUGE);
    (0..size.div_ceil(step)).map(move |i| (i * step, step.min(size - i * step) as usize))
}

/// Clear `[0, size)` through windows of `step` bytes, a refused one again in pieces of 2 MiB:
/// the host's BAR1 is shared and may have no room for a whole window. Returns the windows, or
/// the piece that was refused too.
fn clear_pieces(
    size: u64,
    step: u64,
    mut clear: impl FnMut(u64, usize) -> Result<(), Status>,
) -> Result<u32, (u64, usize, Status)> {
    let mut windows = 0;
    for (at, len) in clear_windows(size, step) {
        if clear(at, len).is_ok() {
            windows += 1;
            continue;
        }
        for (off, len) in clear_windows(len as u64, HUGE) {
            clear(at + off, len).map_err(|st| (at + off, len, st))?;
            windows += 1;
        }
    }
    Ok(windows)
}

#[cfg(test)]
mod clear_tests {
    use super::*;

    #[test]
    fn the_slot_is_cleared_unless_switched_off() {
        assert!(slot_clear(None) && slot_clear(Some("1")) && slot_clear(Some("")));
        assert!(!slot_clear(Some("0")));
    }

    /// The host's options as `/proc/driver/nvidia/params` prints them.
    #[test]
    fn a_host_that_does_not_scrub_is_refused() {
        let params = |dwords: &str, per: &str, file: &str| {
            format!("RegisterPCIDriver: 1\nRegistryDwords: \"{dwords}\"\nRegistryDwordsPerDevice: \"{per}\"\nRegistryBinaryFilePerDevice: \"{file}\"\nRmMsg: \"\"\n")
        };
        assert_eq!(host_scrubs(&params("", "", "")), Ok(None));
        assert_eq!(host_scrubs(""), Ok(None));
        assert_eq!(host_scrubs(&params("RMDisableScrubOnFree=0;PeerMappingOverride=1", "", "")), Ok(None));
        assert!(host_scrubs(&params("PeerMappingOverride=1; rmdisablescrubonfree=0x1", "", "")).is_err());
        assert!(host_scrubs(&params("", "pci=0000:01:00.0;RMDisableScrubOnFree=1", "")).is_err());
        assert!(host_scrubs(&params("", "", "reg.bin")).unwrap().unwrap().contains("reg.bin"));
    }

    /// Invariant (d), the device's part: the clear writes every byte of the slice once.
    #[test]
    fn the_clear_covers_the_whole_slice_once() {
        for (size, step) in [(3 * GIB, 32 * MIB), (GIB + 2 * MIB, 32 * MIB), (2 * MIB, 64 * MIB), (6 * MIB, 0)] {
            let w: Vec<(u64, usize)> = clear_windows(size, step).collect();
            assert_eq!(w[0].0, 0);
            for p in w.windows(2) {
                assert_eq!(p[0].0 + p[0].1 as u64, p[1].0, "{size:#x} {step:#x}");
            }
            let last = w.last().unwrap();
            assert_eq!(last.0 + last.1 as u64, size);
            assert!(w.iter().all(|&(_, l)| l as u64 <= step.max(HUGE) && l > 0));
        }
    }

    /// A window the host has no room for is cleared in small ones; a small one refused ends it.
    #[test]
    fn a_refused_clear_window_is_cleared_in_pieces() {
        let run = |room: usize, broken: u64| {
            let mut done = 0;
            let r = clear_pieces(40 * MIB, 16 * MIB, |off, len| {
                if len > room || off == broken {
                    return Err(0x1A);
                }
                assert_eq!(off, done, "every byte once, in order");
                done += len as u64;
                Ok(())
            });
            (r, done / MIB)
        };
        assert_eq!(run(16 << 20, u64::MAX), (Ok(3), 40));
        assert_eq!(run(8 << 20, u64::MAX), (Ok(8 + 8 + 1), 40));
        assert_eq!(run(2 << 20, 18 * MIB), (Err((18 * MIB, 2 << 20, 0x1A)), 18));
        assert_eq!(run(0, u64::MAX), (Err((0, 2 << 20, 0x1A)), 0));
    }
}

/// Heap attribution tag of the reservation (as host-facts.rs).
const OWNER_TAG: u32 = u32::from_le_bytes(*b"cara");

/// The fixed range of reservation slot `slot` for a profile of `s` bytes (a multiple of
/// 2 MiB) in the host heap region `[heap_base, region_end)`: slot 0 ends at the region
/// end aligned down to 2 MiB, slot n lies n profile sizes below it (P20). Refused when
/// the slot does not fit above `heap_base`.
pub fn slot_range(
    heap_base: u64,
    region_end: u64,
    s: u64,
    slot: u32,
) -> Result<(u64, u64), String> {
    let top = region_end & !(HUGE - 1);
    let fit = (slot as u64)
        .checked_mul(s)
        .and_then(|below| top.checked_sub(below))
        .and_then(|e| e.checked_sub(s).map(|b| (b, e)));
    match fit {
        Some((b, e)) if b >= heap_base => Ok((b, e)),
        _ => Err(format!(
            "refused: slot {slot} of a {} MiB profile ({} MiB below the top) does not fit in the host's FB heap region [{heap_base:#x}, {region_end:#x})",
            s / MIB,
            (slot as u64 + 1).saturating_mul(s) / MIB
        )),
    }
}

/// The fixed-address VRAM range held for the VM.
#[derive(Clone, Debug)]
pub struct Reservation {
    pub handle: u32,
    pub base: u64,
    pub size: u64,
    /// The end of the host's FB heap region (`limit + 1`), before 2 MiB alignment.
    pub region_end: u64,
    /// The host card's FB size (`TOTAL_RAM_SIZE`): the guest's FB address space.
    pub host_fb_total: u64,
    /// The free figures of the rule, in bytes: `HEAP_FREE`, nvidia-smi's FB free.
    pub heap_free: u64,
    pub smi_free: u64,
    pub alloc_ms: u128,
    /// The host's rules for compressed pages, applied to this reservation
    /// (`CARAXES_COMPRESSION=slice`, compslice.rs); `None`: no compression (D16).
    pub compression: Option<crate::compslice::Grant>,
    /// The small compressed object those rules were read from. While it lives, the host
    /// counts a ZBC surface and keeps the VM's clear colours.
    pub compressed_mark: Option<u32>,
}

impl Reservation {
    pub fn end(&self) -> u64 {
        self.base + self.size
    }
}

/// One registered chunk of guest RAM.
#[derive(Clone, Copy, Debug)]
pub struct Descriptor {
    pub handle: u32,
    pub range: DmaRange,
    /// The device's own mapping of the chunk (guestmem.rs `map`, MAP_SHARED).
    pub host_va: usize,
}

/// Remove ownership only after a successful host free. On failure, the failed
/// descriptor and every not-yet-attempted descriptor remain owned by the caller.
fn retire_ram_descriptors<E>(
    descriptors: &mut Vec<Descriptor>, gpa: u64, end: u64,
    mut free: impl FnMut(u32) -> Result<(), E>,
) -> Result<Vec<String>, (u32, E)> {
    let mut log = Vec::new();
    let mut i = 0;
    while i < descriptors.len() {
        let d = descriptors[i];
        if d.range.gpa >= gpa && d.range.gpa + d.range.size <= end {
            free(d.handle).map_err(|e| (d.handle, e))?;
            descriptors.remove(i);
            log.push(format!("freed guest RAM descriptor {:#x} ({})", d.handle, d.range));
        } else {
            i += 1;
        }
    }
    Ok(log)
}

/// `{powerState, writeMode, bypassMode, rcmState}` (ctrl2080fb.h:826) of an L2 that is on and
/// writes through.
fn l2_info_writes_through(p: &[u8; 16]) -> bool {
    p[..8].iter().all(|&b| b == 0)
}

/// Write the card's L2 back, then invalidate it, each with its own status. One invalidate would
/// do both, but the host RM then returns the invalidate's status alone and hides a write-back
/// that timed out (kern_mem_sys_gm200.c:92-112).
fn write_back_and_invalidate(flush: impl Fn(crate::hostabi::L2Flush) -> Status) -> Status {
    use crate::hostabi::L2Flush;
    match flush(L2Flush::WriteBack) {
        sys::NV_OK => flush(L2Flush::Invalidate),
        st => st,
    }
}

/// Evict the card's L2 (`evict`) before a descriptor is freed, tried twice; `evicts` counts the
/// calls and the failed ones. An error means the lines may still be there: the descriptor
/// must then stay, and with it the IOVAs and the pins those lines would be written to.
fn evict_before_free(evicts: &mut (u64, u64), evict: impl FnMut() -> Status) -> Result<()> {
    evict_twice(evicts, evict).map_err(|st| anyhow::anyhow!("L2 evict before the free: status {st:#x}, twice; the descriptor stays"))
}

/// The same before guest pages get a new address on the card: with the old lines left, they
/// must keep the one they have.
fn evict_before_reuse(evicts: &mut (u64, u64), evict: impl FnMut() -> Status) -> Result<()> {
    evict_twice(evicts, evict).map_err(|st| anyhow::anyhow!("L2 evict before the gather: status {st:#x}, twice"))
}

fn evict_twice(evicts: &mut (u64, u64), mut evict: impl FnMut() -> Status) -> std::result::Result<(), Status> {
    let mut last = sys::NV_OK;
    for _ in 0..2 {
        last = evict();
        evicts.0 += 1;
        if last == sys::NV_OK {
            return Ok(());
        }
        evicts.1 += 1;
    }
    Err(last)
}

#[cfg(test)]
mod gather_cache_tests {
    use super::*;

    /// A freed gather comes back only for exactly the same pages in the same order; the
    /// oldest goes when the cache is past its bound (run base-bench5: every other CUDA
    /// context maps the same scattered pages, 30 gathers of about 3 ms each).
    #[test]
    fn a_freed_gather_is_taken_back_only_for_the_same_pages_in_the_same_order() {
        let mut c = GatherCache::new(2);
        let a: Vec<(u32, u64)> = vec![(1, 0x7000), (1, 0x3000), (2, 0x9000)];
        let b: Vec<(u32, u64)> = vec![(1, 0x3000), (1, 0x7000), (2, 0x9000)];
        assert_eq!(c.put(a.clone(), 10), None);
        assert!(c.take(&b).is_none(), "the same pages in another order");
        assert!(c.take(&a[..2]).is_none(), "a part of them");
        assert_eq!(c.put(b.clone(), 11), None);
        assert_eq!(c.take(&a), Some((a.clone(), 10)));
        assert_eq!(c.len(), 1);
        assert!(c.take(&a).is_none(), "taken once");
        assert_eq!(c.put(a.clone(), 10), None);
        assert!(c.take(&[(3, 0x7000), (1, 0x3000), (2, 0x9000)]).is_none(), "another descriptor");
        assert_eq!(c.put(vec![(1, 0x1000)], 12), Some(11), "past the bound the oldest goes");
        assert_eq!(c.pop_oldest(), Some(10));
        assert_eq!(c.pop_oldest(), Some(12));
        assert!(c.is_empty());
    }
}

#[cfg(test)]
mod ram_retirement_tests {
    use super::*;

    #[test]
    fn a_failed_free_preserves_ownership_of_the_remaining_pages() {
        let mut ds: Vec<_> = (1..=3).map(|h| Descriptor {
            handle: h, range: DmaRange { gpa: h as u64 * 4096, iova: h as u64 * 4096, size: 4096 },
            host_va: 0,
        }).collect();
        let mut calls = Vec::new();
        let r = retire_ram_descriptors(&mut ds, 0, 4 * 4096, |h| {
            calls.push(h);
            if h == 2 { Err(0x51) } else { Ok(()) }
        });
        assert_eq!(r, Err((2, 0x51)));
        assert_eq!(calls, vec![1, 2]);
        assert_eq!(ds.iter().map(|d| d.handle).collect::<Vec<_>>(), vec![2, 3]);
    }

    /// Only an L2 that is on and writes through may hold guest RAM.
    #[test]
    fn only_a_write_through_l2_keeps_guest_ram() {
        let info = |power: u8, write: u8| {
            let mut p = [0u8; 16];
            (p[0], p[4], p[8]) = (power, write, 1);
            l2_info_writes_through(&p)
        };
        assert_eq!([info(0, 0), info(0, 1), info(1, 0)], [true, false, false]);
    }

    /// CARAXES_SYSMEM_GPU_CACHE: a refused evict is tried once more, and a second refusal
    /// keeps the descriptor, so a dirty line still has its guest page behind it.
    #[test]
    fn a_failed_l2_evict_keeps_the_descriptor() {
        let run = |answers: &[u32]| {
            let (mut evicts, mut n) = ((0, 0), 0);
            let r = evict_before_free(&mut evicts, || {
                n += 1;
                answers[n - 1]
            });
            (r.is_ok(), n, evicts)
        };
        assert_eq!(run(&[sys::NV_OK]), (true, 1, (1, 0)));
        assert_eq!(run(&[0x65, sys::NV_OK]), (true, 2, (2, 1)));
        assert_eq!(run(&[0x65, 0x65]), (false, 2, (2, 2)));

        // A write-back that failed is the evict's status, and no invalidate follows it.
        use crate::hostabi::L2Flush;
        let ops = std::cell::RefCell::new(Vec::new());
        let evict = |fail: Option<L2Flush>| {
            ops.borrow_mut().clear();
            write_back_and_invalidate(|op| {
                ops.borrow_mut().push(op);
                if Some(op) == fail { 0x65 } else { sys::NV_OK }
            })
        };
        assert_eq!((evict(None), ops.borrow().as_slice()), (sys::NV_OK, &[L2Flush::WriteBack, L2Flush::Invalidate][..]));
        assert_eq!((evict(Some(L2Flush::WriteBack)), ops.borrow().as_slice()), (0x65, &[L2Flush::WriteBack][..]));
        assert_eq!(evict(Some(L2Flush::Invalidate)), 0x65);

        let mut ds: Vec<_> = (1..=2).map(|h| Descriptor {
            handle: h, range: DmaRange { gpa: h as u64 * 4096, iova: h as u64 * 4096, size: 4096 },
            host_va: 0,
        }).collect();
        let mut freed = Vec::new();
        let r = retire_ram_descriptors(&mut ds, 0, 3 * 4096, |h| {
            evict_before_free(&mut (0, 0), || 0x65)?;
            freed.push(h);
            anyhow::Ok(())
        });
        assert_eq!(r.unwrap_err().0, 1);
        assert!(freed.is_empty());
        assert_eq!(ds.len(), 2);
    }
}

/// A hole filler: `len` bytes of VA at `va` backed by one 2 MiB memfd page mapped over
/// and over, registered as a descriptor so the IOVA allocator places the next chunk
/// below it (docs/caraxes/mapping.md §5).
pub struct Filler {
    pub handle: u32,
    pub gpa: u64,
    pub iova: u64,
    va: *mut libc::c_void,
    len: usize,
    _memfd: std::fs::File,
}

// SAFETY: the filler's mapping is only touched by the RM (pinned) and unmapped on drop.
unsafe impl Send for Filler {}

impl Filler {
    fn new(gpa: u64, len: u64) -> Result<Self> {
        use std::os::fd::FromRawFd;
        const PIECE: usize = 2 << 20;
        let len = len as usize;
        // SAFETY: memfd_create with a static name; the fd is owned by the File below.
        let fd = unsafe { libc::memfd_create(c"caraxes-filler".as_ptr(), libc::MFD_CLOEXEC) };
        if fd < 0 {
            bail!("memfd_create: {}", std::io::Error::last_os_error());
        }
        // SAFETY: fd is a fresh memfd owned from here on.
        let memfd = unsafe { std::fs::File::from_raw_fd(fd) };
        memfd.set_len(PIECE as u64)?;
        // SAFETY: an anonymous PROT_NONE reservation, then MAP_FIXED pieces inside it.
        let va = unsafe {
            libc::mmap(std::ptr::null_mut(), len, libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE, -1, 0)
        };
        if va == libc::MAP_FAILED {
            bail!("filler reservation: {}", std::io::Error::last_os_error());
        }
        for i in 0..len.div_ceil(PIECE) {
            let n = PIECE.min(len - i * PIECE);
            // SAFETY: inside the reservation above.
            let p = unsafe {
                libc::mmap(va.cast::<u8>().add(i * PIECE).cast(), n,
                    libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED | libc::MAP_FIXED,
                    memfd.as_raw_fd(), 0)
            };
            if p == libc::MAP_FAILED {
                let e = std::io::Error::last_os_error();
                // SAFETY: the reservation made above.
                unsafe { libc::munmap(va, len) };
                bail!("filler piece {i}: {e}");
            }
        }
        Ok(Filler { handle: 0, gpa, iova: 0, va, len, _memfd: memfd })
    }
}

impl Drop for Filler {
    fn drop(&mut self) {
        // SAFETY: the mapping made in `new`; the descriptor over it is freed before.
        unsafe { libc::munmap(self.va, self.len) };
    }
}

pub struct HostMemory {
    gpu_clock: Option<crate::gpuclock::GpuClock>,
    rm: RmClient,
    /// The GPU node the device allocation needs open, and the node registered to the
    /// client's ctl FD that `RM_ALLOC_MEMORY` runs on (host_pool.rs `Backing::new`).
    _gpu: NvDevice,
    gpu_reg: NvDevice,
    device: u32,
    subdevice: u32,
    privilege: Privilege,
    reservation: Option<Reservation>,
    descriptors: Vec<Descriptor>,
    /// Hole fillers of the linear registration (`register_linear`): descriptors over a
    /// device-owned 2 MiB page mapped many times, which only hold the IOVA space between
    /// guest RAM zones so the zones above keep IOVA = GPA + one offset. Never in the
    /// shadow filter's ranges and never in the guest's table.
    fillers: Vec<Filler>,
    /// Gather descriptors of the shadow (`gather`), live until the shadow frees them; the
    /// shadow teardown frees them before the guest-RAM descriptors (mirror.rs `wait_idle`).
    gathers: Vec<u32>,
    /// The pages (registered guest-RAM descriptor and offset, in window order) of each live
    /// gather descriptor. Host handles are never reused (nvrm-client `Handles::take`), so a
    /// pair names the same pinned page as long as its descriptor is registered.
    gather_keys: std::collections::HashMap<u32, Vec<(u32, u64)>>,
    /// Gather descriptors the shadow freed, kept for a later gather of exactly the same pages
    /// in the same order ([`GATHER_CACHE_MAX`], oldest first; docs/research/
    /// ctxcreate-2026-09-29.md): the guest's page allocator hands the same scattered pages
    /// to every other CUDA context. Freed for good when evicted, before a guest-RAM mapping
    /// change (`check_gpa_mapping_update`) and at the teardown (`free_mirrors`).
    gather_cache: GatherCache,
    /// The gathers, live or in the cache, that were made for GPU cacheable maps.
    gathers_cached: std::collections::HashSet<u32>,
    /// Gathers taken from the cache, made anew, and evicted from it.
    pub gather_cache_stats: [u64; 3],
    /// GPU cacheable maps of guest RAM made since the card's L2 was last known to hold
    /// none of it ([`Self::l2_may_hold_guest_ram`]).
    cacheable_maps: std::sync::atomic::AtomicU64,
    /// L2 evicts before a descriptor free (`Self::free_descriptor`), and the failed ones.
    pub l2_evicts: (u64, u64),
    /// Guest RAM zones mapped by the client but not registered yet (the linear
    /// registration waits for all of them, `CARAXES_GUEST_RAM_BYTES`).
    pending: Vec<(u64, u64, usize)>,
    /// The mirror objects of E5b part 2 (`(parent, handle, what)`, allocation order):
    /// freed LIFO before the descriptors, so no host channel can still use an IOVA
    /// when its pages are unpinned (docs/caraxes/memory-model.md §4).
    live: Vec<(u32, u32, &'static str)>,
    /// GPA registration currently supports firmware RAM-map churn only. Once a
    /// GPU object can cache descriptor handles, mappings stay fixed for this VM.
    gpa_mappings_frozen: bool,
    /// Guest RAM registration off the loop (registrar.rs): the shadow's descriptor snapshot
    /// waits for it (mirror.rs `descs`).
    registrar: Option<std::sync::Arc<crate::registrar::Registrar>>,
    /// Page tables of our own for the shadow VA spaces (owntables.rs), once in use.
    own_tables: Option<crate::owntables::Machine>,
    /// `nr_foll_pin_acquired`/`_released` when the client opened (host-wide counters).
    pins_at_open: (u64, u64),
    shut: bool,
    /// The teardown has run: the RM client is gone, so every later RM call (a shadow worker
    /// still unmapping, 2026-09-25 probe-hole610: `Object handle is not valid` at
    /// mapping.c:302) is answered here with [`CLOSED`] and never reaches the host.
    closed: bool,
    /// Host frees that did not return NV_OK over the device's life (`free_object`,
    /// `free_live`), with a line each. Any entry makes the teardown fail closed
    /// ([`run_teardown`]): a host object whose free failed may still reference the
    /// guest's IOVAs or the reservation.
    free_failures: Vec<String>,
    /// Set when the teardown kept the registrations or the reservation (fail closed):
    /// the reason. The process must then exit non-zero (main.rs).
    fail_closed: Option<String>,
    /// The host VRAM floor (hostfloor.rs): every host allocation and map outside the
    /// reservation is admitted here first.
    guard: crate::hostfloor::HostGuard,
    /// The VM's share of the host's objects (limits.rs).
    limits: crate::limits::HostLimits,
    /// BAR1 budget for private mappings made while holding `HostMemory`. Reservation
    /// windows use `ReservationMapper`'s equivalent guard because they map off-thread.
    userd_bar1: crate::hostfloor::HostGuard,
}

/// One step of the teardown that frees host state the GPU could still reach.
pub trait TeardownOps {
    /// Free the mirror objects (channels, TSGs, VA spaces); returns how many frees failed.
    fn free_mirrors(&mut self, log: &mut Vec<String>) -> usize;
    /// Guest RAM descriptors still registered.
    fn descriptor_count(&self) -> usize;
    /// Free the last registered descriptor (unpinning its guest RAM); false on failure,
    /// in which case the descriptor stays registered.
    fn free_last_descriptor(&mut self, log: &mut Vec<String>) -> bool;
    /// Scrub and free the reservation (if held); false on failure (kept).
    fn free_reservation(&mut self, log: &mut Vec<String>) -> bool;
    /// Free the host RM client; false on failure.
    fn free_client(&mut self, log: &mut Vec<String>) -> bool;
}

/// How a teardown ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TeardownOutcome {
    /// Everything freed.
    Clean,
    /// Fail closed (P20 item 4a, the upstream rule "if ownership or completion is
    /// uncertain, keep the affected VRAM and channels out of the allocators",
    /// nova-vgpu-upstream.md §3.5): a free failed, so nothing after it was freed
    /// explicitly. `descriptors_kept` guest RAM chunks stay pinned, the reservation stays
    /// held when `reservation_kept`; the process exits non-zero and the close of
    /// `/dev/nvidiactl` lets the RM free the client in its own dependency order.
    FailClosed {
        reason: String,
        descriptors_kept: usize,
        reservation_kept: bool,
    },
}

/// The fail-closed teardown order: mirror objects, then the descriptors (unpinning guest
/// RAM), then the reservation, then the client. A failure at any step, or an earlier
/// failed host free (`prior_failures`), stops the sequence there: no descriptor is freed
/// after a failed mirror free, and the reservation is never freed after a failed unpin.
pub fn run_teardown<O: TeardownOps>(
    ops: &mut O,
    prior_failures: usize,
    log: &mut Vec<String>,
) -> TeardownOutcome {
    let failed = ops.free_mirrors(log) + prior_failures;
    let closed = |ops: &O, reason: String, reservation_kept: bool| TeardownOutcome::FailClosed {
        reason,
        descriptors_kept: ops.descriptor_count(),
        reservation_kept,
    };
    if failed > 0 {
        return closed(
            ops,
            format!("{failed} host object free(s) failed before the descriptors"),
            true,
        );
    }
    while ops.descriptor_count() > 0 {
        if !ops.free_last_descriptor(log) {
            return closed(ops, "a guest RAM descriptor free (unpin) failed".into(), true);
        }
    }
    if !ops.free_reservation(log) {
        return closed(ops, "the reservation free failed".into(), true);
    }
    if !ops.free_client(log) {
        return closed(ops, "the host RM client free failed".into(), false);
    }
    TeardownOutcome::Clean
}

fn run_teardown_guarded<O: TeardownOps>(
    ops: &mut O,
    prior_failures: usize,
    owned_gfxp_live: bool,
    log: &mut Vec<String>,
) -> TeardownOutcome {
    if owned_gfxp_live {
        return TeardownOutcome::FailClosed {
            reason: "owned GFXP resources remain attached to a host context".into(),
            descriptors_kept: ops.descriptor_count(),
            reservation_kept: true,
        };
    }
    run_teardown(ops, prior_failures, log)
}

fn has_owned_gfxp(live: &[(u32, u32, &'static str)]) -> bool {
    live.iter().any(|(_, _, what)| *what == "gfxp-virtual")
}

/// One RM status, for callers that log the number rather than fail.
pub type Status = u32;

/// Drop every descendant of `handle` from a `live` list (`(parent, handle, what)`): the
/// RM frees an object's whole subtree. Grandchildren included: before, only the direct
/// children were dropped, so an engine object under a channel under a freed TSG stayed
/// listed, and the exit teardown freed a handle the RM no longer had (a free failure that
/// makes the teardown fail closed).
pub fn forget_subtree(live: &mut Vec<(u32, u32, &'static str)>, handle: u32) {
    let mut gone = vec![handle];
    while let Some(p) = gone.pop() {
        let mut i = 0;
        while i < live.len() {
            if live[i].0 == p {
                gone.push(live.remove(i).1);
            } else {
                i += 1;
            }
        }
    }
}

fn apply_tracked_free(
    live: &mut Vec<(u32, u32, &'static str)>,
    handle: u32,
    result: Result<(), Status>,
) -> Result<(), Status> {
    result?;
    if let Some(i) = live.iter().rposition(|(_, h, _)| *h == handle) {
        live.remove(i);
        forget_subtree(live, handle);
    }
    Ok(())
}

/// Free a LIFO ledger until the first error. An entry is removed only after its free
/// succeeds, so the failed entry and every older dependency remain available for retry.
fn free_lifo_until_error<T: Copy, E>(
    ledger: &mut Vec<T>,
    mut free: impl FnMut(T) -> Result<(), E>,
) -> (usize, Option<E>) {
    let mut freed = 0;
    while let Some(item) = ledger.last().copied() {
        match free(item) {
            Ok(()) => {
                ledger.pop();
                freed += 1;
            }
            Err(e) => return (freed, Some(e)),
        }
    }
    (freed, None)
}

fn apply_leaf_free<T: PartialEq, E>(
    ledger: &mut Vec<T>,
    item: &T,
    result: Result<(), E>,
) -> Result<(), E> {
    result?;
    if let Some(i) = ledger.iter().position(|entry| entry == item) {
        ledger.swap_remove(i);
    }
    Ok(())
}

/// Freed gather descriptors kept for reuse at most (`HostMemory::gather_cache`): 64 of up to
/// 2 MiB of pages each, about two CUDA contexts' worth (30 per context).
pub const GATHER_CACHE_MAX: usize = 64;

/// Gather descriptors the shadow is done with, by their pages (registered descriptor and
/// offset, in window order), oldest first, at most `max`: a gather of exactly the same pages in
/// the same order
/// takes one back instead of a new descriptor (about 3 ms of mremaps, the host RM's pinning
/// and the unmap for 2 MiB of scattered pages).
#[derive(Debug, Default)]
pub struct GatherCache {
    entries: std::collections::VecDeque<(Vec<(u32, u64)>, u32)>,
    max: usize,
}

impl GatherCache {
    pub fn new(max: usize) -> Self {
        GatherCache {
            entries: std::collections::VecDeque::new(),
            max,
        }
    }

    /// The cached descriptor of exactly `pages`, taken out of the cache.
    pub fn take(&mut self, pages: &[(u32, u64)]) -> Option<(Vec<(u32, u64)>, u32)> {
        let i = self
            .entries
            .iter()
            .position(|(k, _)| k.len() == pages.len() && k.first() == pages.first() && k.as_slice() == pages)?;
        self.entries.remove(i)
    }

    /// Keep descriptor `h` of `pages`; the oldest one when the cache is past its bound (the
    /// caller frees it).
    pub fn put(&mut self, pages: Vec<(u32, u64)>, h: u32) -> Option<u32> {
        self.entries.push_back((pages, h));
        (self.entries.len() > self.max)
            .then(|| self.entries.pop_front().map(|(_, h)| h))
            .flatten()
    }

    /// The oldest descriptor, taken out (the caller frees it).
    pub fn pop_oldest(&mut self) -> Option<u32> {
        self.entries.pop_front().map(|(_, h)| h)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// `NV2080_CTRL_FB_INFO_INDEX_BAR1_SIZE` and `_BAR1_AVAIL_SIZE` (ctrl2080fb.h:323, :351;
/// KiB), the host's BAR1 for the soak line.
const FB_INFO_BAR1_SIZE: u32 = 0x05;
const FB_INFO_BAR1_AVAIL_SIZE: u32 = 0x1D;

/// `NVOS47_FLAGS_DEFER_TLB_INVALIDATION_TRUE` (nvos.h:2192-2194, field 0:0).
const NVOS47_FLAGS_DEFER_TLB_INVALIDATION_TRUE: u32 = 1;
/// `NV0080_CTRL_CMD_DMA_INVALIDATE_TLB` (ctrl0080dma.h:495), params `{hVASpace, flags}`.
const CMD_DMA_INVALIDATE_TLB: u32 = 0x0080_180C;

/// Refuse pinning `bytes` more guest RAM when the host would keep less than [`RAM_FLOOR`]
/// available (checked when a `DMA_MAP` is answered; the registrar pins later).
pub fn check_ram_floor(bytes: u64) -> Result<()> {
    let avail = meminfo_kib("MemAvailable:") * KIB;
    if avail < bytes.saturating_add(RAM_FLOOR) {
        bail!(
            "refused: pinning {} MiB of guest RAM would leave the host {} MiB available, below the {} MiB floor (MemAvailable {} MiB)",
            bytes / MIB,
            avail.saturating_sub(bytes) / MIB,
            RAM_FLOOR / MIB,
            avail / MIB
        );
    }
    Ok(())
}

fn meminfo_kib(key: &str) -> u64 {
    std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with(key))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|v| v.parse().ok())
        })
        .unwrap_or(0)
}

/// `nr_foll_pin_acquired`, `nr_foll_pin_released` (host-wide, batched per CPU).
pub fn foll_pins() -> (u64, u64) {
    let s = std::fs::read_to_string("/proc/vmstat").unwrap_or_default();
    let get = |k: &str| {
        s.lines()
            .find(|l| l.starts_with(k))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|v| v.parse().ok())
            .unwrap_or(0u64)
    };
    (get("nr_foll_pin_acquired "), get("nr_foll_pin_released "))
}

/// nvidia-smi's FB free for GPU 0, in bytes (a read-only NVML query).
fn smi_free() -> Result<u64> {
    let out = std::process::Command::new("nvidia-smi")
        .args([
            "-i",
            "0",
            "--query-gpu=memory.free",
            "--format=csv,noheader,nounits",
        ])
        .output()
        .context("run nvidia-smi (the reservation rule reads its FB free)")?;
    if !out.status.success() {
        bail!("nvidia-smi exited with {}", out.status);
    }
    let s = String::from_utf8_lossy(&out.stdout);
    let mib: u64 = s
        .trim()
        .parse()
        .with_context(|| format!("nvidia-smi FB free {s:?}"))?;
    Ok(mib * MIB)
}

/// `NV0041_CTRL_GET_SURFACE_PHYS_ATTR_PARAMS` as bytes (layout in `ver`).
#[repr(C, align(8))]
struct PhysAttr([u8; v::PHYS_ATTR_SIZE]);

impl HostMemory {
    /// A fresh host RM client with device 0 and subdevice 0.
    pub fn open(privilege: Privilege) -> Result<Self> {
        // The version check is start-up's host-ABI selection (hostabi.rs), not the
        // build default's assertion in `RmClient::new` (which panics on 615.71.09).
        crate::hostabi::selected().map_err(|e| anyhow::anyhow!(e))?;
        let mut rm = RmClient::open_without_version_check()
            .map_err(|e| anyhow::anyhow!("host RM client: {e}"))?;
        let gpu = NvDevice::open_gpu(0).map_err(|e| anyhow::anyhow!("open /dev/nvidia0: {e}"))?;
        let gpu_reg = gpu
            .open_for_mapping(rm.ctl())
            .map_err(|e| anyhow::anyhow!("REGISTER_FD: {e}"))?;
        let root = rm.root();
        let device = rm.next_handle();
        let mut dp = sys::NV0080_ALLOC_PARAMETERS::default();
        dp.deviceId = 0;
        // SAFETY: NV0080_ALLOC_PARAMETERS matches NV01_DEVICE_0; no embedded buffers.
        unsafe { rm.alloc(root, device, sys::NV01_DEVICE_0, Some(&mut dp)) }
            .map_err(|e| anyhow::anyhow!("host NV01_DEVICE_0: {e}"))?;
        let subdevice = rm.next_handle();
        let mut sp = sys::NV2080_ALLOC_PARAMETERS::default();
        sp.subDeviceId = 0;
        // SAFETY: NV2080_ALLOC_PARAMETERS matches NV20_SUBDEVICE_0; no embedded buffers.
        unsafe { rm.alloc(device, subdevice, sys::NV20_SUBDEVICE_0, Some(&mut sp)) }
            .map_err(|e| anyhow::anyhow!("host NV20_SUBDEVICE_0: {e}"))?;
        Ok(HostMemory {
            gpu_clock: None,
            rm,
            _gpu: gpu,
            gpu_reg,
            device,
            subdevice,
            privilege,
            reservation: None,
            descriptors: Vec::new(),
            fillers: Vec::new(),
            gathers: Vec::new(),
            gather_keys: std::collections::HashMap::new(),
            gather_cache: GatherCache::new(GATHER_CACHE_MAX),
            gathers_cached: Default::default(),
            gather_cache_stats: [0; 3],
            cacheable_maps: std::sync::atomic::AtomicU64::new(0),
            l2_evicts: (0, 0),
            pending: Vec::new(),
            live: Vec::new(),
            gpa_mappings_frozen: false,
            registrar: None,
            own_tables: None,
            pins_at_open: foll_pins(),
            shut: false,
            closed: false,
            free_failures: Vec::new(),
            fail_closed: None,
            guard: crate::hostfloor::HostGuard::device(),
            limits: crate::limits::HostLimits::default(),
            userd_bar1: crate::hostfloor::HostGuard::bar1_from_env(),
        })
    }

    pub fn privilege(&self) -> &Privilege {
        &self.privilege
    }

    pub fn device(&self) -> u32 {
        self.device
    }

    pub fn subdevice(&self) -> u32 {
        self.subdevice
    }

    pub fn root(&self) -> u32 {
        self.rm.root()
    }

    /// The mirror objects held right now, allocation order.
    pub fn live(&self) -> &[(u32, u32, &'static str)] {
        &self.live
    }

    // ---- raw RM escapes for the mirror objects (mirror.rs) ------------------------

    /// `RM_ALLOC` of `class` under `parent` with `params` (empty: no parameters); the
    /// object is tracked in `live` and freed by [`HostMemory::shutdown`] unless
    /// [`HostMemory::free_object`] frees it first.
    pub fn alloc_object(
        &mut self,
        parent: u32,
        class: u32,
        params: &mut [u8],
        what: &'static str,
    ) -> Result<u32, Status> {
        if self.closed {
            return Err(CLOSED);
        }
        self.admit_class(class, what)?;
        let h = self.rm.next_handle();
        let mut p = sys::NVOS64_PARAMETERS::default();
        p.hRoot = self.rm.root();
        p.hObjectParent = parent;
        p.hObjectNew = h;
        p.hClass = class;
        p.pAllocParms = if params.is_empty() {
            0usize as sys::NvP64
        } else {
            params.as_mut_ptr() as usize as sys::NvP64
        };
        p.pRightsRequested = 0usize as sys::NvP64;
        // SAFETY: NVOS64 is the escape ABI; `params` is the class's whole parameter block,
        // which this crate built (the guest's: `alloc_engine_object`), and RM derives the
        // size from the class.
        if host_call(|| unsafe { self.rm.ctl().ioctl_raw(sys::NV_ESC_RM_ALLOC, &mut p) }).is_err() {
            return Err(0xFFFF_FFFF);
        }
        if p.status as u32 != sys::NV_OK {
            self.guard.note_status(what, p.status as u32, Instant::now());
            return Err(p.status as u32);
        }
        self.gpa_mappings_frozen |= !matches!(what, "os-event" | "usermode");
        self.live.push((parent, h, what));
        Ok(h)
    }

    /// An engine object of the guest's `class` on host channel `channel`, with the guest's
    /// parameters in a block of the host class's size (classes.rs `engine_params`).
    pub fn alloc_engine_object(
        &mut self,
        channel: u32,
        class: u32,
        params: &[u8],
        what: &'static str,
    ) -> Result<u32, Status> {
        let class = crate::board::host_class_of(class);
        let mut p = crate::classes::engine_params(class, params)?;
        self.alloc_object(channel, class, &mut p, what)
    }

    /// `alloc_object` inside one CAP_SYS_ADMIN window (D12). Turing derives a channel's
    /// AUTH_LEVEL from the allocating client's privilege at alloc time
    /// (`kchannelConstruct`, kernel_channel.c:257-287 — a GSP-client channel takes the
    /// caller's `rmclientIsAdmin`, which reads the per-ioctl `secInfo.privLevel` set from
    /// `osIsAdministrator()` = CAP_SYS_ADMIN, escape.c:381), so a privileged host method
    /// such as `MEM_OP MMU_TLB_INVALIDATE` (invalidate.rs) is only accepted on a channel
    /// allocated here. The window covers exactly this one `NV_ESC_RM_ALLOC`.
    pub fn alloc_object_admin(
        &mut self,
        parent: u32,
        class: u32,
        params: &mut [u8],
        what: &'static str,
    ) -> Result<u32, Status> {
        if self.closed {
            return Err(CLOSED);
        }
        self.admit_class(class, what)?;
        let h = self.rm.next_handle();
        let mut p = sys::NVOS64_PARAMETERS::default();
        p.hRoot = self.rm.root();
        p.hObjectParent = parent;
        p.hObjectNew = h;
        p.hClass = class;
        p.pAllocParms = if params.is_empty() {
            0usize as sys::NvP64
        } else {
            params.as_mut_ptr() as usize as sys::NvP64
        };
        p.pRightsRequested = 0usize as sys::NvP64;
        let rm = &self.rm;
        // SAFETY: as `alloc_object`; the admin window is raised only around this ioctl.
        let ioctl = self
            .privilege
            .with_admin(|| unsafe { rm.ctl().ioctl_raw(sys::NV_ESC_RM_ALLOC, &mut p) });
        match ioctl {
            Ok(Ok(())) => {}
            Ok(Err(_)) => return Err(0xFFFF_FFFF),
            Err(_) => return Err(0xFFFF_FFFD),
        }
        if p.status as u32 != sys::NV_OK {
            self.guard.note_status(what, p.status as u32, Instant::now());
            return Err(p.status as u32);
        }
        self.gpa_mappings_frozen |= !matches!(what, "os-event" | "usermode");
        self.live.push((parent, h, what));
        Ok(h)
    }

    /// The floor's admission of an allocation of `class` (hostfloor.rs). Event and
    /// usermode objects hold no VRAM and pass; everything else (VA spaces with their page
    /// directories, virtual objects, TSGs, channels with their instance blocks and
    /// context buffers, engine objects) is checked.
    fn admit_class(&self, class: u32, what: &str) -> Result<(), Status> {
        if class == sys::NV01_EVENT_OS_EVENT || class == sys::VOLTA_USERMODE_A {
            return Ok(());
        }
        self.limits.admit(what, &self.live)?;
        self.admit(what)
    }

    /// The VM's share of the host (limits.rs).
    pub fn limits(&self) -> &crate::limits::HostLimits {
        &self.limits
    }

    /// Admit one host allocation or map outside the reservation (hostfloor.rs): the
    /// host's free VRAM, cached for a short TTL, against the floor.
    pub fn admit(&self, what: &str) -> Result<(), Status> {
        if what == crate::limits::GR_GROUP {
            self.guard.refresh();
        }
        let (need, reserve) = (crate::limits::vram_need(what), crate::limits::map_reserve(what));
        self.guard.admit_below(what, need, reserve, Instant::now(), || self.heap_free())
    }

    /// The host's `HEAP_FREE` in bytes (read-only `FB_GET_INFO_V2`), `None` when the
    /// control fails.
    pub fn heap_free(&self) -> Option<u64> {
        self.fb_info(&[v::FB_INFO_HEAP_FREE]).ok().map(|v| v[0] * KIB)
    }

    /// The floor's counters and its last free size.
    pub fn guard(&self) -> &crate::hostfloor::HostGuard {
        &self.guard
    }

    /// The host's VRAM and BAR1 figures in bytes, read-only (`FB_GET_INFO_V2`): total,
    /// heap free, BAR1 size, BAR1 available. For the soak line (soak.rs).
    pub fn host_figures(&self) -> Option<crate::soak::HostFigures> {
        let i = self
            .fb_info(&[
                v::FB_INFO_TOTAL_RAM_SIZE,
                v::FB_INFO_HEAP_FREE,
                FB_INFO_BAR1_SIZE,
                FB_INFO_BAR1_AVAIL_SIZE,
            ])
            .ok()?;
        Some(crate::soak::HostFigures {
            vram_total: i[0] * KIB,
            vram_free: i[1] * KIB,
            bar1_total: i[2] * KIB,
            bar1_free: i[3] * KIB,
        })
    }

    /// What this client holds on the host, for the soak line (soak.rs): the RM objects by
    /// group, the registered guest RAM, the gathers, the pins and the floor's counters.
    pub fn soak_held(&self) -> crate::soak::HostHeld {
        let mut objects = std::collections::BTreeMap::new();
        for (_, _, what) in &self.live {
            *objects.entry(crate::soak::group_of(what)).or_insert(0) += 1;
        }
        let g = self.guard.stats();
        crate::soak::HostHeld {
            objects,
            descriptors: self.descriptors.len() + self.fillers.len(),
            pinned_bytes: self.pinned_bytes(),
            gathers: self.gathers.len() + self.gather_cache.len(),
            foll_pin: self.foll_pin_delta(),
            floor_refused: g.refused(),
            no_memory: g.rm_no_memory,
        }
    }

    /// `nr_foll_pin_acquired - nr_foll_pin_released` now minus the same at open (host-wide
    /// counters; the other VMs' pins move it too).
    pub fn foll_pin_delta(&self) -> i64 {
        let (a, r) = foll_pins();
        let (a0, r0) = self.pins_at_open;
        (a as i64 - r as i64) - (a0 as i64 - r0 as i64)
    }

    /// Allocate an `NV50_MEMORY_VIRTUAL` reservation of `size` inside `vaspace` and
    /// return `(handle, base VA)` (RM writes the base back into the alloc params). The
    /// shadow VA space (`shadow.rs`) maps the guest's set-A into this range at fixed VAs.
    pub fn alloc_virtual(&mut self, vaspace: u32, size: u64) -> Result<(u32, u64), Status> {
        let mut p = sys::NV_MEMORY_ALLOCATION_PARAMS::default();
        p.owner = u32::from_le_bytes(*b"cara");
        p.type_ = sys::NVOS32_TYPE_IMAGE as u32;
        p.flags = sys::NVOS32_ALLOC_FLAGS_VIRTUAL as u32;
        p.attr = nvos32_attr::LOCATION.set(sys::NVOS32_ATTR_LOCATION_PCI as u32)
            | nvos32_attr::PAGE_SIZE.set(sys::NVOS32_ATTR_PAGE_SIZE_4KB as u32);
        p.size = size;
        p.hVASpace = vaspace;
        let device = self.device();
        // SAFETY: plain-data alloc params viewed as bytes for the escape ABI.
        let bytes = unsafe {
            std::slice::from_raw_parts_mut(
                &mut p as *mut _ as *mut u8,
                std::mem::size_of::<sys::NV_MEMORY_ALLOCATION_PARAMS>(),
            )
        };
        let h = self.alloc_object(device, sys::NV50_MEMORY_VIRTUAL, bytes, "shadow-virtual")?;
        Ok((h, p.offset))
    }

    /// Allocate an `NV50_MEMORY_VIRTUAL` reservation of `size` **fixed at VA `va`** inside
    /// `vaspace`. `page_bytes` is the page-size attribute: 4 KiB, 64 KiB or 2 MiB, or
    /// `None` for `PAGE_SIZE_DEFAULT` (RM locks both 4 KiB and big pages for the range,
    /// the page size is chosen at each map, `gvaspaceApplyDefaultAlignment_IMPL`). A
    /// `DMA_OFFSET_FIXED` map only lands inside the VA range a virtual object reserved
    /// (`dma.c:157-158`, NV_ERR_INVALID_OFFSET otherwise), so the shadow route reserves
    /// one object per 2 MiB region at its VA. `force_align` sets
    /// `ALIGNMENT_FORCE` with the page size as alignment, for an object smaller than the
    /// VAS's compression-page alignment (legal: under D16 nothing is compressed, and under
    /// D16b a compressible leaf is a 64 KiB or 2 MiB page at its own alignment, a multiple
    /// of the 64 KiB compression page). Returns the handle, or the status (a refusal is a
    /// VA collision with the server-reserved range or the host RM's own context VAs).
    pub fn alloc_virtual_fixed(
        &mut self,
        vaspace: u32,
        va: u64,
        size: u64,
        page_bytes: Option<u64>,
        force_align: bool,
    ) -> Result<u32, Status> {
        self.alloc_virtual_fixed_as(
            vaspace,
            va,
            size,
            page_bytes,
            force_align,
            false,
            "shadow-virtual-fixed",
        )
    }

    /// [`Self::alloc_virtual_fixed`] for an owned-GFXP buffer of a slot (gfxpslot.rs), tracked
    /// as `gfxp-virtual`: the teardown fails closed while one is live (its context may still
    /// reference the slot's pages in the reservation).
    pub fn alloc_gfxp_virtual(&mut self, vaspace: u32, va: u64, size: u64) -> Result<u32, Status> {
        self.alloc_virtual_fixed_as(vaspace, va, size, Some(0x1000), false, false, "gfxp-virtual")
    }

    /// A placeholder that only holds `[va, va + size)` and is never mapped: 4 KiB pages, on any
    /// 4 KiB boundary, and lazy, so the RM makes no page tables for it
    /// (`gvaspaceAlloc_IMPL`, gpu_vaspace.c:1274 of 620.85.02). Otherwise it reserves the
    /// tables of the whole range at the allocation and clears every entry at the free.
    pub fn alloc_placeholder(&mut self, vaspace: u32, va: u64, size: u64) -> Result<u32, Status> {
        self.alloc_virtual_fixed_as(vaspace, va, size, Some(0x1000), true, true, "shadow-virtual-fixed")
    }

    #[allow(clippy::too_many_arguments)]
    fn alloc_virtual_fixed_as(
        &mut self,
        vaspace: u32,
        va: u64,
        size: u64,
        page_bytes: Option<u64>,
        force_align: bool,
        lazy: bool,
        what: &'static str,
    ) -> Result<u32, Status> {
        let (page_attr, attr2) = match page_bytes {
            None => (sys::NVOS32_ATTR_PAGE_SIZE_DEFAULT, 0),
            Some(0x1000) => (sys::NVOS32_ATTR_PAGE_SIZE_4KB, 0),
            Some(0x1_0000) => (sys::NVOS32_ATTR_PAGE_SIZE_BIG, 0),
            Some(_) => (sys::NVOS32_ATTR_PAGE_SIZE_HUGE, v::ATTR2_PAGE_SIZE_HUGE_2MB),
        };
        let mut p = sys::NV_MEMORY_ALLOCATION_PARAMS::default();
        p.owner = OWNER_TAG;
        p.type_ = sys::NVOS32_TYPE_IMAGE as u32;
        p.flags =
            sys::NVOS32_ALLOC_FLAGS_VIRTUAL as u32 | sys::NVOS32_ALLOC_FLAGS_FIXED_ADDRESS_ALLOCATE;
        if force_align {
            p.flags |= sys::NVOS32_ALLOC_FLAGS_ALIGNMENT_FORCE;
            p.alignment = page_bytes.unwrap_or(0x1000);
        }
        if lazy {
            p.flags |= sys::NVOS32_ALLOC_FLAGS_LAZY;
        }
        p.attr = nvos32_attr::LOCATION.set(sys::NVOS32_ATTR_LOCATION_PCI as u32)
            | nvos32_attr::PAGE_SIZE.set(page_attr);
        p.attr2 = attr2;
        p.size = size;
        p.offset = va;
        p.hVASpace = vaspace;
        let device = self.device();
        // SAFETY: plain-data alloc params viewed as bytes for the escape ABI.
        let bytes = unsafe {
            std::slice::from_raw_parts_mut(
                &mut p as *mut _ as *mut u8,
                std::mem::size_of::<sys::NV_MEMORY_ALLOCATION_PARAMS>(),
            )
        };
        self.alloc_object(device, sys::NV50_MEMORY_VIRTUAL, bytes, what)
    }

    /// Allocate a **sparse** `NV50_MEMORY_VIRTUAL` fixed at `[va, va + size)` inside
    /// `vaspace` (`NVOS32_ALLOC_FLAGS_SPARSE`, nvos.h:1414-1418): the RM sparsifies the
    /// range at once (`gvaspaceAlloc_IMPL`, gpu_vaspace.c:1394-1425, `mmuWalkSparsify`), so
    /// an unmapped VA in it reads zero and drops a write without a fault. A map into the
    /// object leaves the rest sparse, an unmap returns its VA to sparse (`gvaspaceUnmap_IMPL`,
    /// gpu_vaspace.c:2084-2088), and the free clears the sparse state (`mmuWalkUnmap` in
    /// `_gvaspaceReleaseUnreservedPTEs`, gpu_vaspace.c:4863-4868). No privilege is checked on
    /// the path (`stdmemValidateParams`, `virtmemAllocResources`).
    ///
    /// The page-size attribute follows the range, because the RM rounds a size up to the
    /// largest page it may map there (`gvaspaceApplyDefaultAlignment_IMPL`,
    /// gpu_vaspace.c:1723-1738) and more than the guest's range must never be sparse:
    /// - whole 2 MiB units: `PAGE_SIZE_DEFAULT` (the RM takes 2 MiB as the largest page for a
    ///   size of 2 MiB and more, `memmgrDeterminePageSize_IMPL`): 4 KiB, 64 KiB and 2 MiB maps;
    /// - 64 KiB aligned, under 2 MiB: `PAGE_SIZE_DEFAULT` at a forced 64 KiB alignment: 4 KiB
    ///   and 64 KiB maps;
    /// - anything else: `PAGE_SIZE_4KB` at a forced 4 KiB alignment: 4 KiB maps.
    ///
    /// `LAZY` keeps the RM from reserving page-table memory for the whole range at 4 KiB
    /// pages (`gvaspaceReserveMempool_IMPL`, gpu_vaspace.c:5063-5066; 512 MiB for a 256 GiB
    /// directory entry): tables are made when a leaf is mapped. The reply's offset and size
    /// are checked against the request; an object that came out larger is freed again and
    /// [`SPARSE_MISFIT`] returned.
    pub fn alloc_sparse_fixed(&mut self, vaspace: u32, va: u64, size: u64) -> Result<u32, Status> {
        const BIG: u64 = 0x1_0000;
        const HUGE: u64 = 2 << 20;
        let aligned = |g: u64| va % g == 0 && size % g == 0;
        let (page_attr, align) = if size == 0 || !aligned(0x1000) {
            return Err(0x1f); // NV_ERR_INVALID_ARGUMENT
        } else if aligned(HUGE) {
            (sys::NVOS32_ATTR_PAGE_SIZE_DEFAULT, None)
        } else if aligned(BIG) && size < HUGE {
            (sys::NVOS32_ATTR_PAGE_SIZE_DEFAULT, Some(BIG))
        } else {
            (sys::NVOS32_ATTR_PAGE_SIZE_4KB, Some(0x1000))
        };
        let mut p = sys::NV_MEMORY_ALLOCATION_PARAMS::default();
        p.owner = OWNER_TAG;
        p.type_ = sys::NVOS32_TYPE_IMAGE as u32;
        p.flags = sys::NVOS32_ALLOC_FLAGS_VIRTUAL as u32
            | sys::NVOS32_ALLOC_FLAGS_FIXED_ADDRESS_ALLOCATE
            | sys::NVOS32_ALLOC_FLAGS_SPARSE
            | sys::NVOS32_ALLOC_FLAGS_LAZY;
        if let Some(a) = align {
            p.flags |= sys::NVOS32_ALLOC_FLAGS_ALIGNMENT_FORCE;
            p.alignment = a;
        }
        p.attr = nvos32_attr::LOCATION.set(sys::NVOS32_ATTR_LOCATION_PCI as u32)
            | nvos32_attr::PAGE_SIZE.set(page_attr);
        p.size = size;
        p.offset = va;
        p.hVASpace = vaspace;
        let device = self.device();
        // SAFETY: plain-data alloc params viewed as bytes for the escape ABI; RM writes the
        // VA and the size it took back (virtual_mem.c:608-609).
        let bytes = unsafe {
            std::slice::from_raw_parts_mut(
                &mut p as *mut _ as *mut u8,
                std::mem::size_of::<sys::NV_MEMORY_ALLOCATION_PARAMS>(),
            )
        };
        let h = self.alloc_object(device, sys::NV50_MEMORY_VIRTUAL, bytes, "shadow-virtual-sparse")?;
        if p.offset != va || p.size != size {
            let _ = self.free_object(h);
            return Err(SPARSE_MISFIT);
        }
        Ok(h)
    }

    /// `NV50_MEMORY_VIRTUAL` of `size` bytes (4 KiB pages, 4 KiB aligned) wherever the VA
    /// space's allocator puts it (not fixed): its handle and VA. The shadow's probe of the
    /// host RM's first fit (mirror.rs `place_video_object`); the caller frees it.
    pub fn alloc_virtual_probe(&mut self, vaspace: u32, size: u64) -> Result<(u32, u64), Status> {
        let mut p = sys::NV_MEMORY_ALLOCATION_PARAMS::default();
        p.owner = OWNER_TAG;
        p.type_ = sys::NVOS32_TYPE_IMAGE as u32;
        p.flags = sys::NVOS32_ALLOC_FLAGS_VIRTUAL as u32 | sys::NVOS32_ALLOC_FLAGS_ALIGNMENT_FORCE;
        p.alignment = 0x1000;
        p.attr = nvos32_attr::LOCATION.set(sys::NVOS32_ATTR_LOCATION_PCI as u32)
            | nvos32_attr::PAGE_SIZE.set(sys::NVOS32_ATTR_PAGE_SIZE_4KB);
        p.size = size;
        p.hVASpace = vaspace;
        let device = self.device();
        // SAFETY: plain-data alloc params viewed as bytes for the escape ABI; RM writes the
        // chosen VA back into `offset` (virtual_mem.c:609).
        let bytes = unsafe {
            std::slice::from_raw_parts_mut(
                &mut p as *mut _ as *mut u8,
                std::mem::size_of::<sys::NV_MEMORY_ALLOCATION_PARAMS>(),
            )
        };
        let h = self.alloc_object(device, sys::NV50_MEMORY_VIRTUAL, bytes, "shadow-virtual-probe")?;
        Ok((h, p.offset))
    }

    /// `RM_UNMAP_MEMORY_DMA` (NVOS47) of the mapping of `h_mem` at VA `va`, `length`
    /// bytes, from the virtual object `h_dma` (the inverse of [`Self::map_dma_fixed`];
    /// RM also splits a larger mapping, `virtmemUnmapFrom_IMPL`). RM invalidates the
    /// TLB of the VAS itself unless `defer` sets `NVOS47_FLAGS_DEFER_TLB_INVALIDATION`
    /// (nvos.h:2192, bit 0; honoured by `dmaFreeMapping_GM107`,
    /// virt_mem_allocator_gm107.c:1579); the caller then owes the VAS one
    /// [`Self::invalidate_vas`] before anything relies on the unmap. Returns the status.
    pub fn unmap_dma(&self, h_dma: u32, h_mem: u32, va: u64, length: u64, defer: bool) -> Status {
        if self.closed {
            return CLOSED;
        }
        let mut p = sys::NVOS47_PARAMETERS::default();
        p.hClient = self.rm.root();
        p.hDevice = self.device();
        p.hDma = h_dma;
        p.hMemory = h_mem;
        p.flags = u32::from(defer) * NVOS47_FLAGS_DEFER_TLB_INVALIDATION_TRUE;
        p.dmaOffset = va;
        p.size = length;
        // SAFETY: NVOS47 is the escape ABI; plain-data params, no host pointers.
        match host_call(|| unsafe {
            self.rm
                .ctl()
                .ioctl_raw(sys::NV_ESC_RM_UNMAP_MEMORY_DMA, &mut p)
        }) {
            Ok(()) => p.status as u32,
            Err(_) => 0xFFFF_FFFF,
        }
    }

    /// `RM_MAP_MEMORY_DMA` (NVOS46) of `h_mem` at `[offset, offset+length)` into `h_dma`
    /// (a virtual reservation, or a VA space) at the **fixed** VA `va`, with the given
    /// `page_size` flag (`nvos46_flags::PAGE_SIZE_*`). Snoop for sysmem, off for vidmem.
    /// Read/write; GPU caching inherits the allocation (volatile for guest RAM) unless
    /// `cache` asks for `NVOS46_FLAGS_GPU_CACHEABLE_YES` (nvos.h:2104-2113; the map's own
    /// volatile bit, virt_mem_allocator_gm107.c:1394-1408). The card's L2 then holds lines of
    /// that memory, and RM neither writes them back nor invalidates them at an unmap or a
    /// free on this chip: the device owes that ([`Self::flush_gpu_cache`]). `defer` sets
    /// `NVOS46_FLAGS_DEFER_TLB_INVALIDATION` (nvos.h:2151,
    /// bit 31): RM then skips its flush and VAS TLB invalidate after the PTE writes
    /// (`dmaUpdateVASpace_GF100`, virt_mem_allocator_gm107.c:2567-2577), and the caller owes
    /// the VAS one [`Self::invalidate_vas`]. Returns the status.
    #[allow(clippy::too_many_arguments)]
    pub fn map_dma_fixed(
        &self,
        h_dma: u32,
        h_mem: u32,
        offset: u64,
        length: u64,
        va: u64,
        page_size: u32,
        snoop: bool,
        kind: Option<u8>,
        defer: bool,
        cache: bool,
    ) -> Status {
        use nvrm_abi::nvgpu::nvos46_flags as f;
        let mut p = sys::NVOS46_PARAMETERS::default();
        p.hClient = self.rm.root();
        p.hDevice = self.device();
        p.hDma = h_dma;
        p.hMemory = h_mem;
        p.offset = offset;
        p.length = length;
        p.flags = f::ACCESS.set(f::ACCESS_READ_WRITE)
            | f::PAGE_SIZE.set(page_size)
            | f::CACHE_SNOOP.set(if snoop {
                f::CACHE_SNOOP_ENABLE
            } else {
                f::CACHE_SNOOP_DISABLE
            })
            | f::DMA_OFFSET_FIXED.set(f::DMA_OFFSET_FIXED_TRUE)
            | f::DEFER_TLB_INVALIDATION.set(u32::from(defer));
        if cache {
            p.flags |= f::GPU_CACHEABLE.set(f::GPU_CACHEABLE_YES);
            self.cacheable_maps.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        // A guest kind (shadow.rs `kind_override`): NVOS46_FLAGS_PAGE_KIND_OVERRIDE
        // (nvos.h:2114) with `kindOverride` (nvos.h:2178).
        if let Some(k) = kind {
            p.flags |= f::PAGE_KIND_OVERRIDE.set(1);
            p.kindOverride = k as u32;
        }
        p.dmaOffset = va;
        if self.closed {
            return CLOSED;
        }
        // The map may allocate page tables in host VRAM: the floor first (hostfloor.rs).
        if let Err(st) = self.admit("shadow map") {
            return st;
        }
        // SAFETY: NVOS46 is the escape ABI; plain-data params, no host pointers.
        // The caller (shadow.rs) logs a refusal once per leaf, with VA, PA and reason.
        let st = match host_call(|| unsafe {
            self.rm
                .ctl()
                .ioctl_raw(sys::NV_ESC_RM_MAP_MEMORY_DMA, &mut p)
        }) {
            Ok(()) => p.status as u32,
            Err(_) => 0xFFFF_FFFF,
        };
        self.guard.note_status("shadow map", st, Instant::now());
        st
    }

    /// Whether a GPU cacheable map of guest RAM was ever made: the card's L2 may hold lines
    /// of it.
    pub fn l2_may_hold_guest_ram(&self) -> bool {
        self.cacheable_maps.load(std::sync::atomic::Ordering::Relaxed) > 0
    }

    /// Guest RAM is about to be mapped GPU cacheable by page tables of ours. The host RM evicts
    /// the L2 at such a map (`kmemsysNeedInvalidateGpuCacheOnMap_GV100`) and does not see this
    /// one: without the evict the card could read a line from the page's last use.
    pub fn before_own_cacheable_map(&self) -> Status {
        self.cacheable_maps.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        evict_twice(&mut (0, 0), || self.flush_gpu_cache(crate::hostabi::L2Flush::Invalidate)).err().unwrap_or(sys::NV_OK)
    }

    /// Whether the card's L2 writes through (`NV2080_CTRL_CMD_FB_GET_GPU_CACHE_INFO`): on, and
    /// `writeMode` 0. The discrete chips do, the integrated ones write back
    /// (g_kern_mem_sys_nvoc.c `l2WriteMode`).
    pub fn l2_writes_through(&self) -> Result<bool, Status> {
        let mut p = [0u8; 16];
        match self.control(self.subdevice, crate::ver::common::CMD_FB_GET_GPU_CACHE_INFO, &mut p) {
            sys::NV_OK => Ok(l2_info_writes_through(&p)),
            st => Err(st),
        }
    }

    /// `NV2080_CTRL_CMD_FB_FLUSH_GPU_CACHE` on the device's own subdevice: the whole cache,
    /// system-memory aperture, write-back or invalidate (which the host RM promotes to
    /// write-back plus invalidate, kern_mem_sys_gm200.c:83-112). NON_PRIVILEGED (hostabi.rs
    /// `CMD_FB_FLUSH_GPU_CACHE`). Returns the status.
    pub fn flush_gpu_cache(&self, op: crate::hostabi::L2Flush) -> Status {
        let mut p = crate::hostabi::current().flush_gpu_cache(op);
        self.control(self.subdevice, crate::hostabi::CMD_FB_FLUSH_GPU_CACHE, &mut p)
    }

    /// `NV0080_CTRL_CMD_DMA_INVALIDATE_TLB` (ctrl0080dma.h:467-495) on the device for the VA
    /// space `vas`, flags 0 (`_ALL_FALSE`: only that VAS). NON_PRIVILEGED, runs in the kernel
    /// RM (flags 0x10008, g_device_nvoc.c:1144), where `deviceCtrlCmdDmaInvalidateTLB_IMPL`
    /// (dma.c:967-1010) calls `vaspaceInvalidateTlb(PTE_DOWNGRADE)`: the whole VAS
    /// (`_ALL_VA`, kern_gmmu_gm107.c:194), with the membar of a downgrade. The header names
    /// it the companion of the `DEFER_TLB_INVALIDATION` map and unmap flags. The walker root
    /// it invalidates is the root host channels run on for a normal host-managed VAS (the
    /// shadow's; not for an externally-owned one, invalidate.rs). Returns the status.
    pub fn invalidate_vas(&self, vas: u32) -> Status {
        let mut p = [0u8; 8];
        p[0..4].copy_from_slice(&vas.to_le_bytes());
        self.control(self.device(), CMD_DMA_INVALIDATE_TLB, &mut p)
    }

    /// `RM_CONTROL` `cmd` on `object`; returns the status (0xFFFFFFFF when the ioctl failed).
    pub fn control(&self, object: u32, cmd: u32, params: &mut [u8]) -> Status {
        if self.closed {
            return CLOSED;
        }
        let mut p = sys::NVOS54_PARAMETERS::default();
        p.hClient = self.rm.root();
        p.hObject = object;
        p.cmd = cmd;
        p.params = if params.is_empty() {
            std::ptr::null_mut()
        } else {
            params.as_mut_ptr() as usize as sys::NvP64
        };
        p.paramsSize = params.len() as u32;
        // SAFETY: NVOS54 is the escape ABI; `params` is the control's parameter block.
        match host_call(|| unsafe { self.rm.ctl().ioctl_raw(sys::NV_ESC_RM_CONTROL, &mut p) }) {
            Ok(()) => p.status as u32,
            Err(_) => 0xFFFF_FFFF,
        }
    }

    /// A PRIVILEGED control (D12): `cmd` inside one CAP_SYS_ADMIN window.
    pub fn control_admin(&self, object: u32, cmd: u32, params: &mut [u8]) -> Result<Status> {
        self.privilege
            .with_admin(|| self.control(object, cmd, params))
    }

    /// `RM_FREE` of a tracked object (and of everything RM holds under it).
    pub fn free_object(&mut self, handle: u32) -> Result<(), Status> {
        let Some(i) = self.live.iter().rposition(|(_, h, _)| *h == handle) else {
            return Err(0xFFFF_FFFE);
        };
        let (parent, _, what) = self.live[i];
        let rm_result = self.rm_free(parent, handle);
        let r = apply_tracked_free(&mut self.live, handle, rm_result);
        if let Err(st) = r {
            self.free_failures
                .push(format!("host {what} {handle:#x}: status {st:#x}"));
        }
        r
    }

    /// Have object `handle` outlive every other one in [`Self::free_live`], which frees the
    /// newest first: the card walks the page tables in it as long as a channel lives.
    pub(crate) fn free_last(&mut self, handle: u32) {
        if let Some(i) = self.live.iter().rposition(|(_, h, _)| *h == handle) {
            self.live[..=i].rotate_right(1);
        }
    }

    pub(crate) fn own_tables(&self) -> Option<&crate::owntables::Machine> {
        self.own_tables.as_ref()
    }

    pub(crate) fn own_tables_slot(&mut self) -> &mut Option<crate::owntables::Machine> {
        &mut self.own_tables
    }

    /// Admit a BAR1 window of `len` bytes for page tables.
    pub(crate) fn admit_table_window(&self, len: u64) -> Result<(), Status> {
        self.userd_bar1.admit("page table BAR1 window", len, Instant::now(), || {
            self.fb_info(&[FB_INFO_BAR1_AVAIL_SIZE]).ok().map(|v| v[0] * KIB)
        })
    }

    /// Host frees that failed so far (each makes the teardown fail closed).
    pub fn free_failures(&self) -> &[String] {
        &self.free_failures
    }

    /// Why the teardown failed closed, if it did: the process must exit non-zero.
    pub fn fail_closed(&self) -> Option<&str> {
        self.fail_closed.as_deref()
    }

    fn rm_free(&self, parent: u32, handle: u32) -> Result<(), Status> {
        if self.closed {
            return Err(CLOSED);
        }
        let mut p = sys::NVOS00_PARAMETERS::default();
        p.hRoot = self.rm.root();
        p.hObjectParent = parent;
        p.hObjectOld = handle;
        // SAFETY: NVOS00 carries only handles and status.
        if host_call(|| unsafe { self.rm.ctl().ioctl_raw(sys::NV_ESC_RM_FREE, &mut p) }).is_err() {
            return Err(0xFFFF_FFFF);
        }
        if p.status as u32 == sys::NV_OK {
            Ok(())
        } else {
            Err(p.status as u32)
        }
    }

    /// Free every mirror object, newest first (channels before their TSGs and VA
    /// spaces). Returns one line per object.
    pub fn free_live(&mut self) -> Vec<String> {
        let mut log = Vec::new();
        let mut live = std::mem::take(&mut self.live);
        let (_, failed) = free_lifo_until_error(&mut live, |(parent, h, what)| {
            self.rm_free(parent, h)
                .inspect(|()| log.push(format!("freed host {what} {h:#x}")))
                .inspect_err(|st| {
                    log.push(format!("ERROR freeing host {what} {h:#x}: status {st:#x}"));
                    self.free_failures
                        .push(format!("host {what} {h:#x}: status {st:#x}"));
                })
        });
        self.live = live;
        if failed.is_some() {
            log.push(format!(
                "stopped host object teardown with {} object(s) still live",
                self.live.len()
            ));
        }
        log
    }

    /// An OS descriptor over `len` bytes of the device's own mapping of guest RAM at
    /// `host_va` (a guest USERD or error notifier in sysmem, cuda-path.md §4.1).
    pub fn guest_page_object(
        &mut self,
        host_va: *mut u8,
        len: u64,
        what: &'static str,
    ) -> Result<u32> {
        let h = self.os_descriptor(host_va, len)?;
        self.gpa_mappings_frozen |= !matches!(what, "os-event" | "usermode");
        self.live.push((self.device, h, what));
        Ok(h)
    }

    /// A zeroed page of the device's own memory as an OS descriptor under the device
    /// ([`DevicePage`]). Not guest RAM, so it does not freeze the guest's GPA mappings.
    pub fn device_page_object(&mut self, what: &'static str) -> Result<(u32, DevicePage)> {
        self.device_pages_object(what, DevicePage::LEN)
    }

    /// [`Self::device_page_object`] of `len` bytes, whole pages.
    pub fn device_pages_object(&mut self, what: &'static str, len: usize) -> Result<(u32, DevicePage)> {
        // SAFETY: a fresh anonymous shared mapping; checked below.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED | libc::MAP_ANONYMOUS | libc::MAP_POPULATE,
                -1,
                0,
            )
        };
        if p == libc::MAP_FAILED {
            bail!("device page: mmap: {}", std::io::Error::last_os_error());
        }
        let page = DevicePage { ptr: p.cast(), len };
        let h = self.os_descriptor(page.ptr, len as u64)?;
        self.live.push((self.device, h, what));
        Ok((h, page))
    }

    /// A sampled read of the whole reservation through BAR1 (P20 item 4b): every 16 MiB
    /// a 2 MiB window, its first 64 KiB read; counts the P20 pattern records and the
    /// non-zero dwords. Only with `CARAXES_P20_SCAN=1` (at the reservation and before its
    /// free). Read-only; the windows are dropped before returning.
    pub fn scan_reservation(&mut self, when: &str) -> Option<String> {
        if std::env::var("CARAXES_P20_SCAN").as_deref() != Ok("1") {
            return None;
        }
        let r = self.reservation.clone()?;
        let t = Instant::now();
        let (mut records, mut nonzero, mut bytes, mut windows, mut refused) = (0u64, 0u64, 0u64, 0u32, 0u32);
        let mut hit_offsets = Vec::new();
        let mut buf = vec![0u8; SCAN_READ];
        let mut off = 0;
        while off < r.size {
            match self.map_reservation(off, (2 * MIB) as usize) {
                Ok(w) => {
                    windows += 1;
                    w.read(off, &mut buf);
                    let (rec, nz) = count_pattern(&buf);
                    if rec > 0 && hit_offsets.len() < 8 {
                        hit_offsets.push(off);
                    }
                    records += rec;
                    nonzero += nz;
                    bytes += SCAN_READ as u64;
                }
                Err(_) => refused += 1,
            }
            off += SCAN_STEP;
        }
        Some(format!(
            "P20 scan {when}: reservation [{:#x}, {:#x}) sampled {} KiB in {windows} window(s) ({refused} refused): {records} pattern record(s), {nonzero} non-zero dword(s) of {}{} in {} ms",
            r.base,
            r.end(),
            bytes / KIB,
            bytes / 4,
            if hit_offsets.is_empty() {
                String::new()
            } else {
                format!(
                    " (records at offsets {})",
                    hit_offsets
                        .iter()
                        .map(|o| format!("{o:#x}"))
                        .collect::<Vec<_>>()
                        .join(" ")
                )
            },
            t.elapsed().as_millis()
        ))
    }

    /// A BAR1 window onto `len` bytes at `offset` of another vidmem object of this client
    /// (the compression probe's, examples/comp-slice-probe.rs). The window's offsets are the
    /// object's.
    pub fn map_object(&self, handle: u32, offset: u64, len: usize) -> Result<Window, Status> {
        if self.closed {
            return Err(CLOSED);
        }
        map_window(
            self.rm.ctl(),
            &self._gpu,
            self.rm.root(),
            self.device,
            handle,
            offset,
            len,
        )
    }

    /// A compressed object of one compression page, and what the host granted for it. In 1:1
    /// mode that holds for every page of the card (compslice.rs).
    fn compressed_mark(&mut self) -> std::result::Result<(u32, crate::compslice::Grant), String> {
        use crate::compslice as c;
        let mut p = sys::NV_MEMORY_ALLOCATION_PARAMS::default();
        p.owner = OWNER_TAG;
        p.type_ = sys::NVOS32_TYPE_IMAGE;
        p.attr = nvos32_attr::LOCATION.set(sys::NVOS32_ATTR_LOCATION_VIDMEM)
            | nvos32_attr::PHYSICALITY.set(sys::NVOS32_ATTR_PHYSICALITY_CONTIGUOUS)
            | nvos32_attr::PAGE_SIZE.set(sys::NVOS32_ATTR_PAGE_SIZE_BIG)
            | c::ATTR_COMPR_DISABLE_PLC_ANY << c::ATTR_COMPR_SHIFT;
        // `ZBC_SKIP_ZBCREFCOUNT` stays `_NO`: it counts as a ZBC surface.
        debug_assert_eq!(p.attr2 & c::ATTR2_ZBC_SKIP_ZBCREFCOUNT, 0);
        p.size = c::COMPR_PAGE;
        let h = self.rm.next_handle();
        // SAFETY: NV_MEMORY_ALLOCATION_PARAMS matches NV01_MEMORY_LOCAL_USER; no pointers.
        unsafe { self.rm.alloc(self.device, h, v::NV01_MEMORY_LOCAL_USER, Some(&mut p)) }
            .map_err(|e| format!("the host gave no compressed page ({e})"))?;
        let g = self.query_grant(h, p.offset, c::COMPR_PAGE, p.attr, p.attr2, p.format);
        if let Err(why) = g.verdict() {
            let _ = self.rm.free(h);
            return Err(format!("the host's grant does not isolate a slice ({why}); {}", g.describe()));
        }
        Ok((h, g))
    }

    /// Read back what the host granted for the compressed vidmem object `handle` at host
    /// `[base, base + size)`, returned `attr`, `attr2` and kind `kind` (compslice.rs `Grant`):
    /// `GET_SURFACE_INFO` ATTRS and COMPR_COVERAGE and `GET_SURFACE_COMPRESSION_COVERAGE` on
    /// the object, `FB_GET_INFO_V2` 1TO1_COMPTAG_ENABLED and COMPRESSION_SIZE on the
    /// subdevice. Read-only, every control NON_PRIVILEGED.
    pub fn query_grant(
        &self,
        handle: u32,
        base: u64,
        size: u64,
        attr: u32,
        attr2: u32,
        kind: u32,
    ) -> crate::compslice::Grant {
        use crate::compslice as c;
        let mut g = c::Grant {
            base,
            size,
            attr,
            attr2,
            kind,
            ..Default::default()
        };
        // NV0041_CTRL_GET_SURFACE_INFO_PARAMS {surfaceInfoListSize u32 @0, surfaceInfoList
        // NvP64 @8}; the RM copies the list in and out (embedded_param_copy.c:545-555).
        let mut list = [
            sys::NVXXXX_CTRL_XXX_INFO { index: c::SURFACE_INFO_ATTRS, data: 0 },
            sys::NVXXXX_CTRL_XXX_INFO { index: c::SURFACE_INFO_COMPR_COVERAGE, data: 0 },
        ];
        let mut sp = [0u8; 16];
        sp[0..4].copy_from_slice(&(list.len() as u32).to_le_bytes());
        sp[8..16].copy_from_slice(&(list.as_mut_ptr() as usize as u64).to_le_bytes());
        g.statuses[0] = self.control(handle, c::CMD_GET_SURFACE_INFO, &mut sp);
        g.surface_attrs = list[0].data;
        g.coverage_64k = list[1].data;
        // {hSubDevice u32 @0 (0: the object's GPU), lineMin @4, lineMax @8, format @12}.
        let mut cp = [0u8; 16];
        g.statuses[1] = self.control(handle, c::CMD_GET_SURFACE_COMPRESSION_COVERAGE, &mut cp);
        let rd = |o: usize| u32::from_le_bytes(cp[o..o + 4].try_into().unwrap());
        (g.line_min, g.line_max, g.format) = (rd(4), rd(8), rd(12));
        match self.fb_info(&[c::FB_INFO_1TO1_COMPTAG_ENABLED, c::FB_INFO_COMPRESSION_SIZE]) {
            Ok(v) => (g.one_to_one, g.compression_size) = (v[0], v[1]),
            Err(_) => g.statuses[2] = 0xFFFF_FFFF,
        }
        g
    }

    /// Write zeros over the whole slot through BAR1 windows, one at a time (unless
    /// [`SLOT_CLEAR_ENV`] is 0): the host scrubs what it frees, but not what was never freed
    /// since its driver loaded. This is the device's own guarantee, after the allocation,
    /// before the free and between two clients of one process. The windows are uncompressed:
    /// the comptags of the slot are the host's to clear, at its free (compslice.rs).
    /// `Err` when a window is refused.
    pub fn clear_slice(&mut self, when: &str) -> Result<String, String> {
        let r = self.reservation.clone().ok_or("no reservation")?;
        if !slot_clear(std::env::var(SLOT_CLEAR_ENV).ok().as_deref()) {
            return Ok(format!("slot: not cleared {when} ({SLOT_CLEAR_ENV}=0)"));
        }
        let t = Instant::now();
        let step = crate::fb::CLEAR_WINDOW as u64;
        let windows = clear_pieces(r.size, step, |off, len| {
            self.map_reservation(off, len).map(|w| w.fill_zero(off, len))
        })
        .map_err(|(off, len, st)| {
            format!(
                "BAR1 window at slice offset {off:#x} (+{len:#x}) refused {st:#x} after {} MiB",
                off / MIB
            )
        })?;
        Ok(format!(
            "slot: cleared [{:#x}, {:#x}) {when}: zeros through {windows} BAR1 window(s) of {} MiB in {} ms",
            r.base,
            r.end(),
            step / MIB,
            t.elapsed().as_millis()
        ))
    }

    /// `NV0080_CTRL_CMD_DMA_GET_PTE_INFO` (read-only) of `va` in the VA space `vas`: the
    /// PTE blocks of every page size, or the status. The host RM flags it test-only
    /// (compslice.rs `CMD_DMA_GET_PTE_INFO`).
    pub fn pte_info(&self, vas: u32, va: u64) -> Result<[crate::compslice::PteBlock; 5], Status> {
        #[repr(C, align(8))]
        struct Params([u8; crate::compslice::PTE_INFO_SIZE]);
        let mut p = Params(crate::compslice::pte_info_params(vas, va));
        match self.control(self.device, crate::compslice::CMD_DMA_GET_PTE_INFO, &mut p.0) {
            sys::NV_OK => Ok(crate::compslice::parse_pte_info(&p.0)),
            st => Err(st),
        }
    }

    /// Map `len` bytes of the reservation at reservation offset `offset` through BAR1.
    pub fn map_reservation(&mut self, offset: u64, len: usize) -> Result<Window, Status> {
        let r = self.reservation.as_ref().ok_or(0xFFFF_FFFEu32)?;
        map_window(
            self.rm.ctl(),
            &self._gpu,
            self.rm.root(),
            self.device,
            r.handle,
            offset,
            len,
        )
    }

    /// Allocate and CPU-map one host-private USERD page in vidmem. Turing's PBDMA USERD
    /// address is 40 bits and 512-byte aligned (`NV_PPBDMA_USERD_{HI_,}ADDR`), so an RM
    /// reply outside that range is freed and refused. The object is tracked in `live` and
    /// must be consumed by [`Self::free_host_userd`] before HostMemory teardown.
    pub fn alloc_host_userd(&mut self) -> Result<HostUserd, Status> {
        const PAGE: u64 = 4096;
        self.guard
            .admit("host-userd", PAGE, Instant::now(), || self.heap_free())?;
        if let Err(st) = self.userd_bar1.admit(
            "host USERD BAR1 window",
            PAGE,
            Instant::now(),
            || self.fb_info(&[FB_INFO_BAR1_AVAIL_SIZE]).ok().map(|v| v[0] * KIB),
        ) {
            self.guard.credit(PAGE);
            return Err(st);
        }
        let mut p = sys::NV_MEMORY_ALLOCATION_PARAMS::default();
        p.owner = OWNER_TAG;
        p.type_ = sys::NVOS32_TYPE_IMAGE;
        p.flags = sys::NVOS32_ALLOC_FLAGS_PERSISTENT_VIDMEM;
        p.attr = nvos32_attr::LOCATION.set(sys::NVOS32_ATTR_LOCATION_VIDMEM)
            | nvos32_attr::PHYSICALITY.set(sys::NVOS32_ATTR_PHYSICALITY_CONTIGUOUS)
            | nvos32_attr::PAGE_SIZE.set(sys::NVOS32_ATTR_PAGE_SIZE_4KB);
        p.size = PAGE;
        // SAFETY: NV_MEMORY_ALLOCATION_PARAMS is the plain-data allocation block of
        // NV01_MEMORY_LOCAL_USER.
        let params = unsafe {
            std::slice::from_raw_parts_mut(
                &mut p as *mut _ as *mut u8,
                std::mem::size_of::<sys::NV_MEMORY_ALLOCATION_PARAMS>(),
            )
        };
        let handle = match self.alloc_object(
            self.device,
            v::NV01_MEMORY_LOCAL_USER,
            params,
            "host-userd",
        ) {
            Ok(handle) => handle,
            Err(st) => {
                self.userd_bar1.credit(PAGE);
                self.guard.credit(PAGE);
                return Err(st);
            }
        };
        let contiguous =
            nvos32_attr::PHYSICALITY.get(p.attr) == sys::NVOS32_ATTR_PHYSICALITY_CONTIGUOUS;
        if !valid_host_userd(p.offset, p.size, contiguous) {
            if self.free_object(handle).is_ok() {
                self.guard.credit(PAGE);
            }
            self.userd_bar1.credit(PAGE);
            return Err(sys::NV_ERR_INVALID_ADDRESS as u32);
        }
        let window = match map_window(
            self.rm.ctl(),
            &self._gpu,
            self.rm.root(),
            self.device,
            handle,
            0,
            PAGE as usize,
        ) {
            Ok(window) => window,
            Err(status) => {
                if self.free_object(handle).is_ok() {
                    self.guard.credit(PAGE);
                }
                self.userd_bar1.note_status("host USERD BAR1 window", status, Instant::now());
                self.userd_bar1.credit(PAGE);
                return Err(status);
            }
        };
        Ok(HostUserd { handle, gpu_addr: p.offset, window })
    }

    /// Drop a host USERD's BAR1 mapping before freeing its tracked RM allocation.
    pub fn free_host_userd(&mut self, userd: HostUserd) -> Result<(), Status> {
        const PAGE: u64 = 4096;
        let HostUserd { handle, window, .. } = userd;
        drop(window);
        self.userd_bar1.credit(PAGE);
        let r = self.free_object(handle);
        if r.is_ok() {
            self.guard.credit(PAGE);
        }
        r
    }

    /// A mapper for BAR1 windows of the reservation that holds its own duplicates of the
    /// client's FDs, so the FB store maps windows without the `HostMemory` lock. The
    /// shadow sync and the invalidator hold that lock while they walk the FB; a window
    /// map from inside the walk locked it again and deadlocked the server thread once
    /// BAR1 ran short (P20, docs/caraxes/parallel.md §2).
    pub fn reservation_mapper(&self) -> Result<ReservationMapper, Status> {
        let r = self.reservation.as_ref().ok_or(0xFFFF_FFFEu32)?;
        Ok(ReservationMapper {
            ctl: self.rm.ctl().try_clone().map_err(|_| 0xFFFF_FFFFu32)?,
            gpu: self._gpu.try_clone().map_err(|_| 0xFFFF_FFFFu32)?,
            root: self.rm.root(),
            device: self.device,
            subdevice: self.subdevice,
            handle: r.handle,
            bar1: crate::hostfloor::HostGuard::bar1_from_env(),
        })
    }

    /// P21: export `[fb, fb + len)` of the reservation as a dma-buf for the guest's
    /// BAR1 region (`Bar1Export`). The range must lie inside the reservation; the
    /// caller has checked it against the usable part (`bar1pool::check_size`).
    pub fn export_bar1_passthrough(&self, fb: u64, len: u64) -> Result<Bar1Export> {
        let r = self
            .reservation
            .as_ref()
            .context("BAR1 passthrough needs the reservation")?;
        if fb < r.base || fb + len > r.base + r.size || len == 0 {
            bail!(
                "BAR1 passthrough [{fb:#x}, {:#x}) is not inside the reservation [{:#x}, {:#x})",
                fb + len,
                r.base,
                r.base + r.size
            );
        }
        let fd = export_dmabuf(&self._gpu, self.rm.root(), r.handle, fb - r.base, len)?;
        Ok(Bar1Export { fd, fb, len })
    }

    /// Private RO physical timer with an independent RM lease. Arcs held by
    /// readers keep that lease alive even after this host-memory client shuts down.
    pub fn gpu_clock(&mut self) -> Result<crate::gpuclock::GpuClock> {
        if self.shut { bail!("host memory already shut down"); }
        crate::hostabi::selected().map_err(anyhow::Error::msg)?;
        if self.gpu_clock.is_none() {
            self.gpu_clock = Some(crate::gpuclock::GpuClock::physical(self._gpu.path())?);
        }
        Ok(self.gpu_clock.as_ref().expect("initialized").clone())
    }

    /// The host doorbell page: `VOLTA_USERMODE_A` under the subdevice, mapped write-only
    /// (nvrm-client `map_doorbell`). Returns the object handle and the mapping.
    pub fn map_doorbell(&mut self) -> Result<(u32, CpuMap)> {
        let h = self
            .alloc_object(self.subdevice, sys::VOLTA_USERMODE_A, &mut [], "usermode")
            .map_err(|st| anyhow::anyhow!("VOLTA_USERMODE_A: status {st:#x}"))?;
        let map = nvrm_client::mem::map_doorbell(&self.rm, &self._gpu, self.subdevice, h)
            .map_err(|e| anyhow::anyhow!("map the host doorbell: {e}"))?;
        Ok((h, map))
    }

    /// A host OS event on the subdevice's `notifier` (an `NV2080_NOTIFIERS_*` index, with
    /// `NV01_EVENT_NONSTALL_INTR` or-ed in for the engine's non-stall interrupt), armed to
    /// repeat. The event is bound to its own ctl fd, which `poll` then wakes.
    pub fn os_event(&mut self, notifier: u32, id: u32) -> Result<OsEvent> {
        let ctl = NvDevice::open_ctl().map_err(|e| anyhow::anyhow!("event ctl: {e}"))?;
        let mut a = nvrm_abi::nvgpu::IoctlAllocOsEvent {
            h_client: self.rm.root(),
            h_device: self.subdevice,
            fd: id,
            status: 0,
        };
        // SAFETY: nv_ioctl_alloc_os_event_t is this escape's ABI.
        unsafe { ctl.ioctl_raw(nvrm_abi::nvgpu::NV_ESC_ALLOC_OS_EVENT, &mut a) }
            .map_err(|e| anyhow::anyhow!("ALLOC_OS_EVENT: {e}"))?;
        if a.status != sys::NV_OK {
            bail!("ALLOC_OS_EVENT: status {:#x}", a.status);
        }
        let mut ep = sys::NV0005_ALLOC_PARAMETERS::default();
        ep.hParentClient = self.rm.root();
        ep.hSrcResource = self.subdevice;
        ep.hClass = sys::NV01_EVENT_OS_EVENT;
        ep.notifyIndex = notifier;
        ep.data = id as usize as sys::NvP64;
        let size = std::mem::size_of::<sys::NV0005_ALLOC_PARAMETERS>();
        // SAFETY: a plain-data parameter block viewed as bytes for the raw alloc.
        let bytes = unsafe { std::slice::from_raw_parts_mut(&mut ep as *mut _ as *mut u8, size) };
        let handle = self
            .alloc_object(self.subdevice, sys::NV01_EVENT_OS_EVENT, bytes, "os-event")
            .map_err(|st| {
                anyhow::anyhow!("NV01_EVENT_OS_EVENT notifier {notifier:#x}: status {st:#x}")
            })?;
        // Armed to repeat. The subdevice keeps one action per notifier, set only from
        // DISABLE (subdevice_ctrl_event_kernel.c: "must be in disabled state to transition
        // to an active state", NV_ERR_INVALID_STATE otherwise), and freeing an event does
        // not disarm it (notifyActions is reset only when the subdevice is constructed).
        // A notifier an earlier mirror of this client armed (before a function-level
        // reset) is disarmed and armed again; without that the event never fires.
        let armed = match arm_notification(|action| self.set_notification(notifier, action)) {
            Ok(a) => a,
            Err(why) => {
                let _ = self.free_object(handle);
                bail!("EVENT_SET_NOTIFICATION notifier {notifier:#x}: {why}; event freed");
            }
        };
        Ok(OsEvent {
            ctl,
            id,
            handle,
            notifier,
            armed,
        })
    }

    /// `NV2080_CTRL_CMD_EVENT_SET_NOTIFICATION` on the subdevice: `notifier` (the
    /// `NV01_EVENT_NONSTALL_INTR` flag is not part of the index) to `action`
    /// ([`NOTIFICATION_DISABLE`], [`NOTIFICATION_REPEAT`]). Returns the RM status.
    pub fn set_notification(&mut self, notifier: u32, action: u32) -> u32 {
        // NV2080_CTRL_EVENT_SET_NOTIFICATION_PARAMS {event u32 @0, action u32 @4,
        // bNotifyState u8 @8, info32 u32 @12, info16 u16 @16} = 20 bytes
        // (ctrl2080event.h; host-exec.rs EventSetNotification).
        let mut sn = [0u8; 20];
        sn[0..4].copy_from_slice(&(notifier & 0xFFFF).to_le_bytes());
        sn[4..8].copy_from_slice(&action.to_le_bytes());
        sn[8] = (action != NOTIFICATION_DISABLE) as u8;
        self.control(self.subdevice, v::CMD_EVENT_SET_NOTIFICATION, &mut sn)
    }

    pub fn reservation(&self) -> Option<&Reservation> {
        self.reservation.as_ref()
    }

    pub fn descriptors(&self) -> &[Descriptor] {
        &self.descriptors
    }

    pub fn pinned_bytes(&self) -> u64 {
        self.descriptors.iter().map(|d| d.range.size).sum()
    }

    /// `FB_GET_INFO_V2` for `indices` (KiB values).
    fn fb_info(&self, indices: &[u32]) -> Result<Vec<u64>> {
        let mut p = sys::NV2080_CTRL_FB_GET_INFO_V2_PARAMS::default();
        p.fbInfoListSize = indices.len() as u32;
        for (i, &x) in indices.iter().enumerate() {
            p.fbInfoList[i].index = x;
        }
        // SAFETY: the typed parameter struct of this control; plain data.
        unsafe {
            self.rm
                .control(self.subdevice, v::CMD_FB_GET_INFO_V2, &mut p)
        }
        .map_err(|e| anyhow::anyhow!("FB_GET_INFO_V2: {e}"))?;
        Ok((0..indices.len())
            .map(|i| p.fbInfoList[i].data as u64)
            .collect())
    }

    /// `FB_GET_FB_REGION_INFO`: (base, limit, reserved) per region.
    fn fb_regions(&self) -> Result<Vec<(u64, u64, u64)>> {
        let mut p = v::FbRegionInfoParams::default();
        // SAFETY: the typed parameter struct of this control; plain data.
        unsafe {
            self.rm
                .control(self.subdevice, v::CMD_FB_GET_FB_REGION_INFO, &mut p)
        }
        .map_err(|e| anyhow::anyhow!("FB_GET_FB_REGION_INFO: {e}"))?;
        let n = (p.numFBRegions as usize).min(p.fbRegion.len());
        Ok(p.fbRegion[..n]
            .iter()
            .map(|r| (r.base, r.limit, r.reserved))
            .collect())
    }

    /// Reserve `size` bytes of VRAM at the top of the host's FB heap region by the rule
    /// of host-facts.md §3: `[E - S, E)` with E the region end aligned down to 2 MiB,
    /// refused unless `S + 1 GiB` is free by both `HEAP_FREE` and nvidia-smi, fixed
    /// address and physically contiguous, no floating fallback, the reply checked.
    /// `slot` n places it n profile sizes lower, `[E - (n+1)S, E - nS)` (P20: one slot
    /// per VM, stacked downward; slot 0 is the range above). `compression`
    /// [`Mode::Slice`](crate::compslice::Mode) lets the guest compress in it (decision
    /// D16b): what the host grants for one compressed page must pass
    /// [`Grant::verdict`](crate::compslice::Grant::verdict), anything else is refused and
    /// the reservation freed. The default mode keeps the reservation then, without compression. The reservation itself is uncompressed in every mode, so the
    /// CPU sees its bytes as they are. It is cleared through its own BAR1 windows
    /// ([`Self::clear_slice`]). Returns the log lines.
    pub fn reserve(
        &mut self,
        size: u64,
        slot: u32,
        compression: crate::compslice::Mode,
    ) -> Result<Vec<String>> {
        let mut log = Vec::new();
        if self.reservation.is_some() {
            bail!("a reservation is already held");
        }
        match std::fs::read_to_string(HOST_PARAMS) {
            Ok(text) => log.extend(host_scrubs(&text).map_err(|e| anyhow::anyhow!("refused: {e}"))?),
            Err(e) => log.push(format!("WARNING {HOST_PARAMS}: {e}; whether the host scrubs freed VRAM is not checked")),
        }
        let s = size.div_ceil(HUGE) * HUGE;
        let regions = self.fb_regions()?;
        log.push(format!(
            "host FB regions: {}",
            regions
                .iter()
                .map(|(b, l, r)| format!("[{b:#x}, {:#x}] reserved {r:#x}", l))
                .collect::<Vec<_>>()
                .join(", ")
        ));
        let &(heap_base, heap_limit, _) = regions
            .iter()
            .rfind(|r| r.2 == 0)
            .context("the host reports no non-reserved FB region")?;
        let region_end = heap_limit + 1;
        let (base, e) =
            slot_range(heap_base, region_end, s, slot).map_err(|e| anyhow::anyhow!(e))?;
        let info = self.fb_info(&[
            v::FB_INFO_TOTAL_RAM_SIZE,
            v::FB_INFO_HEAP_FREE,
            v::FB_INFO_HEAP_BASE_KB,
            v::FB_INFO_LARGEST_FREE_REGION_SIZE_KB,
            v::FB_INFO_LARGEST_FREE_REGION_BASE_KB,
        ])?;
        let (total, heap_free) = (info[0] * KIB, info[1] * KIB);
        // LARGEST_FREE_REGION_BASE_KB is relative to the PMA region at HEAP_BASE_KB
        // (host-facts.md H3).
        let largest = format!(
            "largest free region {} MiB at {:#x}",
            info[3] / 1024,
            (info[2] + info[4]) * KIB
        );
        let smi_free = smi_free()?;
        let f = heap_free.min(smi_free);
        log.push(format!(
            "host VRAM: total {} MiB, HEAP_FREE {} MiB, nvidia-smi free {} MiB, {largest}; request {} MiB at [{base:#x}, {e:#x}) (slot {slot}, heap region end {region_end:#x})",
            total / MIB,
            heap_free / MIB,
            smi_free / MIB,
            s / MIB
        ));
        // The floor of the whole device life (hostfloor.rs) or the 1 GiB headroom,
        // whichever keeps more.
        self.guard
            .check_reservation(s, f, VRAM_HEADROOM)
            .map_err(|e| anyhow::anyhow!(e))?;
        let mut p = sys::NV_MEMORY_ALLOCATION_PARAMS::default();
        p.owner = OWNER_TAG;
        p.type_ = sys::NVOS32_TYPE_IMAGE;
        p.flags = sys::NVOS32_ALLOC_FLAGS_FIXED_ADDRESS_ALLOCATE;
        p.attr = nvos32_attr::LOCATION.set(sys::NVOS32_ATTR_LOCATION_VIDMEM)
            | nvos32_attr::PHYSICALITY.set(sys::NVOS32_ATTR_PHYSICALITY_CONTIGUOUS)
            | nvos32_attr::PAGE_SIZE.set(sys::NVOS32_ATTR_PAGE_SIZE_HUGE);
        // Uncompressed also under D16b: the CPU's windows take the object's kind, and must
        // read what lies in the memory (compslice.rs, "The CPU's view").
        p.attr2 = v::ATTR2_PAGE_SIZE_HUGE_2MB;
        p.size = s;
        p.offset = base;
        let h = self.rm.next_handle();
        let t = Instant::now();
        // SAFETY: NV_MEMORY_ALLOCATION_PARAMS matches NV01_MEMORY_LOCAL_USER; no pointers.
        let r = unsafe {
            self.rm
                .alloc(self.device, h, v::NV01_MEMORY_LOCAL_USER, Some(&mut p))
        };
        let alloc_ms = t.elapsed().as_millis();
        if let Err(e) = r {
            bail!(
                "refused: the host RM did not give [{base:#x}, {e_:#x}) ({err}); the host holds part of the range or the heap is fragmented ({largest}); no floating fallback (the guest's FB layout is fixed at start)",
                e_ = base + s,
                err = e
            );
        }
        let contiguous =
            nvos32_attr::PHYSICALITY.get(p.attr) == sys::NVOS32_ATTR_PHYSICALITY_CONTIGUOUS;
        if p.offset != base || !contiguous {
            let got = p.offset;
            let _ = self.rm.free(h);
            bail!(
                "refused: the reservation came back at {got:#x} (asked {base:#x}), attr {:#x} (contiguous {contiguous}); freed",
                p.attr
            );
        }
        log.push(format!(
            "reserved host VRAM [{base:#x}, {:#x}) ({} MiB, slot {slot}), handle {h:#x}, attr {:#x} attr2 {:#x}, contiguous, in {alloc_ms} ms",
            base + s,
            s / MIB,
            p.attr,
            p.attr2
        ));
        use crate::compslice::Mode;
        let (compression, compressed_mark) = match compression {
            Mode::Off => (None, None),
            wanted => match self.compressed_mark() {
                Ok((mark, g)) => {
                    log.push(g.describe());
                    (Some(g.for_slice(base, s)), Some(mark))
                }
                Err(why) if wanted == Mode::IfGranted => {
                    log.push(format!("WARNING no compression for this VM: {why}"));
                    (None, None)
                }
                Err(why) => {
                    let _ = self.rm.free(h);
                    bail!("refused: {}=slice, but {why}; freed", crate::compslice::ENV);
                }
            },
        };
        self.reservation = Some(Reservation {
            handle: h,
            base,
            size: s,
            region_end,
            host_fb_total: total,
            heap_free,
            smi_free,
            alloc_ms,
            compression,
            compressed_mark,
        });
        // D16b (d): the device's own clear, before anything else uses the slot.
        match self.clear_slice("after the allocation") {
            Ok(l) => log.push(l),
            Err(e) => {
                let _ = self.rm.free(h);
                if let Some(mark) = compressed_mark {
                    let _ = self.rm.free(mark);
                }
                self.reservation = None;
                bail!("refused: the slot could not be cleared after the allocation ({e}); freed");
            }
        }
        if let Some(l) = self.scan_reservation("after the reservation") {
            log.push(l);
        }
        Ok(log)
    }

    /// One OS descriptor over `len` bytes at `host_va` (the device's own mapping of the
    /// guest RAM fd): pins the pages and maps them into the GPU's IOMMU domain
    /// (sysmem-iova.md §2). The flags are Leandro v1's (host_pool.rs `OSDESC_FLAGS`).
    fn os_descriptor(&mut self, host_va: *mut u8, len: u64) -> Result<u32> {
        let h = self.rm.next_handle();
        let mut w = Nvos02WithFd::default();
        w.params.hRoot = self.rm.root();
        w.params.hObjectParent = self.device;
        w.params.hObjectNew = h;
        w.params.hClass = sys::NV01_MEMORY_SYSTEM_OS_DESCRIPTOR;
        w.params.flags = nvos02_flags::PHYSICALITY.set(1)
            | nvos02_flags::LOCATION.set(0)
            | nvos02_flags::COHERENCY.set(1)
            | nvos02_flags::MAPPING.set(nvos02_flags::MAPPING_NO_MAP);
        w.params.pMemory = host_va as usize as sys::NvP64;
        w.params.limit = len - 1;
        w.fd = -1;
        // SAFETY: NVOS02-with-fd is this escape's ABI; `host_va..+len` is the device's
        // live shared mapping of guest RAM, which stays mapped until the descriptor is
        // freed (release_region runs before the munmap).
        unsafe { self.gpu_reg.ioctl_raw(sys::NV_ESC_RM_ALLOC_MEMORY, &mut w) }
            .map_err(|e| anyhow::anyhow!("RM_ALLOC_MEMORY: {e}"))?;
        nvrm_abi::check_status(sys::NV_ESC_RM_ALLOC_MEMORY, w.params.status)
            .map_err(|e| anyhow::anyhow!("OS descriptor of {len:#x} bytes: {e}"))?;
        // RM_ALLOC_MEMORY bypasses RmClient::alloc; its tree does not know the handle,
        // so free() falls back to the root as parent; the device is the real parent.
        Ok(h)
    }

    /// A **gather descriptor** (docs/caraxes/memory-model.md §7): one
    /// `NV01_MEMORY_SYSTEM_OS_DESCRIPTOR` whose offsets `0, 4 KiB, 8 KiB, ...` are the guest
    /// pages `pages` in the given order, so that one `RM_MAP_MEMORY_DMA` maps a VA stretch
    /// whose guest pages are scattered. Every page must lie wholly inside one registered
    /// guest-RAM descriptor, named by its handle and page-aligned offset (the shadow filter's
    /// answer, shadow.rs `resolve_leaf`); anything else is refused before any system call.
    /// The pages are placed back to back in a fresh VA window of the device with
    /// `mremap(old_size 0)` of the device's own shared mapping of guest RAM (a second mapping
    /// of the same pages, mremap(2); consecutive pages in one call), the descriptor is made
    /// over the window (the RM pins the pages and maps them for the GPU, as for a registered
    /// chunk), and the window is unmapped again: the RM holds the pages by their page array
    /// from then on (`os_lock_user_pages`), not by the VA, so no mapping accumulates. The
    /// pages are this VM's registered guest RAM, already pinned; the GPU reaches the same
    /// pages through the descriptor's own IOVAs. Freed with [`Self::free_gather`], after
    /// every mapping of it is gone.
    ///
    /// `cached`: for GPU cacheable maps. The gather is then the pages' one address on the
    /// card (cachehome.rs), so no L2 line may be left from before: neither under their
    /// descriptor's IOVAs nor, for one from the cache, under its own.
    pub fn gather(&mut self, pages: &[(u32, u64)], cached: bool) -> Result<u32, String> {
        if cached && self.l2_may_hold_guest_ram() {
            let mut evicts = self.l2_evicts;
            let r = evict_before_reuse(&mut evicts, || write_back_and_invalidate(|op| self.flush_gpu_cache(op)));
            self.l2_evicts = evicts;
            r.map_err(|e| format!("{e:#}"))?;
        }
        let h = self.gather_pages(pages)?;
        if cached {
            self.gathers_cached.insert(h);
        }
        Ok(h)
    }

    fn gather_pages(&mut self, pages: &[(u32, u64)]) -> Result<u32, String> {
        const PAGE: u64 = 4096;
        if pages.is_empty() {
            return Err("no page".into());
        }
        let mut host: Vec<usize> = Vec::with_capacity(pages.len());
        for &(h, off) in pages {
            let d = self
                .descriptors
                .iter()
                .find(|d| d.handle == h)
                .ok_or_else(|| format!("handle {h:#x} is not a registered guest-RAM descriptor"))?;
            if off % PAGE != 0 || off.checked_add(PAGE).is_none_or(|e| e > d.range.size) || d.host_va == 0 {
                return Err(format!("offset {off:#x} is not a page of descriptor {h:#x}"));
            }
            host.push(d.host_va + off as usize);
        }
        // The same pages in the same order as a gather the shadow freed: that descriptor
        // again (it maps exactly these pages of this VM's registered guest RAM).
        if let Some((k, h)) = self.gather_cache.take(pages) {
            self.gathers.push(h);
            self.gather_keys.insert(h, k);
            self.gather_cache_stats[0] += 1;
            crate::profile::record(
                crate::profile::Key::Window("gather: taken from the cache (units: pages)"),
                std::time::Duration::ZERO,
                pages.len() as u64,
                None,
                "",
            );
            return Ok(h);
        }
        self.gather_cache_stats[1] += 1;
        let len = pages.len() * PAGE as usize;
        // SAFETY: an anonymous PROT_NONE reservation; mremap places pages inside it below.
        let win = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
                -1,
                0,
            )
        };
        if win == libc::MAP_FAILED {
            return Err(format!("window mmap: {}", std::io::Error::last_os_error()));
        }
        let unmap = |w: *mut libc::c_void| {
            // SAFETY: the window mapped above, `len` bytes.
            unsafe { libc::munmap(w, len) };
        };
        let mut i = 0usize;
        while i < host.len() {
            let mut j = i + 1;
            while j < host.len() && host[j] == host[j - 1] + PAGE as usize {
                j += 1;
            }
            let dst = win.cast::<u8>().wrapping_add(i * PAGE as usize);
            // SAFETY: old_size 0 duplicates the device's MAP_SHARED mapping of guest RAM
            // (`host[i]..` lies in a registered descriptor's mapping, checked above) at
            // `dst`, inside the window this function owns.
            let got = unsafe {
                libc::mremap(
                    host[i] as *mut libc::c_void,
                    0,
                    (j - i) * PAGE as usize,
                    libc::MREMAP_MAYMOVE | libc::MREMAP_FIXED,
                    dst.cast::<libc::c_void>(),
                )
            };
            if got != dst.cast::<libc::c_void>() {
                let e = std::io::Error::last_os_error();
                unmap(win);
                return Err(format!("mremap of page {i}: {e}"));
            }
            i = j;
        }
        let r = self.os_descriptor(win.cast(), len as u64);
        unmap(win);
        let h = r.map_err(|e| format!("{e:#}"))?;
        self.gathers.push(h);
        self.gather_keys.insert(h, pages.to_vec());
        Ok(h)
    }

    /// The shadow is done with a gather descriptor (its last mapping is gone): kept in the
    /// cache for the same pages again (`Self::gather_cache`); the oldest cached one beyond
    /// [`GATHER_CACHE_MAX`] is freed (unpins its page references). Returns the status.
    pub fn free_gather(&mut self, h: u32) -> Status {
        if !self.gathers.contains(&h) {
            return 0xFFFF_FFFE;
        }
        if let Some(k) = self.gather_keys.remove(&h) {
            if let Some(i) = self.gathers.iter().position(|g| *g == h) {
                self.gathers.swap_remove(i);
            }
            let mut st = sys::NV_OK;
            if let Some(old) = self.gather_cache.put(k, h) {
                self.gather_cache_stats[2] += 1;
                self.gathers.push(old);
                st = self.free_gather_now(old);
            }
            return st;
        }
        self.free_gather_now(h)
    }

    /// Free the oldest cached gather descriptor for good; a failed free keeps it tracked
    /// as live (fail closed: a guest-RAM mapping change is refused while it stands).
    fn free_cached_gather(&mut self) -> bool {
        let Some(h) = self.gather_cache.pop_oldest() else {
            return true;
        };
        self.gathers.push(h);
        self.free_gather_now(h) == sys::NV_OK
    }

    /// Free every cached gather descriptor (before a guest-RAM mapping change and at the
    /// teardown). Whether all went.
    pub fn flush_gather_cache(&mut self) -> bool {
        while !self.gather_cache.is_empty() {
            if !self.free_cached_gather() {
                return false;
            }
        }
        true
    }

    /// The gather cache's line for the exit summary.
    pub fn gather_cache_line(&self) -> String {
        let [hits, made, evicted] = self.gather_cache_stats;
        format!(
            "gather descriptors: {made} made, {hits} taken from the cache of freed ones, {evicted} evicted, {} cached now (at most {GATHER_CACHE_MAX})",
            self.gather_cache.len()
        )
    }

    fn free_gather_now(&mut self, h: u32) -> Status {
        if !self.gathers.contains(&h) {
            return 0xFFFF_FFFE;
        }
        let result = match self.gathers_cached.contains(&h) {
            true => self.free_descriptor(h),
            false => self.rm_free_descriptor(h),
        };
        match apply_leaf_free(&mut self.gathers, &h, result) {
            Ok(()) => {
                self.gathers_cached.remove(&h);
                sys::NV_OK
            }
            Err(e) => {
                self.free_failures.push(format!("host gather descriptor {h:#x}: {e:#}"));
                0xFFFF_FFFF
            }
        }
    }

    fn free_descriptor(&mut self, h: u32) -> Result<()> {
        // A descriptor's pages lose their IOVAs with it. After a GPU cacheable map the card's
        // L2 may hold lines of them, which RM neither writes back nor drops at the free
        // (mem_desc.c:1466, osmemdesc.c:1185-1232): write back and invalidate first. The L2 of
        // the discrete chips is write-through (g_kern_mem_sys_nvoc.c `l2WriteMode`), so there
        // the lines are clean; a write-back L2 needs this.
        if self.l2_may_hold_guest_ram() {
            let mut evicts = self.l2_evicts;
            let r = evict_before_free(&mut evicts, || {
                write_back_and_invalidate(|op| self.flush_gpu_cache(op))
            });
            self.l2_evicts = evicts;
            r?;
            // Without a host mirror object no engine can fill the cache from guest RAM again.
            if self.live.is_empty() {
                self.cacheable_maps.store(0, std::sync::atomic::Ordering::Relaxed);
            }
        }
        self.rm_free_descriptor(h)
    }

    /// The free itself. Alone only for a gather descriptor that was never mapped cacheable:
    /// no L2 line carries its IOVA.
    fn rm_free_descriptor(&mut self, h: u32) -> Result<()> {
        let mut p = sys::NVOS00_PARAMETERS::default();
        p.hRoot = self.rm.root();
        p.hObjectParent = self.device;
        p.hObjectOld = h;
        // SAFETY: NVOS00 carries only handles and status.
        unsafe { self.rm.ctl().ioctl_raw(sys::NV_ESC_RM_FREE, &mut p) }
            .map_err(|e| anyhow::anyhow!("RM_FREE: {e}"))?;
        nvrm_abi::check_status(sys::NV_ESC_RM_FREE, p.status)
            .map_err(|e| anyhow::anyhow!("RM_FREE of descriptor {h:#x}: {e}"))
    }

    /// The IOVA of `offsets` of descriptor `h`, in one privileged window.
    fn phys_attr(&self, h: u32, offsets: &[u64]) -> Result<Vec<(u32, u64, u32)>> {
        let root = self.rm.root();
        let ctl = self.rm.ctl();
        self.privilege.with_admin(|| {
            offsets
                .iter()
                .map(|&off| {
                    let mut a = PhysAttr([0; v::PHYS_ATTR_SIZE]);
                    a.0[v::PHYS_ATTR_MEM_OFFSET..][..8].copy_from_slice(&off.to_le_bytes());
                    let mut p = sys::NVOS54_PARAMETERS::default();
                    p.hClient = root;
                    p.hObject = h;
                    p.cmd = v::CMD_GET_SURFACE_PHYS_ATTR;
                    p.params = a.0.as_mut_ptr() as usize as sys::NvP64;
                    p.paramsSize = v::PHYS_ATTR_SIZE as u32;
                    // SAFETY: NVOS54 escape with the 48-byte parameter block above.
                    let ok = unsafe { ctl.ioctl_raw(sys::NV_ESC_RM_CONTROL, &mut p) }.is_ok();
                    let rd64 = |o: usize| u64::from_le_bytes(a.0[o..o + 8].try_into().unwrap());
                    let rd32 = |o: usize| u32::from_le_bytes(a.0[o..o + 4].try_into().unwrap());
                    (
                        if ok { p.status } else { 0xFFFF_FFFF },
                        rd64(v::PHYS_ATTR_MEM_OFFSET),
                        rd32(v::PHYS_ATTR_MEM_APERTURE),
                    )
                })
                .collect()
        })
    }

    /// Register guest RAM `[gpa, gpa + size)`, mapped by the device at `host_va`, in
    /// 1 GiB chunks aligned in guest physical space. Each chunk must come back as one
    /// IOVA range (checked at offset 0, every 128 MiB and the last page); anything else
    /// is refused and the chunks of this call are freed again. Refused as well when the
    /// pinning would leave the host less than 4 GiB of available RAM.
    pub fn register(
        &mut self,
        gpa: u64,
        size: u64,
        host_va: *mut u8,
    ) -> Result<(Vec<DmaRange>, Vec<String>)> {
        // The guest's RAM size, from the launcher: with it the registration is one linear
        // IOVA offset for the whole guest (docs/caraxes/mapping.md §5).
        let total = std::env::var("CARAXES_GUEST_RAM_BYTES")
            .ok()
            .and_then(|v| v.parse::<u64>().ok());
        let Some(total) = total else {
            return self.register_chunks(gpa, size, host_va, HUGE);
        };
        self.pending.push((gpa, size, host_va as usize));
        let have: u64 = self.pending.iter().map(|z| z.1).sum();
        if have < total {
            return Ok((
                Vec::new(),
                vec![format!(
                    "guest RAM {gpa:#x}+{size:#x}: registration deferred until all {} MiB are mapped ({} MiB so far), so the whole guest gets one IOVA offset",
                    total / MIB,
                    have / MIB
                )],
            ));
        }
        let zones = std::mem::take(&mut self.pending);
        match self.register_linear(&zones) {
            Ok(r) => Ok(r),
            Err(e) => {
                // Fall back to the per-zone chunks (descending IOVAs): the guest still
                // runs, and a buffer crossing a chunk stays refused by the filter.
                let mut log = vec![format!(
                    "ERROR hostmem: linear registration failed ({e:#}); falling back to independent 1 GiB chunks (a guest buffer crossing a chunk boundary keeps no valid IOVA and is refused)"
                )];
                let mut ranges = Vec::new();
                for (g, sz, va) in zones {
                    let (r, l) = self.register_chunks(g, sz, va as *mut u8, HUGE)?;
                    ranges.extend(r);
                    log.extend(l);
                }
                Ok((ranges, log))
            }
        }
    }

    /// Register every guest RAM zone so that IOVA = GPA + one offset for the whole guest
    /// (docs/caraxes/mapping.md §5, parallel.md §8.2). A descriptor gets one IOVA range,
    /// size-aligned and allocated top-down (sysmem-iova.md §1.4, §2), so the 1 GiB chunks
    /// are registered from the highest GPA down, and the holes between zones get filler
    /// descriptors of the same size: each chunk then lands right below the previous one.
    /// The result is checked (every chunk's IOVA minus its GPA must be the same); on a
    /// mismatch everything is freed and an error returned.
    fn register_linear(
        &mut self,
        zones: &[(u64, u64, usize)],
    ) -> Result<(Vec<DmaRange>, Vec<String>)> {
        let mut log = Vec::new();
        let total: u64 = zones.iter().map(|z| z.1).sum();
        let avail = meminfo_kib("MemAvailable:") * KIB;
        if avail < total + RAM_FLOOR {
            bail!(
                "refused: pinning {} MiB of guest RAM would leave the host {} MiB available, below the {} MiB floor",
                total / MIB,
                avail.saturating_sub(total) / MIB,
                RAM_FLOOR / MIB
            );
        }
        let mut zs = zones.to_vec();
        zs.sort_by_key(|z| z.0);
        for z in &zs {
            if z.0 % HUGE != 0 || z.1 % HUGE != 0 {
                bail!("guest RAM region {:#x}+{:#x} is not 2 MiB aligned", z.0, z.1);
            }
        }
        // Pieces: (gpa, len, Some(host va) for guest RAM, None for a hole filler).
        let mut pieces: Vec<(u64, u64, Option<usize>)> = Vec::new();
        let split = |a: u64, b: u64, va: Option<usize>, out: &mut Vec<(u64, u64, Option<usize>)>| {
            let mut at = a;
            while at < b {
                let end = ((at / CHUNK + 1) * CHUNK).min(b);
                out.push((at, end - at, va.map(|v| v + (at - a) as usize)));
                at = end;
            }
        };
        for (i, z) in zs.iter().enumerate() {
            split(z.0, z.0 + z.1, Some(z.2), &mut pieces);
            if let Some(n) = zs.get(i + 1) {
                if n.0 > z.0 + z.1 {
                    split(z.0 + z.1, n.0, None, &mut pieces);
                }
            }
        }
        pieces.sort_by_key(|p| std::cmp::Reverse(p.0));
        let pins0 = foll_pins();
        let t = Instant::now();
        let mut descs: Vec<Descriptor> = Vec::new();
        let mut fillers: Vec<Filler> = Vec::new();
        // Pieces placed out of line (another allocation of the host sat in between) stay
        // registered until the end, so the restarted sequence lands below them; then they
        // are freed.
        let mut stale: Vec<u32> = Vec::new();
        let mut stale_fillers: Vec<Filler> = Vec::new();
        let mut restarts = 0usize;
        let result: Result<()> = (|| {
            let mut i = 0usize;
            while i < pieces.len() {
                let (gpa, len, va) = pieces[i];
                let tc = Instant::now();
                let (h, filler) = match va {
                    Some(va) => (self.os_descriptor(va as *mut u8, len)?, None),
                    None => {
                        let f = Filler::new(gpa, len)?;
                        (self.os_descriptor(f.va.cast(), len)?, Some(f))
                    }
                };
                let reg_ms = tc.elapsed().as_millis();
                let mut offsets: Vec<u64> = (0..len).step_by(SAMPLE_STEP as usize).collect();
                offsets.push(len - 4096);
                let answers = match self.phys_attr(h, &offsets) {
                    Ok(a) => a,
                    Err(e) => {
                        let _ = self.free_descriptor(h);
                        return Err(e);
                    }
                };
                let base = answers[0].1;
                if let Some((o, (st, iova, ap))) = offsets
                    .iter()
                    .zip(&answers)
                    .find(|(&o, &(st, iova, ap))| st != 0 || ap != 1 || iova != base + o)
                {
                    let _ = self.free_descriptor(h);
                    bail!("refused: GPA {gpa:#x}+{len:#x} is not one IOVA range: offset {o:#x} gave status {st:#x} aperture {ap} IOVA {iova:#x} (base {base:#x})");
                }
                let expect = descs
                    .first()
                    .map(|d| d.range.iova.wrapping_sub(d.range.gpa))
                    .or_else(|| fillers.first().map(|f| f.iova.wrapping_sub(f.gpa)));
                if let Some(off) = expect.filter(|off| base.wrapping_sub(gpa) != *off) {
                    restarts += 1;
                    log.push(format!(
                        "linear registration: GPA {gpa:#x} landed at IOVA {base:#x} (offset {:#x}, not {off:#x}): a host allocation sits in between; restart {restarts} below it",
                        base.wrapping_sub(gpa)
                    ));
                    stale.push(h);
                    stale.extend(descs.drain(..).map(|d| d.handle));
                    for mut f in fillers.drain(..) {
                        stale.push(f.handle);
                        f.handle = 0;
                        stale_fillers.push(f);
                    }
                    if let Some(f) = filler {
                        stale_fillers.push(f);
                    }
                    if restarts > 4 {
                        bail!("no run of {} free adjacent IOVA slots after {restarts} restarts", pieces.len());
                    }
                    i = 0;
                    continue;
                }
                match filler {
                    Some(mut f) => {
                        f.handle = h;
                        f.iova = base;
                        log.push(format!(
                            "hole filler GPA {gpa:#x}..{:#x} -> IOVA {base:#x}..{:#x} (descriptor {h:#x} over one device-owned 2 MiB page, {reg_ms} ms; never in the guest's table or the filter)",
                            gpa + len,
                            base + len
                        ));
                        fillers.push(f);
                    }
                    None => {
                        let range = DmaRange { gpa, iova: base, size: len };
                        log.push(format!(
                            "placed guest RAM chunk {range} (descriptor {h:#x}, {reg_ms} ms, {} IOVA samples = base + offset)",
                            offsets.len()
                        ));
                        descs.push(Descriptor { handle: h, range, host_va: va.unwrap_or_default() });
                    }
                }
                i += 1;
            }
            Ok(())
        })();
        for h in stale.drain(..) {
            let _ = self.free_descriptor(h);
        }
        drop(stale_fillers);
        let mut offs: Vec<u64> = descs.iter().map(|d| d.range.iova.wrapping_sub(d.range.gpa)).collect();
        offs.extend(fillers.iter().map(|f| f.iova.wrapping_sub(f.gpa)));
        offs.sort_unstable();
        offs.dedup();
        let linear = offs.len() == 1;
        if result.is_err() || !linear {
            for d in descs {
                let _ = self.free_descriptor(d.handle);
            }
            for f in fillers {
                let _ = self.free_descriptor(f.handle);
            }
            result.map_err(|e| anyhow::anyhow!("{e:#}; placements: {}", log.join(" | ")))?;
            bail!("the chunks did not land adjacent: {} distinct IOVA - GPA offsets {:x?}; placements: {}", offs.len(), offs, log.join(" | "));
        }
        let pins1 = foll_pins();
        log.push(format!(
            "guest RAM {} MiB in {} zone(s): {} chunk(s) + {} hole filler(s) registered from the top GPA down in {} ms ({restarts} restart(s)); IOVA = GPA + {:#x} for the whole guest; pinned now {} MiB; host foll_pin acquired +{} released +{}; privileged windows so far {}",
            total / MIB,
            zs.len(),
            descs.len(),
            fillers.len(),
            t.elapsed().as_millis(),
            offs[0],
            (self.pinned_bytes() + total) / MIB,
            pins1.0 - pins0.0,
            pins1.1 - pins0.1,
            self.privilege.windows()
        ));
        descs.sort_by_key(|d| d.range.gpa);
        for d in &descs {
            log.push(format!(
                "registered guest RAM chunk {} (descriptor {:#x}, linear)",
                d.range, d.handle
            ));
        }
        // The guest's table: one entry per contiguous stretch of guest RAM.
        let mut ranges: Vec<DmaRange> = Vec::new();
        for d in &descs {
            match ranges.last_mut() {
                Some(l) if l.gpa + l.size == d.range.gpa && l.iova + l.size == d.range.iova => {
                    l.size += d.range.size
                }
                _ => ranges.push(d.range),
            }
        }
        self.descriptors.extend(descs);
        self.fillers.extend(fillers);
        Ok((ranges, log))
    }

    /// QEMU exposes exact page-aligned fragments, including conventional RAM below
    /// the VGA hole. Its GPA-speaking guest needs no globally linear host IOVA map.
    pub fn register_gpa(
        &mut self, gpa: u64, size: u64, host_va: *mut u8,
    ) -> Result<(Vec<DmaRange>, Vec<String>)> {
        self.check_gpa_mapping_update()?;
        self.register_chunks(gpa, size, host_va, 4096)
    }

    /// A piece of a `DMA_MAP` the device answered before registering it (registrar.rs),
    /// checked by `check_gpa_mapping_update` when it was answered. Host objects made since
    /// cannot reach it: it has no IOVA in the table yet, and the shadow's descriptor snapshot
    /// waits for the registrar (mirror.rs `descs`).
    pub fn register_gpa_queued(
        &mut self,
        gpa: u64,
        size: u64,
        host_va: *mut u8,
    ) -> Result<(Vec<DmaRange>, Vec<String>)> {
        if !self.free_failures.is_empty() {
            bail!("guest RAM registration refused after failed frees");
        }
        self.register_chunks(gpa, size, host_va, 4096)
    }

    pub fn set_registrar(
        &mut self,
        registrar: Option<std::sync::Arc<crate::registrar::Registrar>>,
    ) {
        self.registrar = registrar;
    }

    pub fn registrar(&self) -> Option<std::sync::Arc<crate::registrar::Registrar>> {
        self.registrar.clone()
    }

    /// A mapping change while channels or gather descriptors exist needs quiescing
    /// first. Refuse it before changing any descriptor or CPU mapping.
    pub fn check_gpa_mapping_update(&mut self) -> Result<()> {
        // Cached gather descriptors map no VA; they go before any mapping change.
        self.flush_gather_cache();
        // Events and the subdevice doorbell mapping exist before guest RAM is
        // registered; neither can fetch RAM without a channel.
        if self.gpa_mappings_frozen
            || self.live.iter().any(|(_, _, what)| !matches!(*what, "os-event" | "usermode"))
            || !self.gathers.is_empty() || !self.free_failures.is_empty() {
            bail!("GPA mapping change requires idle host objects and no failed frees");
        }
        Ok(())
    }

    /// The shadow's descriptor snapshot is valid only while its source mappings
    /// remain fixed, even before the first channel has been created.
    pub fn freeze_gpa_mappings(&mut self) {
        self.gpa_mappings_frozen = true;
    }

    /// A new client (vfio-user.rst "Client Disconnection", device.rs `client_gone`): the
    /// old client's mappings may go once no GPU object can use a descriptor any more (the
    /// device model reset freed the mirror's channels, VA spaces and shadows; the events
    /// and the doorbell mapping fetch no RAM). Refused, and still frozen, otherwise.
    pub fn thaw_gpa_mappings(&mut self) -> Result<()> {
        self.flush_gather_cache();
        if self.live.iter().any(|(_, _, what)| !matches!(*what, "os-event" | "usermode"))
            || !self.gathers.is_empty() || !self.free_failures.is_empty() {
            let held: Vec<&str> = self
                .live
                .iter()
                .map(|(_, _, what)| *what)
                .filter(|w| !matches!(*w, "os-event" | "usermode"))
                .collect();
            bail!(
                "GPA mappings stay frozen: {} host object(s) still held ({}), {} gather(s), {} failed free(s)",
                held.len(),
                held.join(", "),
                self.gathers.len(),
                self.free_failures.len()
            );
        }
        self.gpa_mappings_frozen = false;
        Ok(())
    }

    /// Free an exact GPA mapping before its CPU mapping disappears. Failed frees
    /// remain tracked, and the caller must retain the CPU mapping on any error.
    pub fn release_gpa_region(&mut self, gpa: u64, size: u64) -> Result<Vec<String>> {
        self.check_gpa_mapping_update()?;
        let end = gpa.checked_add(size).ok_or_else(|| anyhow::anyhow!("GPA range overflow"))?;
        let mut descriptors = std::mem::take(&mut self.descriptors);
        let result = retire_ram_descriptors(&mut descriptors, gpa, end, |h| self.free_descriptor(h));
        self.descriptors = descriptors;
        result.map_err(|(h, e)| {
            self.free_failures.push(format!("guest RAM descriptor {h:#x}: {e:#}"));
            e
        })
    }

    fn register_chunks(
        &mut self,
        gpa: u64,
        size: u64,
        host_va: *mut u8,
        granule: u64,
    ) -> Result<(Vec<DmaRange>, Vec<String>)> {
        let mut log = Vec::new();
        if size == 0 || size % granule != 0 || gpa % granule != 0
            || (host_va as usize) % 4096 != 0 || gpa.checked_add(size).is_none()
            || (host_va as usize).checked_add(size as usize).is_none()
        {
            bail!("guest RAM region {gpa:#x}+{size:#x} must be nonempty, aligned to {granule:#x}, and not wrap");
        }
        let avail = meminfo_kib("MemAvailable:") * KIB;
        if avail < size + RAM_FLOOR {
            bail!(
                "refused: pinning {} MiB of guest RAM would leave the host {} MiB available, below the {} MiB floor (MemAvailable {} MiB)",
                size / MIB,
                avail.saturating_sub(size) / MIB,
                RAM_FLOOR / MIB,
                avail / MIB
            );
        }
        let pins0 = foll_pins();
        let t = Instant::now();
        let mut out: Vec<Descriptor> = Vec::new();
        let mut at = gpa;
        let result: Result<()> = (|| {
            while at < gpa + size {
                let end = at.saturating_add(CHUNK - at % CHUNK).min(gpa + size);
                let len = end - at;
                let va = host_va.wrapping_add((at - gpa) as usize);
                let tc = Instant::now();
                let h = self.os_descriptor(va, len)?;
                // Own the descriptor before any query can fail. A zero-sized
                // range cannot authorize DMA until its IOVA has been validated.
                out.push(Descriptor {
                    handle: h, range: DmaRange { gpa: at, iova: 0, size: 0 }, host_va: va as usize,
                });
                let reg_ms = tc.elapsed().as_millis();
                let mut offsets: Vec<u64> = (0..len).step_by(SAMPLE_STEP as usize).collect();
                offsets.push(len - 4096);
                let answers = match self.phys_attr(h, &offsets) {
                    Ok(a) => a,
                    Err(e) => return Err(e),
                };
                let base = answers[0].1;
                let bad = offsets
                    .iter()
                    .zip(&answers)
                    .find(|(&o, &(st, iova, ap))| st != 0 || ap != 1 || iova != base + o);
                if let Some((o, (st, iova, ap))) = bad {
                    bail!(
                        "refused: chunk GPA {at:#x}+{len:#x} is not one IOVA range: offset {o:#x} gave status {st:#x} aperture {ap} IOVA {iova:#x} (base {base:#x})"
                    );
                }
                let range = DmaRange {
                    gpa: at,
                    iova: base,
                    size: len,
                };
                log.push(format!(
                    "registered guest RAM chunk {range} (descriptor {h:#x}, {reg_ms} ms, {} IOVA samples = base + offset)",
                    offsets.len()
                ));
                out.last_mut().expect("staged descriptor").range = range;
                at = end;
            }
            Ok(())
        })();
        if let Err(e) = result {
            for d in out {
                if let Err(free) = self.free_descriptor(d.handle) {
                    self.free_failures.push(format!("registration rollback descriptor {:#x}: {free:#}", d.handle));
                    self.descriptors.push(d);
                }
            }
            return Err(e);
        }
        let pins1 = foll_pins();
        log.push(format!(
            "guest RAM {gpa:#x}+{size:#x}: {} chunk(s) in {} ms; pinned now {} MiB; host foll_pin acquired +{} released +{}; privileged windows so far {}",
            out.len(),
            t.elapsed().as_millis(),
            (self.pinned_bytes() + size) / MIB,
            pins1.0 - pins0.0,
            pins1.1 - pins0.1,
            self.privilege.windows()
        ));
        let ranges = out.iter().map(|d| d.range).collect();
        self.descriptors.extend(out);
        Ok((ranges, log))
    }

    /// Free the descriptors inside guest RAM `[gpa, gpa + size)` (before the device
    /// unmaps it). The GPU must be idle on the guest's channels first: in part 1 no
    /// host channel exists (docs/caraxes/memory-model.md §4).
    pub fn release_region(&mut self, gpa: u64, size: u64) -> Vec<String> {
        // Cached gather descriptors pin guest pages and map no VA: they go first.
        self.flush_gather_cache();
        // Deferred zones hold raw CPU pointers too; a later registration must
        // never pin a zone whose DMA_MAP has already gone away.
        self.pending.retain(|(g, s, _)| !(*g < gpa.saturating_add(size) && gpa < g.saturating_add(*s)));
        // Never unpin while a host object that may reach the IOVAs lives (fail closed):
        // the descriptors stay registered (the pages stay pinned, which is safe after the
        // device's munmap) and the teardown frees them after the mirror objects.
        if !self.live.is_empty() || !self.free_failures.is_empty() {
            return vec![format!(
                "guest RAM {gpa:#x}+{size:#x} unmapped by the client while {} host mirror object(s) live and {} free(s) failed: descriptors kept until the teardown (fail closed)",
                self.live.len(),
                self.free_failures.len()
            )];
        }
        let mut descriptors = std::mem::take(&mut self.descriptors);
        let result = retire_ram_descriptors(&mut descriptors, gpa, gpa + size, |h| self.free_descriptor(h));
        self.descriptors = descriptors;
        result.unwrap_or_else(|(h, e)| {
            // Still registered and counted: the teardown fails closed on it.
            self.free_failures.push(format!("guest RAM descriptor {h:#x}: {e:#}"));
            vec![format!(
                "ERROR freeing descriptor {h:#x}: {e:#}; it and what is left of guest RAM {gpa:#x}+{size:#x} stay registered until the teardown (fail closed)"
            )]
        })
    }

    /// Free everything by [`run_teardown`]: the mirror objects, then the descriptors
    /// (unpinning guest RAM), then the reservation, then the client, failing closed at the
    /// first failure (docs/caraxes/parallel.md, P20 item 4a). Idempotent. After a fail
    /// closed teardown [`HostMemory::fail_closed`] names the reason and the caller exits
    /// non-zero. `CARAXES_INJECT_TEARDOWN_FAILURE=1` counts one failed host free (a test of
    /// the rule on a live device; nothing is freed wrongly by it).
    pub fn shutdown(&mut self) -> Vec<String> {
        if self.shut {
            return Vec::new();
        }
        self.shut = true;
        let mut log = Vec::new();
        if std::env::var("CARAXES_INJECT_TEARDOWN_FAILURE").as_deref() == Ok("1") {
            self.free_failures
                .push("injected by CARAXES_INJECT_TEARDOWN_FAILURE=1".into());
        }
        let prior = self.free_failures.len();
        for f in &self.free_failures {
            log.push(format!("earlier failed host free: {f}"));
        }
        let n = self.descriptors.len();
        let bytes = self.pinned_bytes();
        let p0 = foll_pins();
        let owned_gfxp_live = has_owned_gfxp(&self.live);
        let outcome = run_teardown_guarded(self, prior, owned_gfxp_live, &mut log);
        self.closed = true;
        let p1 = foll_pins();
        let freed = n - self.descriptors.len();
        if self.l2_evicts.0 > 0 {
            log.push(format!(
                "L2 written back and invalidated before {} descriptor free(s), {} failed (GPU cacheable guest RAM maps)",
                self.l2_evicts.0, self.l2_evicts.1
            ));
        }
        if freed > 0 {
            log.push(format!(
                "freed {freed} guest RAM descriptor(s), {} MiB unpinned; host foll_pin released +{} during the free (since open: acquired +{}, released +{})",
                (bytes - self.pinned_bytes()) / MIB,
                p1.1 - p0.1,
                p1.0 - self.pins_at_open.0,
                p1.1 - self.pins_at_open.1
            ));
        }
        if let TeardownOutcome::FailClosed {
            reason,
            descriptors_kept,
            reservation_kept,
        } = &outcome
        {
            let res = self
                .reservation
                .as_ref()
                .map(|r| format!("[{:#x}, {:#x})", r.base, r.end()))
                .unwrap_or_else(|| "none".into());
            log.push(format!(
                "FAIL-CLOSED teardown: {reason}; kept {descriptors_kept} guest RAM descriptor(s) ({} MiB pinned) and the reservation {res} (kept: {reservation_kept}); the client is not freed explicitly: the process exits non-zero and the close of /dev/nvidiactl lets the host RM free everything in its own order",
                self.pinned_bytes() / MIB
            ));
            self.fail_closed = Some(reason.clone());
        }
        log.push(format!(
            "privileged windows opened in total: {}",
            self.privilege.windows()
        ));
        log
    }
}

impl TeardownOps for HostMemory {
    fn free_mirrors(&mut self, log: &mut Vec<String>) -> usize {
        // Mirror channels first (RM preempts and idles each channel in its free), so that
        // no host channel can still reach the IOVAs the descriptors unpin next.
        if self.live.is_empty() && self.gathers.is_empty() && self.gather_cache.is_empty() {
            return 0;
        }
        let n = self.live.len();
        let before = self.free_failures.len();
        log.extend(self.free_live());
        let freed_live = n - self.live.len();
        if !self.live.is_empty() {
            log.push(format!(
                "freed {freed_live} of {n} host mirror object(s) before the descriptors"
            ));
            return self.free_failures.len() - before;
        }
        // Gather descriptors the shadow did not free (it frees them with their mappings):
        // after the channels and VA spaces, before the guest-RAM descriptors.
        let gather_count = self.gathers.len() + self.gather_cache.len();
        let mut freed_gathers = 0;
        self.gather_keys.clear();
        while let Some(g) = self.gathers.last().copied() {
            if self.free_gather_now(g) != sys::NV_OK {
                break;
            }
            freed_gathers += 1;
        }
        while !self.gather_cache.is_empty() {
            if !self.free_cached_gather() {
                break;
            }
            freed_gathers += 1;
        }
        if gather_count > 0 {
            log.push(format!(
                "freed {freed_gathers} of {gather_count} leftover gather descriptor(s) of the shadow"
            ));
        }
        let failed = self.free_failures.len() - before;
        log.push(format!(
            "freed {} of {n} host mirror object(s) before the descriptors",
            freed_live
        ));
        failed
    }

    fn descriptor_count(&self) -> usize {
        self.descriptors.len()
    }

    fn free_last_descriptor(&mut self, log: &mut Vec<String>) -> bool {
        let Some(d) = self.descriptors.last().copied() else {
            return true;
        };
        match self.free_descriptor(d.handle) {
            Ok(()) => {
                self.descriptors.pop();
                true
            }
            Err(e) => {
                log.push(format!(
                    "ERROR freeing descriptor {:#x} ({}): {e}",
                    d.handle, d.range
                ));
                false
            }
        }
    }

    fn free_reservation(&mut self, log: &mut Vec<String>) -> bool {
        // The hole fillers hold only device-owned pages: freed with the guest RAM.
        for f in std::mem::take(&mut self.fillers) {
            match self.free_descriptor(f.handle) {
                Ok(()) => log.push(format!("freed hole filler descriptor {:#x} (GPA {:#x}, IOVA {:#x})", f.handle, f.gpa, f.iova)),
                Err(e) => log.push(format!("ERROR freeing hole filler {:#x}: {e}", f.handle)),
            }
        }
        let Some(r) = self.reservation.clone() else {
            return true;
        };
        // The host RM scrubs a freed vidmem allocation (scrub on free, PMA; parallel.md
        // §4b): the free returns once the scrub is submitted, the next allocation of the
        // range waits for it.
        if let Some(l) = self.scan_reservation("before the free") {
            log.push(l);
        }
        // D16b (d): the device's own clear before the pages go back to the host. A refused
        // window does not stop the free: the host's scrub-on-free writes every page anyway
        // (through its compressible alias, which clears the comptags, compslice.rs).
        match self.clear_slice("before the free") {
            Ok(l) => log.push(l),
            Err(e) => log.push(format!(
                "ERROR the slot clear before the free failed ({e}); the host's scrub-on-free still writes every freed page"
            )),
        }
        let t = Instant::now();
        if let Some(Err(e)) = r.compressed_mark.map(|mark| self.rm.free(mark)) {
            log.push(format!("ERROR freeing the compressed mark: {e}"));
        }
        match self.rm.free(r.handle) {
            Ok(()) => {
                log.push(format!(
                    "freed the VRAM reservation [{:#x}, {:#x}) ({} MiB) in {} ms (host RM scrub on free)",
                    r.base,
                    r.end(),
                    r.size / MIB,
                    t.elapsed().as_millis()
                ));
                self.reservation = None;
                true
            }
            Err(e) => {
                log.push(format!("ERROR freeing the VRAM reservation: {e}"));
                false
            }
        }
    }

    fn free_client(&mut self, log: &mut Vec<String>) -> bool {
        let root = self.rm.root();
        match self.rm.free(root) {
            Ok(()) => {
                log.push(format!("host RM client {root:#x} freed"));
                true
            }
            Err(e) => {
                log.push(format!(
                    "host RM client {root:#x}: {e} (the fd close frees it)"
                ));
                false
            }
        }
    }
}

impl Drop for HostMemory {
    fn drop(&mut self) {
        for l in self.shutdown() {
            eprintln!("vfio-user-nvgpu: hostmem: {l}");
        }
    }
}

#[cfg(test)]
mod slot_tests {
    use super::*;

    /// P20 placement: slot n is n profile sizes below slot 0, 2 MiB aligned, and a slot
    /// that leaves the heap region is refused. Numbers from the RTX 2070 host
    /// (bench v2-hang gpu log: heap region [0x3600000, 0x1e918ffff]).
    #[test]
    fn slots_stack_downward() {
        let (heap, end) = (0x360_0000u64, 0x1_e919_0000u64);
        // Slot 0 is today's range (the 2026-09-24 log: [0xe9000000, 0x1e9000000)).
        assert_eq!(
            slot_range(heap, end, 4 * GIB, 0),
            Ok((0xe900_0000, 0x1_e900_0000))
        );
        assert_eq!(
            slot_range(heap, end, 2 * GIB, 0),
            Ok((0x1_6900_0000, 0x1_e900_0000))
        );
        assert_eq!(
            slot_range(heap, end, 2 * GIB, 1),
            Ok((0xe900_0000, 0x1_6900_0000))
        );
        assert_eq!(
            slot_range(heap, end, 2 * GIB, 2),
            Ok((0x6900_0000, 0xe900_0000))
        );
        // 2.5 GiB (odd sizes are tested, D11): slot 1 ends where slot 0 begins.
        let s = 2560 * MIB;
        let (b0, _) = slot_range(heap, end, s, 0).unwrap();
        let (b1, e1) = slot_range(heap, end, s, 1).unwrap();
        assert_eq!((e1, b0 - b1), (b0, s));
        assert_eq!(b1 % HUGE, 0);
        // Beyond the heap base: refused, never clamped.
        assert!(slot_range(heap, end, 4 * GIB, 1).is_err());
        assert!(slot_range(heap, end, 2 * GIB, 3).is_err());
        assert!(slot_range(heap, end, 2 * GIB, u32::MAX).is_err());
    }
}

#[cfg(test)]
mod teardown_tests {
    use super::*;

    /// A scripted teardown: which step fails, and what was freed.
    #[derive(Default)]
    struct Fake {
        mirror_failures: usize,
        descriptors: usize,
        fail_descriptor_at: Option<usize>,
        fail_reservation: bool,
        reservation: bool,
        client: bool,
        order: Vec<&'static str>,
    }

    impl TeardownOps for Fake {
        fn free_mirrors(&mut self, _: &mut Vec<String>) -> usize {
            self.order.push("mirrors");
            self.mirror_failures
        }
        fn descriptor_count(&self) -> usize {
            self.descriptors
        }
        fn free_last_descriptor(&mut self, _: &mut Vec<String>) -> bool {
            if self.fail_descriptor_at == Some(self.descriptors) {
                return false;
            }
            self.order.push("descriptor");
            self.descriptors -= 1;
            true
        }
        fn free_reservation(&mut self, _: &mut Vec<String>) -> bool {
            if self.fail_reservation {
                return false;
            }
            self.order.push("reservation");
            self.reservation = false;
            true
        }
        fn free_client(&mut self, _: &mut Vec<String>) -> bool {
            self.order.push("client");
            self.client = false;
            true
        }
    }

    fn fake(descriptors: usize) -> Fake {
        Fake {
            descriptors,
            reservation: true,
            client: true,
            ..Fake::default()
        }
    }

    #[test]
    fn a_freed_object_takes_its_whole_subtree_off_the_live_list() {
        // device 1 > TSG 2 > channel 3 > engine 4; device 1 > VAS 5; channel 6 elsewhere.
        let mut live = vec![(1, 5, "vaspace"), (1, 2, "tsg"), (2, 3, "channel"), (3, 4, "engine-object"), (1, 6, "channel")];
        forget_subtree(&mut live, 2);
        // The object itself is removed by the caller (`free_object`).
        assert_eq!(live, vec![(1, 5, "vaspace"), (1, 2, "tsg"), (1, 6, "channel")]);
    }

    #[test]
    fn a_refused_object_free_retains_the_whole_retryable_subtree() {
        let original = vec![
            (1, 2, "tsg"),
            (2, 3, "channel"),
            (3, 4, "engine-object"),
            (1, 5, "vaspace"),
        ];
        let mut live = original.clone();
        assert_eq!(apply_tracked_free(&mut live, 2, Err(0x31)), Err(0x31));
        assert_eq!(live, original);

        assert_eq!(apply_tracked_free(&mut live, 2, Ok(())), Ok(()));
        assert_eq!(live, vec![(1, 5, "vaspace")]);
    }

    #[test]
    fn lifo_free_stops_at_first_error_and_retains_failed_dependencies() {
        let mut live = vec!["vaspace", "tsg", "channel", "engine"];
        let mut attempted = Vec::new();
        let (freed, failed) = free_lifo_until_error(&mut live, |item| {
            attempted.push(item);
            if item == "channel" { Err(0x31) } else { Ok(()) }
        });

        assert_eq!(freed, 1);
        assert_eq!(failed, Some(0x31));
        assert_eq!(attempted, ["engine", "channel"]);
        assert_eq!(live, ["vaspace", "tsg", "channel"]);
    }

    #[test]
    fn failed_leaf_free_keeps_the_descriptor_for_retry() {
        let mut gathers = vec![0x10, 0x20, 0x30];
        assert_eq!(apply_leaf_free(&mut gathers, &0x20, Err(0x31)), Err(0x31));
        assert_eq!(gathers, [0x10, 0x20, 0x30]);

        assert_eq!(apply_leaf_free(&mut gathers, &0x20, Ok::<(), u32>(())), Ok(()));
        assert_eq!(gathers.len(), 2);
        assert!(!gathers.contains(&0x20));
    }

    #[test]
    fn a_clean_teardown_frees_in_order() {
        let mut f = fake(4);
        let out = run_teardown(&mut f, 0, &mut Vec::new());
        assert_eq!(out, TeardownOutcome::Clean);
        assert_eq!(
            f.order,
            [
                "mirrors",
                "descriptor",
                "descriptor",
                "descriptor",
                "descriptor",
                "reservation",
                "client"
            ]
        );
    }

    #[test]
    fn a_failed_mirror_free_keeps_every_registration_and_the_reservation() {
        let mut f = fake(4);
        f.mirror_failures = 1;
        let out = run_teardown(&mut f, 0, &mut Vec::new());
        assert!(matches!(
            out,
            TeardownOutcome::FailClosed {
                descriptors_kept: 4,
                reservation_kept: true,
                ..
            }
        ));
        assert_eq!(f.order, ["mirrors"]);
        assert!(f.reservation && f.client);
    }

    #[test]
    fn live_owned_gfxp_stops_before_every_teardown_callback() {
        let mut f = fake(4);
        let out = run_teardown_guarded(&mut f, 0, true, &mut Vec::new());
        assert!(matches!(
            out,
            TeardownOutcome::FailClosed {
                descriptors_kept: 4,
                reservation_kept: true,
                ..
            }
        ));
        assert!(f.order.is_empty());
        assert!(f.reservation && f.client);

        assert!(has_owned_gfxp(&[(1, 2, "gfxp-virtual")]));
        assert!(!has_owned_gfxp(&[(1, 2, "channel")]));
    }

    #[test]
    fn an_earlier_failed_free_also_fails_closed() {
        let mut f = fake(2);
        let out = run_teardown(&mut f, 1, &mut Vec::new());
        assert!(matches!(
            out,
            TeardownOutcome::FailClosed {
                descriptors_kept: 2,
                ..
            }
        ));
        assert_eq!(f.order, ["mirrors"]);
    }

    #[test]
    fn a_failed_unpin_stops_before_the_reservation() {
        let mut f = fake(4);
        f.fail_descriptor_at = Some(2);
        let out = run_teardown(&mut f, 0, &mut Vec::new());
        assert!(matches!(
            out,
            TeardownOutcome::FailClosed {
                descriptors_kept: 2,
                reservation_kept: true,
                ..
            }
        ));
        assert_eq!(f.order, ["mirrors", "descriptor", "descriptor"]);
        assert!(f.reservation && f.client);
    }

    #[test]
    fn a_failed_reservation_free_keeps_the_client() {
        let mut f = fake(1);
        f.fail_reservation = true;
        let out = run_teardown(&mut f, 0, &mut Vec::new());
        assert!(matches!(
            out,
            TeardownOutcome::FailClosed {
                descriptors_kept: 0,
                reservation_kept: true,
                ..
            }
        ));
        assert!(f.client);
    }
}

#[cfg(test)]
mod scan_tests {
    use super::*;

    #[test]
    fn pattern_records_are_counted_on_16_byte_boundaries() {
        let mut b = vec![0u8; 64];
        for (i, v) in [P20_MAGIC.0, P20_MAGIC.1, 0xA1, 7].iter().enumerate() {
            b[16 + 4 * i..20 + 4 * i].copy_from_slice(&v.to_le_bytes());
        }
        assert_eq!(count_pattern(&b), (1, 4));
        // The same words shifted by 4 bytes are not a record.
        let mut c = vec![0u8; 64];
        c[4..8].copy_from_slice(&P20_MAGIC.0.to_le_bytes());
        c[8..12].copy_from_slice(&P20_MAGIC.1.to_le_bytes());
        assert_eq!(count_pattern(&c), (0, 2));
        assert_eq!(count_pattern(&[0u8; 32]), (0, 0));
    }
}

#[cfg(test)]
mod event_arm_tests {
    use super::*;

    /// The subdevice's notification action as the RM keeps it
    /// (subdevice_ctrl_event_kernel.c): an active action only from DISABLE, DISABLE always;
    /// freeing an event leaves it as it is.
    struct Subdevice {
        action: u32,
        calls: Vec<u32>,
    }

    impl Subdevice {
        fn set(&mut self, action: u32) -> u32 {
            self.calls.push(action);
            if action != NOTIFICATION_DISABLE && self.action != NOTIFICATION_DISABLE {
                return sys::NV_ERR_INVALID_STATE as u32;
            }
            self.action = action;
            sys::NV_OK
        }
    }

    /// C75-C89: the mirror after a function-level reset armed its notifiers on the same
    /// subdevice while the old mirror's REPEAT was still set; the RM refused, no event ever
    /// fired, and the guest waited for its GR completions for good. Now the second arm
    /// disables and arms again; after a teardown's DISABLE it arms from DISABLE.
    #[test]
    fn a_notifier_still_armed_by_an_earlier_mirror_is_armed_again() {
        let mut sd = Subdevice { action: NOTIFICATION_DISABLE, calls: Vec::new() };
        assert_eq!(arm_notification(|a| sd.set(a)), Ok(Armed::Fresh));
        assert_eq!(sd.action, NOTIFICATION_REPEAT);
        // The old mirror's event freed without a DISABLE (before this fix): still armed.
        sd.calls.clear();
        assert_eq!(
            arm_notification(|a| sd.set(a)),
            Ok(Armed::Rearmed(sys::NV_ERR_INVALID_STATE as u32))
        );
        assert_eq!(sd.calls, vec![NOTIFICATION_REPEAT, NOTIFICATION_DISABLE, NOTIFICATION_REPEAT]);
        assert_eq!(sd.action, NOTIFICATION_REPEAT);
        // The teardown's DISABLE: the next mirror arms from DISABLE.
        assert_eq!(sd.set(NOTIFICATION_DISABLE), sys::NV_OK);
        assert_eq!(arm_notification(|a| sd.set(a)), Ok(Armed::Fresh));
    }

    /// Any other refusal is an error that names the status (no retry).
    #[test]
    fn another_refusal_is_an_error_with_its_status() {
        let mut n = 0;
        let r = arm_notification(|_| {
            n += 1;
            0x1f
        });
        assert_eq!(r, Err("REPEAT status 0x1f".to_string()));
        assert_eq!(n, 1);
        // Still refused after the DISABLE: every status named.
        let r = arm_notification(|a| if a == NOTIFICATION_DISABLE { 0 } else { sys::NV_ERR_INVALID_STATE as u32 });
        assert_eq!(
            r,
            Err("REPEAT status 0x40 (still armed), DISABLE status 0x0, REPEAT again status 0x40".to_string())
        );
    }
}
