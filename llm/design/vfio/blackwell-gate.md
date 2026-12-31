<!-- SPDX-License-Identifier: MIT -->
# GB206 in pure emulation

The device presents the [RTX 5060 Ti capture](blackwell-gb206.md) and
[emulates FSP boot](gsp-boot-blackwell.md). No host GPU executes guest work.
The original 610.57.04 gate ended at the first channel allocation.
[Later tests](#4-status) cover 620.85.02 and Nova.

## 1. Stages

Each stage names what is read, where, and what passes. Every wall is read from the guest
dmesg and the device trace and fixed from the 610 source, never from a trace of a real card.

| Stage | Passes when | Read from |
|---|---|---|
| N0 device | the server log says `GB206 (BOOT_0 0x1b6000a1, driver 610.57.04) ... boot model on` and the guest name `Leandro VFIO RTX 5060 Ti-4G` | `$W/gpu.log` |
| N1 PCI identity | guest `lspci -nn -s <bdf>` shows `[10de:2d04] (rev a1)`, subsystem `1043:8a08`; `lspci -vvv` shows BAR0 64 MiB, BAR1 256 MiB 64-bit prefetchable, BAR3 32 MiB, I/O 128 B, ROM 512 KiB, and the capabilities PM, MSI and Express and nothing else (no vendor-specific capability, no MSI-X, no extended capabilities) | guest `lspci` |
| N2 driver load | `modprobe nvidia` returns 0, the log has no `RmInitAdapter failed`, `/dev/nvidia0` exists; the device trace shows the FSP sequence (`fsp: COT version 2 size 860`, `acr: fb ...`, `gsp: target mask released`), `doorbell 1: libos args PA ... (mapped)`, `queues linked`, and the init RPCs answered through GET_GSP_STATIC_INFO | `probe-<label>/guest-dmesg.txt`, `probe-<label>/device-trace.txt` |
| N3 nvidia-smi | `nvidia-smi -q` in the guest shows Product Name `Leandro VFIO RTX 5060 Ti-4G`, FB memory total 4096 MiB, VBIOS 98.06.1F.40.4A, no Xid in dmesg | guest `nvidia-smi -q`, dmesg |
| N4 first channel | the first allocation of a Blackwell channel class (BLACKWELL_CHANNEL_GPFIFO_B 0xCA6F or _A 0xC96F) returns status 0 in the device trace (`alloc: ... class 0xca6f ... -> status 0x0`); stop there | `uvm-<label>/device-trace.txt` |

Predictions before the 610 test:

- N1: nothing; the identity is the capture's (the unit test `config::tests::gb206_capture_without_msix`
  and the client selftest `--selftest ... --board-data rtx5060ti` pass on the build).
- N2, before kgspInitRm: the RmInitAdapter phases before the GSP boot read registers the
  Turing trace never showed (XAL/XTL windows, GB20x fuses, the display fuse of GB20x,
  PTOP). They latch and read 0 today. The first read that 0 does not satisfy is the first
  wall; its offset is in the trace summary as unnamed (chips/gb206/regmap.toml names the
  known ones).
- N2, the GSP boot: `boot_fsp.rs` answers the sequence of gsp-boot-blackwell.md section 2;
  the unit test `gb206_bootstrap_reaches_the_message_queues` runs it register by register.
  A wall here is an access that section misses.
