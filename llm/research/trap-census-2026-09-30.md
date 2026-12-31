<!-- SPDX-License-Identifier: MIT -->
<!-- SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de> -->
# Trap census and elimination plan (2026-09-30)

Scope: every guest access that still exits to Cloud Hypervisor (CH) and the device on today's
code (train-2026-09-30 c3e9bd5b, as train3 on Windows in C104, and the Windows lf24/final1 binaries), per workload on Linux
615 and Windows; what each costs; which fast paths exist and when they are on; the top ten
sources with the spec-true way to remove each. Census and plan only: the eliminations come
after the train merge. `R` = `/var/lib/leandro/vfio/runs-2026-09-30/traps/`.

## Facts

### The fast paths and when they are on

| Fast path | Switch (default) | Removes | Mechanism | Linux B | vm2-615 | Windows |
|---|---|---|---|---|---|---|
| Interrupt page | `LVFIO_INTR_PAGE=1` (off) | BAR0 page 0 (PMC, `INTR_EN`), VF tree 0xb81000 | memfd area; guest stores to the tree applied by the reactor ("tagged") or, mapped read-only, trapped and applied at once ("exact") | on, tagged | on, tagged | on, exact: stores trap |
| Display FE page | `LVFIO_DISPLAY_PAGE=1` (off) | reads of 0x611000 | read-only memfd area, stores trap to a route | on | - | off |
| Display kick page | follows the display page | window/winimm `PUT` 0x690000-0x6d0000 | memfd area, reactor diffs `PUT` | on | - | off |
| BAR1 pool | `LVFIO_BAR1_PASSTHROUGH=pool` | guest BAR1 [0, 32 MiB) | dma-buf area | on | off | on |
| BAR2 memfd | `LVFIO_BAR2_MEMFD=1` (off) | BAR2 except the flush page 0xfea000 | memfd area, synced at the flush read and the invalidate | on | on | off |
| Token pool | `LVFIO_DOORBELL_TOKENS=64` | pool-token doorbells | datamatch ioeventfd | on | on | off |
| Guest tokens | `LVFIO_DOORBELL_GUEST_TOKENS` (auto) | `runlist << 16 \| chid` doorbells, ChID < 48 | datamatch ioeventfd, 253 fds per reply in all | 144 (runlists 0, 1, 7) | 144 | 240 (0, 1, 7, 2, 3) |
| MSI re-arm ioeventfd | `LVFIO_MSI_REARM_IOEVENTFD=1` (off) | `NV_XVE_CYA_2` 0x88704 | ioeventfd | on | on | off (routed trap) |
| Posted doorbell | `LVFIO_POSTED_DOORBELL` (on) | the lock wait only; still a trap | ring gate | on | on | on |
| Fast reads | `LVFIO_FAST_READS` (on) | the lock wait only: PTIMER, `TIME`, `TRIGGER`, flush page | atomics before the lock | on | on | on |
| Held invalidate | `LVFIO_SHADOW_INVALIDATE_ASYNC` (on) | the lock hold at `TRIGGER` | invgate.rs | on | on | on |

- Built, off, not GPU-validated for games: the MMU invalidate page (`LVFIO_INVALIDATE_PAGE`,
  inv_page.rs), the usermode page as read-write memory (`LVFIO_USERMODE_PAGE`, um_page.rs;
  it gives up the doorbell ioeventfds), the flush page as memory
  (`LVFIO_BAR2_FLUSH_PAGE=memory`), the GSP queue-head ioeventfd (`LVFIO_RPC_IOEVENTFD`)
  [intr-page.md §11.3, §12.2; gsp-transport-615.md §11.2; optimization-backlog.md item 3].
- No MSI-X anywhere: every board has `msix=false`; MSI and INTx only [board.rs:227-230].
- Settings: Linux B = desktop-b-dmem.sh; vm2-615 = train/ab/A1/setup.txt; Windows =
  windows-plain/C101-final1/env.json plus run-ch-gpu.sh's read-only areas.
