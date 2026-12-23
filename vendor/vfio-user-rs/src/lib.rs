// Copyright © 2021 Intel Corporation
//
// SPDX-License-Identifier: Apache-2.0
//

use bitflags::bitflags;
use libc::{c_void, iovec, EINVAL};
use libc::{sysconf, _SC_PAGESIZE};
use std::ffi::CString;
use std::fs::File;
use std::io::{IoSlice, Read, Write};
use std::mem::size_of;
use std::num::Wrapping;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::{
    io::{FromRawFd, RawFd},
    net::{UnixListener, UnixStream},
};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use thiserror::Error;
use vfio_bindings::bindings::vfio::*;
use vm_memory::{ByteValued, FileOffset};
use vmm_sys_util::sock_ctrl_msg::ScmSocket;

mod bar_shmem;
pub mod local_irq;

#[macro_use]
extern crate serde_derive;

#[macro_use]
extern crate log;

#[allow(dead_code)]
#[repr(u16)]
#[derive(Clone, Copy, Debug, Default, enumn::N)]
pub enum Command {
    #[default]
    Unknown = 0,
    Version = 1,
    DmaMap = 2,
    DmaUnmap = 3,
    DeviceGetInfo = 4,
    DeviceGetRegionInfo = 5,
    GetRegionIoFds = 6,
    GetIrqInfo = 7,
    SetIrqs = 8,
    RegionRead = 9,
    RegionWrite = 10,
    DmaRead = 11,
    DmaWrite = 12,
    DeviceReset = 13,
    UserDirtyPages = 14,
    /// Private Caraxes extension, valid only after explicit VERSION negotiation.
    LocalIrq = 0x8000,
    /// Private extension, valid only after VERSION negotiation: a request is in the
    /// shared slot (bar_shmem.rs). Header only, without a reply.
    RegionShmemKick = 0x8001,
}

#[allow(dead_code)]
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
enum HeaderFlags {
    #[default]
    Command = 0,
    Reply = 1,
    NoReply = 1 << 4,
    Error = 1 << 5,
}

#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
struct Header {
    message_id: u16,
    command: u16,
    message_size: u32,
    flags: u32,
    error: u32,
}

impl Header {
    fn no_reply(&self) -> bool {
        self.flags & HeaderFlags::NoReply as u32 != 0
    }
}

#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
struct Version {
    header: Header,
    major: u16,
    minor: u16,
}

#[derive(Serialize, Deserialize, Debug)]
struct MigrationCapabilities {
    pgsize: u32,
}

const fn default_max_msg_fds() -> u32 {
    1
}

const fn default_max_data_xfer_size() -> u32 {
    1048576
}

#[inline(always)]
fn pagesize() -> u32 {
    // SAFETY: sysconf
    unsafe { sysconf(_SC_PAGESIZE) as u32 }
}

fn default_migration_capabilities() -> MigrationCapabilities {
    MigrationCapabilities { pgsize: pagesize() }
}

bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct DmaMapFlags: u32 {
        const READ = 1 << 0;
        const WRITE = 1 << 1;
        const READ_WRITE = Self::READ.bits() | Self::WRITE.bits();

        // There might be unknown bits and we don't want bitflags to clear them.
        const _ = !0;
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct DmaUnmapFlags: u32 {
        const GET_DIRTY_PAGE_INFO = 1 << 1;
        const UNMAP_ALL = 1 << 2;

        // See above.
        const _ = !0;
    }
}

#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
struct DmaMap {
    header: Header,
    argsz: u32,
    flags: u32,
    offset: u64,
    address: u64,
    size: u64,
}

#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
struct DmaUnmap {
    header: Header,
    argsz: u32,
    flags: u32,
    address: u64,
    size: u64,
}

#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
struct DeviceGetInfo {
    header: Header,
    argsz: u32,
    flags: u32,
    num_regions: u32,
    num_irqs: u32,
}

#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
struct DeviceGetRegionInfo {
    header: Header,
    region_info: vfio_region_info,
}

#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
struct RegionAccess {
    header: Header,
    offset: u64,
    region: u32,
    count: u32,
}

#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
struct GetIrqInfo {
    header: Header,
    argsz: u32,
    flags: u32,
    index: u32,
    count: u32,
}

#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
struct SetIrqs {
    header: Header,
    argsz: u32,
    flags: u32,
    index: u32,
    start: u32,
    count: u32,
}

#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
struct DeviceReset {
    header: Header,
}

// SAFETY: data structure only contain a series of integers
unsafe impl ByteValued for Header {}
// SAFETY: data structure only contain a series of integers
unsafe impl ByteValued for Version {}
// SAFETY: data structure only contain a series of integers
unsafe impl ByteValued for DmaMap {}
// SAFETY: data structure only contain a series of integers
unsafe impl ByteValued for DmaUnmap {}
// SAFETY: data structure only contain a series of integers
unsafe impl ByteValued for DeviceGetInfo {}
// SAFETY: data structure only contain a series of integers
unsafe impl ByteValued for DeviceGetRegionInfo {}
// SAFETY: data structure only contain a series of integers
unsafe impl ByteValued for RegionAccess {}
// SAFETY: data structure only contain a series of integers
unsafe impl ByteValued for GetIrqInfo {}
// SAFETY: data structure only contain a series of integers
unsafe impl ByteValued for SetIrqs {}
// SAFETY: data structure only contain a series of integers
unsafe impl ByteValued for DeviceReset {}

// VFIO_USER_DEVICE_GET_REGION_IO_FDS. Citations name sections of the vfio-user
// specification, vfio-user.rst (QEMU docs/interop/vfio-user.rst).

/// `VFIO_USER_DEVICE_GET_REGION_IO_FDS` request (vfio-user.rst,
/// "VFIO_USER_DEVICE_GET_REGION_IO_FDS", "Request"). The reply's fixed part has
/// the same four fields at the same offsets ("Reply").
#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
struct RegionIoFdsInfo {
    /// vfio-user.rst, "Header": message ID 0, command 2, message size 4, flags 8, error 12.
    header: Header,
    /// "Request"/"Reply": argsz, offset 0, size 4. In the request the maximum
    /// reply payload size, in the reply the size of the full payload.
    argsz: u32,
    /// "Request"/"Reply": flags, offset 4, size 4; must be zero in both.
    flags: u32,
    /// "Request"/"Reply": index, offset 8, size 4; the region queried.
    index: u32,
    /// "Request"/"Reply": count, offset 12, size 4; zero in the request, the
    /// number of sub-regions in the reply.
    count: u32,
}

// SAFETY: data structure only contain a series of integers
unsafe impl ByteValued for RegionIoFdsInfo {}

/// Size of argsz, flags, index and count; the sub-region array follows at offset
/// 16 (vfio-user.rst, "VFIO_USER_DEVICE_GET_REGION_IO_FDS", "Reply": sub-regions,
/// offset 16).
pub const REGION_IO_FDS_INFO_SIZE: u32 = 16;

/// Size of a Sub-Region IO FD info entry: the last field of both formats ends at
/// offset 40 (vfio-user.rst, "Sub-Region IO FD info format (ioeventfd)" and
/// "(ioregionfd)"; "Reply": "currently this is 40 bytes for both IO FD types").
pub const SUB_REGION_IO_FD_INFO_SIZE: u32 = 40;

/// Sub-region `type` ioeventfd (vfio-user.rst, "Sub-Region IO FD info format
/// (ioeventfd)": type is `VFIO_USER_IO_FD_TYPE_IOEVENTFD`). The specification
/// gives no number; 0 is libvfio-user's (include/vfio-user.h:174).
pub const VFIO_USER_IO_FD_TYPE_IOEVENTFD: u32 = 0;
/// Sub-region `type` ioregionfd (vfio-user.rst, "Sub-Region IO FD info format
/// (ioregionfd)"). The specification gives no number; 1 is libvfio-user's
/// (include/vfio-user.h:175).
pub const VFIO_USER_IO_FD_TYPE_IOREGIONFD: u32 = 1;
/// `KVM_IOREGION_POSTED_WRITES`, a flag of an ioregionfd sub-region: a write is done once it
/// is on its way, without waiting for the server. The value is the one of the KVM RFC the
/// specification refers to; no released kernel defines it.
pub const KVM_IOREGION_POSTED_WRITES: u32 = 1 << 1;

/// ioeventfd `flags` bit `KVM_IOEVENTFD_FLAG_DATAMATCH` (vfio-user.rst,
/// "Sub-Region IO FD info format (ioeventfd)", flags; value from `<linux/kvm.h>`,
/// `1 << kvm_ioeventfd_flag_nr_datamatch`).
pub const IOEVENTFD_FLAG_DATAMATCH: u32 = 1 << 0;
/// ioeventfd `flags` bit `KVM_IOEVENTFD_FLAG_PIO` (same section; `<linux/kvm.h>`,
/// `1 << kvm_ioeventfd_flag_nr_pio`).
pub const IOEVENTFD_FLAG_PIO: u32 = 1 << 1;
/// ioeventfd `flags` bit `KVM_IOEVENTFD_FLAG_VIRTIO_CCW_NOTIFY` (same section;
/// `<linux/kvm.h>`, `1 << kvm_ioeventfd_flag_nr_virtio_ccw_notify`).
pub const IOEVENTFD_FLAG_VIRTIO_CCW_NOTIFY: u32 = 1 << 3;

/// The flags vfio-user.rst lists for an ioeventfd sub-region ("flags is any of").
const IOEVENTFD_FLAGS: u32 =
    IOEVENTFD_FLAG_DATAMATCH | IOEVENTFD_FLAG_PIO | IOEVENTFD_FLAG_VIRTIO_CCW_NOTIFY;

/// Largest argsz the client asks for. It stays below 65536: a server that does
/// not read the payload of this request (vfio_user up to 0.1.6) takes the
/// payload for the next message header, and with argsz < 65536 that header has
/// command 0, which such a server refuses instead of acting on it.
const REGION_IO_FDS_MAX_ARGSZ: u32 = 0xffff;

/// argsz of the first request: room for 16 entries.
const REGION_IO_FDS_FIRST_ARGSZ: u32 = REGION_IO_FDS_INFO_SIZE + 16 * SUB_REGION_IO_FD_INFO_SIZE;

/// Linux's limit on the descriptors of one `SCM_RIGHTS` message (`SCM_MAX_FD`,
/// include/net/scm.h: 253); `sendmsg()` refuses more. No reply carries more,
/// whatever `max_msg_fds` says.
pub const SCM_MAX_FD: u32 = 253;

/// The client's `max_msg_fds` (vfio-user.rst, "VFIO_USER_VERSION", capabilities:
/// "Maximum number of file descriptors that can be received by the sender in one
/// message. Optional. If not specified then the receiver must assume a value of
/// 1"): as many as Linux delivers with one message, so that a server can hand
/// over one eventfd per ioeventfd sub-region, for example one per datamatch
/// value at the same offset.
pub const CLIENT_MAX_MSG_FDS: u32 = SCM_MAX_FD;

/// Region capability with one file descriptor per sparse mmap area (vfio-user.rst,
/// "VFIO sparse mmap fds cap header": "defined as 0x8001 to avoid clashing with
/// kernel VFIO capabilities").
const VFIO_REGION_INFO_CAP_SPARSE_MMAP_FDS: u32 = 0x8001;

/// File descriptors the client accepts with one reply: its `max_msg_fds`. A
/// reply with more is cut by the kernel (`MSG_CTRUNC`); vmm-sys-util's
/// `recv_with_fds` then closes them and fails. The server side receives 16.
const MAX_RECEIVED_FDS: usize = CLIENT_MAX_MSG_FDS as usize;

/// Reply payload the client reads and drops to stay in step when a server sends
/// more than it asked for (the default max_data_xfer_size, vfio-user.rst,
/// "VFIO_USER_VERSION", capabilities).
const MAX_DRAINED_PAYLOAD: usize = 1 << 20;

/// One entry of a `VFIO_USER_DEVICE_GET_REGION_IO_FDS` reply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubRegionIoFd {
    /// vfio-user.rst, "Sub-Region IO FD info format (ioeventfd)".
    IoEventFd {
        /// offset, offset 0, size 8: start of the sub-region within the region.
        offset: u64,
        /// size, offset 8, size 8: length of the sub-region; may be zero.
        size: u64,
        /// fd_index, offset 16, size 4: index into the reply's descriptors.
        fd_index: u32,
        /// flags, offset 24, size 4: `IOEVENTFD_FLAG_*`.
        flags: u32,
        /// datamatch, offset 32, size 8.
        datamatch: u64,
    },
    /// vfio-user.rst, "Sub-Region IO FD info format (ioregionfd)".
    IoRegionFd {
        /// offset, offset 0, size 8.
        offset: u64,
        /// size, offset 8, size 8.
        size: u64,
        /// fd_index, offset 16, size 4.
        fd_index: u32,
        /// flags, offset 24, size 4: `KVM_IOREGION_PIO`, `KVM_IOREGION_POSTED_WRITES`.
        flags: u32,
        /// user_data, offset 32, size 8.
        user_data: u64,
    },
}

/// The reply to `VFIO_USER_DEVICE_GET_REGION_IO_FDS`.
#[derive(Debug)]
pub struct RegionIoFds {
    /// vfio-user.rst, "Reply": index, the region queried.
    pub index: u32,
    /// "Reply": sub-regions, `count` entries.
    pub sub_regions: Vec<SubRegionIoFd>,
    /// The descriptors of the ancillary data ("Reply": "The reply message will
    /// additionally include at least one file descriptor in the ancillary
    /// data"); `fd_index` indexes this list.
    pub fds: Vec<File>,
}

/// An ioeventfd sub-region a server offers (see [`Server::add_ioeventfd`]); it
/// is sent as vfio-user.rst, "Sub-Region IO FD info format (ioeventfd)".
#[derive(Debug)]
pub struct IoEventFdSubRegion {
    /// offset (offset 0): start within the region.
    pub offset: u64,
    /// size (offset 8): length; the access size for KVM, 0 for any.
    pub size: u64,
    /// flags (offset 24): `IOEVENTFD_FLAG_*`.
    pub flags: u32,
    /// datamatch (offset 32): the value a write must carry with
    /// `IOEVENTFD_FLAG_DATAMATCH`.
    pub datamatch: u64,
    /// The eventfd the client is to signal; its position in the ancillary data
    /// is fd_index (offset 16). Sub-regions that share one eventfd share this
    /// `Arc`, and the reply then carries the descriptor once ("more than one
    /// sub-region may share the same file descriptor").
    pub fd: Arc<OwnedFd>,
}

/// An ioregionfd sub-region a server offers ([`Server::add_ioregionfd`]).
#[derive(Debug)]
pub struct IoRegionFdSubRegion {
    pub offset: u64,
    pub size: u64,
    /// Whether the guest goes on without waiting for the server ([`KVM_IOREGION_POSTED_WRITES`]).
    pub posted_writes: bool,
    pub fd: Arc<OwnedFd>,
}

/// A parsed `VFIO_USER_DEVICE_GET_REGION_IO_FDS` reply payload.
#[derive(Debug, PartialEq, Eq)]
pub enum RegionIoFdsReply {
    /// The full reply: its sub-regions.
    Complete { sub_regions: Vec<SubRegionIoFd> },
    /// argsz exceeded the request's: the payload is left out and `argsz` is the
    /// size needed (vfio-user.rst, "Message sizes").
    Truncated { argsz: u32 },
}

fn read_u32_ne(buf: &[u8], at: usize) -> u32 {
    u32::from_ne_bytes(buf[at..at + 4].try_into().unwrap())
}

fn read_u64_ne(buf: &[u8], at: usize) -> u64 {
    u64::from_ne_bytes(buf[at..at + 8].try_into().unwrap())
}

/// Parse the payload (what follows the 16-byte message header) of a reply to a
/// `VFIO_USER_DEVICE_GET_REGION_IO_FDS` request that had `argsz` and `index`.
/// All data is in host byte order (vfio-user.rst, "Protocol Specification").
///
/// The reply is accepted only in the exact form the specification lays out: a
/// complete payload of argsz = 16 + count * 40 bytes, flags 0, the requested
/// index and entries of type ioeventfd (0) or ioregionfd (1); a truncated one of
/// the 16-byte fixed part. Anything else is `Error::InvalidReply`, and a client
/// keeps the region trapped.
///
/// libvfio-user (nutanix/libvfio-user 803924493a7c, include/vfio-user.h:178-187)
/// sends a different ioeventfd entry: gpa_offset 0, size 8, fd_index 16, type 20,
/// flags 24, shadow_mem_fd_index 28, shadow_offset 32 and datamatch 40, 48 bytes,
/// with an extra type VFIO_USER_IO_FD_TYPE_IOEVENTFD_SHADOW = 2
/// (include/vfio-user.h:176) for its out-of-tree shadow ioeventfd
/// (docs/shadow_ioeventfd.md). Its reply array is a union of that and the
/// 40-byte ioregionfd entry, so every entry is 48 bytes apart. The specification
/// places datamatch at 32 of a 40-byte entry. Reading a libvfio-user reply by
/// the specification would take shadow_offset for datamatch, so such a reply is
/// refused here (argsz is not 16 + count * 40): on this message this client is
/// not wire-compatible with libvfio-user until the specification adopts that
/// layout. The specification's formula for the entry offset,
/// i * ((argsz - 32) / count), cannot hold either (the array starts at 16 per
/// the reply table, which gives 40 only with argsz - 16); with the exact size
/// check the entries are at 16 + i * 40.
pub fn parse_region_io_fds_reply(
    argsz: u32,
    index: u32,
    payload: &[u8],
) -> Result<RegionIoFdsReply, Error> {
    let invalid = |why| Error::InvalidReply(Command::GetRegionIoFds, why);
    if payload.len() < REGION_IO_FDS_INFO_SIZE as usize {
        return Err(invalid("shorter than argsz, flags, index and count"));
    }
    // "Reply": argsz 0, flags 4, index 8, count 12, each 4 bytes.
    let reply_argsz = read_u32_ne(payload, 0);
    let flags = read_u32_ne(payload, 4);
    let reply_index = read_u32_ne(payload, 8);
    let count = read_u32_ne(payload, 12);
    if flags != 0 {
        // "Reply": "flags must be zero".
        return Err(invalid("flags must be zero"));
    }
    if reply_index != index {
        // "Reply": "index is the index of memory region being queried".
        return Err(invalid("index differs from the request"));
    }
    if reply_argsz > argsz {
        // "Message sizes": argsz above the request's maximum means "the full
        // payload is not included", so only the fixed part may be there.
        if payload.len() != REGION_IO_FDS_INFO_SIZE as usize {
            return Err(invalid("truncated reply longer than its fixed part"));
        }
        return Ok(RegionIoFdsReply::Truncated { argsz: reply_argsz });
    }
    // "Reply": argsz "is the size of the region IO FD info structure plus the
    // total size of the sub-region array", entries of 40 bytes.
    let expected = u64::from(REGION_IO_FDS_INFO_SIZE)
        + u64::from(count) * u64::from(SUB_REGION_IO_FD_INFO_SIZE);
    if u64::from(reply_argsz) != expected {
        return Err(invalid("argsz is not 16 + count * 40"));
    }
    if payload.len() != reply_argsz as usize {
        return Err(invalid("payload size differs from argsz"));
    }
    let mut sub_regions = Vec::with_capacity(count as usize);
    for e in payload[REGION_IO_FDS_INFO_SIZE as usize..]
        .chunks_exact(SUB_REGION_IO_FD_INFO_SIZE as usize)
    {
        // "Sub-Region IO FD info format (ioeventfd)" and "(ioregionfd)": offset 0
        // (8), size 8 (8), fd_index 16 (4), type 20 (4), flags 24 (4), padding 28
        // (4), datamatch or user_data 32 (8).
        let offset = read_u64_ne(e, 0);
        let size = read_u64_ne(e, 8);
        let fd_index = read_u32_ne(e, 16);
        let type_ = read_u32_ne(e, 20);
        let flags = read_u32_ne(e, 24);
        sub_regions.push(match type_ {
            VFIO_USER_IO_FD_TYPE_IOEVENTFD => SubRegionIoFd::IoEventFd {
                offset,
                size,
                fd_index,
                flags,
                datamatch: read_u64_ne(e, 32),
            },
            VFIO_USER_IO_FD_TYPE_IOREGIONFD => SubRegionIoFd::IoRegionFd {
                offset,
                size,
                fd_index,
                flags,
                user_data: read_u64_ne(e, 32),
            },
            // "Each sub-region given in the response has one of two possible
            // structures".
            _ => {
                return Err(invalid(
                    "sub-region type is neither ioeventfd nor ioregionfd",
                ))
            }
        });
    }
    Ok(RegionIoFdsReply::Complete { sub_regions })
}

/// Build the payload of a `VFIO_USER_DEVICE_GET_REGION_IO_FDS` reply for region
/// `index`: the fixed part (argsz the full size, flags 0, index, count) and, if
/// `with_entries`, one ioregionfd entry per `(sub-region, fd_index)` of `regions`
/// and one ioeventfd entry per one of `entries`.
fn encode_region_io_fds_reply(
    index: u32,
    regions: &[(&IoRegionFdSubRegion, u32)],
    entries: &[(&IoEventFdSubRegion, u32)],
    with_entries: bool,
) -> Vec<u8> {
    let count = (regions.len() + entries.len()) as u32;
    let argsz = REGION_IO_FDS_INFO_SIZE + count * SUB_REGION_IO_FD_INFO_SIZE;
    let mut buf = Vec::with_capacity(argsz as usize);
    // vfio-user.rst, "VFIO_USER_DEVICE_GET_REGION_IO_FDS", "Reply": argsz 0,
    // flags 4 ("must be zero"), index 8, count 12.
    buf.extend_from_slice(&argsz.to_ne_bytes());
    buf.extend_from_slice(&0u32.to_ne_bytes());
    buf.extend_from_slice(&index.to_ne_bytes());
    buf.extend_from_slice(&count.to_ne_bytes());
    if with_entries {
        for (sub_region, fd_index) in regions {
            // "Sub-Region IO FD info format (ioregionfd)": offset 0, size 8,
            // fd_index 16, type 20, flags 24, padding 28, user_data 32.
            buf.extend_from_slice(&sub_region.offset.to_ne_bytes());
            buf.extend_from_slice(&sub_region.size.to_ne_bytes());
            buf.extend_from_slice(&fd_index.to_ne_bytes());
            buf.extend_from_slice(&VFIO_USER_IO_FD_TYPE_IOREGIONFD.to_ne_bytes());
            let posted = u32::from(sub_region.posted_writes) * KVM_IOREGION_POSTED_WRITES;
            buf.extend_from_slice(&posted.to_ne_bytes());
            buf.extend_from_slice(&[0; 12]);
        }
        for (sub_region, fd_index) in entries {
            // "Sub-Region IO FD info format (ioeventfd)": offset 0, size 8,
            // fd_index 16, type 20, flags 24, padding 28, datamatch 32.
            buf.extend_from_slice(&sub_region.offset.to_ne_bytes());
            buf.extend_from_slice(&sub_region.size.to_ne_bytes());
            buf.extend_from_slice(&fd_index.to_ne_bytes());
            buf.extend_from_slice(&VFIO_USER_IO_FD_TYPE_IOEVENTFD.to_ne_bytes());
            buf.extend_from_slice(&sub_region.flags.to_ne_bytes());
            buf.extend_from_slice(&0u32.to_ne_bytes());
            buf.extend_from_slice(&sub_region.datamatch.to_ne_bytes());
        }
    }
    buf
}

