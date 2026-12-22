<!-- SPDX-License-Identifier: MIT -->
<!-- SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de> -->
# Handoff, 13 October 2026

One day of parallel lanes on Leandro VFIO: why Windows and Linux guests render at a quarter of
native, what the device acknowledges without applying, and compatibility for other cards.

- Work line: `codex/windows-3dmark-2026-10-04` at `df30ffd3`. Every lane branches from it.
- Nothing is merged and nothing is pushed. No lane passed the four-guest gate.
- Private notes with all evidence paths: `/mnt/vmstore/caraxes/re/NOTES.md`.

## Result

- No frame-rate gain. Fire Strike in the Windows guest stays at 19 to 21 fps (graphics test 1) and
  31 to 35 fps (test 2), graphics score 5400 to 5950. Public results of a desktop RTX 2070 are
  22400 to 23700 points, about 100 fps in the mean of both tests.
- One fault is fixed and shown fixed in its own test: a guest read of a sparse range.
- Two claims made during the day were withdrawn: the ZCULL bind as the cause of the frame rate, and
  the host compositor as the main loss.
- The open frame-rate lead is the GPU cacheability of guest RAM. Its mechanism is measured; the
  A/B is not done.

## Lanes

| Branch | Head | What it holds | State |
|---|---|---|---|
| `sparse-mirror-2026-10-13` | `48c8a209` | guest sparse ranges mirrored as sparse host objects; `caraxes/tools/vk-sparse` | works on Linux and Windows; not gate-ready |
| `zcull-bind-2026-10-13` | `409f4415` | the guest's ZCULL bind applied to the host context, behind `CARAXES_ZCULL_BIND`, default off | gain not shown; Fire Strike unstable with it on |
| `chips-2026-10-13` | `bdec2eb1` | recorded answers as chip data; class lists and control tables per chip; TU106 runlist ids from the captured `NV_PTOP` | TU106 Linux leg passed |
| `audit-2026-10-13` | `8cae3352` | the audit note, doc corrections, corrected labels | text only |
| `kmd-runlist-diag-2026-10-13` | `7ca014d5` | diagnostic for the Windows driver's runlist control, on top of the audit branch | diagnostic |
| `l2-cache-2026-10-13` | `d4155aee` | leaf census, per-draw probe, `CARAXES_SYSMEM_GPU_CACHE`, default off | do not merge the switch |
| `steel-nomad-diag-2026-10-13` | `ae6a6bee` | sparse census diagnostic; the Windows kit accepts `WIN_BAR1_POOL_MIB=0` | small |
| `handoff-2026-10-13` | this file | | |

Worktrees: `/mnt/vmstore/caraxes/wt-{sparse,zcull,chips,audit,l2,sn,report}`.

## Frame rate: what is known

Measured:

- The device process is not the bottleneck: about one doorbell per frame, about 10 % of wall time
  in trapped accesses (run C220).
