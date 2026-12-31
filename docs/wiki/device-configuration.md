<!-- SPDX-License-Identifier: MIT -->
# Device configuration

One configuration of `vfio-user-nvgpu` serves every guest and both hypervisors. `--host-exec` switches on
everything host execution needs; pure emulation (nova, emu-boot) keeps its trapped paths. The 28 variables are
`VARS` in `crates/vfio-user-nvgpu/src/settings.rs`, the test `the_table_is_the_sources_list` keeps the table
equal to what the sources read. For users: [configuration](../configuration.md#variables).

## What --host-exec implies

- Flags: `--boot-model`, `--host-rm`, `--reserve-vram` and `--register-guest-ram`; naming them
  as well changes nothing (argument parsing in `crates/vfio-user-nvgpu/src/main.rs`).
- Refused: `--host-exec` with `--identity-dma-table`, and on a chip other than the host's TU106
  unless the board is a costume-ladder board with `host_chip = "tu106"`.
- On with host execution (each was a variable before):
  - every host channel on a shadow VA space (`MIRROR_CHANNELS`, `MIRROR_GR_SHADOW`, `MIRROR_BARE_CE`);
  - guest DMA addresses are GPAs, registered RAM at one linear IOVA offset (`GUEST_DMA_GPA`);
  - the interrupt page (`INTR_PAGE`) and the hybrid doorbell reactor;
  - the BAR1 pool, 8 to 32 MiB by the VRAM, and the host boost (`HOST_BOOST`);
  - since 2026-12-30: 64 doorbell tokens, the BAR2 memfd, the re-arm ioeventfd and its immediate answer, the
    usermode and invalidate pages, private USERD for channels with USERD in guest RAM, deferred contexts, the
    guest's framebuffer at 0, the fence over the Windows kernel range, a host BAR1 floor of 64 MiB, and with a
    display its status page, read-only.
- Always on: the CE shadow, the posted doorbell, the reads before the device lock, the shadow's
  coalescing, bulk free, region pool, gathers and worker, the untrapped-GPPut hold, the held
  invalidate, `MEM_OP` invalidates, the video object mirror, the BAR TLB, the forward cache,
  the linear IOVA, the compression clear, the pool pin, the deferred BAR2 memfd flush.
- Fixed values: BAR1 windows 8 x 4 MiB, host VRAM floor 1024 MiB, `LAUNCH_FAST` 2, map budget
  32768, ZBC entries 4, interrupt page sleep 1 ms and re-trigger 10 ms, reactor idle 200 us.
- Chosen by the device: the guest tokens (automatic with `--boot-model`), the reactor's core,
  the guest ABI (the guest's GSP boot decides, `--guest-abi` pins,
  [research: one-abi-binary-2026-09-28](../../llm/research/one-abi-binary-2026-09-28.md)).

## The five knobs

| Knob | Default | Values |
|---|---|---|
| VRAM: `--profile` / `--fb-mib` | 4096 MiB | a size |
| `--fb-slice /dev/nova-slice` | off | takes that VRAM from a slice of the host's nova driver; `--boot-model` only ([nova-host.md](../../llm/design/vfio/nova-host.md)) |
| Display: `--display` | off | flag |
| `LVFIO_COMPRESSION` | on where the host grants it (since 2026-12-25) | `off`, `slice` (real compression per VM slice, D16b; refuses to start without `--host-exec` and the host's grant). A Linux guest with `RMDisableScrubOnFree=1` runs without it |
| `LVFIO_DOORBELL_POLL` | `hybrid` with `--host-exec`, else `off` | `off`, `hybrid`, `spin`; `off` is refused while the interrupt page runs |
| `LVFIO_BAR1_POOL_MIB` | 8 to 32 with `--host-exec`, by the VRAM | 0 (none) or an even 2 to 128; refused without host execution |

## Removed variables

- 2026-12-30: 66 more, 28 are left. What was proven is always on: a pool token's doorbell without the
  device lock, the falcon's page and the BAR2 flush page as memory, the traps through shared memory, the
  direct interrupts, the shadow's 2 MiB blocks, the cached gathers, the slice clear, Landlock, the limits
  on time slices, preemption waits and host time. The experiments that were off and the finished
  diagnostics went with their code. `LEA_` names are not checked: a removed one has no effect.
- 2026-09-30: 54 removed: 42 became defaults, 11 were deleted with their code, and `LVFIO_WIN_COMPBIT`
  was retired by D16 (without compression the compbit store is refused, with it it is answered).
- Deleted: the fixed-layout BAR1 passthrough (design G, four variables), the token-less doorbell
  ioeventfd, the c2 GR experiment (`MIRROR_GR`, `MIRROR_CE=0`), `BAR1_POOL_WARM`,
  `DOORBELL_POLL_ADAPT_US`, `INTR_PAGE_VBLANK_SPIN_US`, `BAR2_MEMFD_SYNC_DOORBELL`, `GSP_FW_VERSION`.
- An unknown `LVFIO_` name ends the start with an error (`settings::unread`).

## The config block

- After the warnings and before the server starts, `config_block` in `main.rs` logs lines with
  the prefix `vfio-user-nvgpu: config:`:
  - `mode ...; chip ..., board ...; guest ABI ...`: host execution with its slot, or emulation with the host parts in use;
  - `knobs:` the VRAM size, the display, and the three variables, each marked `(set)` or `(default)`;
  - `paths:` shadow VA spaces, GPA DMA and host boost, the BAR1 windows, the interrupt page, doorbell
    and guest tokens, the MSI re-arm and GSP queue-head ioeventfds, the display, kick, usermode and
    invalidate pages, the BAR2 memfd, a zero-based FB;
  - `chip data:` the chip's recorded answers (their count, or `none for <chip>`: its
    unmodelled controls are refused) and the open RM export counts by driver version;
  - `open switches:` and `diagnostics:` the set members, or `none`;
  - `inputs:`, and `not read by the device (launcher settings or misspelled):`, only when non-empty.

## What still differs per guest

`leandro-vm` passes the VM's file, and the device derives these itself:

| Guest | Set | Why |
|---|---|---|
| Windows | `WIN_ACKS`, `WIN_DISPLAY_QUERIES`, `RUSD`, `LPWR_2806_OK`, `ACK_UNANSWERED` with `WIN_EXCEPT` | its driver asks controls that a Linux driver never asks; without the answers it stops with Code 43 |
| Windows | `HOST_CONTROL_OFFLOCK` | two frequent power queries without the device lock; it excludes `RPC_IOEVENTFD` |
| Windows under QEMU | `BAR1_POOL_MIB=16` | the tested value |
| Linux with `leandro_uvm` loaded | `LEA_UVM`, `LEA_OWN_TABLES` | managed memory on demand |

- `ACK_UNANSWERED` for every guest would make a Linux `nvidia-smi` show 0 instead of N/A for temperatures. Fifteen
  controls are what Windows really needs (2026-12-30); a fixed list of them is to replace the switch.
- A display flip costs one exit, because the display's status page is read-only: vkcube without a frame limit 2,562
  against 3,787 fps with a writable page; no difference at 60 Hz (2026-12-30, one run each). The writable page is gone:
  `nvidia-drm` warned about flip events with it.
- The nova gate runs pure emulation (`--boot-model`) with the guest ABI pinned to 570.

## Diagnostics and inputs

- Diagnostics (11): the profile and its output prefix, the access trace (off by default) and its size
  limit, the flight recorder, the soak interval, recorded host answers, the Windows bisect aids
  (`ACK_UNANSWERED`, `WIN_EXCEPT`), a dumpable process, the host layout override.
- `ACK_UNANSWERED` with `WIN_EXCEPT` is still part of Windows production.
- Inputs (2): `LEA_ROOT`, `LVFIO_GUEST_RAM_BYTES` (the guest RAM size for the linear IOVA).

## Depth

- `llm/runs/flags-2026-09-30/NOTE.md`: the 110 names, the rule, the evidence per default.
- [verification-methods](verification-methods.md): the gates that set the defaults.
