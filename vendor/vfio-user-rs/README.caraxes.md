<!-- SPDX-License-Identifier: MIT -->
# vendor/vfio-user-rs: vfio_user 0.1.7 with VFIO_USER_DEVICE_GET_REGION_IO_FDS

This directory is the `vfio_user` crate as published on crates.io, version 0.1.7
(`vfio_user-0.1.7.crate`, sha256
`7a64e7c1e41fd8574ace87ded52ff64752e821e2769077d150a0a60399b6733e`), built from
rust-vmm/vfio at `2fda454749cdc71899ced30f6a9c774d25c2b858` (path `vfio-user`; the crate
metadata names `https://github.com/rust-vmm/vfio-user` as the repository, the crate lives
in `https://github.com/rust-vmm/vfio`). It is the version Cloud Hypervisor v55.0 locks.
The licence files `LICENSE-APACHE` and `LICENSE-BSD-3-Clause`, `README.md`, `Cargo.toml`,
`Cargo.toml.orig` and `examples/` are the package's, unchanged. The crate's own licence is
Apache-2.0 (`Cargo.toml`), with the BSD-3-Clause file shipped by upstream.

Three changes, each available as a patch:

| Change | Files | Patch | Upstream |
|---|---|---|---|
| `VFIO_USER_DEVICE_GET_REGION_IO_FDS`: `Client::get_region_io_fds()`, `parse_region_io_fds_reply()`, `Server::add_ioeventfd()` and the server's reply; tests | `src/lib.rs`, `CHANGELOG.md` | [../../patches/vfio-user-rs/0001-vfio-user-support-VFIO_USER_DEVICE_GET_REGION_IO_FDS.patch](../../patches/vfio-user-rs/0001-vfio-user-support-VFIO_USER_DEVICE_GET_REGION_IO_FDS.patch), `git format-patch` against the published 0.1.7 (paths `vfio-user/...`) | candidate for rust-vmm/vfio |
| One eventfd per ioeventfd sub-region: the client announces `max_msg_fds` 253 (`SCM_MAX_FD`) and receives that many; the server sends at most 253; `add_ioeventfd()` accepts datamatch sub-regions at one offset and refuses what KVM would refuse as a duplicate; tests | `src/lib.rs`, `CHANGELOG.md` | [../../patches/vfio-user-rs/0002-vfio-user-one-eventfd-per-ioeventfd-sub-region.patch](../../patches/vfio-user-rs/0002-vfio-user-one-eventfd-per-ioeventfd-sub-region.patch), on top of 0001 | with 0001, as one change |
| One file descriptor per sparse mmap area: the `sparse_mmap_fds` capability and `VFIO_REGION_INFO_CAP_SPARSE_MMAP_FDS` (QEMU `docs/interop/vfio-user.rst` of October 2026, commit `3c423051`); `SparseArea::fd` on the server, `Region::sparse_area_file()` on the client. The device uses it for the pages the guest may only read, whose file cannot be mapped writable; tests | `src/lib.rs`, `CHANGELOG.md` | [../../patches/vfio-user-rs/0003-vfio-user-one-file-descriptor-per-sparse-mmap-area.patch](../../patches/vfio-user-rs/0003-vfio-user-one-file-descriptor-per-sparse-mmap-area.patch), on top of 0002 | candidate for rust-vmm/vfio, on its own |

Until 2026-12-22 this was 0.1.6 with its `vfio-bindings` requirement widened for Cloud
Hypervisor v53.0. v55.0 and 0.1.7 both use `vfio-bindings` 0.7.0, so that change is gone.
0.1.7 differs from 0.1.6 by that requirement and by failing `VFIO_USER_DEVICE_GET_REGION_INFO`
instead of reporting no sparse mmap areas (rust-vmm/vfio#172).

An additional local diagnostic adds `Server::run_with_idle_poll()` with `IdlePollMode`
(`Off`, bounded `Hybrid`, or `Spin`). The default `run()` retains its blocking wait;
the opt-in mode peeks for header readiness before that receive and may consume a CPU
while idle. The server now completes short headers with `read_exact()` and owns any
received `SCM_RIGHTS` descriptors before that fallible read. These changes are local
to this vendored copy and are not represented by the upstream-candidate patches above.

The local client also fixes an inverted `VFIO_DEVICE_FLAGS_RESET` test in
`get_regions()`. `Client::resettable()` now follows the advertised flag. A socketpair
regression checks real `DEVICE_GET_INFO` replies with and without RESET support.

`VFIO_USER_DEVICE_GET_REGION_INFO` carries one descriptor per region, and the mmap context of
`/dev/nvidia0` accepts file offset 0 only, so an NVIDIA page cannot be an mmap area of a BAR
that has another file or shows the page elsewhere. The private "views" capability (id
`0xC001`, `RegionView`) closes that gap: `Server::add_views()` adds a read-only region behind
the PCI ones, with its own descriptor, and names the bytes of other regions that read as
bytes of it. A client may map a page-aligned view read-only or answer a small one itself;
writes to a view still go to the server. `Client::regions()` returns the regions with their
views. A client that does not know the capability ignores it and sends every access.


## Who uses it

- The Leandro workspace: `[patch.crates-io] vfio_user = { path = "vendor/vfio-user-rs" }`
  in `../../Cargo.toml`. `crates/vfio-user-nvgpu` declares the doorbell sub-region with
  `Server::add_ioeventfd()` when `CARAXES_DOORBELL_IOEVENTFD=1`.
- Cloud Hypervisor with `patches/0005-vfio-user-region-io-fds.patch`, which adds
  `[patch.crates-io] vfio_user = { path = "../vfio-user-rs" }`: the tree
  `vendor/cloud-hypervisor` finds this directory beside it. A checkout elsewhere needs
  `../vfio-user-rs` to point here (a symlink does).

## What the change implements

The protocol, the byte layouts, the spec citations and the deviations of libvfio-user
are in [../../patches/README.md](../../patches/README.md), "Patch 0005". In short:

- Client: the request (argsz, flags 0, index, count 0), the reply with its `SCM_RIGHTS`
  descriptors, one retry with the argsz a truncated reply names, and a parser that
  accepts only the specification's layout: argsz = payload size = 16 + count * 40,
  flags 0, the requested index, 40-byte entries of type 0 (ioeventfd, datamatch at 32)
  or 1 (ioregionfd, user_data at 32). Anything else is `Error::InvalidReply` with the
  stream still in step. A libvfio-user reply (48-byte ioeventfd entries, datamatch at
  40) is refused, not misread.
- An error reply is `Error::ErrorReply`. Servers of this crate up to 0.1.8 answer the
  request before reading its 16-byte payload and then answer that payload as a
  message of command 0; the client drops that one stray header-only error reply
  behind a `VFIO_USER_DEVICE_GET_INFO` round trip, so the connection stays usable.
- Server: `add_ioeventfd(region, IoEventFdSubRegion { offset, size, flags, datamatch,
  fd })` declares a sub-region; the request is answered with 40-byte ioeventfd entries,
  at most as many distinct descriptors as the client's `max_msg_fds` (1 when the client
  does not say), and the fixed part alone when the reply exceeds the request's argsz.