#[derive(Serialize, Deserialize, Debug)]
struct Capabilities {
    #[serde(default = "default_max_msg_fds")]
    max_msg_fds: u32,
    #[serde(default = "default_max_data_xfer_size")]
    max_data_xfer_size: u32,
    #[serde(default = "default_migration_capabilities")]
    migration: MigrationCapabilities,
    /// VFIO_REGION_INFO_CAP_SPARSE_MMAP_FDS is understood.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    sparse_mmap_fds: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    x_caraxes_local_irq: Option<LocalIrqCapability>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    x_region_shmem: Option<RegionShmemCapability>,
}

/// Region accesses through a slot in shared memory (bar_shmem.rs). The client offers
/// it, and a server that takes it repeats it in its reply, which then carries the
/// slot's descriptor. A peer that does not know it ignores it, and the accesses stay on
/// the socket.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
struct RegionShmemCapability {
    version: u32,
}

impl RegionShmemCapability {
    const V1: Self = Self { version: 1 };
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
struct LocalIrqCapability {
    versions: Vec<u16>,
    layouts: Vec<String>,
    transports: Vec<String>,
    owner: String,
    page: String,
    irq: String,
    supports_reset_epochs: bool,
}

impl LocalIrqCapability {
    fn v1() -> Self {
        Self { versions: vec![1], layouts: vec!["tu106-exact-page-v1".into()],
            transports: vec!["shm-fold-v1".into()], owner: "vmm".into(),
            page: "vmm-private-tree-page-v1".into(), irq: "single-msi".into(),
            supports_reset_epochs: true }
    }
}

#[derive(Serialize, Deserialize, Debug, Default)]
struct CapabilitiesData {
    capabilities: Capabilities,
}

impl Default for Capabilities {
    fn default() -> Self {
        Self {
            max_msg_fds: default_max_msg_fds(),
            max_data_xfer_size: default_max_data_xfer_size(),
            migration: default_migration_capabilities(),
            sparse_mmap_fds: false,
            x_caraxes_local_irq: None,
            x_region_shmem: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct ClientOptions {
    pub local_irq_required: bool,
    /// Offer the server to pass region accesses through shared memory. The server
    /// decides; without its consent they stay on the socket.
    pub region_shmem: bool,
}

pub struct Client {
    stream: UnixStream,
    next_message_id: Wrapping<u16>,
    num_irqs: u32,
    resettable: bool,
    regions: Vec<Region>,
    local_irq_negotiated: bool,
    region_shmem: Option<bar_shmem::ClientSlot>,
}

#[derive(Debug)]
pub struct Region {
    pub flags: u32,
    pub index: u32,
    pub size: u64,
    pub file_offset: Option<FileOffset>,
    pub sparse_areas: Vec<vfio_region_sparse_mmap_area>,
    /// The file of each of `sparse_areas` when the server backs them with
    /// distinct ones; `file_offset` is `None` then. Empty otherwise.
    pub sparse_area_files: Vec<FileOffset>,
    /// Read-only views of this region in another one ([`RegionView`]).
    pub views: Vec<RegionView>,
}

impl Region {
    /// The file, and the offset in it, to map sparse area `index` from.
    pub fn sparse_area_file(&self, index: usize) -> Option<FileOffset> {
        let area = self.sparse_areas.get(index)?;
        if !self.sparse_area_files.is_empty() {
            return self.sparse_area_files.get(index).cloned();
        }
        let file_offset = self.file_offset.as_ref()?;
        Some(FileOffset::from_arc(
            file_offset.arc().clone(),
            file_offset.start().checked_add(area.offset)?,
        ))
    }
}

/// What a region's capability list says about mmap, and its views.
#[derive(Debug, Default)]
struct RegionCaps {
    sparse_areas: Vec<vfio_region_sparse_mmap_area>,
    /// For each area the index of its descriptor in the reply and the offset in
    /// that file; empty without VFIO_REGION_INFO_CAP_SPARSE_MMAP_FDS.
    area_fds: Vec<(usize, u64)>,
    views: Vec<RegionView>,
}

impl RegionCaps {
    /// The files of the areas, from the descriptors `fds` of the reply.
    fn area_files(&self, fds: &[Arc<File>]) -> Result<Vec<FileOffset>, Error> {
        self.area_fds
            .iter()
            .map(|&(fd_index, start)| {
                let fd = fds.get(fd_index).ok_or(Error::InvalidReply(
                    Command::DeviceGetRegionInfo,
                    "fd_index without a descriptor",
                ))?;
                Ok(FileOffset::from_arc(fd.clone(), start))
            })
            .collect()
    }
}

/// Private region capability (not in the vfio-user specification, whose own private
/// range starts at 0x8001 with the sparse mmap fds capability): reads of parts of
/// another region return what this region holds.
pub const REGION_INFO_CAP_VIEWS: u16 = 0xC001;

/// `[offset, offset + size)` of region `target` reads as `[source, source + size)` of the
/// region that carries the view, without side effects the server would miss. So a client may
/// show the page there read-only, or answer the read itself. Writes still go to the
/// server. It is for pages that cannot sit in the mmap file of `target`, for example those
/// of a device file that only maps at offset 0.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RegionView {
    pub target: u32,
    pub reserved: u32,
    pub offset: u64,
    pub size: u64,
    pub source: u64,
}

#[derive(Clone, Copy, Debug)]
pub struct IrqInfo {
    pub index: u32,
    pub flags: u32,
    pub count: u32,
}

#[derive(Error, Debug)]
pub enum Error {
    #[error("Error connecting: {0}")]
    Connect(#[source] std::io::Error),
    #[error("Error serializing capabilities: {0}")]
    SerializeCapabilites(#[source] serde_json::Error),
    #[error("Error deserializing capabilities: {0}")]
    DeserializeCapabilites(#[source] serde_json::Error),
    #[error("Error writing to stream: {0}")]
    StreamWrite(#[source] std::io::Error),
    #[error("Error reading from stream: {0}")]
    StreamRead(#[source] std::io::Error),
    #[error("Error shutting down stream: {0}")]
    StreamShutdown(#[source] std::io::Error),
    #[error("Error writing with file descriptors: {0}")]
    SendWithFd(#[source] vmm_sys_util::errno::Error),
    #[error("Error reading with file descriptors: {0}")]
    ReceiveWithFd(#[source] vmm_sys_util::errno::Error),
    #[error("Not a PCI device")]
    NotPciDevice,
    #[error("Socket path already exists")]
    SocketPathExists,
    #[error("Error binding to socket: {0}")]
    SocketBind(#[source] std::io::Error),
    #[error("Error accepting connection: {0}")]
    SocketAccept(#[source] std::io::Error),
    #[error("Unknown command: {0}")]
    UnknownCommand(u16),
    #[error("Unsupported command: {0:?}")]
    UnsupportedCommand(Command),
    #[error("Unsupported feature")]
    UnsupportedFeature,
    #[error("Error from backend: {0:?}")]
    Backend(#[source] std::io::Error),
    /// The server answered with the Error bit set (vfio-user.rst, "Header":
    /// "Error in a reply message indicates the command being acknowledged had
    /// an error"); `errno` is the reply's Error field, which may be 0.
    #[error("Error reply to {command:?}: errno {errno}")]
    ErrorReply { command: Command, errno: u32 },
    /// A well-framed reply whose content the specification does not allow; the
    /// stream is still in step.
    #[error("Invalid reply to {0:?}: {1}")]
    InvalidReply(Command, &'static str),
    /// A message that is not the reply to the request; the stream is out of step.
    #[error("Unexpected reply to {0:?}: {1}")]
    UnexpectedReply(Command, &'static str),
    #[error("Invalid input")]
    InvalidInput,
    #[error("No_reply bit unexpectedly set for command: {0:?}")]
    UnexpectedNoReply(Command),
    #[error("Terminal local IRQ session failure: {0}")]
    LocalIrqTerminal(&'static str),
    /// The shared slot failed; the connection is closed.
    #[error("Error accessing a region through shared memory: {0}")]
    RegionShmem(#[source] std::io::Error),
}

/// The header every capability of a region begins with.
#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
struct CapabilityHeader {
    id: u16,
    version: u16,
    next: u32,
}

/// Fixed-size header at the start of a sparse mmap or views capability.
#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
struct SparseMmapHeader {
    nr_areas: u32,
    reserved: u32,
}

/// One area of a sparse mmap fds capability ("VFIO region info cap sparse mmap fds").
#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
struct SparseMmapFdArea {
    offset: u64,
    fd_offset: u64,
    size: u64,
    fd_index: u32,
    pad: u32,
}

impl SparseMmapFdArea {
    /// What the specification asks of an area: not empty, inside the region of
    /// `region_size` bytes, and apart from the areas `before` it.
    fn check(
        &self,
        region_size: u64,
        before: &[vfio_region_sparse_mmap_area],
    ) -> Result<(), CapabilityError> {
        let end = self.offset.checked_add(self.size);
        let reason = match end {
            _ if self.size == 0 => "empty",
            Some(end) if end <= region_size => {
                if !before
                    .iter()
                    .any(|a| a.offset < end && self.offset < a.offset + a.size)
                {
                    return Ok(());
                }
                "overlaps another area"
            }
            _ => "outside the region",
        };
        Err(CapabilityError::Area {
            area: self.offset,
            size: self.size,
            reason,
        })
    }
}

// SAFETY: data structure only contain a series of integers
unsafe impl ByteValued for SparseMmapFdArea {}
// SAFETY: data structure only contain a series of integers
unsafe impl ByteValued for CapabilityHeader {}
// SAFETY: data structure only contain a series of integers
unsafe impl ByteValued for SparseMmapHeader {}
// SAFETY: data structure only contain a series of integers
unsafe impl ByteValued for RegionView {}

/// Error encountered while walking a region's capability list.
#[derive(Debug, Error)]
enum CapabilityError {
    #[error("offset {0} does not advance")]
    NotAdvancing(usize),
    #[error("offset {offset} is outside the {len} bytes of capability data")]
    Outside { offset: usize, len: usize },
    #[error("capability at offset {offset} is truncated")]
    Truncated {
        offset: usize,
        #[source]
        source: std::io::Error,
    },
    #[error("capability at offset {offset} claims {count} entries, which do not fit")]
    AreaCount {
        offset: usize,
        count: usize,
        #[source]
        source: std::io::Error,
    },
    #[error("sparse mmap area at {area:#x} of {size:#x} bytes: {reason}")]
    Area {
        area: u64,
        size: u64,
        reason: &'static str,
    },
    #[error("sparse mmap fds capability without areas")]
    NoAreas,
    #[error("both kinds of sparse mmap capability in one region")]
    BothSparse,
}

impl Client {
    pub fn new(path: &Path) -> Result<Client, Error> {
        Self::new_with_options(path, ClientOptions::default())
    }

    pub fn new_with_options(path: &Path, options: ClientOptions) -> Result<Client, Error> {
        let stream = UnixStream::connect(path).map_err(Error::Connect)?;

        let mut client = Client {
            next_message_id: Wrapping(0),
            stream,
            num_irqs: 0,
            resettable: false,
            regions: Vec::new(),
            local_irq_negotiated: false,
            region_shmem: None,
        };

        client.negotiate_version(options)?;

        client.regions = client.get_regions()?;

        Ok(client)
    }

    fn negotiate_version(&mut self, options: ClientOptions) -> Result<(), Error> {
        // "VFIO_USER_VERSION", capabilities: max_msg_fds is what this side can
        // receive in one message, sparse_mmap_fds that it takes one descriptor per
        // sparse mmap area; the other capabilities keep their defaults.
        let caps = CapabilitiesData {
            capabilities: Capabilities {
                max_msg_fds: CLIENT_MAX_MSG_FDS,
                sparse_mmap_fds: true,
                x_caraxes_local_irq: options.local_irq_required.then(LocalIrqCapability::v1),
                x_region_shmem: options.region_shmem.then_some(RegionShmemCapability::V1),
                ..Default::default()
            },
        };

        let version_data = serde_json::to_string(&caps).map_err(Error::SerializeCapabilites)?;

        let version = Version {
            header: Header {
                message_id: self.next_message_id.0,
                command: Command::Version as u16,
                flags: HeaderFlags::Command as u32,
                message_size: (size_of::<Version>() + version_data.len() + 1) as u32,
                ..Default::default()
            },
            major: 0,
            minor: 1,
        };
        debug!("Command: {version:?}");

        let version_data = CString::new(version_data.as_bytes()).unwrap();
        let bufs = vec![
            IoSlice::new(version.as_slice()),
            IoSlice::new(version_data.as_bytes_with_nul()),
        ];

        if options.local_irq_required || options.region_shmem {
            // A short VERSION frame would make private extension negotiation ambiguous.
            self.stream.write_all(version.as_slice()).map_err(Error::StreamWrite)?;
            self.stream.write_all(version_data.as_bytes_with_nul()).map_err(Error::StreamWrite)?;
        } else {
            // Preserve the generic path's existing write behavior.
            let _ = self.stream.write_vectored(&bufs).map_err(Error::StreamWrite)?;
        }

        debug!(
            "Sent client version information: major = {} minor = {} capabilities = {:?}",
            version.major, version.minor, caps.capabilities
        );

        self.next_message_id += Wrapping(1);

        let (reply, payload, fds) =
            self.recv_reply(&version.header, 4096 - size_of::<Header>() as u32)?;
        let mut server_version = Version {
            header: reply,
            ..Default::default()
        };
        const NUMBERS: usize = size_of::<Version>() - size_of::<Header>();
        if reply.flags != HeaderFlags::Reply as u32 || reply.error != 0 || payload.len() <= NUMBERS
        {
            return Err(Error::InvalidReply(Command::Version, "version envelope"));
        }
        let (numbers, server_version_data) = payload.split_at(NUMBERS);
        server_version.as_mut_slice()[size_of::<Header>()..].copy_from_slice(numbers);
        if server_version.major != 0 || server_version.minor > 1 {
            return Err(Error::InvalidReply(Command::Version, "version envelope"));
        }

        debug!("Reply: {server_version:?}");

        if server_version_data.last()!=Some(&0) {
            return Err(Error::InvalidReply(Command::Version,"missing NUL"));
        }

        let server_caps: CapabilitiesData =
            serde_json::from_slice(&server_version_data[0..server_version_data.len() - 1])
                .map_err(Error::DeserializeCapabilites)?;

        self.local_irq_negotiated = options.local_irq_required
            && server_caps.capabilities.x_caraxes_local_irq.as_ref()
                == Some(&LocalIrqCapability::v1());
        if options.local_irq_required && !self.local_irq_negotiated {
            return Err(Error::UnsupportedFeature);
        }
        if options.region_shmem
            && server_caps.capabilities.x_region_shmem == Some(RegionShmemCapability::V1)
        {
            let [fd] = fds.as_slice() else {
                return Err(Error::InvalidReply(Command::Version, "slot descriptor"));
            };
            let slot = bar_shmem::ClientSlot::new(fd).map_err(Error::RegionShmem)?;
            self.region_shmem = Some(slot);
        }

        debug!(
            "Received server version information: major = {} minor = {} capabilities = {:?}",
            server_version.major, server_version.minor, server_caps.capabilities
        );

        Ok(())
    }

    pub fn local_irq_negotiated(&self) -> bool { self.local_irq_negotiated }

    /// Whether region accesses of up to 8 bytes go through shared memory.
    pub fn region_shmem(&self) -> bool {
        self.region_shmem.is_some()
    }

    /// Access a region through the shared slot. A failed slot closes the connection:
    /// nobody knows whether the server carried the request out, so nothing may follow it.
    /// `None`: the access has to take the socket.
    fn shared_access(&mut self, access: bar_shmem::Access) -> Option<Result<u64, Error>> {
        if !bar_shmem::fits(access.len) {
            return None;
        }
        let kick = Header {
            message_id: self.next_message_id.0,
            command: Command::RegionShmemKick as u16,
            flags: HeaderFlags::NoReply as u32,
            message_size: size_of::<Header>() as u32,
            ..Default::default()
        };
        let slot = self.region_shmem.as_mut()?;
        let mut stream = &self.stream;
        Some(match slot.access(stream, access, || stream.write_all(kick.as_slice())) {
            Ok(result) => result.map_err(|errno| Error::ErrorReply {
                command: if access.write {
                    Command::RegionWrite
                } else {
                    Command::RegionRead
                },
                errno,
            }),
            Err(e) => {
                error!("Shared memory region access failed, closing the connection: {e}");
                let _ = self.stream.shutdown(std::net::Shutdown::Both);
                self.region_shmem = None;
                Err(Error::RegionShmem(e))
            }
        })
    }

    /// Poll-only clone; callers must never read from this descriptor.
    pub fn local_irq_liveness_stream(&self) -> std::io::Result<UnixStream> {
        self.stream.try_clone()
    }

    fn local_irq_request(&mut self, op:u16, token:u64, epoch:u64, ticket:u64,
        max_payload:u32) -> Result<(Vec<u8>,Vec<File>),Error> {
        if !self.local_irq_negotiated { return Err(Error::UnsupportedFeature); }
        let result=(|| {
        let header=Header{message_id:self.next_message_id.0,command:Command::LocalIrq as u16,
            message_size:48,flags:HeaderFlags::Command as u32,..Default::default()};
        let mut request=[0u8;48];request[..16].copy_from_slice(header.as_slice());
        request[16..20].copy_from_slice(b"LIRQ");
        request[20..22].copy_from_slice(&1u16.to_le_bytes());
        request[22..24].copy_from_slice(&op.to_le_bytes());
        request[24..32].copy_from_slice(&token.to_le_bytes());
        request[32..40].copy_from_slice(&epoch.to_le_bytes());
        request[40..48].copy_from_slice(&ticket.to_le_bytes());
        self.next_message_id+=Wrapping(1);
        self.stream.write_all(&request).map_err(Error::StreamWrite)?;
        let (reply,payload,fds)=self.recv_reply(&header,max_payload)?;
        if reply.flags != HeaderFlags::Reply as u32 || reply.error != 0 {
            return Err(Error::ErrorReply{command:Command::LocalIrq,errno:reply.error});
        }
        Ok((payload,fds))
        })();
        if result.is_err() {
            self.local_irq_negotiated=false;
            let _=self.stream.shutdown(std::net::Shutdown::Both);
        }
        result
    }

    fn local_irq_invalid(&mut self,detail:&'static str)->Error {
        self.local_irq_negotiated=false;
        let _=self.stream.shutdown(std::net::Shutdown::Both);
        Error::InvalidReply(Command::LocalIrq,detail)
    }

    pub fn local_irq_prepare(&mut self) -> Result<local_irq::Prepared,Error> {
        let (payload,mut fds)=self.local_irq_request(1,0,0,0,128)?;
        if payload.len()!=128 || fds.len()!=2 {
            return Err(self.local_irq_invalid("prepare size or FD count"));
        }
        let metadata=local_irq::Metadata::decode(&payload)
            .map_err(|_|self.local_irq_invalid("prepare metadata"))?;
        let event_fd=fds.pop().unwrap();let queue_fd=fds.pop().unwrap();
        Ok(local_irq::Prepared{metadata,queue_fd,event_fd})
    }

    pub fn local_irq_commit(&mut self,token:u64,epoch:u64,ticket:u64)->Result<(),Error>{
        let (payload,fds)=self.local_irq_request(2,token,epoch,ticket,0)?;
        if !payload.is_empty() || !fds.is_empty(){return Err(self.local_irq_invalid("commit reply"));}
        Ok(())
    }

    pub fn local_irq_abort(&mut self,token:u64)->Result<(),Error>{
        let (payload,fds)=self.local_irq_request(3,token,0,0,0)?;
        if !payload.is_empty() || !fds.is_empty(){return Err(self.local_irq_invalid("abort reply"));}
        Ok(())
    }

    pub fn dma_map(
        &mut self,
        offset: u64,
        address: u64,
        size: u64,
        fd: RawFd,
    ) -> Result<(), Error> {
        let dma_map = DmaMap {
            header: Header {
                message_id: self.next_message_id.0,
                command: Command::DmaMap as u16,
                flags: HeaderFlags::Command as u32,
                message_size: size_of::<DmaMap>() as u32,
                ..Default::default()
            },
            argsz: (size_of::<DmaMap>() - size_of::<Header>()) as u32,
            flags: DmaMapFlags::READ_WRITE.bits(),
            offset,
            address,
            size,
        };
        debug!("Command: {dma_map:?}");
        self.next_message_id += Wrapping(1);
        self.stream
            .send_with_fd(dma_map.as_slice(), fd)
            .map_err(Error::SendWithFd)?;

        let mut reply = Header::default();
        self.stream
            .read_exact(reply.as_mut_slice())
            .map_err(Error::StreamRead)?;
        debug!("Reply: {reply:?}");

        Ok(())
    }

    pub fn dma_unmap(&mut self, address: u64, size: u64) -> Result<(), Error> {
        let dma_unmap = DmaUnmap {
            header: Header {
                message_id: self.next_message_id.0,
                command: Command::DmaUnmap as u16,
                flags: HeaderFlags::Command as u32,
                message_size: size_of::<DmaUnmap>() as u32,
                ..Default::default()
            },
            argsz: (size_of::<DmaUnmap>() - size_of::<Header>()) as u32,
            flags: 0,
            address,
            size,
        };
        debug!("Command: {dma_unmap:?}");
        self.next_message_id += Wrapping(1);
        self.stream
            .write_all(dma_unmap.as_slice())
            .map_err(Error::StreamWrite)?;

        let mut reply = DmaUnmap::default();
        self.stream
            .read_exact(reply.as_mut_slice())
            .map_err(Error::StreamRead)?;
        debug!("Reply: {reply:?}");

        Ok(())
    }

    pub fn reset(&mut self) -> Result<(), Error> {
        let reset = DeviceReset {
            header: Header {
                message_id: self.next_message_id.0,
                command: Command::DeviceReset as u16,
                flags: HeaderFlags::Command as u32,
                message_size: size_of::<DeviceReset>() as u32,
                ..Default::default()
            },
        };
        debug!("Command: {reset:?}");
        self.next_message_id += Wrapping(1);
        self.stream
            .write_all(reset.as_slice())
            .map_err(Error::StreamWrite)?;

        let mut reply = Header::default();
        self.stream
            .read_exact(reply.as_mut_slice())
            .map_err(Error::StreamRead)?;
        debug!("Reply: {reply:?}");

        Ok(())
    }

    fn get_regions(&mut self) -> Result<Vec<Region>, Error> {
        let get_info = DeviceGetInfo {
            header: Header {
                message_id: self.next_message_id.0,
                command: Command::DeviceGetInfo as u16,
                flags: HeaderFlags::Command as u32,
                message_size: size_of::<DeviceGetInfo>() as u32,
                ..Default::default()
            },
            argsz: size_of::<DeviceGetInfo>() as u32,
            ..Default::default()
        };
        debug!("Command: {get_info:?}");
        self.next_message_id += Wrapping(1);

        self.stream
            .write_all(get_info.as_slice())
            .map_err(Error::StreamWrite)?;

        let mut reply = DeviceGetInfo::default();
        self.stream
            .read_exact(reply.as_mut_slice())
            .map_err(Error::StreamRead)?;
        debug!("Reply: {reply:?}");
        self.num_irqs = reply.num_irqs;

        if reply.flags & VFIO_DEVICE_FLAGS_PCI != VFIO_DEVICE_FLAGS_PCI {
            return Err(Error::NotPciDevice);
        }

        self.resettable = reply.flags & VFIO_DEVICE_FLAGS_RESET == VFIO_DEVICE_FLAGS_RESET;

        let num_regions = reply.num_regions;
        let mut regions = Vec::new();
        for index in 0..num_regions {
            let (region_info, fds, caps) = self.get_region_info(index)?;
            let fds: Vec<Arc<File>> = fds.into_iter().map(Arc::new).collect();
            let sparse_area_files = caps.area_files(&fds)?;
            let file_offset = fds
                .first()
                .filter(|_| sparse_area_files.is_empty())
                .map(|fd| FileOffset::from_arc(fd.clone(), region_info.offset));
            regions.push(Region {
                flags: region_info.flags,
                index: region_info.index,
                size: region_info.size,
                file_offset,
                sparse_areas: caps.sparse_areas,
                sparse_area_files,
                views: caps.views,
            });
        }

        Ok(regions)
    }

    fn get_region_info(
        &mut self,
        index: u32,
    ) -> Result<(vfio_region_info, Vec<File>, RegionCaps), Error> {
        // Retrieve the region info without capability
        let mut get_region_info = DeviceGetRegionInfo {
            header: Header {
                message_id: self.next_message_id.0,
                command: Command::DeviceGetRegionInfo as u16,
                flags: HeaderFlags::Command as u32,
                message_size: std::mem::size_of::<DeviceGetRegionInfo>() as u32,
                ..Default::default()
            },
            region_info: vfio_region_info {
                argsz: size_of::<vfio_region_info>() as u32,
                index,
                ..Default::default()
            },
        };
        debug!("Command: {get_region_info:?}");
        self.next_message_id += Wrapping(1);

        self.stream
            .write_all(get_region_info.as_slice())
            .map_err(Error::StreamWrite)?;

        let (reply, fds) = self.recv_region_info()?;

        // Retrieve the region info again with capabilities if needed
        if reply.region_info.argsz > std::mem::size_of::<vfio_region_info>() as u32 {
            get_region_info.region_info.argsz = reply.region_info.argsz;
            debug!("Command: {get_region_info:?}");
            self.next_message_id += Wrapping(1);

            self.stream
                .write_all(get_region_info.as_slice())
                .map_err(Error::StreamWrite)?;

            let (reply, fds) = self.recv_region_info()?;

            let cap_size = reply.region_info.argsz - std::mem::size_of::<vfio_region_info>() as u32;
            assert_eq!(
                cap_size,
                reply.header.message_size - size_of::<DeviceGetRegionInfo>() as u32
            );
            let mut cap_data = vec![0; cap_size as usize];
            self.stream
                .read_exact(cap_data.as_mut_slice())
                .map_err(Error::StreamRead)?;

            let caps = Self::parse_region_caps(&cap_data, &reply.region_info)
                .inspect_err(|error| warn!("Region {index}: {error}"))
                .map_err(|_| Error::InvalidInput)?;

            Ok((reply.region_info, fds, caps))
        } else {
            Ok((reply.region_info, fds, RegionCaps::default()))
        }
    }

    /// Receives the fixed part of a `DEVICE_GET_REGION_INFO` reply and the
    /// descriptors sent with it.
    fn recv_region_info(&mut self) -> Result<(DeviceGetRegionInfo, Vec<File>), Error> {
        let mut reply = DeviceGetRegionInfo::default();
        let mut raw_fds = vec![0 as RawFd; MAX_RECEIVED_FDS];
        let mut iovecs = [iovec {
            iov_base: reply.as_mut_slice().as_mut_ptr() as *mut c_void,
            iov_len: size_of::<DeviceGetRegionInfo>(),
        }];
        // SAFETY: the iovec covers `reply` and `raw_fds` has MAX_RECEIVED_FDS entries
        let (_, fds_received) = unsafe {
            self.stream
                .recv_with_fds(&mut iovecs, &mut raw_fds)
                .map_err(Error::ReceiveWithFd)?
        };
        let fds = raw_fds[..fds_received]
            .iter()
            // SAFETY: the kernel installed these descriptors for this process
            .map(|fd| unsafe { File::from_raw_fd(*fd) })
            .collect();
        debug!("Reply: {reply:?} with {fds_received} fd(s)");
        Ok((reply, fds))
    }

    /// Collects the mmap-able areas of every sparse mmap capability and the
    /// views of every [`REGION_INFO_CAP_VIEWS`] in the list that follows
    /// `vfio_region_info` in a `DEVICE_GET_REGION_INFO` reply.
    ///
    /// Offsets in the list are relative to the start of the
    /// `vfio_region_info` structure, which `cap_data` does not include.
    fn parse_region_caps(
        cap_data: &[u8],
        region_info: &vfio_region_info,
    ) -> Result<RegionCaps, CapabilityError> {
        let mut caps = RegionCaps::default();
        let mut next = region_info.cap_offset as usize;
        let mut previous = 0;

        while next != 0 {
            let offset = next;
            if next <= previous {
                return Err(CapabilityError::NotAdvancing(offset));
            }
            previous = next;

            let mut capability = next
                .checked_sub(size_of::<vfio_region_info>())
                .and_then(|from| cap_data.get(from..))
                .ok_or(CapabilityError::Outside {
                    offset,
                    len: cap_data.len(),
                })?;

            let header = CapabilityHeader::read_exact_from(&mut capability)
                .map_err(|source| CapabilityError::Truncated { offset, source })?;
            next = header.next as usize;

            if header.id == REGION_INFO_CAP_VIEWS {
                // The same fixed part as a sparse mmap capability: a count.
                let count = SparseMmapHeader::read_exact_from(&mut capability)
                    .map_err(|source| CapabilityError::Truncated { offset, source })?
                    .nr_areas as usize;
                for _ in 0..count {
                    caps.views
                        .push(RegionView::read_exact_from(&mut capability).map_err(|source| {
                            CapabilityError::AreaCount {
                                offset,
                                count,
                                source,
                            }
                        })?);
                }
                continue;
            }

            let with_fds = match u32::from(header.id) {
                VFIO_REGION_INFO_CAP_SPARSE_MMAP => false,
                VFIO_REGION_INFO_CAP_SPARSE_MMAP_FDS => true,
                id => {
                    warn!("Ignoring unsupported vfio region capability (id = '{id}')");
                    continue;
                }
            };
            // "cannot both be specified for the same region"
            if !caps.sparse_areas.is_empty() && with_fds == caps.area_fds.is_empty() {
                return Err(CapabilityError::BothSparse);
            }

            let sparse = SparseMmapHeader::read_exact_from(&mut capability)
                .map_err(|source| CapabilityError::Truncated { offset, source })?;
            let count = sparse.nr_areas as usize;
            if with_fds && count == 0 {
                return Err(CapabilityError::NoAreas);
            }
            let too_many = |source| CapabilityError::AreaCount {
                offset,
                count,
                source,
            };

            for _ in 0..count {
                let area = if with_fds {
                    let area =
                        SparseMmapFdArea::read_exact_from(&mut capability).map_err(too_many)?;
                    area.check(region_info.size, &caps.sparse_areas)?;
                    caps.area_fds.push((area.fd_index as usize, area.fd_offset));
                    vfio_region_sparse_mmap_area {
                        offset: area.offset,
                        size: area.size,
                    }
                } else {
                    vfio_region_sparse_mmap_area {
                        offset: u64::read_exact_from(&mut capability).map_err(too_many)?,
                        size: u64::read_exact_from(&mut capability).map_err(too_many)?,
                    }
                };
                caps.sparse_areas.push(area);
            }
        }

        Ok(caps)
    }

    pub fn region_read(&mut self, region: u32, offset: u64, data: &mut [u8]) -> Result<(), Error> {
        if let Some(result) = self.shared_access(bar_shmem::Access {
            write: false,
            region,
            offset,
            len: data.len(),
            value: 0,
        }) {
            data.copy_from_slice(&result?.to_le_bytes()[..data.len()]);
            return Ok(());
        }
        let region_read = RegionAccess {
            header: Header {
                message_id: self.next_message_id.0,
                command: Command::RegionRead as u16,
                flags: HeaderFlags::Command as u32,
                message_size: size_of::<RegionAccess>() as u32,
                ..Default::default()
            },
            offset,
            count: data.len() as u32,
            region,
        };
        debug!("Command: {region_read:?}");
        self.next_message_id += Wrapping(1);
        self.stream
            .write_all(region_read.as_slice())
            .map_err(Error::StreamWrite)?;

        let mut reply = RegionAccess::default();
        self.stream
            .read_exact(reply.as_mut_slice())
            .map_err(Error::StreamRead)?;
        debug!("Reply: {reply:?}");
        self.stream.read_exact(data).map_err(Error::StreamRead)?;
        Ok(())
    }

    pub fn region_write(&mut self, region: u32, offset: u64, data: &[u8]) -> Result<(), Error> {
        if let Some(result) = self.shared_access(bar_shmem::Access {
            write: true,
            region,
            offset,
            len: data.len(),
            value: data
                .iter()
                .rev()
                .fold(0, |value, byte| (value << 8) | u64::from(*byte)),
        }) {
            return result.map(drop);
        }
        let region_write = RegionAccess {
            header: Header {
                message_id: self.next_message_id.0,
                command: Command::RegionWrite as u16,
                flags: HeaderFlags::Command as u32,
                message_size: (size_of::<RegionAccess>() + data.len()) as u32,
                ..Default::default()
            },
            offset,
            count: data.len() as u32,
            region,
        };
        debug!("Command: {region_write:?}");
        self.next_message_id += Wrapping(1);

        let bufs = vec![IoSlice::new(region_write.as_slice()), IoSlice::new(data)];

        // TODO: Use write_all_vectored() when ready
        let _ = self
            .stream
            .write_vectored(&bufs)
            .map_err(Error::StreamWrite)?;

        let mut reply = RegionAccess::default();
        self.stream
            .read_exact(reply.as_mut_slice())
            .map_err(Error::StreamRead)?;
        debug!("Reply: {reply:?}");
        Ok(())
    }

    pub fn get_irq_info(&mut self, index: u32) -> Result<IrqInfo, Error> {
        let get_irq_info = GetIrqInfo {
            header: Header {
                message_id: self.next_message_id.0,
                command: Command::GetIrqInfo as u16,
                flags: HeaderFlags::Command as u32,
                message_size: size_of::<GetIrqInfo>() as u32,
                ..Default::default()
            },
            argsz: (size_of::<GetIrqInfo>() - size_of::<Header>()) as u32,
            flags: 0,
            index,
            count: 0,
        };
        debug!("Command: {get_irq_info:?}");
        self.next_message_id += Wrapping(1);

        self.stream
            .write_all(get_irq_info.as_slice())
            .map_err(Error::StreamWrite)?;

        let mut reply = GetIrqInfo::default();
        self.stream
            .read_exact(reply.as_mut_slice())
            .map_err(Error::StreamRead)?;
        debug!("Reply: {reply:?}");

        Ok(IrqInfo {
            index: reply.index,
            flags: reply.flags,
            count: reply.count,
        })
    }

    pub fn set_irqs(
        &mut self,
        index: u32,
        flags: u32,
        start: u32,
        count: u32,
        fds: &[RawFd],
    ) -> Result<(), Error> {
        let set_irqs = SetIrqs {
            header: Header {
                message_id: self.next_message_id.0,
                command: Command::SetIrqs as u16,
                flags: HeaderFlags::Command as u32,
                message_size: size_of::<SetIrqs>() as u32,
                ..Default::default()
            },
            argsz: (size_of::<SetIrqs>() - size_of::<Header>()) as u32,
            flags,
            start,
            index,
            count,
        };
        debug!("Command: {set_irqs:?}");
        self.next_message_id += Wrapping(1);

        self.stream
            .send_with_fds(&[set_irqs.as_slice()], fds)
            .map_err(Error::SendWithFd)?;

        let mut reply = Header::default();
        self.stream
            .read_exact(reply.as_mut_slice())
            .map_err(Error::StreamRead)?;
        debug!("Reply: {reply:?}");

        Ok(())
    }

    /// Ask the server which sub-regions of region `index` it wants accessed
    /// through file descriptors (vfio-user.rst, "VFIO_USER_DEVICE_GET_REGION_IO_FDS").
    ///
    /// `Error::ErrorReply`: the server refused, for example because it does not
    /// implement the request. `Error::InvalidReply`: the reply is not in the
    /// specification's form (see [`parse_region_io_fds_reply`]). After either the
    /// connection stays usable. Other errors leave it out of step.
    pub fn get_region_io_fds(&mut self, index: u32) -> Result<RegionIoFds, Error> {
        let mut argsz = REGION_IO_FDS_FIRST_ARGSZ;
        // A truncated reply names the size needed: ask once more with that.
        for _ in 0..2 {
            // "Request": argsz is "the maximum size of the reply payload", "the
            // client must set flags to zero and specify the region being queried
            // in the index", "all other fields must be zero".
            let request = RegionIoFdsInfo {
                header: Header {
                    message_id: self.next_message_id.0,
                    command: Command::GetRegionIoFds as u16,
                    flags: HeaderFlags::Command as u32,
                    message_size: size_of::<RegionIoFdsInfo>() as u32,
                    ..Default::default()
                },
                argsz,
                flags: 0,
                index,
                count: 0,
            };
            debug!("Command: {request:?}");
            self.next_message_id += Wrapping(1);
            self.stream
                .write_all(request.as_slice())
                .map_err(Error::StreamWrite)?;

            let (reply, payload, fds) = self.recv_reply(&request.header, argsz)?;
            if reply.flags & HeaderFlags::Error as u32 != 0 {
                self.resync_after_error_reply()?;
                return Err(Error::ErrorReply {
                    command: Command::GetRegionIoFds,
                    errno: reply.error,
                });
            }
            match parse_region_io_fds_reply(argsz, index, &payload)? {
                RegionIoFdsReply::Complete { sub_regions } => {
                    return Ok(RegionIoFds {
                        index,
                        sub_regions,
                        fds,
                    })
                }
                RegionIoFdsReply::Truncated { argsz: needed } => {
                    if needed > REGION_IO_FDS_MAX_ARGSZ {
                        return Err(Error::InvalidReply(
                            Command::GetRegionIoFds,
                            "argsz above 65535",
                        ));
                    }
                    argsz = needed;
                }
            }
        }
        Err(Error::InvalidReply(
            Command::GetRegionIoFds,
            "reply truncated twice",
        ))
    }

    /// Receive the reply to `request` (vfio-user.rst, "Header"): its header, the
    /// payload, which must not exceed `max_payload` bytes, and the descriptors of
    /// the ancillary data.
    fn recv_reply(
        &mut self,
        request: &Header,
        max_payload: u32,
    ) -> Result<(Header, Vec<u8>, Vec<File>), Error> {
        let command = Command::n(request.command).unwrap_or_default();
        let mut header = Header::default();
        let mut raw_fds = vec![0 as RawFd; MAX_RECEIVED_FDS];
        let mut iovecs = vec![iovec {
            iov_base: header.as_mut_slice().as_mut_ptr() as *mut c_void,
            iov_len: size_of::<Header>(),
        }];
        // SAFETY: the iovec covers `header` and `raw_fds` has MAX_RECEIVED_FDS entries
        let (bytes, fds_received) = unsafe {
            self.stream
                .recv_with_fds(&mut iovecs, &mut raw_fds)
                .map_err(Error::ReceiveWithFd)?
        };
        let fds: Vec<File> = raw_fds[..fds_received]
            .iter()
            // SAFETY: the kernel installed these descriptors for this process
            .map(|fd| unsafe { File::from_raw_fd(*fd) })
            .collect();
        if bytes == 0 {
            return Err(Error::StreamRead(std::io::ErrorKind::UnexpectedEof.into()));
        }
        if bytes < size_of::<Header>() {
            self.stream
                .read_exact(&mut header.as_mut_slice()[bytes..])
                .map_err(Error::StreamRead)?;
        }
        debug!("Reply: {header:?} with {} fd(s)", fds.len());

        // "Header": the reply echoes the message ID and the command, and its
        // Type bits are Reply (0x1).
        if header.message_id != request.message_id
            || header.command != request.command
            || header.flags & 0xf != HeaderFlags::Reply as u32
        {
            return Err(Error::UnexpectedReply(
                command,
                "not the reply to the request",
            ));
        }
        // "Message size contains the size of the entire message, including the header".
        let payload_size = (header.message_size as usize)
            .checked_sub(size_of::<Header>())
            .ok_or(Error::UnexpectedReply(command, "message size below 16"))?;
        if payload_size > MAX_DRAINED_PAYLOAD {
            return Err(Error::UnexpectedReply(command, "message size above 1 MiB"));
        }
        let mut payload = vec![0u8; payload_size];
        self.stream
            .read_exact(&mut payload)
            .map_err(Error::StreamRead)?;
        // "Message sizes": the request's argsz "defines the maximum expected reply
        // payload size".
        if payload_size > max_payload as usize {
            return Err(Error::InvalidReply(command, "payload larger than argsz"));
        }
        Ok((header, payload, fds))
    }

    /// Put the stream back in step after an error reply. A vfio_user server up
    /// to 0.1.6 answers a command it does not implement before reading the
    /// payload, takes the payload for the next message header and answers that
    /// with one more error reply, to a command that was never sent. A
    /// `VFIO_USER_DEVICE_GET_INFO` round trip finds the end of it: one
    /// header-only error reply ahead of the GET_INFO reply is dropped. A
    /// conforming server sends none ("Each command message in Commands must be
    /// replied to with a reply message").
    fn resync_after_error_reply(&mut self) -> Result<(), Error> {
        let get_info = DeviceGetInfo {
            header: Header {
                message_id: self.next_message_id.0,
                command: Command::DeviceGetInfo as u16,
                flags: HeaderFlags::Command as u32,
                message_size: size_of::<DeviceGetInfo>() as u32,
                ..Default::default()
            },
            argsz: size_of::<DeviceGetInfo>() as u32,
            ..Default::default()
        };
        debug!("Command: {get_info:?}");
        self.next_message_id += Wrapping(1);
        self.stream
            .write_all(get_info.as_slice())
            .map_err(Error::StreamWrite)?;

        for _ in 0..2 {
            let mut header = Header::default();
            self.stream
                .read_exact(header.as_mut_slice())
                .map_err(Error::StreamRead)?;
            if header.message_id == get_info.header.message_id
                && header.command == Command::DeviceGetInfo as u16
                && header.flags & 0xf == HeaderFlags::Reply as u32
            {
                let rest = (header.message_size as usize).saturating_sub(size_of::<Header>());
                if rest > size_of::<DeviceGetInfo>() - size_of::<Header>() {
                    return Err(Error::UnexpectedReply(
                        Command::DeviceGetInfo,
                        "payload larger than the request's",
                    ));
                }
                let mut payload = vec![0u8; rest];
                self.stream
                    .read_exact(&mut payload)
                    .map_err(Error::StreamRead)?;
                return Ok(());
            }
            // "If an error occurs, the reply message must only include the reply header."
            if header.flags & HeaderFlags::Error as u32 == 0
                || header.message_size as usize != size_of::<Header>()
            {
                return Err(Error::UnexpectedReply(
                    Command::DeviceGetInfo,
                    "unexpected message while resynchronising",
                ));
            }
            warn!("Dropping an error reply to a command that was not sent: {header:?}");
        }
        Err(Error::UnexpectedReply(
            Command::DeviceGetInfo,
            "more than one stray reply",
        ))
    }

    pub fn region(&self, region_index: u32) -> Option<&Region> {
        self.regions
            .iter()
            .find(|&region| region.index == region_index)
    }

    pub fn regions(&self) -> &[Region] {
        &self.regions
    }

    pub fn resettable(&self) -> bool {
        self.resettable
    }

    pub fn shutdown(&self) -> Result<(), Error> {
        self.stream
            .shutdown(std::net::Shutdown::Both)
            .map_err(Error::StreamShutdown)
    }
}

pub trait ServerBackend {
    /// Explicit opt-in: generic backends never advertise this private extension.
    fn local_irq_offer(&self) -> bool { false }
    fn local_irq_prepare(&mut self) -> Result<local_irq::PreparedServer, std::io::Error> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
    fn local_irq_commit(&mut self, _token:u64, _epoch:u64, _ticket:u64)
        -> Result<(), std::io::Error> { Err(std::io::ErrorKind::Unsupported.into()) }
    fn local_irq_abort(&mut self, _token:u64) -> Result<(), std::io::Error> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
    fn local_irq_disconnected(&mut self) {}
    /// Publish all causes of the just completed command before its reply.
    fn local_irq_before_reply(&mut self) -> Result<(), std::io::Error> { Ok(()) }
    fn region_read(
        &mut self,
        _region: u32,
        _offset: u64,
        _data: &mut [u8],
    ) -> Result<(), std::io::Error>;
    fn region_write(
        &mut self,
        _region: u32,
        _offset: u64,
        _data: &[u8],
    ) -> Result<(), std::io::Error>;
    fn dma_map(
        &mut self,
        _flags: DmaMapFlags,
        _offset: u64,
        _address: u64,
        _size: u64,
        _fd: Option<File>,
    ) -> Result<(), std::io::Error>;
    fn dma_unmap(
        &mut self,
        _flags: DmaUnmapFlags,
        _address: u64,
        _size: u64,
    ) -> Result<(), std::io::Error>;
    fn reset(&mut self) -> Result<(), std::io::Error>;
    fn set_irqs(
        &mut self,
        _index: u32,
        _flags: u32,
        _start: u32,
        _count: u32,
        _fds: Vec<File>,
    ) -> Result<(), std::io::Error>;
}

/// A file descriptor of its own for a sparse mmap area, and where in that file
/// the area starts.
#[derive(Clone, Copy)]
pub struct SparseAreaFd {
    pub fd: RawFd,
    pub offset: u64,
}

#[derive(Clone, Copy)]
pub struct SparseArea {
    pub area: vfio_region_sparse_mmap_area,
    /// `None`: the area lies in the region's `mmap_fd`. An area with a
    /// descriptor of its own, for example one that only allows reading, is
    /// offered to clients with the `sparse_mmap_fds` capability. Others do not
    /// learn of it, so `region_read` and `region_write` must still handle it.
    pub fd: Option<SparseAreaFd>,
}

#[derive(Clone)]
pub struct ServerRegion {
    pub region_info: vfio_region_info,
    pub sparse_areas: Vec<SparseArea>,
    pub mmap_fd: Option<RawFd>,
}

/// Whether KVM would refuse `b` as a duplicate of `a` (both of one region):
/// `KVM_IOEVENTFD` returns `EEXIST` for a second ioeventfd at the same address
/// in the same I/O space when either has length 0, or both have the same length
/// and either has no datamatch or both have the same datamatch (Linux
/// virt/kvm/eventfd.c, `ioeventfd_check_collision`).
fn ioeventfds_collide(a: &IoEventFdSubRegion, b: &IoEventFdSubRegion) -> bool {
    let wildcard = |s: &IoEventFdSubRegion| s.flags & IOEVENTFD_FLAG_DATAMATCH == 0;
    a.offset == b.offset
        && a.flags & IOEVENTFD_FLAG_PIO == b.flags & IOEVENTFD_FLAG_PIO
        && (a.size == 0
            || b.size == 0
            || (a.size == b.size && (wildcard(a) || wildcard(b) || a.datamatch == b.datamatch)))
}

pub struct Server {
    listener: UnixListener,
    path: Option<PathBuf>,
    resettable: bool,
    irqs: Vec<IrqInfo>,
    regions: Vec<ServerRegion>,
    /// Sub-regions offered through VFIO_USER_DEVICE_GET_REGION_IO_FDS, by region.
    io_fds: Vec<(u32, IoEventFdSubRegion)>,
    io_regions: Vec<(u32, IoRegionFdSubRegion)>,
    /// The views of each region added by [`Server::add_views`].
    views: Vec<(u32, Vec<RegionView>)>,
    /// The client's max_msg_fds capability; 1 until it says otherwise
    /// (vfio-user.rst, "VFIO_USER_VERSION": "If not specified then the receiver
    /// must assume a value of 1").
    client_max_msg_fds: AtomicU32,
    /// The client's sparse_mmap_fds capability.
    client_sparse_mmap_fds: AtomicBool,
    /// Take region accesses through shared memory, spinning for at most this long after
    /// one.
    region_shmem: Option<Duration>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LocalIrqPhase { Off, Negotiated, Prepared, Active }
struct SessionContext {
    version_seen: bool,
    phase: LocalIrqPhase,
    token: u64,
    epoch: u64,
    producer: Option<local_irq::QueueProducer>,
    region_shmem: Option<bar_shmem::ServerSlot>,
}
impl Default for SessionContext {
    fn default() -> Self { Self { version_seen:false,phase:LocalIrqPhase::Off,token:0,epoch:0,producer:None,
        region_shmem:None } }
}
impl SessionContext {
    fn terminal(&self) -> bool { self.producer.as_ref().is_some_and(|p|p.is_terminal()) }
}

/// Optional CPU-for-latency wait before the server's unchanged blocking header receive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdlePollMode {
    Off,
    Hybrid(Duration),
    Spin,
}

fn idle_poll_header(stream: &UnixStream, mode: IdlePollMode) -> std::io::Result<()> {
    if mode == IdlePollMode::Off {
        return Ok(());
    }
    let start = Instant::now();
    loop {
        let mut byte = 0u8;
        // SAFETY: `byte` is writable for one byte. PEEK does not consume the header or
        // its ancillary FDs; the ordinary recv_with_fds below remains their sole reader.
        let n = unsafe {
            libc::recv(
                stream.as_raw_fd(),
                &mut byte as *mut u8 as *mut c_void,
                1,
                libc::MSG_PEEK | libc::MSG_DONTWAIT,
            )
        };
        if n >= 0 {
            // A byte is ready, or EOF: let the existing receive handle either case.
            return Ok(());
        }
        let e = std::io::Error::last_os_error();
        if !matches!(
            e.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
        ) {
            return Err(e);
        }
        if let IdlePollMode::Hybrid(limit) = mode {
            if start.elapsed() >= limit {
                // Fall back to the original blocking receive after the bounded spin.
                return Ok(());
            }
        }
        std::hint::spin_loop();
    }
}

fn receive_header(stream: &mut UnixStream) -> Result<Option<(Header, Vec<File>)>, Error> {
    let mut header = Header::default();
    // The maximum number of FDs that can be sent is 16 so that is also the
    // maximum that can be received.
    let mut fds = vec![0; 16];
    let mut iovecs = vec![iovec {
        iov_base: header.as_mut_slice().as_mut_ptr() as *mut c_void,
        iov_len: header.as_mut_slice().len(),
    }];
    // SAFETY: the header and descriptor arrays are writable and correctly sized.
    let (bytes, fds_received) = unsafe {
        stream
            .recv_with_fds(&mut iovecs, &mut fds)
            .map_err(Error::ReceiveWithFd)?
    };
    fds.truncate(fds_received);
    // Own every received descriptor before read_exact can fail on a short header.
    let fds: Vec<File> = fds
        .into_iter()
        // SAFETY: recv_with_fds returned ownership of these descriptors.
        .map(|fd| unsafe { File::from_raw_fd(fd) })
        .collect();
    if bytes == 0 {
        return Ok(None);
    }
    if bytes < size_of::<Header>() {
        stream
            .read_exact(&mut header.as_mut_slice()[bytes..])
            .map_err(Error::StreamRead)?;
    }
    Ok(Some((header, fds)))
}

impl Server {
    pub fn new(
        path: &Path,
        resettable: bool,
        irqs: Vec<IrqInfo>,
        regions: Vec<ServerRegion>,
    ) -> Result<Server, Error> {
        if path.exists() {
            return Err(Error::SocketPathExists);
        }

        let listener = UnixListener::bind(path).map_err(Error::SocketBind)?;

        Ok(Server {
            listener,
            path: Some(path.to_path_buf()),
            resettable,
            irqs,
            regions,
            io_fds: Vec::new(),
            io_regions: Vec::new(),
            views: Vec::new(),
            client_max_msg_fds: AtomicU32::new(default_max_msg_fds()),
            client_sparse_mmap_fds: AtomicBool::new(false),
            region_shmem: None,
        })
    }

    pub fn from_owned_fd(
        fd: OwnedFd,
        resettable: bool,
        irqs: Vec<IrqInfo>,
        regions: Vec<ServerRegion>,
    ) -> Server {
        let listener = UnixListener::from(fd);

        Server {
            listener,
            path: None,
            resettable,
            irqs,
            regions,
            io_fds: Vec::new(),
            io_regions: Vec::new(),
            views: Vec::new(),
            client_max_msg_fds: AtomicU32::new(default_max_msg_fds()),
            client_sparse_mmap_fds: AtomicBool::new(false),
            region_shmem: None,
        }
    }

    /// Let clients that offer it pass region accesses of up to 8 bytes through shared
    /// memory (bar_shmem.rs). After such an access [`run`](Self::run) spins for the next
    /// one, for `limit` at most, before it sleeps.
    pub fn enable_region_shmem(&mut self, limit: Duration) {
        self.region_shmem = Some(limit);
    }

    /// Offer an ioeventfd sub-region of region `index` through
    /// `VFIO_USER_DEVICE_GET_REGION_IO_FDS` (vfio-user.rst, "Sub-Region IO FD info
    /// format (ioeventfd)"). A client that configures it, for example with
    /// KVM_IOEVENTFD, signals `sub_region.fd` for guest writes there instead of
    /// sending `VFIO_USER_REGION_WRITE`; the written value is not passed on. A
    /// client may also ignore it, so `region_write` must still handle the range.
    ///
    /// The sub-region must lie within the region ("offset is the offset of the
    /// start of the sub-region within the region") and `flags` must be a
    /// combination of the `IOEVENTFD_FLAG_*` values ("flags is any of").
    ///
    /// Several sub-regions may start at the same offset when each carries
    /// `IOEVENTFD_FLAG_DATAMATCH` with its own datamatch: KVM then signals the
    /// eventfd of the value written, so the server learns the value without a
    /// `VFIO_USER_REGION_WRITE`. The fields follow `KVM_IOEVENTFD`, to which
    /// "Sub-Region IO FD info format (ioeventfd)" refers: with DATAMATCH the size
    /// is the access width (1, 2, 4 or 8) and the datamatch fits in it. A
    /// sub-region KVM would refuse as a duplicate of an earlier one of the same
    /// region ([`ioeventfds_collide`]) is refused here, so that every sub-region
    /// offered can be registered.
    pub fn add_ioeventfd(
        &mut self,
        index: u32,
        sub_region: IoEventFdSubRegion,
    ) -> Result<(), Error> {
        let region = self
            .regions
            .get(index as usize)
            .ok_or(Error::InvalidInput)?;
        let end = sub_region
            .offset
            .checked_add(sub_region.size.max(1))
            .ok_or(Error::InvalidInput)?;
        if end > region.region_info.size || sub_region.flags & !IOEVENTFD_FLAGS != 0 {
            return Err(Error::InvalidInput);
        }
        if sub_region.flags & IOEVENTFD_FLAG_DATAMATCH != 0 {
            let fits = match sub_region.size {
                8 => true,
                1 | 2 | 4 => sub_region.datamatch >> (8 * sub_region.size) == 0,
                _ => false,
            };
            if !fits {
                return Err(Error::InvalidInput);
            }
        }
        if self
            .io_fds
            .iter()
            .any(|(i, s)| *i == index && ioeventfds_collide(s, &sub_region))
            || self.io_regions.iter().any(|(i, s)| {
                *i == index && sub_region.offset < s.offset + s.size && s.offset < end
            })
        {
            return Err(Error::InvalidInput);
        }
        self.io_fds.push((index, sub_region));
        Ok(())
    }

    /// Offer `sub_region` of region `index` as an ioregionfd (vfio-user.rst, "Sub-Region
    /// IO FD info format (ioregionfd)"), without user data. A client may ignore
    /// it, so `region_read` and `region_write` must still handle the range. It must lie in
    /// the region, and no ioeventfd or other ioregionfd may lie in it.
    pub fn add_ioregionfd(
        &mut self,
        index: u32,
        sub_region: IoRegionFdSubRegion,
    ) -> Result<(), Error> {
        let region = self
            .regions
            .get(index as usize)
            .ok_or(Error::InvalidInput)?;
        let (start, size) = (sub_region.offset, sub_region.size);
        let end = start.checked_add(size).ok_or(Error::InvalidInput)?;
        let within = |offset: u64, len: u64| offset < end && start < offset + len;
        let event = |(i, s): &(u32, IoEventFdSubRegion)| {
            *i == index && within(s.offset, s.size.max(1))
        };
        let other =
            |(i, s): &(u32, IoRegionFdSubRegion)| *i == index && within(s.offset, s.size);
        if size == 0
            || end > region.region_info.size
            || self.io_fds.iter().any(event)
            || self.io_regions.iter().any(other)
        {
            return Err(Error::InvalidInput);
        }
        self.io_regions.push((index, sub_region));
        Ok(())
    }

    /// Add a read-only region of `size` bytes, mmap-able from `fd` at offset 0, whose only
    /// use is its `views` in other regions ([`RegionView`]). Returns its index, behind the
    /// PCI ones. A client that does not know the capability keeps sending the reads, so
    /// `region_read` must still answer them. `fd` must stay open while the server runs.
    ///
    /// A view must lie in this region and in its target, and clear of the target's own
    /// mmap-able areas and of earlier views: one byte must not have two sources.
    pub fn add_views(
        &mut self,
        fd: RawFd,
        size: u64,
        views: Vec<RegionView>,
    ) -> Result<u32, Error> {
        let index = self.regions.len() as u32;
        for (i, view) in views.iter().enumerate() {
            let target = self
                .regions
                .get(view.target as usize)
                .ok_or(Error::InvalidInput)?;
            let within = |start: u64, limit: u64| {
                start.checked_add(view.size).is_some_and(|end| end <= limit)
            };
            if view.size == 0
                || !within(view.source, size)
                || !within(view.offset, target.region_info.size)
            {
                return Err(Error::InvalidInput);
            }
            let areas = target
                .sparse_areas
                .iter()
                .map(|a| (a.area.offset, a.area.size));
            let earlier = self
                .views
                .iter()
                .flat_map(|(_, v)| v)
                .chain(&views[..i])
                .filter(|v| v.target == view.target)
                .map(|v| (v.offset, v.size));
            if areas
                .chain(earlier)
                .any(|(offset, size)| view.offset < offset + size && offset < view.offset + view.size)
            {
                return Err(Error::InvalidInput);
            }
        }
        self.regions.push(ServerRegion {
            region_info: vfio_region_info {
                argsz: size_of::<vfio_region_info>() as u32,
                flags: VFIO_REGION_INFO_FLAG_READ | VFIO_REGION_INFO_FLAG_MMAP,
                index,
                size,
                ..Default::default()
            },
            sparse_areas: vec![SparseArea {
                area: vfio_region_sparse_mmap_area { offset: 0, size },
                fd: None,
            }],
            mmap_fd: Some(fd),
        });
        self.views.push((index, views));
        Ok(index)
    }

    /// The reply payload and file descriptors for a `VFIO_USER_DEVICE_GET_REGION_IO_FDS`
    /// request for region `index` with `argsz`. Sub-regions whose descriptor
    /// would exceed the client's `max_msg_fds` ("Maximum number of file
    /// descriptors that can be received by the sender in one message",
    /// "VFIO_USER_VERSION") are left out. When the reply does not fit `argsz`,
    /// only the fixed part is sent, with the argsz needed ("Message sizes").
    /// The ioregionfd entries come first.
    fn region_io_fds_reply(&self, index: u32, argsz: u32) -> (Vec<u8>, Vec<RawFd>) {
        // One message carries at most SCM_MAX_FD descriptors, whatever the
        // client announced.
        let max_fds = self
            .client_max_msg_fds
            .load(Ordering::Relaxed)
            .min(SCM_MAX_FD) as usize;
        let mut fds: Vec<RawFd> = Vec::new();
        let mut regions = Vec::new();
        for (_, sub_region) in self.io_regions.iter().filter(|(i, _)| *i == index) {
            if fds.len() < max_fds {
                fds.push(sub_region.fd.as_raw_fd());
                regions.push((sub_region, fds.len() as u32 - 1));
            }
        }
        let mut entries = Vec::new();
        for (_, sub_region) in self.io_fds.iter().filter(|(i, _)| *i == index) {
            let fd = sub_region.fd.as_raw_fd();
            let fd_index = match fds.iter().position(|&f| f == fd) {
                Some(i) => i,
                None if fds.len() < max_fds => {
                    fds.push(fd);
                    fds.len() - 1
                }
                None => {
                    warn!(
                        "Region {index}: sub-region at {:#x} left out, the client accepts {max_fds} fd(s) per message",
                        sub_region.offset
                    );
                    continue;
                }
            };
            entries.push((sub_region, fd_index as u32));
        }
        let argsz_needed = REGION_IO_FDS_INFO_SIZE
            + (regions.len() + entries.len()) as u32 * SUB_REGION_IO_FD_INFO_SIZE;
        let complete = argsz >= argsz_needed;
        let payload = encode_region_io_fds_reply(index, &regions, &entries, complete);
        (payload, if complete { fds } else { Vec::new() })
    }

    /// The sparse mmap capability of `region` for this client and the
    /// descriptors that go with it. Areas with a descriptor of their own need
    /// VFIO_REGION_INFO_CAP_SPARSE_MMAP_FDS, which "the server may only include"
    /// if the client advertised `sparse_mmap_fds`; a client that did not, or that
    /// takes fewer descriptors, gets the areas in `mmap_fd` alone.
    fn sparse_mmap_cap(&self, region: &ServerRegion) -> (Vec<u8>, Vec<RawFd>) {
        // The structures the client reads the list back through, in the order it
        // reads them.
        let head = |id: u32, areas: usize| {
            let header = CapabilityHeader {
                id: id as u16,
                version: 1,
                next: 0,
            };
            let sparse = SparseMmapHeader {
                nr_areas: areas as u32,
                reserved: 0,
            };
            [header.as_slice(), sparse.as_slice()].concat()
        };

        let areas = &region.sparse_areas;
        if self.client_sparse_mmap_fds.load(Ordering::Relaxed)
            && areas.iter().any(|a| a.fd.is_some())
        {
            let max_fds = self
                .client_max_msg_fds
                .load(Ordering::Relaxed)
                .min(SCM_MAX_FD) as usize;
            let files: Vec<_> = areas
                .iter()
                .filter_map(|SparseArea { area, fd }| {
                    let in_mmap_fd = region.mmap_fd.map(|fd| SparseAreaFd {
                        fd,
                        offset: region.region_info.offset + area.offset,
                    });
                    Some((area, fd.or(in_mmap_fd)?))
                })
                .collect();
            let mut cap_data = head(VFIO_REGION_INFO_CAP_SPARSE_MMAP_FDS, files.len());
            let mut fds: Vec<RawFd> = Vec::new();
            for (area, file) in files {
                let fd_index = fds.iter().position(|fd| *fd == file.fd).unwrap_or_else(|| {
                    fds.push(file.fd);
                    fds.len() - 1
                });
                let area = SparseMmapFdArea {
                    offset: area.offset,
                    fd_offset: file.offset,
                    size: area.size,
                    fd_index: fd_index as u32,
                    pad: 0,
                };
                cap_data.extend_from_slice(area.as_slice());
            }
            if fds.len() <= max_fds {
                return (cap_data, fds);
            }
        }

        let areas: Vec<_> = areas.iter().filter(|a| a.fd.is_none()).collect();
        if areas.is_empty() {
            return (Vec::new(), Vec::new());
        }
        let mut cap_data = head(VFIO_REGION_INFO_CAP_SPARSE_MMAP, areas.len());
        for sparse_area in areas {
            cap_data.extend_from_slice(sparse_area.area.offset.as_slice());
            cap_data.extend_from_slice(sparse_area.area.size.as_slice());
        }
        (cap_data, region.mmap_fd.into_iter().collect())
    }

    fn handle_command(
        &self,
        backend: &mut dyn ServerBackend,
        stream: &mut UnixStream,
        header: Header,
        fds: Vec<File>,
        session: &mut SessionContext,
    ) -> Result<(), Error> {
        let command = Command::n(header.command).ok_or(Error::UnknownCommand(header.command))?;
        match command {
            Command::Unknown | Command::DmaRead | Command::DmaWrite | Command::UserDirtyPages => {
                return Err(Error::UnsupportedCommand(command));
            }
            Command::Version => {
                if header.no_reply() {
                    return Err(Error::UnexpectedNoReply(Command::Version));
                }

                if header.message_size < size_of::<Version>() as u32
                    || header.message_size > 4096 || !fds.is_empty()
                    || header.flags != HeaderFlags::Command as u32 || header.error != 0
                    || session.version_seen
                { return Err(Error::InvalidInput); }
                session.version_seen=true;

                // TODO: Make version/capabilities configurable
                let mut client_version = Version {
                    header,
                    ..Default::default()
                };
                stream
                    .read_exact(&mut client_version.as_mut_slice()[size_of::<Header>()..])
                    .map_err(Error::StreamRead)?;
                if client_version.major != 0 || client_version.minor > 1 {
                    return Err(Error::InvalidInput);
                }

                let mut raw_version_data =
                    vec![0; header.message_size as usize - size_of::<Version>()];
                stream
                    .read_exact(&mut raw_version_data)
                    .map_err(Error::StreamRead)?;
                let client_version_data = CString::from_vec_with_nul(raw_version_data)
                    .map_err(|_| Error::InvalidInput)?
                    .to_string_lossy().into_owned();
                let client_capabilities: CapabilitiesData =
                    serde_json::from_str(&client_version_data)
                        .map_err(Error::DeserializeCapabilites)?;

                info!(
                    "Received client version: major = {} minor = {} capabilities = {:?}",
                    client_version.major, client_version.minor, client_capabilities.capabilities,
                );
                self.client_max_msg_fds.store(
                    client_capabilities.capabilities.max_msg_fds,
                    Ordering::Relaxed,
                );
                self.client_sparse_mmap_fds.store(
                    client_capabilities.capabilities.sparse_mmap_fds,
                    Ordering::Relaxed,
                );

                let mut server_capabilities = CapabilitiesData::default();
                if backend.local_irq_offer()
                    && client_capabilities.capabilities.x_caraxes_local_irq.as_ref()
                        == Some(&LocalIrqCapability::v1())
                    && client_capabilities.capabilities.max_msg_fds >= 2
                {
                    server_capabilities.capabilities.x_caraxes_local_irq =
                        Some(LocalIrqCapability::v1());
                    session.phase = LocalIrqPhase::Negotiated;
                }
                let mut slot_fd = None;
                if let (Some(limit), Some(RegionShmemCapability::V1)) = (
                    self.region_shmem,
                    client_capabilities.capabilities.x_region_shmem,
                ) {
                    let (slot, fd) =
                        bar_shmem::ServerSlot::new(limit).map_err(Error::RegionShmem)?;
                    server_capabilities.capabilities.x_region_shmem =
                        Some(RegionShmemCapability::V1);
                    session.region_shmem = Some(slot);
                    slot_fd = Some(fd);
                }
                let server_version_data = serde_json::to_string(&server_capabilities)
                    .map_err(Error::SerializeCapabilites)?;
                let server_version = Version {
                    header: Header {
                        message_id: client_version.header.message_id,
                        command: Command::Version as u16,
                        flags: HeaderFlags::Reply as u32,
                        message_size: (size_of::<Version>() + server_version_data.len() + 1) as u32,
                        ..Default::default()
                    },
                    major: 0,
                    minor: 0,
                };

                let server_version_data = CString::new(server_version_data.as_bytes()).unwrap();

                let bufs = vec![
                    IoSlice::new(server_version.as_slice()),
                    IoSlice::new(server_version_data.as_bytes_with_nul()),
                ];

                if let Some(fd) = slot_fd {
                    let bytes = [
                        server_version.as_slice(),
                        server_version_data.as_bytes_with_nul(),
                    ]
                    .concat();
                    stream
                        .send_with_fd(bytes.as_slice(), fd.as_raw_fd())
                        .map_err(Error::SendWithFd)?;
                } else if session.phase == LocalIrqPhase::Negotiated {
                    stream.write_all(server_version.as_slice()).map_err(Error::StreamWrite)?;
                    stream.write_all(server_version_data.as_bytes_with_nul()).map_err(Error::StreamWrite)?;
                } else {
                    // Preserve generic VERSION serialization and send behavior.
                    let _ = stream.write_vectored(&bufs).map_err(Error::StreamWrite)?;
                }

                info!(
                    "Sent server version: major = {} minor = {} capabilities = {:?}",
                    server_version.major, server_version.minor, server_capabilities.capabilities
                );
            }
            Command::LocalIrq => {
                if header.message_size != 48 || header.flags != HeaderFlags::Command as u32
                    || !fds.is_empty() || session.phase == LocalIrqPhase::Off
                { return Err(Error::LocalIrqTerminal("bad local IRQ request")); }
                let mut request=[0u8;32];
                stream.read_exact(&mut request).map_err(Error::StreamRead)?;
                if &request[0..4] != b"LIRQ" || u16::from_le_bytes(request[4..6].try_into().unwrap()) != 1 {
                    return Err(Error::LocalIrqTerminal("bad local IRQ magic/version"));
                }
                let op=u16::from_le_bytes(request[6..8].try_into().unwrap());
                let token=u64::from_le_bytes(request[8..16].try_into().unwrap());
                let epoch=u64::from_le_bytes(request[16..24].try_into().unwrap());
                let ticket=u64::from_le_bytes(request[24..32].try_into().unwrap());
                match op {
                    1 if session.phase == LocalIrqPhase::Negotiated && token==0 && epoch==0 && ticket==0 => {
                        let prepared=backend.local_irq_prepare().map_err(Error::Backend)?;
                        session.producer=Some(prepared.producer.clone());
                        session.phase=LocalIrqPhase::Prepared;
                        prepared.metadata.validate().map_err(|_|Error::LocalIrqTerminal("invalid prepared metadata"))?;
                        prepared.producer.attach_terminal_stream(stream).map_err(Error::StreamRead)?;
                        if prepared.producer.metadata()!=&prepared.metadata
                            || self.client_max_msg_fds.load(Ordering::Relaxed)<2
                        {return Err(Error::LocalIrqTerminal("prepared transport mismatch"));}
                        let queue_fd=prepared.producer.queue_fd().map_err(Error::StreamRead)?;
                        let event_fd=prepared.producer.event_fd().map_err(Error::StreamRead)?;
                        session.token=prepared.metadata.token;session.epoch=prepared.metadata.epoch;
                        let reply=Header{message_id:header.message_id,command:header.command,
                            message_size:144,flags:HeaderFlags::Reply as u32,..Default::default()};
                        let mut buf=Vec::with_capacity(144);buf.extend_from_slice(reply.as_slice());
                        buf.extend_from_slice(&prepared.metadata.wire());
                        let sent=stream.send_with_fds(&[buf.as_slice()],&[queue_fd.as_raw_fd(),event_fd.as_raw_fd()])
                            .map_err(Error::SendWithFd)?;
                        if sent!=buf.len(){return Err(Error::LocalIrqTerminal("short prepare reply"));}
                    }
                    2 if session.phase == LocalIrqPhase::Prepared && token==session.token
                        && epoch==session.epoch && ticket==0
                        && session.producer.as_ref().unwrap().published_tail()==0 => {
                        backend.local_irq_commit(token,epoch,ticket).map_err(Error::Backend)?;
                        backend.local_irq_before_reply().map_err(|_|Error::LocalIrqTerminal("commit fence"))?;
                        session.phase=LocalIrqPhase::Active;
                        let reply=Header{message_id:header.message_id,command:header.command,
                            message_size:16,flags:HeaderFlags::Reply as u32,..Default::default()};
                        stream.write_all(reply.as_slice()).map_err(Error::StreamWrite)?;
                    }
                    3 if session.phase == LocalIrqPhase::Prepared && token==session.token
                        && epoch==0 && ticket==0 => {
                        backend.local_irq_abort(token).map_err(Error::Backend)?;
                        session.producer=None;session.phase=LocalIrqPhase::Negotiated;
                        let reply=Header{message_id:header.message_id,command:header.command,
                            message_size:16,flags:HeaderFlags::Reply as u32,..Default::default()};
                        stream.write_all(reply.as_slice()).map_err(Error::StreamWrite)?;
                    }
                    _ => return Err(Error::LocalIrqTerminal("local IRQ state/token")),
                }
            }
            // The request is in the slot, where the serve loop looks next.
            Command::RegionShmemKick => {
                if session.region_shmem.is_none()
                    || header.message_size != size_of::<Header>() as u32
                    || !fds.is_empty()
                {
                    return Err(Error::InvalidInput);
                }
            }
            Command::DmaMap => {
                let mut cmd = DmaMap {
                    header,
                    ..Default::default()
                };
                stream
                    .read_exact(&mut cmd.as_mut_slice()[size_of::<Header>()..])
                    .map_err(Error::StreamRead)?;

                let mut fds = fds;

                // The specification demands that the caller passes 0
                // or 1 file descriptor.
                if fds.len() > 1 {
                    return Err(Error::InvalidInput);
                }

                let result = backend.dma_map(
                        DmaMapFlags::from_bits_truncate(cmd.flags),
                        cmd.offset,
                        cmd.address,
                        cmd.size,
                        fds.pop(),
                    );
                if session.phase == LocalIrqPhase::Active {
                    backend.local_irq_before_reply().map_err(|_|Error::LocalIrqTerminal("DMA map fence"))?;
                }
                result.map_err(Error::Backend)?;

                if header.no_reply() {
                    return Ok(());
                }

                let reply = Header {
                    message_id: cmd.header.message_id,
                    command: Command::DmaMap as u16,
                    flags: HeaderFlags::Reply as u32,
                    message_size: size_of::<Header>() as u32,
                    ..Default::default()
                };
                stream
                    .write_all(reply.as_slice())
                    .map_err(Error::StreamWrite)?;
            }
            Command::DmaUnmap => {
                let mut cmd = DmaUnmap {
                    header,
                    ..Default::default()
                };
                stream
                    .read_exact(&mut cmd.as_mut_slice()[size_of::<Header>()..])
                    .map_err(Error::StreamRead)?;

                let result = backend.dma_unmap(
                        DmaUnmapFlags::from_bits_truncate(cmd.flags),
                        cmd.address,
                        cmd.size,
                    );
                if session.phase == LocalIrqPhase::Active {
                    backend.local_irq_before_reply().map_err(|_|Error::LocalIrqTerminal("DMA unmap fence"))?;
                }
                result.map_err(Error::Backend)?;

                if header.no_reply() {
                    return Ok(());
                }

                let reply = DmaUnmap {
                    header: Header {
                        message_id: cmd.header.message_id,
                        command: Command::DmaUnmap as u16,
                        flags: HeaderFlags::Reply as u32,
                        message_size: size_of::<DmaUnmap>() as u32,
                        ..Default::default()
                    },
                    argsz: cmd.argsz,
                    flags: cmd.flags,
                    address: cmd.address,
                    size: cmd.size,
                };
                stream
                    .write_all(reply.as_slice())
                    .map_err(Error::StreamWrite)?;
            }
            Command::DeviceGetInfo => {
                if header.no_reply() {
                    return Err(Error::UnexpectedNoReply(Command::DeviceGetInfo));
                }

                let mut cmd = DeviceGetInfo {
                    header,
                    ..Default::default()
                };
                stream
                    .read_exact(&mut cmd.as_mut_slice()[size_of::<Header>()..])
                    .map_err(Error::StreamRead)?;

                let reply = DeviceGetInfo {
                    header: Header {
                        message_id: cmd.header.message_id,
                        command: Command::DeviceGetInfo as u16,
                        flags: HeaderFlags::Reply as u32,
                        message_size: size_of::<DeviceGetInfo>() as u32,
                        ..Default::default()
                    },
                    argsz: size_of::<DeviceGetInfo>() as u32 - size_of::<Header>() as u32,
                    // TODO: Consider non-PCI devices
                    flags: VFIO_DEVICE_FLAGS_PCI
                        | if self.resettable {
                            VFIO_DEVICE_FLAGS_RESET
                        } else {
                            0
                        },
                    num_regions: self.regions.len() as u32,
                    num_irqs: self.irqs.len() as u32,
                };
                stream
                    .write_all(reply.as_slice())
                    .map_err(Error::StreamWrite)?;
            }
            Command::DeviceGetRegionInfo => {
                if header.no_reply() {
                    return Err(Error::UnexpectedNoReply(Command::DeviceGetRegionInfo));
                }

                let mut cmd = DeviceGetRegionInfo {
                    header,
                    ..Default::default()
                };
                stream
                    .read_exact(&mut cmd.as_mut_slice()[size_of::<Header>()..])
                    .map_err(Error::StreamRead)?;

                if cmd.region_info.index as usize >= self.regions.len() {
                    return Err(Error::InvalidInput);
                }

                let server_region = &self.regions[cmd.region_info.index as usize];
                let mut region_info = server_region.region_info;
                let (mut cap_data, fds) = self.sparse_mmap_cap(server_region);
                if cap_data.is_empty() && !server_region.sparse_areas.is_empty() {
                    // Without its areas the flag would offer the whole region.
                    region_info.flags &= !VFIO_REGION_INFO_FLAG_MMAP;
                }
                if let Some((_, views)) = self
                    .views
                    .iter()
                    .find(|(index, _)| *index == cmd.region_info.index)
                    .filter(|_| !cap_data.is_empty())
                {
                    // Behind the sparse mmap capability `add_views` gave the region.
                    let next = (size_of::<vfio_region_info>() + cap_data.len()) as u32;
                    let next_at = std::mem::offset_of!(CapabilityHeader, next);
                    cap_data[next_at..next_at + 4].copy_from_slice(&next.to_ne_bytes());
                    let header = CapabilityHeader {
                        id: REGION_INFO_CAP_VIEWS,
                        version: 1,
                        next: 0,
                    };
                    cap_data.extend_from_slice(header.as_slice());
                    let count = SparseMmapHeader {
                        nr_areas: views.len() as u32,
                        reserved: 0,
                    };
                    cap_data.extend_from_slice(count.as_slice());
                    for view in views {
                        cap_data.extend_from_slice(view.as_slice());
                    }
                }

                let send_cap_data = if !cap_data.is_empty() {
                    let full_argsz = (size_of::<vfio_region_info>() + cap_data.len()) as u32;
                    region_info.flags |= VFIO_REGION_INFO_FLAG_CAPS;
                    region_info.argsz = full_argsz;
                    region_info.cap_offset = size_of::<vfio_region_info>() as u32;
                    cmd.region_info.argsz >= full_argsz
                } else {
                    false
                };

                let message_size = if send_cap_data {
                    (size_of::<DeviceGetRegionInfo>() + cap_data.len()) as u32
                } else {
                    size_of::<DeviceGetRegionInfo>() as u32
                };

                let reply = DeviceGetRegionInfo {
                    header: Header {
                        message_id: cmd.header.message_id,
                        command: Command::DeviceGetRegionInfo as u16,
                        flags: HeaderFlags::Reply as u32,
                        message_size,
                        ..Default::default()
                    },
                    region_info,
                };

                if send_cap_data {
                    let reply_bytes = reply.as_slice();
                    let mut buf = Vec::with_capacity(reply_bytes.len() + cap_data.len());
                    buf.extend_from_slice(reply_bytes);
                    buf.extend_from_slice(&cap_data);

                    if fds.is_empty() {
                        stream.write_all(&buf).map_err(Error::StreamWrite)?;
                    } else {
                        stream
                            .send_with_fds(&[&buf[..]], &fds)
                            .map_err(Error::SendWithFd)?;
                    }
                } else {
                    stream
                        .write_all(reply.as_slice())
                        .map_err(Error::StreamWrite)?;
                }
            }
            Command::GetRegionIoFds => {
                if header.no_reply() {
                    return Err(Error::UnexpectedNoReply(Command::GetRegionIoFds));
                }

                let mut cmd = RegionIoFdsInfo {
                    header,
                    ..Default::default()
                };
                stream
                    .read_exact(&mut cmd.as_mut_slice()[size_of::<Header>()..])
                    .map_err(Error::StreamRead)?;

                // vfio-user.rst, "VFIO_USER_DEVICE_GET_REGION_IO_FDS", "Request": flags
                // and count "must be zero"; argsz "should be at least the size of
                // the fixed reply payload headers" ("Message sizes").
                if cmd.flags != 0
                    || cmd.count != 0
                    || cmd.index as usize >= self.regions.len()
                    || cmd.argsz < REGION_IO_FDS_INFO_SIZE
                {
                    return Err(Error::InvalidInput);
                }

                let (payload, fds) = self.region_io_fds_reply(cmd.index, cmd.argsz);
                // "Header": the reply echoes the message ID and the command, Type
                // Reply; the descriptors go as SCM_RIGHTS ancillary data ("Reply").
                let reply = Header {
                    message_id: cmd.header.message_id,
                    command: Command::GetRegionIoFds as u16,
                    flags: HeaderFlags::Reply as u32,
                    message_size: (size_of::<Header>() + payload.len()) as u32,
                    ..Default::default()
                };
                let mut buf = Vec::with_capacity(size_of::<Header>() + payload.len());
                buf.extend_from_slice(reply.as_slice());
                buf.extend_from_slice(&payload);
                if fds.is_empty() {
                    stream.write_all(&buf).map_err(Error::StreamWrite)?;
                } else {
                    stream
                        .send_with_fds(&[&buf[..]], &fds)
                        .map_err(Error::SendWithFd)?;
                }
            }
            Command::GetIrqInfo => {
                if header.no_reply() {
                    return Err(Error::UnexpectedNoReply(Command::GetIrqInfo));
                }

                let mut cmd = GetIrqInfo {
                    header,
                    ..Default::default()
                };
                stream
                    .read_exact(&mut cmd.as_mut_slice()[size_of::<Header>()..])
                    .map_err(Error::StreamRead)?;

                if cmd.index as usize >= self.irqs.len() {
                    return Err(Error::InvalidInput);
                }

                let irq = &self.irqs[cmd.index as usize];

                let reply = GetIrqInfo {
                    header: Header {
                        message_id: cmd.header.message_id,
                        command: Command::GetIrqInfo as u16,
                        flags: HeaderFlags::Reply as u32,
                        message_size: size_of::<GetIrqInfo>() as u32,
                        ..Default::default()
                    },
                    argsz: (size_of::<GetIrqInfo>() - size_of::<Header>()) as u32,
                    index: irq.index,
                    flags: irq.flags,
                    count: irq.count,
                };
                stream
                    .write_all(reply.as_slice())
                    .map_err(Error::StreamWrite)?;
            }
            Command::SetIrqs => {
                let mut cmd = SetIrqs {
                    header,
                    ..Default::default()
                };
                stream
                    .read_exact(&mut cmd.as_mut_slice()[size_of::<Header>()..])
                    .map_err(Error::StreamRead)?;

                if cmd.index as usize >= self.irqs.len() {
                    return Err(Error::InvalidInput);
                }

                if cmd.flags & VFIO_IRQ_SET_DATA_BOOL > 0 {
                    return Err(Error::UnsupportedFeature);
                }

                let result = backend.set_irqs(cmd.index, cmd.flags, cmd.start, cmd.count, fds);
                if session.phase == LocalIrqPhase::Active {
                    backend.local_irq_before_reply().map_err(|_|Error::LocalIrqTerminal("IRQ fence"))?;
                }
                result.map_err(Error::Backend)?;

                if header.no_reply() {
                    return Ok(());
                }

                let reply = Header {
                    message_id: cmd.header.message_id,
                    command: Command::SetIrqs as u16,
                    flags: HeaderFlags::Reply as u32,
                    message_size: size_of::<Header>() as u32,
                    ..Default::default()
                };
                stream
                    .write_all(reply.as_slice())
                    .map_err(Error::StreamWrite)?;
            }
            Command::RegionRead => {
                if header.no_reply() {
                    return Err(Error::UnexpectedNoReply(Command::RegionRead));
                }

                let mut cmd = RegionAccess {
                    header,
                    ..Default::default()
                };
                stream
                    .read_exact(&mut cmd.as_mut_slice()[size_of::<Header>()..])
                    .map_err(Error::StreamRead)?;

                let (region, offset, count) = (cmd.region, cmd.offset, cmd.count);

                if region as usize >= self.regions.len() {
                    return Err(Error::InvalidInput);
                }

                let mut data = vec![0u8; count as usize];
                let result = backend.region_read(region, offset, &mut data);
                if session.phase == LocalIrqPhase::Active {
                    backend.local_irq_before_reply().map_err(|_|Error::LocalIrqTerminal("region read fence"))?;
                }
                result.map_err(Error::Backend)?;

                let reply = RegionAccess {
                    header: Header {
                        message_id: cmd.header.message_id,
                        command: Command::RegionRead as u16,
                        flags: HeaderFlags::Reply as u32,
                        message_size: size_of::<RegionAccess>() as u32 + count,
                        ..Default::default()
                    },
                    region,
                    offset,
                    count,
                };
                stream
                    .write_all(reply.as_slice())
                    .map_err(Error::StreamWrite)?;
                stream.write_all(&data).map_err(Error::StreamWrite)?;
            }
            Command::RegionWrite => {
                let mut cmd = RegionAccess {
                    header,
                    ..Default::default()
                };
                stream
                    .read_exact(&mut cmd.as_mut_slice()[size_of::<Header>()..])
                    .map_err(Error::StreamRead)?;

                let (region, offset, count) = (cmd.region, cmd.offset, cmd.count);

                if region as usize >= self.regions.len() {
                    return Err(Error::InvalidInput);
                }

                let mut data = vec![0u8; count as usize];
                stream.read_exact(&mut data).map_err(Error::StreamRead)?;
                let result = backend.region_write(region, offset, &data);
                if session.phase == LocalIrqPhase::Active {
                    backend.local_irq_before_reply().map_err(|_|Error::LocalIrqTerminal("region write fence"))?;
                }
                result.map_err(Error::Backend)?;

                if header.no_reply() {
                    return Ok(());
                }

                let reply = RegionAccess {
                    header: Header {
                        message_id: cmd.header.message_id,
                        command: Command::RegionWrite as u16,
                        flags: HeaderFlags::Reply as u32,
                        message_size: size_of::<RegionAccess>() as u32,
                        ..Default::default()
                    },
                    region,
                    offset,
                    count,
                };
                stream
                    .write_all(reply.as_slice())
                    .map_err(Error::StreamWrite)?;
            }
            Command::DeviceReset => {
                let result=backend.reset();
                if session.phase == LocalIrqPhase::Active {
                    backend.local_irq_before_reply().map_err(|_|Error::LocalIrqTerminal("reset fence"))?;
                }
                result.map_err(Error::Backend)?;

                if header.no_reply() {
                    return Ok(());
                }

                let reply = Header {
                    message_id: header.message_id,
                    command: Command::DeviceReset as u16,
                    flags: HeaderFlags::Reply as u32,
                    message_size: size_of::<Header>() as u32,
                    ..Default::default()
                };
                stream
                    .write_all(reply.as_slice())
                    .map_err(Error::StreamWrite)?;
            }
        }

        Ok(())
    }

    /// Serve the request in the shared slot, as `handle_command` serves
    /// `VFIO_USER_REGION_READ` and `VFIO_USER_REGION_WRITE`. An error ends the session.
    fn serve_region_shmem(
        &self,
        backend: &mut dyn ServerBackend,
        slot: &mut bar_shmem::ServerSlot,
        phase: LocalIrqPhase,
    ) -> Result<(), Error> {
        let access = slot.request().map_err(Error::RegionShmem)?;
        if access.region as usize >= self.regions.len() {
            slot.reply(Err(EINVAL as u32));
            return Ok(());
        }
        let mut data = access.value.to_le_bytes();
        let bytes = &mut data[..access.len];
        let result = if access.write {
            backend.region_write(access.region, access.offset, bytes)
        } else {
            backend.region_read(access.region, access.offset, bytes)
        };
        if phase == LocalIrqPhase::Active {
            backend.local_irq_before_reply().map_err(|_|Error::LocalIrqTerminal("region fence"))?;
        }
        match result {
            Ok(()) => slot.reply(Ok(u64::from_le_bytes(data))),
            Err(e) => {
                error!("Error handling region access {access:x?}: {e}");
                slot.reply(Err(e.raw_os_error().unwrap_or(libc::EIO) as u32));
                if phase == LocalIrqPhase::Active {
                    return Err(Error::Backend(e));
                }
            }
        }
        Ok(())
    }

    pub fn run(&self, backend: &mut dyn ServerBackend) -> Result<(), Error> {
        self.run_inner(backend, IdlePollMode::Off)
    }

    /// Serve with an optional busy wait before each header receive. The normal receive
    /// still owns header bytes, file descriptors, replies, and message ordering.
    pub fn run_with_idle_poll(
        &self,
        backend: &mut dyn ServerBackend,
        mode: IdlePollMode,
    ) -> Result<(), Error> {
        self.run_inner(backend, mode)
    }

    fn run_inner(&self, backend: &mut dyn ServerBackend, mode: IdlePollMode) -> Result<(), Error> {
        let (mut stream, _) = self.listener.accept().map_err(Error::SocketAccept)?;
        self.client_max_msg_fds.store(default_max_msg_fds(), Ordering::Relaxed);
        self.client_sparse_mmap_fds.store(false, Ordering::Relaxed);
        let mut session=SessionContext::default();
        let result=(|| {
            loop {
                if session.terminal(){return Err(Error::LocalIrqTerminal("producer fault"));}
                if let Some(slot) = &mut session.region_shmem {
                    if slot.wait(&stream) {
                        self.serve_region_shmem(backend, slot, session.phase)?;
                        continue;
                    }
                } else {
                    idle_poll_header(&stream, mode).map_err(Error::StreamRead)?;
                }
                let received = receive_header(&mut stream)?;
                if let Some(slot) = &mut session.region_shmem {
                    slot.awake();
                }
                let Some((header, fds)) = received else {
                    if session.terminal(){return Err(Error::LocalIrqTerminal("producer fault"));}
                    info!("Connection closed");
                    break;
                };
                if let Err(e) = self.handle_command(backend, &mut stream, header, fds, &mut session) {
                    error!("Error handling command: {:?}: {e}", header.command);
                    if session.phase == LocalIrqPhase::Prepared
                        || session.phase == LocalIrqPhase::Active
                        || header.command == Command::LocalIrq as u16
                        || matches!(e,Error::LocalIrqTerminal(_))
                    {return Err(e);}
                    let reply = Header {
                        message_id: header.message_id,
                        command: header.command,
                        flags: HeaderFlags::Error as u32 | HeaderFlags::Reply as u32,
                        message_size: size_of::<Header>() as u32,
                        error: if matches!(e, Error::InvalidInput) {EINVAL as u32} else {0},
                    };
                    stream.write_all(reply.as_slice()).map_err(Error::StreamWrite)?;
                }
            }
            Ok(())
        })();
        if session.phase == LocalIrqPhase::Prepared || session.phase == LocalIrqPhase::Active {
            if let Some(p)=&session.producer {p.terminal();}
        }
        backend.local_irq_disconnected();
        result
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Some(path) = &self.path {
            if path.exists() {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_get_info_reset_flag_controls_client_resettable() {
        for (flags, expected) in [
            (VFIO_DEVICE_FLAGS_PCI | VFIO_DEVICE_FLAGS_RESET, true),
            (VFIO_DEVICE_FLAGS_PCI, false),
        ] {
            let (stream, mut peer) = UnixStream::pair().unwrap();
            let server = std::thread::spawn(move || {
                let mut request = DeviceGetInfo::default();
                peer.read_exact(request.as_mut_slice()).unwrap();
                assert_eq!(request.header.command, Command::DeviceGetInfo as u16);
                assert_eq!(request.header.message_size as usize, size_of::<DeviceGetInfo>());
                let reply = DeviceGetInfo {
                    header: Header {
                        message_id: request.header.message_id,
                        command: Command::DeviceGetInfo as u16,
                        flags: HeaderFlags::Reply as u32,
                        message_size: size_of::<DeviceGetInfo>() as u32,
                        ..Default::default()
                    },
                    argsz: size_of::<DeviceGetInfo>() as u32,
                    flags,
                    num_regions: 0,
                    num_irqs: 2,
                };
                peer.write_all(reply.as_slice()).unwrap();
            });
            let mut client = Client {
                stream,
                next_message_id: Wrapping(0),
                num_irqs: 0,
                resettable: !expected,
                regions: Vec::new(),
                local_irq_negotiated: false,
                region_shmem:None,
            };
            assert!(client.get_regions().unwrap().is_empty());
            assert_eq!(client.num_irqs, 2);
            assert_eq!(client.resettable(), expected, "advertised flags {flags:#x}");
            server.join().unwrap();
        }
    }

    #[test]
    fn idle_peek_preserves_fragmented_header_and_scm_rights() {
        let (sender, mut receiver) = UnixStream::pair().unwrap();
        // SAFETY: a new descriptor, checked and owned by `original`.
        let raw = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        assert!(raw >= 0);
        // SAFETY: `raw` was returned by eventfd above.
        let mut original = unsafe { File::from_raw_fd(raw) };
        let header = Header {
            message_id: 7,
            command: Command::DeviceReset as u16,
            message_size: size_of::<Header>() as u32,
            ..Default::default()
        };
        sender
            .send_with_fds(&[&header.as_slice()[..5]], &[original.as_raw_fd()])
            .unwrap();
        let tail = header.as_slice()[5..].to_vec();
        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(2));
            (&sender).write_all(&tail).unwrap();
        });

        idle_poll_header(&receiver, IdlePollMode::Spin).unwrap();
        let (received, mut fds) = receive_header(&mut receiver).unwrap().unwrap();
        writer.join().unwrap();
        assert_eq!(fds.len(), 1);
        assert_eq!(received.message_id, header.message_id);
        assert_eq!(received.command, header.command);
        fds[0].write_all(&37u64.to_ne_bytes()).unwrap();
        let mut value = [0u8; 8];
        original.read_exact(&mut value).unwrap();
        assert_eq!(u64::from_ne_bytes(value), 37);
    }

    #[test]
    fn receive_header_midframe_eof_closes_passed_fd() {
        let (sender, mut receiver) = UnixStream::pair().unwrap();
        let (passed, mut peer) = UnixStream::pair().unwrap();
        let header = Header {
            message_id: 8,
            command: Command::DeviceReset as u16,
            message_size: size_of::<Header>() as u32,
            ..Default::default()
        };
        sender
            .send_with_fds(&[&header.as_slice()[..5]], &[passed.as_raw_fd()])
            .unwrap();
        drop(passed);
        drop(sender);

        let err = receive_header(&mut receiver).unwrap_err();
        assert!(matches!(
            err,
            Error::StreamRead(e) if e.kind() == std::io::ErrorKind::UnexpectedEof
        ));
        peer.set_read_timeout(Some(Duration::from_millis(100))).unwrap();
        let mut byte = [0u8];
        assert_eq!(peer.read(&mut byte).unwrap(), 0);
    }

    #[test]
    fn idle_poll_hybrid_falls_back_and_spin_observes_eof() {
        let (sender, mut receiver) = UnixStream::pair().unwrap();
        idle_poll_header(&receiver, IdlePollMode::Hybrid(Duration::from_micros(100))).unwrap();
        drop(sender);
        idle_poll_header(&receiver, IdlePollMode::Spin).unwrap();
        assert!(receive_header(&mut receiver).unwrap().is_none());
    }

    mod capability {
        use super::*;

        /// Offsets in a capability list are relative to the region info
        /// structure.
        const FIRST_CAPABILITY: u32 = size_of::<vfio_region_info>() as u32;

        fn sparse_cap(next: u32, nr_areas: u32, areas: &[(u64, u64)]) -> Vec<u8> {
            let header = CapabilityHeader {
                id: VFIO_REGION_INFO_CAP_SPARSE_MMAP as u16,
                version: 1,
                next,
            };
            let sparse = SparseMmapHeader {
                nr_areas,
                reserved: 0,
            };

            let mut data = Vec::new();
            data.extend_from_slice(header.as_slice());
            data.extend_from_slice(sparse.as_slice());
            for (offset, size) in areas {
                data.extend_from_slice(offset.as_slice());
                data.extend_from_slice(size.as_slice());
            }
            data
        }

        fn area(offset: u64, size: u64) -> vfio_region_sparse_mmap_area {
            vfio_region_sparse_mmap_area { offset, size }
        }

        fn walk(
            cap_offset: u32,
            cap_data: &[u8],
        ) -> Result<Vec<vfio_region_sparse_mmap_area>, CapabilityError> {
            walk_caps(cap_offset, cap_data).map(|caps| caps.sparse_areas)
        }

        fn walk_caps(cap_offset: u32, cap_data: &[u8]) -> Result<RegionCaps, CapabilityError> {
            let region_info = vfio_region_info {
                argsz: (size_of::<vfio_region_info>() + cap_data.len()) as u32,
                flags: VFIO_REGION_INFO_FLAG_CAPS,
                cap_offset,
                size: 0x10_0000,
                ..Default::default()
            };
            Client::parse_region_caps(cap_data, &region_info)
        }

        #[test]
        fn absent_list_collects_none() {
            assert_eq!(walk(0, &[]).ok(), Some(vec![]));
        }

        #[test]
        fn unsupported_id_is_skipped() {
            let mut cap_data = sparse_cap(0, 1, &[(0x0, 0x1000)]);
            cap_data[0..2].copy_from_slice(&0xffffu16.to_ne_bytes());

            assert_eq!(walk(FIRST_CAPABILITY, &cap_data).ok(), Some(vec![]));
        }

        #[test]
        fn offset_inside_region_info_fails() {
            let cap_data = sparse_cap(0, 1, &[(0x0, 0x1000)]);

            assert!(matches!(
                walk(FIRST_CAPABILITY - 4, &cap_data),
                Err(CapabilityError::Outside { .. })
            ));
        }

        #[test]
        fn offset_past_list_fails() {
            let cap_data = sparse_cap(0, 1, &[(0x0, 0x1000)]);
            let past = FIRST_CAPABILITY + cap_data.len() as u32;

            assert!(matches!(
                walk(past, &cap_data),
                Err(CapabilityError::Truncated { .. })
            ));
        }

        #[test]
        fn next_pointing_at_itself_fails() {
            let cap_data = sparse_cap(FIRST_CAPABILITY, 1, &[(0x0, 0x1000)]);

            assert!(matches!(
                walk(FIRST_CAPABILITY, &cap_data),
                Err(CapabilityError::NotAdvancing(_))
            ));
        }

        mod sparse {
            use super::*;

            #[test]
            fn areas_keep_wire_order() {
                let cap_data = sparse_cap(0, 2, &[(0x0, 0x1000), (0x2000, 0x3000)]);

                assert_eq!(
                    walk(FIRST_CAPABILITY, &cap_data).ok(),
                    Some(vec![area(0x0, 0x1000), area(0x2000, 0x3000)])
                );
            }

            #[test]
            fn count_of_zero_collects_none() {
                let cap_data = sparse_cap(0, 0, &[]);

                assert_eq!(walk(FIRST_CAPABILITY, &cap_data).ok(), Some(vec![]));
            }

            #[test]
            fn count_beyond_list_fails() {
                let cap_data = sparse_cap(0, u32::MAX, &[(0x0, 0x1000)]);

                assert!(matches!(
                    walk(FIRST_CAPABILITY, &cap_data),
                    Err(CapabilityError::AreaCount { .. })
                ));
            }

            #[test]
            fn truncated_areas_fail() {
                let cap_data = sparse_cap(0, 2, &[(0x0, 0x1000)]);

                assert!(matches!(
                    walk(FIRST_CAPABILITY, &cap_data),
                    Err(CapabilityError::AreaCount { .. })
                ));
            }
        }

        mod sparse_fds {
            use super::*;

            /// "VFIO region info cap sparse mmap fds", byte by byte: nr_areas 0 (4),
            /// reserved 4 (4), then per area offset 0 (8), fd_offset 8 (8),
            /// size 16 (8), fd_index 24 (4), pad 28 (4).
            fn cap(next: u32, nr_areas: u32, areas: &[(u64, u64, u64, u32)]) -> Vec<u8> {
                let mut data = Vec::new();
                data.extend_from_slice(&0x8001u16.to_ne_bytes());
                data.extend_from_slice(&1u16.to_ne_bytes());
                data.extend_from_slice(&next.to_ne_bytes());
                data.extend_from_slice(&nr_areas.to_ne_bytes());
                data.extend_from_slice(&0u32.to_ne_bytes());
                for (offset, fd_offset, size, fd_index) in areas {
                    data.extend_from_slice(&offset.to_ne_bytes());
                    data.extend_from_slice(&fd_offset.to_ne_bytes());
                    data.extend_from_slice(&size.to_ne_bytes());
                    data.extend_from_slice(&fd_index.to_ne_bytes());
                    data.extend_from_slice(&0u32.to_ne_bytes());
                }
                data
            }

            #[test]
            fn areas_name_their_descriptor() {
                let areas = [(0x3000, 0, 0x2000, 1), (0x0, 0x8000, 0x1000, 0)];
                let caps = walk_caps(FIRST_CAPABILITY, &cap(0, 2, &areas)).unwrap();

                assert_eq!(caps.sparse_areas, [area(0x3000, 0x2000), area(0, 0x1000)]);
                assert_eq!(caps.area_fds, [(1, 0), (0, 0x8000)]);
                // Descriptor 1 has to come with the reply.
                let file = Arc::new(memory_file(1, 0));
                assert!(matches!(
                    caps.area_files(std::slice::from_ref(&file)),
                    Err(Error::InvalidReply(Command::DeviceGetRegionInfo, _))
                ));
                let files = caps.area_files(&[file.clone(), file]).unwrap();
                assert_eq!(files[0].start(), 0);
                assert_eq!(files[1].start(), 0x8000);
            }

            #[test]
            fn areas_the_specification_forbids_fail() {
                for (areas, why) in [
                    (vec![(0, 0, 0, 0)], "empty"),
                    (vec![(0xf_f000, 0, 0x2000, 0)], "outside the region"),
                    (vec![(u64::MAX, 0, 0x1000, 0)], "outside the region"),
                    (
                        vec![(0, 0, 0x2000, 0), (0x1000, 0, 0x1000, 1)],
                        "overlaps another area",
                    ),
                ] {
                    let cap_data = cap(0, areas.len() as u32, &areas);
                    assert!(
                        matches!(
                            walk(FIRST_CAPABILITY, &cap_data),
                            Err(CapabilityError::Area { reason, .. }) if reason == why
                        ),
                        "{why}: {areas:?}"
                    );
                }
            }

            #[test]
            fn count_that_does_not_fit_fails() {
                assert!(matches!(
                    walk(FIRST_CAPABILITY, &cap(0, 2, &[(0, 0, 0x1000, 0)])),
                    Err(CapabilityError::AreaCount { .. })
                ));
                assert!(matches!(
                    walk(FIRST_CAPABILITY, &cap(0, 0, &[])),
                    Err(CapabilityError::NoAreas)
                ));
            }

            #[test]
            fn both_kinds_in_one_region_fail() {
                let fds = |next| cap(next, 1, &[(0, 0, 0x1000, 0)]);
                let plain = |next| sparse_cap(next, 1, &[(0x2000, 0x1000)]);
                let second = |first: Vec<u8>| FIRST_CAPABILITY + first.len() as u32;

                for list in [
                    [fds(second(fds(0))), plain(0)].concat(),
                    [plain(second(plain(0))), fds(0)].concat(),
                ] {
                    assert!(matches!(
                        walk(FIRST_CAPABILITY, &list),
                        Err(CapabilityError::BothSparse)
                    ));
                }
            }
        }
    }

    /// The views of a region reach the client with the region's file; what would give one
    /// byte two sources, or lies outside either region, is refused by the server.
    #[test]
    fn views_reach_the_client_with_their_file() {
        use std::os::unix::fs::FileExt;
        let path = std::env::temp_dir().join(format!("vfio-user-views-{}.sock", std::process::id()));
        let mut regions = vec![region(0, 0x10_0000), region(1, 0)];
        regions[0].sparse_areas.push(SparseArea {
            area: vfio_region_sparse_mmap_area {
                offset: 0x1000,
                size: 0x1000,
            },
            fd: None,
        });
        let mut server = Server::new(&path, false, Vec::new(), regions).unwrap();
        // SAFETY: a valid name; the new descriptor is owned by the File alone.
        let file = unsafe { File::from_raw_fd(libc::memfd_create(c"views".as_ptr(), 0)) };
        file.write_all_at(&[0x5a; 0x1000], 0).unwrap();
        let view = |target, offset, size, source| RegionView {
            target,
            offset,
            size,
            source,
            ..Default::default()
        };
        let fd = file.as_raw_fd();
        for bad in [
            view(0, 0x8000, 0, 0),
            view(0, 0x8000, 0x1000, 4),
            view(0, 0x8000, 4, u64::MAX),
            view(0, 0xf_f004, 0x1000, 0),
            view(0, u64::MAX, 4, 0),
            view(1, 0, 4, 0),
            view(2, 0, 4, 0),
            view(0, 0x1ffc, 8, 0),
        ] {
            let r = server.add_views(fd, 0x1000, vec![bad]);
            assert!(matches!(r, Err(Error::InvalidInput)), "{bad:?}");
        }
        let twice = vec![view(0, 0x9000, 0x1000, 0), view(0, 0x9400, 4, 0x80)];
        assert!(server.add_views(fd, 0x1000, twice).is_err());
        let views = vec![view(0, 0x8000, 0x1000, 0), view(0, 0x9400, 4, 0x80)];
        assert_eq!(server.add_views(fd, 0x1000, views.clone()).unwrap(), 2);
        let again = server.add_views(fd, 0x1000, vec![view(0, 0x9400, 4, 0x84)]);
        assert!(again.is_err(), "taken by another region's view");

        let thread = std::thread::spawn(move || server.run(&mut NullBackend));
        let client = Client::new(&path).unwrap();
        assert!(client.region(0).unwrap().views.is_empty());
        let r = client.region(2).unwrap();
        assert_eq!(r.views, views);
        assert_eq!((r.size, r.sparse_areas.len()), (0x1000, 1));
        assert_eq!(r.flags & VFIO_REGION_INFO_FLAG_WRITE, 0);
        let mut first = [0u8; 1];
        let received = r.file_offset.as_ref().unwrap();
        assert_eq!(received.start(), 0);
        received.file().read_exact_at(&mut first, 0).unwrap();
        assert_eq!(first, [0x5a]);
        assert!(client.regions().iter().map(|r| r.index).eq(0..3));
        client.shutdown().unwrap();
        thread.join().unwrap().unwrap();
    }

    /// One Sub-Region IO FD info entry, byte by byte as vfio-user.rst, "Sub-Region
    /// IO FD info format (ioeventfd)" and "(ioregionfd)" lay it out: offset 0 (8),
    /// size 8 (8), fd_index 16 (4), type 20 (4), flags 24 (4), padding 28 (4),
    /// datamatch or user_data 32 (8).
    #[allow(clippy::too_many_arguments)]
    fn spec_entry(
        offset: u64,
        size: u64,
        fd_index: u32,
        type_: u32,
        flags: u32,
        padding: u32,
        last: u64,
    ) -> Vec<u8> {
        let mut e = vec![0u8; 40];
        e[0..8].copy_from_slice(&offset.to_ne_bytes());
        e[8..16].copy_from_slice(&size.to_ne_bytes());
        e[16..20].copy_from_slice(&fd_index.to_ne_bytes());
        e[20..24].copy_from_slice(&type_.to_ne_bytes());
        e[24..28].copy_from_slice(&flags.to_ne_bytes());
        e[28..32].copy_from_slice(&padding.to_ne_bytes());
        e[32..40].copy_from_slice(&last.to_ne_bytes());
        e
    }

    /// libvfio-user's ioeventfd entry (include/vfio-user.h:178-187 at
    /// 803924493a7c): gpa_offset 0, size 8, fd_index 16, type 20, flags 24,
    /// shadow_mem_fd_index 28, shadow_offset 32, datamatch 40; 48 bytes.
    fn libvfio_user_entry(offset: u64, size: u64, flags: u32, datamatch: u64) -> Vec<u8> {
        let mut e = vec![0u8; 48];
        e[0..8].copy_from_slice(&offset.to_ne_bytes());
        e[8..16].copy_from_slice(&size.to_ne_bytes());
        e[24..28].copy_from_slice(&flags.to_ne_bytes());
        e[40..48].copy_from_slice(&datamatch.to_ne_bytes());
        e
    }

    /// A reply payload per vfio-user.rst, "VFIO_USER_DEVICE_GET_REGION_IO_FDS",
    /// "Reply": argsz 0 (4), flags 4 (4), index 8 (4), count 12 (4), sub-regions
    /// from 16.
    fn spec_reply(argsz: u32, flags: u32, index: u32, count: u32, entries: &[Vec<u8>]) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&argsz.to_ne_bytes());
        p.extend_from_slice(&flags.to_ne_bytes());
        p.extend_from_slice(&index.to_ne_bytes());
        p.extend_from_slice(&count.to_ne_bytes());
        for e in entries {
            p.extend_from_slice(e);
        }
        p
    }

    #[test]
    fn test_parse_region_io_fds_reply_spec_layout() {
        let entries = [
            spec_entry(0x90, 4, 0, 0, IOEVENTFD_FLAG_DATAMATCH, 0, 0x1234_5678),
            // The padding at 28 is not read.
            spec_entry(0x1000, 8, 1, 1, 0, 0xffff_ffff, 0xdead_beef_0000_0001),
        ];
        let payload = spec_reply(16 + 2 * 40, 0, 3, 2, &entries);
        let reply = parse_region_io_fds_reply(REGION_IO_FDS_FIRST_ARGSZ, 3, &payload).unwrap();
        assert_eq!(
            reply,
            RegionIoFdsReply::Complete {
                sub_regions: vec![
                    SubRegionIoFd::IoEventFd {
                        offset: 0x90,
                        size: 4,
                        fd_index: 0,
                        flags: IOEVENTFD_FLAG_DATAMATCH,
                        datamatch: 0x1234_5678,
                    },
                    SubRegionIoFd::IoRegionFd {
                        offset: 0x1000,
                        size: 8,
                        fd_index: 1,
                        flags: 0,
                        user_data: 0xdead_beef_0000_0001,
                    },
                ],
            }
        );
    }

    #[test]
    fn test_parse_region_io_fds_reply_refuses_libvfio_user_layout() {
        // What libvfio-user sends for two ioeventfds with datamatch: 48-byte
        // entries, datamatch at 40. Read by the specification, offset 32 would
        // give shadow_offset (0) as the datamatch; the reply is refused instead.
        let entries = [
            libvfio_user_entry(0x10, 4, IOEVENTFD_FLAG_DATAMATCH, 7),
            libvfio_user_entry(0x20, 8, IOEVENTFD_FLAG_DATAMATCH, 9),
        ];
        let payload = spec_reply(16 + 2 * 48, 0, 0, 2, &entries);
        assert!(matches!(
            parse_region_io_fds_reply(REGION_IO_FDS_FIRST_ARGSZ, 0, &payload),
            Err(Error::InvalidReply(
                Command::GetRegionIoFds,
                "argsz is not 16 + count * 40"
            ))
        ));
        // One entry alone, too.
        let payload = spec_reply(16 + 48, 0, 0, 1, &entries[..1]);
        assert!(matches!(
            parse_region_io_fds_reply(REGION_IO_FDS_FIRST_ARGSZ, 0, &payload),
            Err(Error::InvalidReply(..))
        ));
        // libvfio-user's shadow ioeventfd type 2 in a 40-byte entry.
        let payload = spec_reply(56, 0, 0, 1, &[spec_entry(0, 4, 0, 2, 0, 1, 0)]);
        assert!(matches!(
            parse_region_io_fds_reply(REGION_IO_FDS_FIRST_ARGSZ, 0, &payload),
            Err(Error::InvalidReply(
                Command::GetRegionIoFds,
                "sub-region type is neither ioeventfd nor ioregionfd"
            ))
        ));
    }

    #[test]
    fn test_parse_region_io_fds_reply_empty_and_truncated() {
        let payload = spec_reply(16, 0, 2, 0, &[]);
        assert_eq!(
            parse_region_io_fds_reply(REGION_IO_FDS_FIRST_ARGSZ, 2, &payload).unwrap(),
            RegionIoFdsReply::Complete {
                sub_regions: Vec::new()
            }
        );
        // "Message sizes": argsz above the request's maximum, payload left out.
        let payload = spec_reply(16 + 20 * 40, 0, 2, 20, &[]);
        assert_eq!(
            parse_region_io_fds_reply(REGION_IO_FDS_FIRST_ARGSZ, 2, &payload).unwrap(),
            RegionIoFdsReply::Truncated { argsz: 816 }
        );
    }

    #[test]
    fn test_parse_region_io_fds_reply_rejects_malformed() {
        let e = spec_entry(0, 4, 0, 0, 0, 0, 0);
        let mut long = spec_reply(56, 0, 0, 1, std::slice::from_ref(&e));
        long.extend_from_slice(&[0; 8]);
        let mut long_truncated = spec_reply(1000, 0, 0, 24, &[]);
        long_truncated.extend_from_slice(&e);
        let cases: Vec<(Vec<u8>, &str)> = vec![
            (vec![0; 15], "short"),
            (spec_reply(56, 1, 0, 1, std::slice::from_ref(&e)), "flags"),
            (spec_reply(56, 0, 1, 1, std::slice::from_ref(&e)), "index"),
            (spec_reply(8, 0, 0, 0, &[]), "argsz below 16"),
            (
                spec_reply(56, 0, 0, 0, std::slice::from_ref(&e)),
                "count 0 with an entry",
            ),
            (
                spec_reply(56, 0, 0, 2, std::slice::from_ref(&e)),
                "count 2 with one entry",
            ),
            (
                spec_reply(96, 0, 0, 2, std::slice::from_ref(&e)),
                "payload shorter than argsz",
            ),
            (long, "payload longer than argsz"),
            (long_truncated, "truncated reply with entries"),
        ];
        for (payload, what) in cases {
            assert!(
                matches!(
                    parse_region_io_fds_reply(REGION_IO_FDS_FIRST_ARGSZ, 0, &payload),
                    Err(Error::InvalidReply(Command::GetRegionIoFds, _))
                ),
                "{what}"
            );
        }
    }

    fn eventfd() -> OwnedFd {
        // SAFETY: plain syscall; the result is checked before use
        let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC) };
        assert!(fd >= 0);
        // SAFETY: a new descriptor owned by nobody else
        unsafe { OwnedFd::from_raw_fd(fd) }
    }

    #[test]
    fn test_encode_region_io_fds_reply() {
        let a = IoEventFdSubRegion {
            offset: 0x90,
            size: 4,
            flags: IOEVENTFD_FLAG_DATAMATCH,
            datamatch: 0x2a,
            fd: Arc::new(eventfd()),
        };
        let b = IoEventFdSubRegion {
            offset: 0x94,
            size: 0,
            flags: 0,
            datamatch: 0,
            fd: Arc::new(eventfd()),
        };
        let payload = encode_region_io_fds_reply(5, &[], &[(&a, 0), (&b, 1)], true);
        assert_eq!(
            payload,
            spec_reply(
                96,
                0,
                5,
                2,
                &[
                    spec_entry(0x90, 4, 0, 0, IOEVENTFD_FLAG_DATAMATCH, 0, 0x2a),
                    spec_entry(0x94, 0, 1, 0, 0, 0, 0),
                ]
            )
        );
        // Truncated: the fixed part with the argsz needed, and the count.
        assert_eq!(
            encode_region_io_fds_reply(5, &[], &[(&a, 0), (&b, 1)], false),
            spec_reply(96, 0, 5, 2, &[])
        );
    }

    struct NullBackend;

    impl ServerBackend for NullBackend {
        fn region_read(&mut self, _: u32, _: u64, _: &mut [u8]) -> Result<(), std::io::Error> {
            Ok(())
        }
        fn region_write(&mut self, _: u32, _: u64, _: &[u8]) -> Result<(), std::io::Error> {
            Ok(())
        }
        fn dma_map(
            &mut self,
            _: DmaMapFlags,
            _: u64,
            _: u64,
            _: u64,
            _: Option<File>,
        ) -> Result<(), std::io::Error> {
            Ok(())
        }
        fn dma_unmap(&mut self, _: DmaUnmapFlags, _: u64, _: u64) -> Result<(), std::io::Error> {
            Ok(())
        }
        fn reset(&mut self) -> Result<(), std::io::Error> {
            Ok(())
        }
        fn set_irqs(
            &mut self,
            _: u32,
            _: u32,
            _: u32,
            _: u32,
            _: Vec<File>,
        ) -> Result<(), std::io::Error> {
            Ok(())
        }
    }

    struct LocalBackend {
        producer: Option<local_irq::QueueProducer>,
        metadata: Option<local_irq::Metadata>,
        active: bool,
        just_committed: bool,
        fail_write: bool,
        disconnects: Arc<std::sync::atomic::AtomicU32>,
        writes: Arc<std::sync::atomic::AtomicU32>,
    }

    impl LocalBackend {
        fn new(fail_write: bool, disconnects: Arc<std::sync::atomic::AtomicU32>) -> Self {
            Self { producer:None,metadata:None,active:false,just_committed:false,fail_write,disconnects,
                writes:Arc::new(AtomicU32::new(0)) }
        }
    }

    impl ServerBackend for LocalBackend {
        fn local_irq_offer(&self)->bool {true}
        fn local_irq_prepare(&mut self)->Result<local_irq::PreparedServer,std::io::Error>{
            let metadata=local_irq::Metadata::fresh(0,0xb81000,0xb82000,[0;8],1000,true)?;
            let producer=local_irq::QueueProducer::create(&metadata)
                .map_err(std::io::Error::other)?;
            self.producer=Some(producer.clone());self.metadata=Some(metadata.clone());
            Ok(local_irq::PreparedServer{metadata,producer})
        }
        fn local_irq_commit(&mut self,token:u64,epoch:u64,_ticket:u64)->Result<(),std::io::Error>{
            let m=self.metadata.as_ref().unwrap();
            if token!=m.token || epoch!=m.epoch {return Err(std::io::ErrorKind::InvalidInput.into());}
            self.active=true;self.just_committed=true;Ok(())
        }
        fn local_irq_abort(&mut self,token:u64)->Result<(),std::io::Error>{
            if self.metadata.as_ref().is_none_or(|m|m.token!=token){return Err(std::io::ErrorKind::InvalidInput.into());}
            self.producer=None;self.metadata=None;Ok(())
        }
        fn local_irq_disconnected(&mut self){
            self.disconnects.fetch_add(1,Ordering::Relaxed);
            self.producer=None;self.metadata=None;self.active=false;
        }
        fn local_irq_before_reply(&mut self)->Result<(),std::io::Error>{
            if self.just_committed {self.just_committed=false;return Ok(());}
            if self.active {self.producer.as_ref().unwrap().reserve()
                .and_then(|r|r.publish(local_irq::RecordKind::Hints([7;8])))
                .map_err(std::io::Error::other)?;}
            Ok(())
        }
        fn region_read(&mut self,_:u32,_:u64,data:&mut[u8])->Result<(),std::io::Error>{data.fill(0x5a);Ok(())}
        fn region_write(&mut self,_:u32,_:u64,_:&[u8])->Result<(),std::io::Error>{
            self.writes.fetch_add(1,Ordering::Relaxed);
            if self.fail_write {Err(std::io::ErrorKind::Other.into())}else{Ok(())}
        }
        fn dma_map(&mut self,_:DmaMapFlags,_:u64,_:u64,_:u64,_:Option<File>)->Result<(),std::io::Error>{Ok(())}
        fn dma_unmap(&mut self,_:DmaUnmapFlags,_:u64,_:u64)->Result<(),std::io::Error>{Ok(())}
        fn reset(&mut self)->Result<(),std::io::Error>{Ok(())}
        fn set_irqs(&mut self,_:u32,_:u32,_:u32,_:u32,_:Vec<File>)->Result<(),std::io::Error>{Ok(())}
    }

    fn local_test_path(tag:&str)->PathBuf {
        std::env::temp_dir().join(format!("vfio-local-irq-{tag}-{}-{}.sock",
            std::process::id(),std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()))
    }

    #[test]
    fn local_irq_version_prepare_two_fds_commit_and_reply_fence(){
        let path=local_test_path("complete");
        let server=Server::new(&path,false,Vec::new(),vec![region(0,4096)]).unwrap();
        let disconnects=Arc::new(AtomicU32::new(0));let seen=disconnects.clone();
        let worker=std::thread::spawn(move||server.run(&mut LocalBackend::new(false,seen)));
        let mut client=Client::new_with_options(&path,ClientOptions{local_irq_required:true,..Default::default()}).unwrap();
        assert!(client.local_irq_negotiated());
        let prepared=client.local_irq_prepare().unwrap();
        assert_eq!(prepared.metadata.initial_ticket,0);
        let mut consumer=local_irq::QueueConsumer::map(&prepared).unwrap();
        client.local_irq_commit(prepared.metadata.token,prepared.metadata.epoch,0).unwrap();
        let mut data=[0;4];client.region_read(0,0,&mut data).unwrap();
        assert_eq!(data,[0x5a;4]);
        let ticket=consumer.published_tail().unwrap();
        assert_eq!(ticket,1,"backend fence publishes before RPC reply");
        assert_eq!(consumer.drain_through(ticket).unwrap()[0].kind,
            local_irq::RecordKind::Hints([7;8]));
        drop(client);let outcome=worker.join().unwrap();assert!(outcome.is_ok(),"{outcome:?}");
        assert_eq!(disconnects.load(Ordering::Relaxed),1);
    }

    #[test]
    fn local_irq_default_is_generic_and_required_refuses_unsupported_peer(){
        let path=local_test_path("generic");
        let server=Server::new(&path,false,Vec::new(),vec![region(0,4096)]).unwrap();
        let worker=std::thread::spawn(move||server.run(&mut NullBackend));
        assert!(matches!(Client::new_with_options(&path,ClientOptions{local_irq_required:true,..Default::default()}),
            Err(Error::UnsupportedFeature)));
        assert!(worker.join().unwrap().is_ok());

        let path=local_test_path("optout");
        let server=Server::new(&path,false,Vec::new(),vec![region(0,4096)]).unwrap();
        let worker=std::thread::spawn(move||server.run(&mut LocalBackend::new(false,Arc::new(AtomicU32::new(0)))));
        let client=Client::new(&path).unwrap();
        assert!(!client.local_irq_negotiated());
        assert!(!client.region_shmem());
        drop(client);assert!(worker.join().unwrap().is_ok());
    }

    #[test]
    fn local_irq_backend_error_after_grant_closes_connection(){
        let path=local_test_path("error");
        let server=Server::new(&path,false,Vec::new(),vec![region(0,4096)]).unwrap();
        let disconnects=Arc::new(AtomicU32::new(0));let seen=disconnects.clone();
        let worker=std::thread::spawn(move||server.run(&mut LocalBackend::new(true,seen)));
        let mut client=Client::new_with_options(&path,ClientOptions{local_irq_required:true,..Default::default()}).unwrap();
        let prepared=client.local_irq_prepare().unwrap();
        client.local_irq_commit(prepared.metadata.token,prepared.metadata.epoch,0).unwrap();
        assert!(client.region_write(0,0,&[1]).is_err());
        assert!(worker.join().unwrap().is_err());
        assert_eq!(disconnects.load(Ordering::Relaxed),1);
    }

    #[test]
    fn local_irq_prepare_rejects_missing_fd_and_private_error_reply(){
        for error in [false,true] {
            let (stream,mut peer)=UnixStream::pair().unwrap();
            let server=std::thread::spawn(move||{
                let mut request=[0u8;48];peer.read_exact(&mut request).unwrap();
                assert_eq!(&request[16..20],b"LIRQ");
                assert_eq!(u16::from_le_bytes(request[22..24].try_into().unwrap()),1);
                let message_id=u16::from_ne_bytes(request[0..2].try_into().unwrap());
                let reply=Header{message_id,command:Command::LocalIrq as u16,
                    message_size:if error {16}else{144},
                    flags:HeaderFlags::Reply as u32 | if error {HeaderFlags::Error as u32}else{0},
                    error:if error {EINVAL as u32}else{0}};
                if error {peer.write_all(reply.as_slice()).unwrap();}
                else {
                    let mut buf=Vec::from(reply.as_slice());buf.extend_from_slice(&[0;128]);
                    let fd=eventfd();
                    peer.send_with_fds(&[buf.as_slice()],&[fd.as_raw_fd()]).unwrap();
                }
            });
            let mut client=Client{stream,next_message_id:Wrapping(0),num_irqs:0,
                resettable:false,regions:Vec::new(),local_irq_negotiated:true,
                region_shmem:None};
            let result=client.local_irq_prepare();
            if error {assert!(matches!(result,Err(Error::ErrorReply{command:Command::LocalIrq,errno}) if errno==EINVAL as u32));}
            else {assert!(matches!(result,Err(Error::InvalidReply(Command::LocalIrq,"prepare size or FD count"))));}
            server.join().unwrap();
        }
    }

    fn region(index: u32, size: u64) -> ServerRegion {
        ServerRegion {
            region_info: vfio_region_info {
                argsz: size_of::<vfio_region_info>() as u32,
                flags: VFIO_REGION_INFO_FLAG_READ | VFIO_REGION_INFO_FLAG_WRITE,
                index,
                size,
                ..Default::default()
            },
            sparse_areas: Vec::new(),
            mmap_fd: None,
        }
    }

    #[test]
    fn test_region_io_fds_round_trip() {
        let path =
            std::env::temp_dir().join(format!("vfio-user-io-fds-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut server = Server::new(
            &path,
            false,
            Vec::new(),
            vec![region(0, 0x1000), region(1, 0)],
        )
        .unwrap();

        // Out of bounds and unknown flags are refused.
        for (offset, size, flags) in [(0xffc, 8, 0), (0x1000, 0, 0), (0, 4, 1 << 2)] {
            let r = server.add_ioeventfd(
                0,
                IoEventFdSubRegion {
                    offset,
                    size,
                    flags,
                    datamatch: 0,
                    fd: Arc::new(eventfd()),
                },
            );
            assert!(matches!(r, Err(Error::InvalidInput)));
        }

        // 20 sub-regions on one eventfd (more than the client's first argsz
        // holds), then one on a second eventfd, which the client's max_msg_fds
        // (CLIENT_MAX_MSG_FDS) admits.
        let shared = Arc::new(eventfd());
        let observer = File::from(shared.try_clone().unwrap());
        for i in 0..20u64 {
            server
                .add_ioeventfd(
                    0,
                    IoEventFdSubRegion {
                        offset: 0x80 + 4 * i,
                        size: 4,
                        flags: IOEVENTFD_FLAG_DATAMATCH,
                        datamatch: 0x100 + i,
                        fd: shared.clone(),
                    },
                )
                .unwrap();
        }
        server
            .add_ioeventfd(
                0,
                IoEventFdSubRegion {
                    offset: 0x200,
                    size: 0,
                    flags: 0,
                    datamatch: 0,
                    fd: Arc::new(eventfd()),
                },
            )
            .unwrap();

        let thread = std::thread::spawn(move || server.run(&mut NullBackend));
        let mut client = Client::new(&path).unwrap();

        let r = client.get_region_io_fds(0).unwrap();
        assert_eq!(r.index, 0);
        assert_eq!(r.sub_regions.len(), 21);
        assert_eq!(r.fds.len(), 2);
        assert_eq!(
            r.sub_regions[20],
            SubRegionIoFd::IoEventFd {
                offset: 0x200,
                size: 0,
                fd_index: 1,
                flags: 0,
                datamatch: 0,
            }
        );
        for (i, s) in r.sub_regions[..20].iter().enumerate() {
            assert_eq!(
                *s,
                SubRegionIoFd::IoEventFd {
                    offset: 0x80 + 4 * i as u64,
                    size: 4,
                    fd_index: 0,
                    flags: IOEVENTFD_FLAG_DATAMATCH,
                    datamatch: 0x100 + i as u64,
                }
            );
        }
        // The received descriptor is the server's eventfd.
        (&r.fds[0]).write_all(&3u64.to_ne_bytes()).unwrap();
        let mut value = [0u8; 8];
        (&observer).read_exact(&mut value).unwrap();
        assert_eq!(u64::from_ne_bytes(value), 3);

        // No sub-regions: count 0, no descriptors.
        let r = client.get_region_io_fds(1).unwrap();
        assert!(r.sub_regions.is_empty() && r.fds.is_empty());

        // A refused request leaves the connection usable.
        assert!(matches!(
            client.get_region_io_fds(7),
            Err(Error::ErrorReply { command: Command::GetRegionIoFds, errno }) if errno == EINVAL as u32
        ));
        assert_eq!(client.get_region_io_fds(0).unwrap().sub_regions.len(), 21);

        client.shutdown().unwrap();
        thread.join().unwrap().unwrap();
    }

    /// ioregionfds: in the specification's layout, first in the reply, and with nothing else
    /// in their range.
    #[test]
    fn test_ioregionfds_are_offered_before_ioeventfds() {
        let path =
            std::env::temp_dir().join(format!("vfio-user-io-regions-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut server =
            Server::new(&path, false, Vec::new(), vec![region(0, 0x4000), region(1, 0)]).unwrap();
        let ioregion = |offset, size, posted_writes| IoRegionFdSubRegion {
            offset,
            size,
            posted_writes,
            fd: Arc::new(eventfd()),
        };
        server.add_ioeventfd(0, datamatch_sub_region(0x90, 4, 7)).unwrap();
        for (index, offset, size) in [
            (0, 0, 0x1000),           // the ioeventfd is in it
            (0, 0x1000, 0),           // empty
            (0, 0x3000, 0x2000),      // past the end
            (0, u64::MAX, 2),         // wraps
            (1, 0, 0x1000),           // a region without bytes
            (9, 0, 0x1000),           // no region
        ] {
            let r = server.add_ioregionfd(index, ioregion(offset, size, false));
            assert!(matches!(r, Err(Error::InvalidInput)), "{index} {offset:#x} {size:#x}");
        }
        server.add_ioregionfd(0, ioregion(0x1000, 0x1000, false)).unwrap();
        server.add_ioregionfd(0, ioregion(0x2000, 0x2000, true)).unwrap();
        let r = server.add_ioregionfd(0, ioregion(0x1000, 0x1000, true));
        assert!(matches!(r, Err(Error::InvalidInput)), "twice");
        let r = server.add_ioeventfd(0, datamatch_sub_region(0x1ffc, 4, 7));
        assert!(matches!(r, Err(Error::InvalidInput)), "an ioeventfd in the range");

        let thread = std::thread::spawn(move || server.run(&mut NullBackend));
        let mut client = Client::new(&path).unwrap();
        let r = client.get_region_io_fds(0).unwrap();
        assert_eq!(r.fds.len(), 3);
        let entry = |offset, size, fd_index, flags| SubRegionIoFd::IoRegionFd {
            offset,
            size,
            fd_index,
            flags,
            user_data: 0,
        };
        assert_eq!(
            r.sub_regions,
            [
                entry(0x1000, 0x1000, 0, 0),
                entry(0x2000, 0x2000, 1, KVM_IOREGION_POSTED_WRITES),
                SubRegionIoFd::IoEventFd {
                    offset: 0x90,
                    size: 4,
                    fd_index: 2,
                    flags: IOEVENTFD_FLAG_DATAMATCH,
                    datamatch: 7,
                },
            ]
        );
        client.shutdown().unwrap();
        thread.join().unwrap().unwrap();
    }

    fn datamatch_sub_region(offset: u64, size: u64, datamatch: u64) -> IoEventFdSubRegion {
        IoEventFdSubRegion {
            offset,
            size,
            flags: IOEVENTFD_FLAG_DATAMATCH,
            datamatch,
            fd: Arc::new(eventfd()),
        }
    }

    /// Several sub-regions at one offset, told apart by datamatch (a token pool
    /// on one doorbell register): what KVM_IOEVENTFD would refuse as a duplicate
    /// is refused when declared, the rest is accepted.
    #[test]
    fn test_add_ioeventfd_datamatch_at_one_offset() {
        let path =
            std::env::temp_dir().join(format!("vfio-user-io-fds-dm-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut server = Server::new(&path, false, Vec::new(), vec![region(0, 0x1000)]).unwrap();
        for token in 0..4u64 {
            server
                .add_ioeventfd(0, datamatch_sub_region(0x90, 4, 0xca70_0000 + token))
                .unwrap();
        }
        // The same datamatch again, a wildcard or an any-size entry at the same
        // offset: KVM would answer EEXIST.
        let refused = [
            datamatch_sub_region(0x90, 4, 0xca70_0002),
            IoEventFdSubRegion {
                offset: 0x90,
                size: 4,
                flags: 0,
                datamatch: 0,
                fd: Arc::new(eventfd()),
            },
            IoEventFdSubRegion {
                offset: 0x90,
                size: 0,
                flags: 0,
                datamatch: 0,
                fd: Arc::new(eventfd()),
            },
            // DATAMATCH needs an access width, and the value must fit it.
            datamatch_sub_region(0x100, 0, 1),
            datamatch_sub_region(0x100, 3, 1),
            datamatch_sub_region(0x100, 2, 0x1_0000),
            datamatch_sub_region(0x100, 4, 0x1_0000_0000),
        ];
        for s in refused {
            assert!(matches!(
                server.add_ioeventfd(0, s),
                Err(Error::InvalidInput)
            ));
        }
        // Another width at the same offset, or the same value at another offset,
        // is a different ioeventfd for KVM.
        server
            .add_ioeventfd(0, datamatch_sub_region(0x90, 8, 0xca70_0000))
            .unwrap();
        server
            .add_ioeventfd(0, datamatch_sub_region(0x94, 4, 0xca70_0000))
            .unwrap();
        assert_eq!(server.io_fds.len(), 6);
        let _ = std::fs::remove_file(&path);
    }

    /// A memory file of `pages` pages, each filled with `fill` plus its number.
    fn memory_file(pages: u8, fill: u8) -> File {
        // SAFETY: plain syscall; the result is checked before use
        let fd = unsafe { libc::memfd_create(c"vfio-user-test".as_ptr(), libc::MFD_CLOEXEC) };
        assert!(fd >= 0);
        // SAFETY: a new descriptor owned by nobody else
        let mut file = unsafe { File::from_raw_fd(fd) };
        for page in 0..pages {
            file.write_all(&[fill + page; 0x1000]).unwrap();
        }
        file
    }

    fn sparse(offset: u64, size: u64, fd: Option<SparseAreaFd>) -> SparseArea {
        SparseArea {
            area: vfio_region_sparse_mmap_area { offset, size },
            fd,
        }
    }

    /// A region of 8 pages with page 1 in the region's own file and pages 4 and 6
    /// in a second one, at that file's pages 0 and 2.
    fn two_file_region(own: &File, other: &File) -> ServerRegion {
        let mut r = region(0, 0x8000);
        r.region_info.flags |= VFIO_REGION_INFO_FLAG_MMAP;
        r.mmap_fd = Some(own.as_raw_fd());
        let at = |offset| {
            Some(SparseAreaFd {
                fd: other.as_raw_fd(),
                offset,
            })
        };
        r.sparse_areas = vec![
            sparse(0x4000, 0x1000, at(0)),
            sparse(0x1000, 0x1000, None),
            sparse(0x6000, 0x1000, at(0x2000)),
        ];
        r
    }

    /// The client learns every area with its file and offset, whether the server
    /// sent one file or two.
    #[test]
    fn test_sparse_mmap_fds_round_trip() {
        use std::os::unix::fs::FileExt;

        let path =
            std::env::temp_dir().join(format!("vfio-user-sparse-fds-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let (own, other) = (memory_file(8, 0x10), memory_file(3, 0x40));
        let mut plain = region(1, 0x8000);
        plain.region_info.flags |= VFIO_REGION_INFO_FLAG_MMAP;
        plain.mmap_fd = Some(own.as_raw_fd());
        plain.sparse_areas = vec![sparse(0x5000, 0x1000, None)];
        let server = Server::new(
            &path,
            false,
            Vec::new(),
            vec![two_file_region(&own, &other), plain],
        )
        .unwrap();
        let thread = std::thread::spawn(move || server.run(&mut NullBackend));

        let client = Client::new(&path).unwrap();
        for (region, areas) in [
            (0, vec![(0x4000, 0x40u8), (0x1000, 0x11), (0x6000, 0x42)]),
            (1, vec![(0x5000, 0x15)]),
        ] {
            let region = client.region(region).unwrap();
            assert_ne!(region.flags & VFIO_REGION_INFO_FLAG_MMAP, 0);
            assert_eq!(region.sparse_areas.len(), areas.len());
            assert_eq!(
                region.file_offset.is_none(),
                region.index == 0,
                "one file cannot stand for a region with two"
            );
            for (i, (offset, fill)) in areas.into_iter().enumerate() {
                assert_eq!(region.sparse_areas[i].offset, offset);
                let file = region.sparse_area_file(i).unwrap();
                let mut byte = [0u8];
                file.file().read_exact_at(&mut byte, file.start()).unwrap();
                assert_eq!(byte[0], fill, "area at {offset:#x}");
            }
            assert!(region.sparse_area_file(3).is_none());
        }
        client.shutdown().unwrap();
        thread.join().unwrap().unwrap();
    }

    /// A client without the capability, or one that takes fewer descriptors, is
    /// told of the areas in the region's own file only.
    #[test]
    fn test_sparse_mmap_fds_only_for_clients_that_take_them() {
        let path = std::env::temp_dir().join(format!(
            "vfio-user-sparse-fds-old-{}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let (own, other) = (memory_file(1, 0), memory_file(1, 0));
        let server = Server::new(&path, false, Vec::new(), Vec::new()).unwrap();
        let mixed = two_file_region(&own, &other);
        let mut apart = two_file_region(&own, &other);
        apart.sparse_areas.remove(1);
        let id = |cap: &[u8]| u16::from_ne_bytes([cap[0], cap[1]]) as u32;

        for (takes, max_fds) in [(false, 253), (true, 1)] {
            server
                .client_sparse_mmap_fds
                .store(takes, Ordering::Relaxed);
            server.client_max_msg_fds.store(max_fds, Ordering::Relaxed);
            let (cap, fds) = server.sparse_mmap_cap(&mixed);
            assert_eq!(id(&cap), VFIO_REGION_INFO_CAP_SPARSE_MMAP);
            assert_eq!(fds, [own.as_raw_fd()]);
            let info = vfio_region_info {
                cap_offset: size_of::<vfio_region_info>() as u32,
                ..Default::default()
            };
            let areas = Client::parse_region_caps(&cap, &info).unwrap().sparse_areas;
            assert_eq!(
                areas,
                [vfio_region_sparse_mmap_area {
                    offset: 0x1000,
                    size: 0x1000
                }]
            );
        }
        // One file for all of its areas is one descriptor.
        let (cap, fds) = server.sparse_mmap_cap(&apart);
        assert_eq!(id(&cap), VFIO_REGION_INFO_CAP_SPARSE_MMAP_FDS);
        assert_eq!(fds, [other.as_raw_fd()]);
        // Nothing left to map: no capability.
        server
            .client_sparse_mmap_fds
            .store(false, Ordering::Relaxed);
        let (cap, fds) = server.sparse_mmap_cap(&apart);
        assert!(cap.is_empty() && fds.is_empty());
    }

    /// A region none of whose areas the client can take is not offered for mmap at
    /// all: with the flag and without areas it would be the whole region.
    #[test]
    fn test_region_without_usable_areas_is_not_mappable() {
        let path = std::env::temp_dir().join(format!(
            "vfio-user-sparse-fds-none-{}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let (own, other) = (memory_file(1, 0), memory_file(1, 0));
        let mut r = two_file_region(&own, &other);
        r.sparse_areas.remove(1);
        let server = Server::new(&path, false, Vec::new(), vec![r]).unwrap();
        let thread = std::thread::spawn(move || server.run(&mut NullBackend));

        // A client of the time before the capability.
        let mut stream = UnixStream::connect(&path).unwrap();
        let capabilities = b"{\"capabilities\":{\"max_msg_fds\":8}}\0";
        let version = Version {
            header: Header {
                command: Command::Version as u16,
                message_size: (size_of::<Version>() + capabilities.len()) as u32,
                ..Default::default()
            },
            major: 0,
            minor: 1,
        };
        stream
            .write_all(&[version.as_slice(), capabilities].concat())
            .unwrap();
        let mut version = Version::default();
        stream.read_exact(version.as_mut_slice()).unwrap();
        let mut data = vec![0; version.header.message_size as usize - size_of::<Version>()];
        stream.read_exact(&mut data).unwrap();

        let request = DeviceGetRegionInfo {
            header: Header {
                command: Command::DeviceGetRegionInfo as u16,
                message_size: size_of::<DeviceGetRegionInfo>() as u32,
                ..Default::default()
            },
            region_info: vfio_region_info {
                argsz: 0x1000,
                ..Default::default()
            },
        };
        stream.write_all(request.as_slice()).unwrap();
        let mut reply = DeviceGetRegionInfo::default();
        let (_, fd) = stream.recv_with_fd(reply.as_mut_slice()).unwrap();
        assert!(fd.is_none());
        assert_eq!(
            reply.region_info.flags,
            VFIO_REGION_INFO_FLAG_READ | VFIO_REGION_INFO_FLAG_WRITE
        );
        assert_eq!(
            reply.region_info.argsz as usize,
            size_of::<vfio_region_info>()
        );
        drop(stream);
        thread.join().unwrap().unwrap();
    }

    /// A reply never carries more descriptors than the client's max_msg_fds nor
    /// more than SCM_MAX_FD; sub-regions beyond are left out (they stay trapped).
    #[test]
    fn test_region_io_fds_reply_descriptor_limits() {
        let path =
            std::env::temp_dir().join(format!("vfio-user-io-fds-lim-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut server = Server::new(&path, false, Vec::new(), vec![region(0, 0x1000)]).unwrap();
        for token in 0..300u64 {
            server
                .add_ioeventfd(0, datamatch_sub_region(0x90, 4, token))
                .unwrap();
        }
        let argsz = REGION_IO_FDS_MAX_ARGSZ;
        for (announced, expected) in [(1u32, 1usize), (64, 64), (253, 253), (1000, 253)] {
            server
                .client_max_msg_fds
                .store(announced, Ordering::Relaxed);
            let (payload, fds) = server.region_io_fds_reply(0, argsz);
            assert_eq!(fds.len(), expected, "max_msg_fds {announced}");
            match parse_region_io_fds_reply(argsz, 0, &payload).unwrap() {
                RegionIoFdsReply::Complete { sub_regions } => {
                    assert_eq!(sub_regions.len(), expected);
                    for (i, s) in sub_regions.iter().enumerate() {
                        assert_eq!(
                            *s,
                            SubRegionIoFd::IoEventFd {
                                offset: 0x90,
                                size: 4,
                                fd_index: i as u32,
                                flags: IOEVENTFD_FLAG_DATAMATCH,
                                datamatch: i as u64,
                            }
                        );
                    }
                }
                r => panic!("{r:?}"),
            }
        }
        let _ = std::fs::remove_file(&path);
    }

    /// The whole path of a token pool: the client announces max_msg_fds
    /// CLIENT_MAX_MSG_FDS, the server offers SCM_MAX_FD datamatch sub-regions at
    /// one offset with one eventfd each (and one more, left out), and every
    /// received descriptor is the eventfd of its entry's datamatch.
    #[test]
    fn test_region_io_fds_round_trip_one_eventfd_per_datamatch() {
        let path =
            std::env::temp_dir().join(format!("vfio-user-io-fds-pool-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut server =
            Server::new(&path, false, Vec::new(), vec![region(0, 0x100_0000)]).unwrap();
        let mut observers = Vec::new();
        for token in 0..=SCM_MAX_FD as u64 {
            let s = datamatch_sub_region(0xbb_0090, 4, 0xca70_0000 + token);
            observers.push(File::from(s.fd.try_clone().unwrap()));
            server.add_ioeventfd(0, s).unwrap();
        }
        let thread = std::thread::spawn(move || server.run(&mut NullBackend));
        let mut client = Client::new(&path).unwrap();
        let r = client.get_region_io_fds(0).unwrap();
        assert_eq!(r.sub_regions.len(), SCM_MAX_FD as usize);
        assert_eq!(r.fds.len(), SCM_MAX_FD as usize);
        for (i, s) in r.sub_regions.iter().enumerate() {
            let SubRegionIoFd::IoEventFd {
                offset,
                size,
                fd_index,
                flags,
                datamatch,
            } = *s
            else {
                panic!("{s:?}");
            };
            assert_eq!(
                (offset, size, flags),
                (0xbb_0090, 4, IOEVENTFD_FLAG_DATAMATCH)
            );
            assert_eq!(datamatch, 0xca70_0000 + i as u64);
            // Signal the received descriptor; the server's eventfd of that token
            // counts it.
            (&r.fds[fd_index as usize])
                .write_all(&(i as u64 + 1).to_ne_bytes())
                .unwrap();
            let mut value = [0u8; 8];
            (&observers[i]).read_exact(&mut value).unwrap();
            assert_eq!(u64::from_ne_bytes(value), i as u64 + 1);
        }
        client.shutdown().unwrap();
        thread.join().unwrap().unwrap();
    }

    /// A hand-built reply in the specification's layout with several datamatch
    /// entries at one offset, each naming its own descriptor.
    #[test]
    fn test_parse_region_io_fds_reply_datamatch_pool() {
        let entries: Vec<Vec<u8>> = (0..3u32)
            .map(|i| {
                spec_entry(
                    0xbb_0090,
                    4,
                    i,
                    VFIO_USER_IO_FD_TYPE_IOEVENTFD,
                    IOEVENTFD_FLAG_DATAMATCH,
                    0,
                    0xca70_0000 + u64::from(i),
                )
            })
            .collect();
        let payload = spec_reply(16 + 3 * 40, 0, 0, 3, &entries);
        let reply = parse_region_io_fds_reply(REGION_IO_FDS_FIRST_ARGSZ, 0, &payload).unwrap();
        let RegionIoFdsReply::Complete { sub_regions } = reply else {
            panic!("{reply:?}");
        };
        for (i, s) in sub_regions.iter().enumerate() {
            assert_eq!(
                *s,
                SubRegionIoFd::IoEventFd {
                    offset: 0xbb_0090,
                    size: 4,
                    fd_index: i as u32,
                    flags: IOEVENTFD_FLAG_DATAMATCH,
                    datamatch: 0xca70_0000 + i as u64,
                }
            );
        }
    }

    /// A server that does not implement the request (vfio_user up to 0.1.6):
    /// it answers before reading the payload, then answers the payload as if
    /// it were a message header.
    #[test]
    fn test_region_io_fds_unsupported_by_server() {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let mut client = Client {
            stream,
            next_message_id: Wrapping(0),
            num_irqs: 0,
            resettable: false,
            regions: Vec::new(),
            local_irq_negotiated: false,
            region_shmem:None,
        };
        let fake = std::thread::spawn(move || {
            let error_reply = |peer: &mut UnixStream, raw: &[u8]| {
                let reply = Header {
                    message_id: u16::from_ne_bytes([raw[0], raw[1]]),
                    command: u16::from_ne_bytes([raw[2], raw[3]]),
                    message_size: size_of::<Header>() as u32,
                    flags: HeaderFlags::Reply as u32 | HeaderFlags::Error as u32,
                    error: 0,
                };
                peer.write_all(reply.as_slice()).unwrap();
            };
            let mut raw = [0u8; 16];
            peer.read_exact(&mut raw).unwrap();
            assert_eq!(
                u16::from_ne_bytes([raw[2], raw[3]]),
                Command::GetRegionIoFds as u16
            );
            error_reply(&mut peer, &raw);
            // The unread payload taken for a header: command = argsz >> 16 = 0.
            peer.read_exact(&mut raw).unwrap();
            assert_eq!(u16::from_ne_bytes([raw[2], raw[3]]), 0);
            error_reply(&mut peer, &raw);
            let mut get_info = DeviceGetInfo::default();
            peer.read_exact(get_info.as_mut_slice()).unwrap();
            assert_eq!(get_info.header.command, Command::DeviceGetInfo as u16);
            let reply = DeviceGetInfo {
                header: Header {
                    message_id: get_info.header.message_id,
                    command: Command::DeviceGetInfo as u16,
                    flags: HeaderFlags::Reply as u32,
                    message_size: size_of::<DeviceGetInfo>() as u32,
                    ..Default::default()
                },
                argsz: 16,
                flags: VFIO_DEVICE_FLAGS_PCI,
                ..Default::default()
            };
            peer.write_all(reply.as_slice()).unwrap();
            // The next command is the client's next request, in step.
            let mut next = Header::default();
            peer.read_exact(next.as_mut_slice()).unwrap();
            assert_eq!(next.command, Command::DeviceReset as u16);
            let reply = Header {
                message_id: next.message_id,
                command: next.command,
                flags: HeaderFlags::Reply as u32,
                message_size: size_of::<Header>() as u32,
                ..Default::default()
            };
            peer.write_all(reply.as_slice()).unwrap();
        });
        assert!(matches!(
            client.get_region_io_fds(0),
            Err(Error::ErrorReply {
                command: Command::GetRegionIoFds,
                errno: 0
            })
        ));
        client.reset().unwrap();
        fake.join().unwrap();
    }

    /// Records what reaches the device; `log` holds every access and reset in order.
    #[derive(Clone, Default)]
    struct ShmemBackend {
        log: Arc<std::sync::Mutex<Vec<String>>>,
        delay: Duration,
    }

    impl ServerBackend for ShmemBackend {
        fn region_read(
            &mut self,
            region: u32,
            offset: u64,
            data: &mut [u8],
        ) -> Result<(), std::io::Error> {
            std::thread::sleep(self.delay);
            let len = data.len();
            self.log
                .lock()
                .unwrap()
                .push(format!("R{region} {offset:#x} {len}"));
            if offset == 0xbad {
                return Err(std::io::Error::from_raw_os_error(libc::EACCES));
            }
            assert!(data.iter().all(|b| *b == 0));
            data.iter_mut().zip(1..).for_each(|(b, i)| *b = i);
            Ok(())
        }
        fn region_write(
            &mut self,
            region: u32,
            offset: u64,
            data: &[u8],
        ) -> Result<(), std::io::Error> {
            self.log
                .lock()
                .unwrap()
                .push(format!("W{region} {offset:#x} {data:x?}"));
            Ok(())
        }
        fn dma_map(
            &mut self,
            _: DmaMapFlags,
            _: u64,
            _: u64,
            _: u64,
            _: Option<File>,
        ) -> Result<(), std::io::Error> {
            Ok(())
        }
        fn dma_unmap(&mut self, _: DmaUnmapFlags, _: u64, _: u64) -> Result<(), std::io::Error> {
            Ok(())
        }
        fn reset(&mut self) -> Result<(), std::io::Error> {
            self.log.lock().unwrap().push("reset".into());
            Ok(())
        }
        fn set_irqs(
            &mut self,
            _: u32,
            _: u32,
            _: u32,
            _: u32,
            _: Vec<File>,
        ) -> Result<(), std::io::Error> {
            Ok(())
        }
    }

    /// A server with two regions that spins for `limit`, `None` without shared memory,
    /// and a client that offers it if `offer` is set.
    fn shmem_pair(
        tag: &str,
        limit: Option<Duration>,
        offer: bool,
        backend: ShmemBackend,
    ) -> (Client, std::thread::JoinHandle<Result<(), Error>>) {
        let path = local_test_path(tag);
        let mut server = Server::new(
            &path,
            true,
            Vec::new(),
            vec![region(0, 0x1000), region(1, 0x1000)],
        )
        .unwrap();
        if let Some(limit) = limit {
            server.enable_region_shmem(limit);
        }
        let worker = std::thread::spawn(move || server.run(&mut backend.clone()));
        let options = ClientOptions {
            region_shmem: offer,
            ..Default::default()
        };
        (Client::new_with_options(&path, options).unwrap(), worker)
    }

    #[test]
    fn region_shmem_needs_both_sides() {
        for (enabled, offered) in [(false, true), (true, false), (true, true)] {
            let limit = enabled.then_some(Duration::from_micros(100));
            let (mut client, worker) =
                shmem_pair("shmem-version", limit, offered, ShmemBackend::default());
            assert_eq!(client.region_shmem(), enabled && offered);
            let mut data = [0; 4];
            client.region_read(1, 8, &mut data).unwrap();
            assert_eq!(data, [1, 2, 3, 4]);
            drop(client);
            worker.join().unwrap().unwrap();
        }
    }

    #[test]
    fn region_shmem_equals_the_socket_and_keeps_the_order() {
        let mut logs = Vec::new();
        for offered in [false, true] {
            let backend = ShmemBackend::default();
            let log = backend.log.clone();
            let limit = Duration::from_micros(100);
            let (mut client, worker) = shmem_pair("shmem-order", Some(limit), offered, backend);
            for round in 0..20u8 {
                // Every length, those that do not fit the slot too, with the server
                // awake and asleep.
                for len in 1..=9 {
                    let value: Vec<u8> = (0..len).map(|i| round + i).collect();
                    client.region_write(0, u64::from(len), &value).unwrap();
                    let mut data = vec![0; len as usize];
                    client.region_read(1, u64::from(len), &mut data).unwrap();
                    assert_eq!(data, (1..=len).collect::<Vec<u8>>());
                }
                client.reset().unwrap();
                if round % 4 == 0 {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            drop(client);
            worker.join().unwrap().unwrap();
            logs.push(std::mem::take(&mut *log.lock().unwrap()));
        }
        assert_eq!(logs[0].len(), 20 * 19);
        assert_eq!(logs[0], logs[1]);
    }

    #[test]
    fn region_shmem_error_fails_one_access() {
        let limit = Duration::from_micros(100);
        let (mut client, worker) =
            shmem_pair("shmem-error", Some(limit), true, ShmemBackend::default());
        for (region, offset, expected) in [(0, 0xbad, libc::EACCES), (2, 0, EINVAL)] {
            let result = client.region_read(region, offset, &mut [0; 4]);
            assert!(
                matches!(
                    result,
                    Err(Error::ErrorReply { command: Command::RegionRead, errno })
                        if errno == expected as u32
                ),
                "{result:?}"
            );
            client.region_write(0, 0, &[1]).unwrap();
        }
        drop(client);
        worker.join().unwrap().unwrap();
    }

    #[test]
    fn region_shmem_sleeping_client_is_woken() {
        let backend = ShmemBackend {
            delay: Duration::from_millis(5),
            ..Default::default()
        };
        let (mut client, worker) = shmem_pair("shmem-slow", Some(Duration::ZERO), true, backend);
        let start = Instant::now();
        for _ in 0..20 {
            client.region_read(0, 0, &mut [0; 8]).unwrap();
        }
        // Without the wake-up each access would last until the client looks for a dead
        // server, 100 ms.
        assert!(start.elapsed() < Duration::from_secs(1));
        drop(client);
        worker.join().unwrap().unwrap();
    }

    /// A client whose server has accepted the slot and then does what `server` does.
    fn shmem_client(
        tag: &str,
        server: impl FnOnce(UnixStream, bar_shmem::ServerSlot) + Send + 'static,
    ) -> (Client, std::thread::JoinHandle<()>) {
        let (stream, peer) = UnixStream::pair().unwrap();
        let (slot, fd) = bar_shmem::ServerSlot::new(Duration::from_millis(1)).unwrap();
        let worker = std::thread::Builder::new()
            .name(tag.into())
            .spawn(move || server(peer, slot))
            .unwrap();
        let client = Client {
            stream,
            next_message_id: Wrapping(0),
            num_irqs: 0,
            resettable: false,
            regions: Vec::new(),
            local_irq_negotiated: false,
            region_shmem: Some(bar_shmem::ClientSlot::new(&fd).unwrap()),
        };
        (client, worker)
    }

    #[test]
    fn region_shmem_dead_server_ends_in_an_error() {
        // The server is gone before the request, with the request in the slot, and
        // without its destructor, as after a kill.
        type Death = fn(UnixStream, bar_shmem::ServerSlot);
        let deaths: [Death; 3] = [
            |_, _| (),
            |stream, mut slot| {
                while !slot.wait(&stream) {}
            },
            |stream, mut slot| {
                while !slot.wait(&stream) {}
                std::mem::forget(slot);
            },
        ];
        for (i, death) in deaths.into_iter().enumerate() {
            let (mut client, worker) = shmem_client("dead", death);
            if i == 0 {
                worker.join().unwrap();
            }
            let start = Instant::now();
            assert!(client.region_read(0, 0, &mut [0; 4]).is_err(), "{i}");
            // The slot is not used again once it failed.
            assert!(client.region_write(0, 0, &[0; 4]).is_err(), "{i}");
            assert!(start.elapsed() < Duration::from_secs(2), "{i}");
        }
    }
}
