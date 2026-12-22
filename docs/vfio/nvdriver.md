<!-- SPDX-License-Identifier: MIT -->
<!-- SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de> -->
# nvdriver as a guest driver

[nvdriver](https://github.com/nvdriver/nvdriver) is an NVIDIA kernel driver written in Rust.
On Turing it loads NVIDIA's signed GSP-RM and does the kernel side itself: queues, BAR1 page
tables, channels, the RM API and UVM. It shares no code with OpenRM or nova-core, so it is a
fourth independent reading of the hardware and firmware interface the device presents.

Checked: nvdriver commit `282d371` (0.4.0), Linux 7.3.9, GSP-RM **580.178.04**, 2026-12-22.

## Result

Pure emulation (`--boot-model`, no host GPU, no privileges), 1 GiB of video memory,
`CARAXES_EMU_GR=1`:

| Step | What the guest log shows |
|---|---|
| VBIOS, FWSEC | `VBIOS: image0, image 0xe0 at, FWSEC V2 desc`, `fwsec-frts: result, error` 0 0 |
| Booter, GSP-RM | `booter-load` mailboxes 0 0, `GSP-RM up` |
| Static info | FB length 0x40000000, BAR1 root, internal client, device and subdevice |
| BAR1 | `BAR1 check: window->BAR1, BAR1->window (want 6a102b1a, 51de0ba1) 6a102b1a 51de0ba1`; the dynamic window passes the same check |
| Channels | `CE scrubber active (engine, class, chid, token) b c5b5 8 10008` |
| User space | `nvidia-smi` of 620.85.02: `NVIDIA GeForce RTX 2070, 620.85.02, 90.06.3D.00.76, 1024 MiB`, exit code 0 |

`nvidia-smi` shows `N/A` for the fan and `ERR!` for the temperature: without a host nothing
measures them.

Not checked: CUDA, UVM and rendering through nvdriver (they need host execution), and
unloading. The module pins itself once it owns DMA memory, so `rmmod` answers "in use"; that is
nvdriver's design and not the device's.

## The 580 guest ABI

580.178.04 lies between the two ABIs the device already had, and most of it is one or the
other's (`crates/vfio-user-nvgpu/src/ver/v580.rs`; the tests compare each with
`caraxes/abi/gsp-580.178.04`):

| Structure | 580.178.04 |
|---|---|
| Queue element, CPU sequencer event, `GSP_INIT_DONE`, channel allocation | as 570.144 |
| RM control header (params at 40), error log, VA space, interrupt table, control ids | as 610.57.04 |
| `GspStaticConfigInfo` | its own, 0x700 bytes, remapped by a generated table |
| Internal GR structs (floorsweeping masks, SM order) | its own, 16 GPCs and 240 SMs |

A 570 and a 580 guest frame their queue elements alike. Both send `GSP_SET_SYSTEM_INFO`
first, and its size tells them apart: 928 bytes in 570.144, 936 in 580.178.04
(`ver::pre_610_guest`). `--guest-abi 580` pins the ABI.

## What it needs

- `CARAXES_EMU_GR=1` in pure emulation: nvdriver sizes its GR context buffers at its first
  open and stops with `ENOSPC` when the device has none. With host execution the sizes come from
  the host.
- Time: the first open takes about 90 s in pure emulation, because every access traps.
  About 14 s are the VBIOS, read four bytes at a time through the PROM window, and 75 s are
  buffers cleared through BAR1. Later opens in the same boot take milliseconds.
- The warnings about `RmDisableGlobalCeUtils`, `RmRcWatchdog` and `RMDisableScrubOnFree` do
  not apply: they are OpenRM's module options, and nvdriver's copy-engine scrubber works.

## Running it

Build the module (`make modules`) with a stable Rust that has the `x86_64-unknown-none`
target (1.100.0 here), and give the guest NVIDIA's `gsp_tu10x.bin` of 580.178.04 as
`/usr/lib/firmware/nvidia/580.178.04/gsp_tu10x.bin`. Start the device as for nova-core, with
`CARAXES_EMU_GR=1`.
