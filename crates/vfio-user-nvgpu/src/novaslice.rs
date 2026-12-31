// SPDX-License-Identifier: MIT
//! The FB on a host that runs nova: a slice of VRAM from `/dev/nova-slice` (the kernel side is
//! nova-core's slice interface and the module nova-slice; llm/design/vfio/nova-host.md). The kernel maps the slice
//! as a whole and moves its BAR1 windows behind the mapping, so there is nothing to manage here.
//!
//! nova-core has no channels yet: the slice carries the pure emulation (`--boot-model` without
//! `--host-rm`), nothing runs on the card's engines.

use crate::fb::FbStore;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::path::Path;

/// `struct nova_slice_info` (include/uapi/linux/nova_slice.h).
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct Info {
    pub vram_free: u64,
    pub bar1_free: u64,
    pub chunk_size: u64,
}

/// `struct nova_slice_create`.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
struct Create {
    size: u64,
    bar1_size: u64,
    map_offset: u64,
}

const BASE: u32 = 0xBC;
/// `_IOC(dir, BASE, nr, size)`, dir 2 = the kernel writes, 3 = both.
const fn ioc(dir: u32, nr: u32, size: usize) -> libc::c_ulong {
    ((dir << 30) | ((size as u32) << 16) | (BASE << 8) | nr) as libc::c_ulong
}
const IOCTL_INFO: libc::c_ulong = ioc(2, 0, std::mem::size_of::<Info>());
const IOCTL_CREATE: libc::c_ulong = ioc(3, 1, std::mem::size_of::<Create>());

/// The share of BAR1 that one device takes, at most: 32 MiB, as for the BAR1 pool of a card
/// behind the host's RM.
const BAR1_SIZE: u64 = 32 << 20;

/// Unit in which [`SliceStore`] remembers what it has to wipe.
const TOUCH: usize = 1 << 16;

/// An [`FbStore`] in a slice of the host's VRAM.
pub struct SliceStore {
    ptr: *mut u8,
    len: usize,
    /// The 64 KiB chunks that a guest has stored to.
    touched: Vec<bool>,
    /// Bytes read and written, for the exit summary.
    traffic: (std::cell::Cell<u64>, u64),
    /// Closing it frees the slice.
    _file: File,
}

// SAFETY: the store owns the mapping, and the pointer carries no thread affinity.
unsafe impl Send for SliceStore {}

fn ioctl<T>(file: &File, request: libc::c_ulong, arg: &mut T) -> io::Result<()> {
    // SAFETY: `arg` is the structure that `request` names, and lives across the call.
    match unsafe { libc::ioctl(file.as_raw_fd(), request as _, arg as *mut T) } {
        -1 => Err(io::Error::last_os_error()),
        _ => Ok(()),
    }
}

impl SliceStore {
    /// Allocate a slice of `len` bytes on the GPU behind `path` and map it.
    pub fn open(path: &Path, len: u64) -> io::Result<(Self, Info)> {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        let mut info = Info::default();
        ioctl(&file, IOCTL_INFO, &mut info)?;
        let mut create = Create {
            size: len,
            bar1_size: BAR1_SIZE.min(info.bar1_free),
            map_offset: 0,
        };
        ioctl(&file, IOCTL_CREATE, &mut create)?;
        // SAFETY: a new shared mapping of the whole slice, checked below; it is unmapped at drop.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len as usize,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                create.map_offset as libc::off_t,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok((SliceStore::over(ptr.cast(), len as usize, file), info))
    }

    /// The store over a mapping of `len` bytes, which it unmaps at drop.
    fn over(ptr: *mut u8, len: usize, file: File) -> Self {
        SliceStore {
            ptr,
            len,
            touched: vec![false; len.div_ceil(TOUCH)],
            traffic: Default::default(),
            _file: file,
        }
    }

    /// The part of `[pa, pa + len)` inside of the slice.
    fn inside(&self, pa: u64, len: usize) -> usize {
        (self.len as u64).saturating_sub(pa).min(len as u64) as usize
    }
}

/// The width of the next access: device memory takes aligned accesses of at most eight bytes.
fn width(at: usize, left: usize) -> usize {
    [8, 4, 2].into_iter().find(|w| at % w == 0 && left >= *w).unwrap_or(1)
}

impl FbStore for SliceStore {
    fn read(&self, pa: u64, buf: &mut [u8]) {
        let n = self.inside(pa, buf.len());
        let (inside, outside) = buf.split_at_mut(n);
        outside.fill(0);
        self.traffic.0.set(self.traffic.0.get() + n as u64);
        let mut i = 0;
        while i < n {
            let at = pa as usize + i;
            let w = width(at, n - i);
            // SAFETY: `[at, at + w)` lies in the mapping (`inside`) and is aligned to `w`;
            // volatile because it is device memory.
            unsafe {
                let p = self.ptr.add(at);
                match w {
                    8 => inside[i..i + 8].copy_from_slice(&p.cast::<u64>().read_volatile().to_ne_bytes()),
                    4 => inside[i..i + 4].copy_from_slice(&p.cast::<u32>().read_volatile().to_ne_bytes()),
                    2 => inside[i..i + 2].copy_from_slice(&p.cast::<u16>().read_volatile().to_ne_bytes()),
                    _ => inside[i] = p.read_volatile(),
                }
            }
            i += w;
        }
    }

