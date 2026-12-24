<!-- SPDX-License-Identifier: MIT -->
<!-- SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de> -->
# nova as the host driver: slices of a GPU without SR-IOV

[nova-guest.md](nova-guest.md) has nova-core as a guest of the device. Here it is also the host's
driver: the device takes the VM's VRAM from `/dev/nova-slice` instead of from its own memory.

## What the kernel does

The example is a series of nine patches for Linux 7.4, not sent yet. It adds:

- **nova-core**, about 500 lines: `VramSlice` (contiguous VRAM with one owner, zeroed before
  anybody sees it), `Bar1Window` (64 KiB of a slice in BAR1) and `AddressSpace` (GPU page tables
  that lead into one slice only). Two fixes in the page table code come first.
- **nova-slice**, a second-level driver of about 700 lines: an open `/dev/nova-slice` holds one
  slice. The process maps it as a whole, and page faults move the windows behind it. GPU mappings
  go by offset in the slice; the process never sees a physical address. VFIO cannot map a slice
  for a device, because it would not notice that a window has moved.
- a self-test, the uAPI header and `Documentation/gpu/nova/core/slice.rst`.

The model of the GPU stays in user space. The kernel only keeps what one VM must not break for
another: memory, the share of BAR1, and what the page tables may point to.

## What our device does with it

`--fb-slice /dev/nova-slice` works with `--boot-model` only. The slice holds the VM's framebuffer
of `--fb-mib` MiB, and its share of BAR1 is 32 MiB. It survives a reset of the VM; the next client
finds it zeroed (`novaslice.rs`).

## The test

`tools/nova-check.sh --slice KERNEL_BUILD` needs no NVIDIA card:

| Level | Runs |
|---|---|
| L0 | the device in pure emulation, Cloud Hypervisor |
| L1 | nova-core, nova-slice and its self-test, KVM; the device on a slice, Cloud Hypervisor |
| L2 | nova-core: probe, three unbind and bind cycles |

Results of 2026-12-24 (Ryzen 7 3800X, kernel 7.3.9 on L0):

- The script passes in 42 s: the self-test with 23 of 23 checks in L1, and nova-core in L2 with
  probe and three cycles.
- L2 can run nova-slice as well; its self-test passes there too.
- nova-core never reads its framebuffer in L2 and writes 32 KiB of it. The self-test in L2 moves
  7 MiB through the slice, which L0 sees as 1.9 million trapped accesses to BAR1.

The test found two bugs of ours, both fixed:

- The emulated GSP did not clear the root of the BAR1 page tables when it booted, so nova found
  stale entries after an unbind and a bind. The fix passed the gates of nouveau with NVK, nova
  and Linux with the same build, and Windows ran Time Spy with it.
- A reset of the VM put the framebuffer back into the device's own memory. The first runs of L2
  passed without a slice behind them; the missing BAR1 accesses in L0 gave it away.

## What is missing

nova-core has no channels, so no engine works on a slice yet. Time slices, GPU page faults for
the owner of a slice, and interrupts need them.