- N2, after the queues: phase-5 controls the GB20x kernel RM asks and the TU106 dispatcher
  does not answer (the trace's `unanswered` list); BAR1/BAR2 page-table walks in the GMMU v3
  format, which `fb.rs` does not implement (`MMU_FORMATS_UNWALKED`, chip/mod.rs).
- N3/N4: FB accounting against the ACR layout the model computed (gsp-boot-blackwell.md
  section 6), and the channel class checks in `ctrl.rs`/`channel.rs` for 0xCA6F.

## 2. Preconditions

- A build of this tree: `cargo build --release -p vfio-user-nvgpu` (or the worktree build
  `target/gb206/release/vfio-user-nvgpu` through `LVFIO_SERVER`).
- `vfio/reference/gb206/gpu-0000_01_00.0/rom.bin` and `config-space.txt` in the tree the
  launcher runs from (the launcher and the device fail closed without them).
- The guest image has the GB20x GSP firmware of its driver: 610.57.04 maps GB20x to
  `gsp_ga10x.bin` (`src/nvidia/arch/nvalloc/common/inc/nv-firmware.h:97-104`), so
  `/lib/firmware/nvidia/610.57.04/gsp_ga10x.bin` must exist in the guest (the TU106 runs
  used `gsp_tu10x.bin`). Check with the `ssh` command below before N2.
- The guest's module options of [quickstart.md](lab-quickstart.md) section 2 step 3
  (`/etc/modprobe.d/leandro.conf`, `RmDisableGlobalCeUtils=1;RMDisableScrubOnFree=1;RmRcWatchdog=0`).
  Without `RmRcWatchdog=0` N2 fails at `numGpcs > 0` (section 5); the device warns about a
  missing key in its log (`WARNING guest registry ...`).
- vm3's state directory (`/var/lib/leandro/vfio/vm3`: rootfs.qcow2, seed.img) and its tap.
  Without a tap, the serial-console variant of the gate is
  `llm/runs/emu-regress-2026-09-25/README.md <dir> LVFIO_CHIP=gb206 LVFIO_FB_MIB=4096`
  on vm7 (its `guest-check.sh` covers N1 to N4).

## 3. The command

From the tree with this change (paths relative to it; `LVFIO_SERVER` only when running
the worktree build):

```sh
# N0/N1: start the device and the VM (pure emulation: no host RM, no reservation, no DMA table)
VM=vm3 LVFIO_TAP=lvfio3 LVFIO_IP=198.18.103.23 LVFIO_MAC=02:00:00:00:00:23 \
LVFIO_CHIP=gb206 LVFIO_BOOT_MODEL=1 LVFIO_FB_MIB=4096 \
tools/vfio-vm.sh up
VM=vm3 LVFIO_IP=198.18.103.23 tools/vfio-vm.sh wait
VM=vm3 LVFIO_IP=198.18.103.23 tools/vfio-vm.sh ssh 'lspci -nn -d 10de:; sudo lspci -vvv -d 10de:2d04; ls -la /lib/firmware/nvidia/610.57.04/'
# N2: load the driver, keep the guest log and the device trace of the window
VM=vm3 LVFIO_IP=198.18.103.23 LVFIO_CHIP=gb206 tools/vfio-vm.sh probe n2
# N3
VM=vm3 LVFIO_IP=198.18.103.23 tools/vfio-vm.sh ssh 'nvidia-smi -q | head -60; sudo dmesg | grep -iE "xid|nvrm" | tail -20'
# N4: UVM registration allocates the first channels
VM=vm3 LVFIO_IP=198.18.103.23 LVFIO_CHIP=gb206 tools/vfio-vm.sh uvm n4
VM=vm3 tools/vfio-vm.sh down
```

The tap, IP and MAC follow the vm2 pattern of [memory-model.md](memory-model.md) section 3;
use vm3's own values if they differ. `LVFIO_HOST_RM`, `LVFIO_RESERVE_VRAM`,
`LVFIO_HOST_EXEC` and `LVFIO_DMA=register` are refused with `LVFIO_CHIP=gb206`.
Evidence goes to `the blackwell- experiment<date>/` (the `probe-*`/`uvm-*` directories, the
`lspci` and `nvidia-smi` output, `gpu.log`), rows to the "Blackwell N gate" section of
[experiments.md](../../history/experiments-2026-09-29.md).

## 4. Status

2026-09-24: defined; the device side is built and unit-tested (GB206 identity, FSP boot to
the linked queues). First runs on vm1 (12:06-12:19, VM=vm1 LVFIO_TAP=lvfio1
LVFIO_IP=198.18.101.21 LVFIO_MAC=02:00:00:00:00:21, otherwise section 3): N0 and N1
pass; N2 reaches the GSP boot, the init RPCs, the static info and the phase-5 controls, and
stops at `kbusVerifyBar2_GB202` because the device cannot walk GMMU v3 BAR2 page tables
(experiments.md rows b1, b2). Preconditions learnt: the guest image needs `gsp_ga10x.bin`
(installed in vm1 from the host's 610.57.04 firmware directory).

2026-09-24, 12:31-12:51 on vm1 (rows b4 to b8): with the GMMU v3 walker, the heartbeat
model and four physical-RM answers from the capture (`src/chip/physical.rs`: device-info
table, CE physical caps, CE PCE masks, GR info) **N0 to N4 pass**: RmInitAdapter succeeds,
`nvidia-smi -q` shows "Leandro VFIO RTX 5060 Ti-4G" with 4096 MiB and VBIOS 98.06.1F.40.4A
(`the blackwell experiment`), and UVM's first channel
(BLACKWELL_CHANNEL_GPFIFO_B 0xCA6F, chid 1, COPY4) is allocated with status 0. Beyond the
gate, the first push did not complete and `UVM_REGISTER_GPU` hung in this 610 run.

2026-12-30, driver 620.85.02 in the guest: **N0 to N3 pass** (`nvidia-smi` shows the card with 4096 MiB,
0.4 s after `insmod`). Until then a 615 or 620 guest
stopped at `GspStatusQueueInit: msgqRxLink failed`, for two reasons: the FSP boot model did not
say where the libos arguments and the queue registers are, and it read `GSP_FMC_BOOT_PARAMS` with
the 610 offsets. The guest needs both GB20x firmware files, `gsp_ga10x.bin` and `ucodes_ga10x.bin`.
It asks for CCU and confidential-computing data, which are refused without harm.

2026-12-30, the first 620 UVM registration trace gets
past buffer registration with the GB206 access-counter answer from `g_uvm_nvoc.c`. UVM
publishes GP_PUT 1 and 2, then token `0x40010001` through its BAR1 Hopper usermode mapping;
the BAR1 PTE resolves to the VF-relative doorbell `0x30090` (`gb202/dev_vm.h:27-32`).
The software channel previously saw only a system-memory write at that address.
With the doorbell routed by runlist and ChID, the four COPY4/COPY7 channels release
their first semaphores; COPY4 then copies 16 bytes into UVM's new PD4 root and releases
its second semaphore. `regthree` returns NV_OK for three register/unregister pairs;
`regreloadtwo` unloads and reloads 620 NVIDIA and UVM with both `nvidia-smi` calls OK.
The subsequent `cuInit` still returns 100; its trace includes refusals of unrecorded
BINAPI `0x20810108` and BUS_GET_INFO_V2 `0x20801823` controls. No CUDA copy was tested.

For [Linux 7.4 Nova](nova-guest.md#linux-74), use board `rtx5060ti`.
The guest reported `Leandro VFIO RTX 5060 Ti-4G`.
Build the overlay with
`tools/nova-tlv.py /usr/lib/firmware/nvidia/gb206/gsp ROOT/usr/lib/firmware/nvidia/gb206/gsp`.
Pack the tree from `ROOT` as a newc archive, including the chip and GSP directories.

## 5. Pure emulation regressions of 2026-09-24

**Report.** The costume ladder ([costume-ladder.md](costume-ladder.md) section 2.1) found two
failures of pure emulation on main that the frozen main binary 7621cfb shows too: the TU106
no longer reached `RmInitAdapter succeeded` (`memmgrMemSet ... TRANSFER_FLAGS_PREFER_CE`
timed out, mem_mgr.c:445, then `memmgrInitCeUtils` mem_mgr.c:508, RmInitAdapter 0x25:0x65;
the device trace said `chid 2: VAS root unknown, nothing run`, `src/channel.rs:841`), and
this gate's GB206 stopped at `numGpcs > 0` (kernel_graphics_object.c:192) in `krcWatchdogInit`.
Both had passed the day before (section 4; the TU106 boots of the 615 transport).

**Bisect** (`llm/runs/emu-regress-2026-09-25/README.md`, 2026-09-25, VM vm7 without a network
device, no host RM, no reservation, no GPU; each commit built into `target/bisect`, booted
through a frozen copy of the HEAD launcher, verdict from the serial log). In the ladder's
rig, the declared good end 61e0b6a fails for both chips, and so does 6650623, the commit
where this gate was recorded as passing. In the rig of every other Leandro VFIO guest, the
declared bad end 7621cfb boots both chips, and so does main 541b9a9 (TU106 with the 610
and the 615 guest, GB206 N0 to N4). No commit between the ends changes the verdict in
either rig, so there was nothing to bisect.

**Cause.** The rig, not the device. The ladder's vm6 was a fresh overlay on the 610 image,
and that image has no `/etc/modprobe.d/leandro.conf`: vm0 to vm5 got it by the quickstart's
step 3 ([quickstart.md](lab-quickstart.md) section 2), the 615 base image ships it. Without the
three registry keys the guest RM runs work the device cannot serve yet:

- `RmDisableGlobalCeUtils` (interface/nvrm_registry.h:975-977, read at mem_mgr.c:331-335)
  absent: the kernel builds its global CeUtils and tests it with a CE memset (mem_mgr.c:445)
  on a channel whose VA space the software executor never learns (the CeUtils VAS gets its
  root through `COPY_SERVER_RESERVED_PDES` and is freed before the channel runs). This is the
  wall [mapping.md](mapping.md) section 9 measured on 2026-09-24 when it dropped the key on
  purpose; the TU106's failure.
- `RmRcWatchdog` (nvrm_registry.h:1584-1587, default enabled, read at kernel_rc.c:198-203)
  absent: `krcWatchdogInit` allocates a GR object, which needs a GPC in the floorsweeping masks
  (kernel_graphics_object.c:190-192); without a host, `INTERNAL_STATIC_KGR_GET_FLOORSWEEPING_MASKS`
  is answered with zero masks. The GB206's failure (its CeUtils test does not stop it first).
- `RMDisableScrubOnFree` (nvrm_registry.h:926, mem_mgr.c:204-208) absent: freed video
  memory is scrubbed through the copy engine.

The registry the device receives shows the difference: 40 `SET_REGISTRY` entries from the
ladder's guest, 43 from vm1 in this gate's runs (`the blackwell experiment`)
and from vm7 with the file. The first failure the ladder recorded before its own KGR change
(`pGrInfo` NULL, kernel_channel_group_api.c:914) is the same cause: with the keys, 61e0b6a
boots the TU106 although it still answered `INTERNAL_STATIC_KGR_GET_INFO` with NOT_SUPPORTED.

**Fix.** Nothing in the device's answers changed, so nothing was moved or re-categorised:
no family refusal, D rule, class database entry, RPC or channel ordering is involved.
- The rig: `prepare-vm7.sh` installs the quickstart's `leandro.conf` (step 2 of its README);
  vm6 itself is the ladder's and was left as it is (it needs the same file before its
  pure-emulation results can be compared with any other VM's).
- The device (dcce8ea) now reads the 610 guest's `SET_REGISTRY` table (`rpc::packed_registry`,
  generated/g_os_nvoc.h:222-235) as it reads the 615 `GSP_INIT` registry, traces every entry,
  and warns in the trace and in `gpu.log` for each of the three keys that is absent or wrong
  (`gspboot::missing_guest_keys`; unit tests `rpc::tests::set_registry_entries`,
  `gspboot::tests::guest_keys_the_device_needs`, and the captured 615 registry in
  `boot::tests::opt_in_registry_suspend_and_resume` gives none).
- A check without a GPU: `tools/emu-boot-check.sh` boots the TU106 in pure emulation to
  RmInitAdapter and nvidia-smi (vm7; `--driver 615` vm7-615, `--chip gb206`), names missing
  module options before the boot and prints the device's warnings on a failure; it exits 77
  with a SKIP note when Cloud Hypervisor, the overlay, the firmware or the check service in
  the image, or the ROM capture is absent. `tools/check.sh` runs it as the step `emu-boot`
  with `LVFIO_CHECK_EMU_BOOT=1` (reported as SKIP otherwise).

**Boots** (device dcce8ea, `llm/runs/emu-regress-2026-09-25/README.md`): the TU106 with the
610 guest and with the 615 guest reaches `RmInitAdapter succeeded` and nvidia-smi
(`tools/emu-boot-check.sh`, PASS both), and this gate's GB206 passes N0 to N4 on vm7 over the
serial console (N4: `alloc 0xca6f ... chid 1 ... -> status 0x0`). The costume ladder's six
pure-emulation rungs, rerun with the module options, all reach nvidia-smi as well (the run
README, "Ladder").