- Host GPU counters during graphics test 1 (the other agent's captures, analysed today): the
  engine is busy, but shader instruction issue sits at its floor in 61 % of the busy samples. By
  inference from these counters the shading of a frame fits into about 10 ms of a 54 ms frame.
- A draw costs about 47 us against under 9 us native, at 850 to 1100 draws per frame. In the
  stalled time the busiest path is the card's reads of guest RAM over PCIe.
- Test 1 is slower than test 2 here. On real cards it is the faster one.

Ruled out as the main cause:

- The host compositor. It takes the engine once per monitor refresh (144 Hz). Bound for render
  seconds: at most about 18 %, about 5 % by the folded counters.
- The ZCULL bind. Test 1 stays at 19.6 fps with it.
- The Windows driver's runlist control `0x20801111`. The list does not change during the tests.
- BAR1 pool size and server polling (the other agent's C220 to C222).

The lead (`docs/research/l2-cache-sysmem-2026-10-13.md` on branch `l2-cache-2026-10-13`):

- The device registers guest RAM without `NVOS02_FLAGS_GPU_CACHEABLE`, so the host maps every
  guest-RAM page volatile. The guest PTE's volatile bit is not read.
- Fire Strike leaves the volatile bit clear on about nine tenths of its system memory: 58 to
  67 MiB in test 1, 35 MiB in test 2.
- Per-draw probe (`tools/windows/d3d11-draw-timing.ps1`): refetching the same 3.84 KiB per draw
  costs 2.0 to 2.1 us from guest RAM against 0.057 us from video memory. Fire Strike loses about
  38 us per draw, so the probe shows the mechanism, not the size.
- The A/B is not done: the switch-off arm gave no Fire Strike result twice (UI automation, host
  load), so the switch-on arm never ran.

Risk of the switch as it stands:

- The guest flushes the card's L2 at every TLB invalidate (27898 times in one session). The device
  drops these. The host RM on this chip neither writes back nor invalidates at unmap or free.
- With the switch on, dirty L2 lines of guest RAM can therefore be written into reused guest
  pages, and after the device exits into an unmapped or reused host IOVA.
- Forward the flushes first. Until then the switch runs only on a throwaway disk overlay and with
  the user's explicit consent.

## What the device acknowledges without applying

Full table: `docs/research/silent-acknowledgements-2026-10-13.md` on branch `audit-2026-10-13`.
The items that matter:

- Sparse entries: dropped by the shadow. Fixed on the sparse lane.
- ZCULL bind: recorded only. Built, off by default.
- Graphics preemption: off since `9dffdabb` (2026-09-29), also on `main`. Every mirrored GR context
  runs in wait-for-idle. Windows asks for it (57 binds acknowledged in one session), Linux does
  not. Even switched on nothing would bind: the slot VA lies outside the shadow address space.
  Four doc passages said it was on; they are corrected on the audit branch.
- Guest RAM cacheability and the guest's L2 maintenance: see above.
- The Windows driver's runlist control: membership and the 11:1 interleave are not reproduced; for
  about 14 s after desktop start parked contexts keep running on the host.
- PTE read-only and privilege bits, compressible kinds with compression off, context-share and
  runqueue flags: listed, not worked on.

## Host isolation

- Without the mirror, a guest read of a sparse range stalls the graphics engine until the host's
  4.29 s context-switch timeout (host Xid 109, run L1 at 11:04). The host desktop froze for that
  time. With the mirror the same test passes 14 of 14 without a host line.
- The general gap stays: a guest context that does not drain holds the engine, because graphics
  preemption is off.

## Steel Nomad, fault at VA 0

- The guest's PTE at VA 0 is plain invalid, not sparse. The mirror does not change the fault.
- In 10 of 15 older runs, and in today's S5, compute-only channels of the same D3D12 device hold
  the same fault record. They have no MME data RAM, which weakens the macro explanation.
- The BAR1 pool is not the cause: the same fault with `WIN_BAR1_POOL_MIB=0`.
- `0x20801111` returns no data and is not called in the 83 s before the fault.
- Every D3D12 capture so far predates the decoder fixes of C136.

## Other cards

Gate batch on `chips-2026-10-13` (15:05 to 15:13, evidence in
`/mnt/vmstore/caraxes/runs-2026-10-13/chips/`):

- Pass: TU106 in pure emulation, TU106 Linux 615 kick-smoke, TU104, GA106, AD106.
- Fail: GB206, GB206 on TU106 and GH100. The 615 guest never gets its status queue;
  `chip/boot_fsp.rs` has no `libos_args_pa()`. The same code is on the work line; the earlier
  passes were with the 610 guest. Not measured with the base binary.
- Fail: GA100 (one register missing), TU106 as a vGPU id (expected: the open driver refuses it).
- A ladder chip now answers its class list from its own data and labels the 303 recorded answers
  it borrows from the TU106 capture.

## Measuring on this host

- The host ran another project's builds all day, load 6 to 40. CPU-bound numbers scatter by a
  factor of two and more, and the guest stops answering ssh under load.
- The depth probe is bimodal without the ZCULL bind: 35 or 78 us per sample, by what else switches
  contexts at that moment. A before and after in different sessions proves nothing.
- 3DMark by UI automation is fragile: its system scan hung in several sessions after 15:50, a
  screenshot step that activates the window aborts a running test, and an unchecked click once
  landed on a "buy" button (nothing bought, the VM was stopped).
- The Windows lab image had three unclean shutdowns after display-driver timeouts with the ZCULL
  bind on.
- `locks/vmlock.sh` is first come, first served since 14:53. `locks/priority` names the one guest
  that may start next; a lane must not write it itself.

## Manual session with the cache switch on

- Run M2, 17:01 to 17:14, by the user over Sunshine and Moonlight, on a throwaway disk overlay.
- The switch acted: 11879 guest-RAM leaves (46 MiB) mapped cacheable.
- `Sunshine.exe` aborted once at 17:05:13, at the start of a 3DMark test (exception `0x80000003`
  in `KERNELBASE.dll`). No display-driver timeout, no host line, no 3DMark result.
- Whether the switch caused the abort is open: the same session with the switch off was not run.
- The lab disk is unchanged. The overlays of M1 and M2 are kept beside it
  (`win11.manual-M{1,2}-cache-on.qcow2`, 0.6 GiB each) and can be deleted.

## Next

1. Cache lead: forward the guest's L2 flushes to the host, then the A/B on a quiet host. First the
   per-draw probe (the shared-data row must move), then Fire Strike off and on.
2. ZCULL: depth probe off and on under the same forced context switch; the cause of the
   display-driver timeouts.
3. Sparse: kick-smoke on `b4e92960`, Windows D3D11 stages and Heaven, nova, nouveau; the two slow
   glmark2 runs on the mirror (B1, L3).
4. Graphics preemption: a VA design for the five buffers, then switch it on.
5. FSP-boot chips with the 615 guest; the GA100 register.
6. Decisions that are the user's: a host-side counter capture during test 1 (names the stalled
   pipeline stage), reading the PBDMA map from the card, the host key that enables the PTE audit.
7. Unchanged from before: Leandro `main` sync, command-line options instead of environment
   variables, the Windows disk flatten, the vkmark regression on nouveau, SotTR on Linux.

## Left on disk

- Staged binaries with `-cap` copies in `windows-plain/CH-build/`: `sparsemirror-8dbc9777`,
  `sparsemirror-b4e92960`, `zcull-cda3f57c`, `zcull-base-df30ffd3`, `chips-bdec2eb1`,
  `kmdrunlist-80c964eb`, `l2diag-fb964c74`, `l2cache-340bbb9b`, `sparsediag-e3560c64`.
- Run data: `/mnt/vmstore/caraxes/runs-2026-10-13/` and `/mnt/vmstore/caraxes/zcull-2026-10-13/`.
- `/mnt/vmstore`: 115 GiB free at 17:15.
