<!-- SPDX-License-Identifier: MIT -->
# Device configuration

Since 2026-09-30 one configuration of `vfio-user-nvgpu` serves every guest OS. `--host-exec`
is a mode, not an OS: it switches on everything host execution needs, and pure emulation (nova,
emu-boot) keeps its trapped paths. Five knobs tune the device; 25 open switches wait for an A/B,
24 diagnostics and 3 inputs complete the list. The table is `VARS` and `REMOVED` in
`crates/vfio-user-nvgpu/src/settings.rs`, and the test `the_table_is_the_sources_list` keeps it
equal to the variables the sources read. Evidence: `caraxes/runs/flags-2026-09-30/NOTE.md`.

## What --host-exec implies

- Flags: `--boot-model`, `--host-rm`, `--reserve-vram` and `--register-guest-ram`; naming them
  as well changes nothing (argument parsing in `crates/vfio-user-nvgpu/src/main.rs`).
- Refused: `--host-exec` with `--identity-dma-table`, and on a chip other than the host's TU106
  unless the board is a costume-ladder board with `host_chip = "tu106"`.
- On with host execution (each was a variable before):
  - every host channel on a shadow VA space (`MIRROR_CHANNELS`, `MIRROR_GR_SHADOW`, `MIRROR_BARE_CE`);
  - guest DMA addresses are GPAs, registered RAM at one linear IOVA offset (`GUEST_DMA_GPA`);
  - the interrupt page (`INTR_PAGE`) and the hybrid doorbell reactor;
  - the BAR1 pool of 32 MiB (`BAR1_PASSTHROUGH=pool`) and the host boost (`HOST_BOOST`).
- Always on: the CE shadow, the posted doorbell, the reads before the device lock, the shadow's
  coalescing, bulk free, region pool, gathers and worker, the untrapped-GPPut hold, the held
  invalidate, `MEM_OP` invalidates, the video object mirror, the BAR TLB, the forward cache,
  the linear IOVA, the compression clear, the pool pin, the deferred BAR2 memfd flush.
- Fixed values: BAR1 windows 8 x 4 MiB, host VRAM floor 1024 MiB, `LAUNCH_FAST` 2, map budget
  32768, ZBC entries 4, interrupt page sleep 1 ms and re-trigger 10 ms, reactor idle 200 us.
- Chosen by the device: the guest tokens (automatic with `--boot-model`), the reactor's core,
  the guest ABI (the guest's GSP boot decides, `--guest-abi` pins,
  [research: one-abi-binary-2026-09-28](../research/one-abi-binary-2026-09-28.md)).

## The five knobs

| Knob | Default | Values |
|---|---|---|
| VRAM: `--profile` / `--fb-mib`, else `LEA_VRAM_PROFILE_MIB` | 4096 MiB | a size |
| `--fb-slice /dev/nova-slice` | off | takes that VRAM from a slice of the host's nova driver; `--boot-model` only ([nova-host.md](../vfio/nova-host.md)) |
| Display: `--display` | off | flag |
| `CARAXES_COMPRESSION` | on where the host grants it (since 2026-12-25) | `off`, `slice` (real compression per VM slice, D16b; refuses to start without `--host-exec` and the host's grant). A Linux guest with `RMDisableScrubOnFree=1` runs without it |
| `CARAXES_DOORBELL_POLL` | `hybrid` with `--host-exec`, else `off` | `off`, `hybrid`, `spin`; `off` is refused while the interrupt page runs |
| `CARAXES_BAR1_POOL_MIB` | 32 with `--host-exec` | 0 (none) or an even 2 to 128; refused without host execution |

## Removed variables

- 54 removed: 42 became defaults, 11 were deleted with their code, and `CARAXES_WIN_COMPBIT`
  was retired by D16 (without compression the compbit store is refused, with it it is answered).
- Deleted: the fixed-layout BAR1 passthrough (design G, four variables), the token-less doorbell
  ioeventfd, the c2 GR experiment (`MIRROR_GR`, `MIRROR_CE=0`), `BAR1_POOL_WARM`,
  `DOORBELL_POLL_ADAPT_US`, `INTR_PAGE_VBLANK_SPIN_US`, `BAR2_MEMFD_SYNC_DOORBELL`, `GSP_FW_VERSION`.
- A removed variable that is still set is ignored and named once at start:
  `vfio-user-nvgpu: config: WARNING <VAR>=<value> is no longer read (removed 2026-09-30: <what now>); ignored`
  (`settings::removed_warnings`). The Windows kit (`caraxes/runs/win11-2026-09-25/run44.py`,
  `DEV`) still sets some of them.

## The config block

- After the warnings and before the server starts, `config_block` in `main.rs` logs lines with
  the prefix `vfio-user-nvgpu: config:`:
  - `mode ...; chip ..., board ...; guest ABI ...`: host execution with its slot, or emulation with the host parts in use;
  - `knobs:` the VRAM size, the display, and the three variables, each marked `(set)` or `(default)`;
  - `paths:` shadow VA spaces, GPA DMA and host boost, the BAR1 windows, the interrupt page, doorbell
    and guest tokens, the MSI re-arm and GSP queue-head ioeventfds, the display, kick, usermode and
    invalidate pages, the BAR2 memfd, a zero-based FB;
  - `chip data:` the chip's recorded answers (their count, or `none for <chip>`: its
    unmodelled controls are refused) and the control table of its GSP-RM image;
  - `open switches:` and `diagnostics:` the set members, or `none`;
  - `inputs:`, and `not read by the device (launcher settings or misspelled):`, only when non-empty.

## Open switches per guest (production wrappers, 2026-09-30)