- **Profile gap (fixed in a7495f0e):** accesses served by `Routes` (device.rs) returned before
  `profile::access`. Windows C101: 1392638 routed traps (the interrupt page's own count)
  beside 4.32 M access rows; C100: 1700385 beside 3.88 M. Linux B on train routes its display
  page stores the same way [windows-plain/C10{0,1}*/gpu.log "trapped access(es) served
  without the device mutex"].

### Cost per trap

| Access | Cost | Evidence |
|---|---|---|
| trapped access, no device work (KVM exit, CH, vfio-user round trip) | 23-27 µs p50 on a quiet host; 35.5 µs p50 (p99 93) read, 40.0 µs (p99 116) write on train beside two VMs | mapping.md §6; R/L0-census/rtt.txt |
| trapped read answered before the device lock (PTIMER, usermode `TIME`) | 38.3 / 38.6 µs p50: the lock is not the cost, the exit and the socket are | R/L0-census/rtt.txt |
| back-to-back trapped BAR2 writes, Windows under CH | 27-32 µs guest-seen | R/phase1/win-C8{1,3}.md, win-C96.md |
| datamatch ioeventfd: MMIO address / inside a read-only memslot | 1.28 / 1.91 µs | R/kvm-ro-ioeventfd-probe.txt |
| write into a read-only memslot, no match (userspace exit, empty handler) | 6.5 µs | same |
| read of a mapped page | ~1 ns | same |
| device time behind a trap | invalidate `TRIGGER` write 150-890 µs; GSP queue head 67-1520 µs; Linux FE ack 280-1070 µs; L2 flush write 750-835 µs; flush-page read 50-145 µs; Windows window `PUT` 48-66 µs; `TIME`/PTIMER 0.3-68 µs; BAR2 write 2-5 µs | R/phase1/*.md |

### Per workload

| Workload (record) | traps/s | modelled vCPU % (seen) | top sources, /s |
|---|---:|---:|---|
| Linux idle GNOME desktop, 60 s (L0, train) | 421 | 1.6 (1.1) | `TIME` 360 (120 hi-lo-hi triples), display acks 60 (routed, 1.2 µs) |
| Linux glmark2, score 4410, 91 s (L0) | 3206 | 13.9 (19.6) | flush read 1407, `TIME` 907, invalidate 704 (141 × 5), display acks 179 |
| Linux vkmark, score 3922, 91 s (L0) | 3061 | 14.2 (19.9) | flush read 1385, `TIME` 852, invalidate 626, display acks 179 |
| Linux Moonlight stream, 60 fps (vkcube + NVENC), 60 s (L0) | 4300 | 23.2 (33.0) | flush read 1620, invalidate 1323, `TIME` 1177, display acks 180 |
| Linux CUDA loop (`cuwork`), 40 s (L0) | 474 | 2.2 (1.7) | the idle desktop's `TIME` 361 and acks 60; invalidate 22, GSP 5 RPC; submissions 6087 rings/s all on the token pool |
| Linux vkmark, 2026-09-28 record (older binary) | ~3000 | - | per 60 Hz period 22.5 flush reads, 13.8 `TIME`, 2 invalidates (10), 3 FE writes, 1.1 kicks [vkmark-frame-2026-09-28.md] |
| Linux Mutter desktop, 2026-09-25 record | 2400-3000 | - | 40-50 per frame: 23 flush reads, `TIME` 925/s fixed, 10 invalidate accesses, 1.3 kicks [optimization-backlog.md item 3] |
| Linux vm2-615 boot + CUDA context bench (train/ab A1) | 1507 | 8 (9) | invalidate 404, BAR1 288 (no pool), PROM 198, flush read 185, GSP 40 RPC |
| Windows Heaven 4.0, 133 fps, 292 s (C100 client 0xc1d000a4) | 3290 + ~5330 routed | 9.9 (46) + ~14 | interrupt tree stores ~5330, BAR2 writes 1228, PTIMER 896, doorbell 497, `TIME` 295, window `PUT` 138, ARMED reads 90 |
| Windows Superposition 1080p medium, 80.8 fps, 208 s (C101 0xc1d000d7) | 2373 + ~4570 routed | 7.5 (27) + ~12 | tree stores ~4570, PTIMER 902, BAR2 525, `TIME` 306, doorbell 291, window `PUT` 138, ARMED 91 |
| Windows Superposition on train3, 161 s (C104 0xc1d000d7) | 2577 + ~4780 routed | 8.1 (28) + ~13 | tree stores ~4780, PTIMER 882, BAR2 719, doorbell 326, `TIME` 301, window `PUT` 135, ARMED 88 |
| Windows Sunshine NVENC stream, 21 fps, 106 s (w3 0xc1d00145) | 478 + ~2380 routed | 1.6 (7.6) + ~6 | tree stores ~2380, doorbell 170, GSP 45 RPC (+133 falcon), BAR2 83 |
| Windows Sunshine x264 stream, 116 s (w3 0xc1d0019a) | 2217 + ~750 routed | 6.4 (6.7) + ~2 | BAR2 writes 2133, tree stores ~750, invalidate 26 |
| Windows without a desktop session, 677 s (C96 0xc1d0002f) | 720 + ~650 routed | 1.8 (5.1) + ~2 | PTIMER 360, `TIME` 360 (a 120 Hz hi-lo-hi pair), tree stores ~650 |
| Windows desktop start and the session's first ssh steps, 47 s (C100 0xc1d00044 − 0xc1d00089) | 21380 | 65 (74) | BAR2 writes 20567, invalidate 271, GSP 49 RPC |
| Windows boot (C93-C96, w1, same counts) | ~1 M per boot | ~27 s of vCPU | BAR2 0.83-1.0 M, PROM 80948, SEC2 25259, config 19075, PRAMIN 17535, ROM 15154 |

## Consequence for Leandro VFIO

### The ranked table

| # | Source | Linux, /s | Windows, /s | Cost | vCPU share (modelled) |
|---|---|---|---|---|---|
| 1 | Interrupt tree stores (exact mode) | 0 | Heaven ~5330, Superposition ~4570, NVENC stream ~2380, idle ~650 | ~27 µs, device few µs | Windows 3D 12-14 % |
| 3 | BAR2 writes (Windows, no memfd) | 0 | Heaven 1228, Superposition 525, x264 stream 2133, desktop start 20567, ~0.9 M per boot | 27-32 µs | Windows 3D 1.5-3.6 %, desktop start 58 % |
| 7 | Windows display USERD: `PUT`, ARMED, scanline, GET, cursor | kick page on | 3D ~330 (`PUT` 138, ARMED 90, winimm 45, scanline 45, GET 11-14); cursor 4 per move | `PUT` 48-66 µs device | Windows 3D ~1.7 % |
| 9 | Linux display FE acks (read-only display page stores, routed) | idle 60, benchmarks and stream 179-180 (3 per frame) | - | 1.2-2.3 µs device on train (280-1070 µs on 09-29) plus the exit | 0.7 % |
| 10 | Boot and recovery: PROM window, SEC2, PRAMIN, config, ROM | ~75k per boot | ~160k per boot (+ BAR2) | ~25-30 µs | ~2 s (Linux), ~5 s + BAR2 ~25 s (Windows) per boot, FLR or TDR recovery |

### The elimination plan: how the card avoids each round trip

| # | Spec-true elimination | Gain | Linux/Windows | Risk | Effort | Built? |
|---|---|---|---|---|---|---|
| 1 | The tree page as the VF's own memory: Windows on the tagged (read-write) page Linux uses; on the card these are posted MMIO stores to VF-local registers | −4.6-5.3 k traps/s in Windows 3D, ~12-14 % of a vCPU; −2.4 k/s in a stream | Windows | high: the tagged page gave TDRs at the first D3D11 device under QEMU (P37 arm 2), cause not found; exact mode was the fix | A/B under CH, then the TDR's cause | yes (Linux default) |
| 2 | BAR2 as memory: the Windows BAR2 memfd (BAR2 is a plain aperture on the card) | −0.5-2.1 k/s in 3D and streams, −20 k/s at desktop start, −0.9 M traps (~25 s of vCPU) per boot | Windows | medium: C80's 54 Xid 31 (PTEs the shadow walk missed); 1c31cac2 syncs before every re-plan; the Windows agent's A/B | A/B | yes |
| 3 | The clock as read-only memory: the usermode page and PTIMER page 0x9000 mapped read-only (the CH fork's read-only areas), `TIME` and PTIMER published as one aligned qword each from one clock; the doorbell at 0xbb0090 keeps its ioeventfds (fire inside a read-only slot, 1.91 µs); other stores trap as today | Linux −530-925/s (1.5-5 %); Windows −1.2 k/s in 3D, −720/s idle (~3 %); vkmark's vblank ISR loses 6 traps | both | medium: freshness (um_page publishes at most every µs while the reactor runs, stands still up to the hybrid reactor's 1 ms sleep); Windows readers of the pair unknown | moderate: a read-only mode for um_page.rs, a PTIMER page model with every readable register | half: um_page.rs (read-write), CH read-only areas |
| 6 | Doorbells: every guest token an ioeventfd (the card never traps a doorbell). Per-ChID eventfds shared by all runlists of that ChID, or more ChIDs on the hot runlists; the new token rows name the misses | Windows −170-500/s (~1.4 %) | Windows mainly | low | small | half: guest tokens (240) |
| 8 | Windows display: the kick page for windows and window-immediates, the ARMED half as read-only memory published at latch; scanline stays a trap (a counter cannot be memory without a clock) | −270/s in 3D (~1.4 %), less flip latency (`PUT` 48-66 µs) | Windows (Linux has the kick page) | medium: TDRs if kicks lag | moderate | half: kick page |
| 9 | The flush page as memory once the sync is cheap (a flush read orders posted writes on the card; it does no work) | Linux −240-1370/s (2-8 %) | Linux | medium: every doorbell then pays a sync (P1 run: ring to host doorbell 10 → 56 µs) | depends on 5 | yes: `LVFIO_BAR2_FLUSH_PAGE=memory` |
| 10 | Boot: the PROM window as read-only memory holding the VBIOS image; SEC2/PRAMIN loads posted (4) | Windows ~2-5 s and Linux ~1-2 s per boot and recovery | both | low | small | no |