## Tests

`cargo test` on the published 0.1.7 with the three patches: 27 passed (18 new).
This directory is not a workspace member, so the tests are not run from the Leandro
workspace. The tests of the local changes below need an isolated manifest (47 passed on
2026-12-22) and are not part of that count.

## Private local IRQ transport (experimental, opt-in)

`ClientOptions { local_irq_required: true }` and an offering `ServerBackend` can
negotiate `x_caraxes_local_irq` in VERSION. The private command `0x8000` carries
fixed 32-byte little-endian PREPARE, COMMIT and ABORT requests. PREPARE returns
fixed 128-byte metadata and exactly two descriptors: a sealed-size queue memfd
and a notification eventfd. The first ticket is zero and the queue stays empty
until COMMIT; initial hints and MSI state come only from metadata. Generic
`Client::new` does not send the capability or use the private command.

`src/local_irq.rs` defines the versioned `shm-fold-v1` queue: separate 4 KiB
head/tail header pages and 1024 fixed 128-byte record slots. Fold records carry
one complete eight-word pending drain; Hints, MsiEnabled and ResetCommit share
the same per-epoch sequence. The producer reserves space before consuming a
pending drain. Queue full or corruption latches a terminal flag, wakes the
consumer and shuts down the active socket; no producer waits for space. The
backend alone produces records, and the VMM alone advances head. Both are
trusted host processes: the O_RDWR memfd can be remapped despite each side's
cooperative read-only mmap protection. This is not an access-control boundary.

## Region accesses through shared memory (experimental, opt-in)

`Server::enable_region_shmem(limit)` and `ClientOptions { region_shmem: true }`
negotiate `"x_region_shmem": {"version": 1}` in VERSION. The client offers it, and a
server that takes it repeats it and sends one descriptor with its reply: a memfd of
4 KiB, sealed against resizing. A peer that does not know the capability ignores it,
and all accesses stay on the socket. It needs neither local IRQ nor `x86_64`.

Region reads and writes of 1, 2, 4 or 8 bytes in any region then use the one request
slot in that page (`src/bar_shmem.rs`). Every other command, and every other length,
stays on the socket. The client is borrowed mutably for each command, so the two paths
cannot overtake each other. The slot is for two cooperating host processes; it is never
guest memory.

- Server: the command thread serves both paths. It spins for up to `limit` after an
  access through the slot, for a time that adapts to the gaps between the accesses. Then
  it says that it sleeps and blocks in the socket receive. A client that sees this sends
  the header-only command `0x8001` behind its request.
- Client: it spins for up to 50 us, then says that it sleeps and waits on the server's
  sequence number as a futex. Every 100 ms it looks for a closed socket.
- Errors: a malformed slot ends the session. A closed socket, a reply out of sequence or
  30 s without a reply fail the access with `Error::RegionShmem` and close the
  connection. The request is not repeated on the socket, because the server may have
  carried it out. An errno of the backend fails only that access (`Error::ErrorReply`).

Measured on 2026-12-22 in a guest without a GPU, medians of eight alternating runs on a
host whose 16 threads were all busy (load 17 to 51): back to back 9 us instead of 43 to
48 us (p99 0.6 ms instead of 2.0 to 2.2 ms); 50 to 200 us apart 42 us instead of 51 to
55 us, with no clear difference at p99. The wake-ups dominate as soon as the server
sleeps, and it finds no CPU of its own to spin on when all of them are busy.