    fn write(&mut self, pa: u64, data: &[u8]) {
        let data = &data[..self.inside(pa, data.len())];
        if data.is_empty() {
            return;
        }
        self.traffic.1 += data.len() as u64;
        self.touched[pa as usize / TOUCH..=(pa as usize + data.len() - 1) / TOUCH].fill(true);
        let mut i = 0;
        while i < data.len() {
            let at = pa as usize + i;
            let w = width(at, data.len() - i);
            let d = &data[i..i + w];
            // SAFETY: as in `read`.
            unsafe {
                let p = self.ptr.add(at);
                match w {
                    8 => p.cast::<u64>().write_volatile(u64::from_ne_bytes(d.try_into().unwrap())),
                    4 => p.cast::<u32>().write_volatile(u32::from_ne_bytes(d.try_into().unwrap())),
                    2 => p.cast::<u16>().write_volatile(u16::from_ne_bytes(d.try_into().unwrap())),
                    _ => p.write_volatile(d[0]),
                }
            }
            i += w;
        }
    }

    fn outlives_reset(&self) -> bool {
        true
    }

    fn wipe(&mut self) {
        for chunk in 0..self.touched.len() {
            if self.touched[chunk] {
                self.write((chunk * TOUCH) as u64, &[0; TOUCH]);
                self.touched[chunk] = false;
            }
        }
    }

    fn summary(&self) -> Option<String> {
        Some(format!(
            "VRAM slice: {} KiB read, {} KiB written, {} of {} chunks of 64 KiB written to",
            self.traffic.0.get() >> 10,
            self.traffic.1 >> 10,
            self.touched.iter().filter(|t| **t).count(),
            self.touched.len()
        ))
    }

    fn flush(&self) {
        // SAFETY: SSE is part of x86-64.
        unsafe { std::arch::x86_64::_mm_sfence() }
    }
}

impl Drop for SliceStore {
    fn drop(&mut self) {
        // SAFETY: the mapping of `open`, which nothing uses any more.
        unsafe { libc::munmap(self.ptr.cast(), self.len) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A store over a plain file: everything but the ioctls.
    fn store(len: usize) -> SliceStore {
        // SAFETY: a new memfd, then a mapping of its whole length.
        unsafe {
            let fd = libc::memfd_create(c"slice".as_ptr(), 0);
            assert!(fd >= 0);
            let file = <File as std::os::fd::FromRawFd>::from_raw_fd(fd);
            file.set_len(len as u64).unwrap();
            let ptr = libc::mmap(std::ptr::null_mut(), len, 3, libc::MAP_SHARED, fd, 0);
            assert_ne!(ptr, libc::MAP_FAILED);
            SliceStore::over(ptr.cast(), len, file)
        }
    }

    #[test]
    fn ioctl_numbers_match_the_uapi_header() {
        assert_eq!(IOCTL_INFO, 0x8018_BC00);
        assert_eq!(IOCTL_CREATE, 0xC018_BC01);
    }

    #[test]
    fn unaligned_ranges_come_back_and_the_end_of_the_slice_holds() {
        let mut s = store(0x2000);
        let data: Vec<u8> = (0..61).map(|i| i + 1).collect();
        for pa in 0..9 {
            s.write(0x100 + pa, &data);
            let mut back = [0u8; 63];
            s.read(0xFF + pa, &mut back);
            assert_eq!(&back[1..62], &data[..]);
        }
        s.write(0x1FF0, &data);
        s.write(0x9000, &data);
        let mut back = [0xEE; 61];
        s.read(0x1FF0, &mut back);
        assert_eq!(&back[..16], &data[..16]);
        assert!(back[16..].iter().all(|b| *b == 0));
    }

    #[test]
    fn the_slice_outlives_a_reset_and_is_wiped_for_the_next_client() {
        let f = crate::fixture::rtx2070();
        let mut b = crate::boot::BootModel::new(f.chip, crate::fb::FbLayout::plain(1 << 30), f.identity(1 << 30));
        b.fb = std::mem::take(&mut b.fb).with_store(Box::new(store(1 << 20)));
        assert!(b.fb.write(0x2_0000, &[0x5A; 8]));
        b.reset();
        let mut back = [0u8; 8];
        assert!(b.fb.read(0x2_0000, &mut back));
        assert_eq!(back, [0x5A; 8]);
        assert!(b.fb.store_summary().unwrap().contains("1 of 16 chunks"));
        assert_eq!(b.wipe_for_next_client(), Ok(None));
        assert!(b.fb.read(0x2_0000, &mut back));
        assert_eq!(back, [0; 8]);
    }
}