| Switch (default off) | Linux 615 | nouveau + NVK | Windows | A/B owed |
|---|---|---|---|---|
| `DOORBELL_TOKENS=64` | set | set | not set | pool tokens beside the guest tokens |
| `BAR2_MEMFD=1` | set | set | not set | none: slower on Windows (below) |
| `MSI_REARM_IOEVENTFD=1` | set | set | not set | Windows |
| `DISPLAY_PAGE=1` | set | not set | not set | Windows |
| `ALLOC_LAZY=1` | set | not set | not set | nouveau, Windows |
| `HOST_BAR1_FLOOR_MIB` (96) | 64 | 64 | 96 | host Vulkan with 64 MiB free |
| `SHADOW_USERD`, `DEFERRED_CONTEXT`, `FB_ZERO_BASED`, `SHADOW_FENCE` | not set | not set | set | Linux 615, nouveau |
| `WIN_ACKS`, `WIN_DISPLAY_QUERIES`, `RUSD`, `LPWR_2806_OK` | not set | not set | set | Linux (the card answers every OS alike) |
| knob `COMPRESSION` | `slice` | `slice` | `off` | Windows (D16) |

- Windows, measured on 2026-12-22 with driver 620.85.02 on a quiet host: `DISPLAY_PAGE=ro`, `USERMODE_PAGE=gpu`,
  `INTR_TAGGED_REARM=1`, `MSI_REARM_IOEVENTFD=1`, `SYSMEM_GPU_CACHE=1`, the tree page read-write (no
  `x_readonly_mmap_areas`) and `core_scheduling=off` for the vCPUs. Heaven 163.1 and 160.3 fps against 130.3 and
  129.7 with the tree page read-only and these switches off, Superposition 90.5 and 89.4 against 78.2 and 80.1.
  `BAR2_MEMFD=1` together with `COMPRESSION=slice` made each doorbell slower there (p50 313 to 322 us against 42 us).
  `BAR2_MEMFD=1` without compression is slow there too: 3DMark Time Spy graphics 1937 against 5260 with BAR2 trapped,
  a doorbell reached the card after 308 us on average (one run, other work on the host). It stays off on Windows.
- Windows, added on 2026-12-23: `HOST_CONTROL_OFFLOCK=1` with
  `WIN_EXCEPT=2080a70a,2080a709,2080a801,2080a02f,20803c01,2080a612,2080a613` (the last two
  are new, and `HOST_CONTROL_OFFLOCK` asks for them). The two power telemetry controls then reach the host
  without the device lock: 0.9 s of a Steel Nomad and Time Spy run instead of 35 s of Time Spy alone.
  `SYSMEM_GPU_CACHE=1` gathers scattered guest pages by itself; `CACHED_GATHER=0` maps them page by page, for an
  A/B run. `GR_CILP=1` faults (host Xid 44).
- Linux keeps `DISPLAY_PAGE=1`: `ro` has no kick page, and vkmark with immediate present fell from 6520 to 1651.
- `EMU_GR` and `PREFER_RECORDED` act only in pure emulation (Windows bring-up); `EMU_GR` breaks
  the Linux emu-boot. Both, `WIN_ACKS` and `LPWR_2806_OK` answer from the chip's recorded
  data, so they act only on TU106 and the ladder chips on top of it.
- On by default since 2026-12-26: `BAR_SHMEM`, `GSP_PAGE`, `RPC_IOEVENTFD` (not with `HOST_CONTROL_OFFLOCK=1`)
  and, with `BAR2_MEMFD=1`, `BAR2_FLUSH_PAGE=memory`. `0` or `trap` gives the trap back. They replaced the
  host module `leandro_kvm` ([comparison](../vfio/leandro-kvm.md)).
- Built, off, set by no wrapper: `USERMODE_PAGE`, `SYSMEM_GPU_CACHE`, `INVALIDATE_PAGE`,
  `CLOCK_KICKS`, `CLOCK_SLICE_US`, `INTR_GATE_MS`, `INTR_TAGGED_REARM`, `DISPLAY_SINGLE_ACK`,
  `LEGACY_CACHEABLE`, `EXT_CONFIG`.
- `INTR_DIRECT` is on with the interrupt page (host execution); `0` gives the interrupts back to
  the reactor.
- Interrupt tree mode is a launcher choice: the Windows wrappers map the tree page read-only in Cloud
  Hypervisor (exact mode), Linux keeps it read-write (tagged mode).
- The nova gate runs pure emulation (`--boot-model`) with the guest ABI pinned to 570.

## Diagnostics and inputs

- Diagnostics (24): the profile and its output prefix, the access trace filter, launch timing,
  the soak interval, mirror, shadow-channel and semaphore diagnostics, the deferred API capture,
  the shadow reference modes (full resync, re-read), kernel payload dumps, recorded host answers,
  the Windows bisect aids (`ACK_UNANSWERED`, `WIN_EXCEPT`, `WIN_ACK_EXTRA`, `WIN_DISP_CAPS`),
  an unplugged display, the isolation scan, fault and self-test injection, the host layout override.
- `ACK_UNANSWERED` with `WIN_EXCEPT` is still part of Windows production.
- Inputs (3): `LEA_ROOT`, `CARAXES_GUEST_RAM_BYTES` (the guest RAM size for the linear IOVA),
  `LEA_GPU_NAME_FORMAT` (`transport` or `legacy`, shared with v1; [identity-and-costume](identity-and-costume.md)).

## Depth

- `caraxes/runs/flags-2026-09-30/NOTE.md`: the 110 names, the rule, the evidence per default.
- [verification-methods](verification-methods.md): the gates that set the defaults.
