<!-- SPDX-License-Identifier: MIT -->
<!-- SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de> -->
# Isolation rules

The host desktop and the other guests share the card with every VM. These are the rules a
Leandro VFIO device enforces so that a guest reaches only its own memory and its faults
stay its own, what they rest on, and where Leandro VirtIO's boundary differs. Malicious
guests are untested in both; every isolation run used the stock driver.

## The rules (Leandro VFIO)

| Rule | Statement | Enforced by | Evidence |
|---|---|---|---|
| D11 VRAM slice | the device reserves a fixed, contiguous range of the card's VRAM sized to the profile, and refuses when the host would be left without enough free VRAM | one `NV01_MEMORY_LOCAL_USER` FIXED_ADDRESS allocation per VM at its slot; no floating fallback; 1024 MiB host floor | a third 2 GiB VM refused with a 455 MiB shortfall while two ran; every FB access outside `[B, E)` counted, 0 in every run |
| D16 comptags | without compression (the default) no guest comptag line reaches the host; with `CARAXES_COMPRESSION=slice` (the Linux gates) compression stays inside the VM's slice | off: every FB, memsys and caps answer says no compression, a PTE filter maps only uncompressed kinds with COMPTAGLINE 0, a leaf of a compressible kind as its uncompressed twin, an audit sweep after each gate; slice: Turing's 1:1 comptag mode derives the line from the physical address | the audit read only kinds 0x00 and 0x06 with comptagline 0 over 924737 PTEs of two VMs; Windows' kind-0x09 surfaces, refused until 2026-12-22 and not touched by the desktop (no fault at their VAs): 3744 to 4741 leaves per session in runs C100 to C113 (2026-09-30), 15494 leaves in one VA space in the Steel Nomad run S5-pool0 (2026-10-13) |
| D17 shadow tables | the GPU walks only the device's validated copy of the guest's tables; the guest stays bare metal | `resolve_leaf`; GR and CE on the filtered shadow; no host channel on a guest root | 400 of 400 channels on shadow VA spaces, 0 `DMA_SET_PAGE_DIRECTORY` on a guest root |
| D18 reachable set | the GPU may reach only this VM's slice and guest-RAM pages the device registered | the registered-descriptor table, `GuestMemory::translate`, the swiotlb alias check | the cross-VM pattern test found 0 records and 0 non-zero words in both directions |
| private pages | the top 512 KiB of the slice (the invalidator's and the device CE's tables, rings and USERD) is no guest memory | the software CE's range, the shadow's leaves, trapped BAR1 and BAR2 accesses, the BAR2 memfd and PRAMIN stop below it (`devce.rs` `PRIVATE_AT`, `fb.rs` `bar_access`); so does every address a channel or a display record names (`fb.rs` `read_guest`, `write_guest`: page tables, semaphores, inline data, USERD) and the USERD of a mirrored channel (`mirror.rs`) | fixed in 8dbce31a and, for channels, records and USERDs, in c40bf8fa: before, a guest could have pointed an ADMIN host channel's PTEs at any host VRAM |
| D12 privilege | the device runs unprivileged and raises `CAP_SYS_ADMIN` on one thread only around named controls | `setcap cap_sys_admin+p` on its copy; windows around `GET_SURFACE_PHYS_ATTR`, `DMA_SET_PAGE_DIRECTORY`, `GPU_PROMOTE_CTX`, the invalidator's `MEM_OP` | the RM refuses a PRIVILEGED control below `USER_ROOT` (`osIsAdministrator`, `escape.c`, `control.c`) |
| confinement | after the start-up, before the first message of a guest, the device process gives up what it no longer needs: files only in its run directory, the NVIDIA device files and `/proc`, no network, no foreign socket, signal or mount (Landlock), no core dump, no debugger; a seccomp filter knows the system calls of the running device and logs or refuses (`CARAXES_SECCOMP=1`) every other | `confine.rs`, the same for all threads | the unit test runs a confined process; the 620 guest boots, is restarted twice and answers `nvidia-smi` in pure emulation with the filter refusing, no call logged (2026-12-22) |
| channel privilege | a guest channel's privilege never becomes host privilege | every host mirror is allocated with `NVOS04_FLAGS_CHANNEL_DENY_PHYSICAL_MODE_CE`; the guest kernel's privileged copy channels run in the software executor | a Windows copy channel mirrored unprivileged took host Xid 32 (`HCE_PRIV`) on its own channel at its first physical-mode `LAUNCH_DMA` ([research: windows-2026-09-27](../research/windows-2026-09-27.md)); the rule per channel: [software-executor](software-executor.md) |
| refusals | registers, bus, power, clocks, ECC, NVLink, profilers and other clients' state are refused in the GSP role | the D DENY rows, the public-control filter of B forwards, `GPU_EXEC_REG_OPS` answering `NOACCESS` | [gsp-control-categories](gsp-control-categories.md) |
| scrub | the slice is scrubbed by the host before the next owner, and cleared by the device at the start, at the exit and between two clients | the host's scrub on free (`PMA` without `SKIP_SCRUB`, `phys_mem_allocator.c`; on by default, the device refuses to start where `/proc/driver/nvidia/params` turns it off); `hostmem.rs` `clear_slice` (`CARAXES_SLOT_CLEAR`) | the 2 GiB free returned in 1 ms, the next allocation waited 23 to 38 ms, a sampled scan read 0 pattern records |
| teardown | fail closed: mirrors, descriptors, reservation, client, stop at the first failure | `FAIL-CLOSED teardown`, exit status 3, the reservation kept | 4096 MiB stayed pinned, the host RM freed the client with 0 Xid |
| budgets | host resources without quota get per-device budgets | BAR1 windows 2 x 16 MiB and the BAR1 pool (`CARAXES_BAR1_POOL_MIB`, 32 by default); 32768 live mappings; a host BAR1 floor (`CARAXES_HOST_BAR1_FLOOR_MIB`, Linux 64, Windows 96); channels, groups, VA spaces, time slices and host driver time ([host-resources](../vfio/host-resources.md) §8) | a window leak produced 732088 refused host BAR1 mappings without a Xid |
| containment | every host Xid names the device pid and lands on the VM's mirrors | the run checker compares Xid lines with the device pid and stops at the first outside it | the catalogue in [research/isolation-and-xids.md](../research/isolation-and-xids.md) |

- Sources: [research: isolation-and-xids](../research/isolation-and-xids.md) (D11 to D18,
  scrub, teardown, containment); [research: windows-findings](../research/windows-findings.md)
  (the private pages, the security fix of 2026-09-29; Windows D16, step 23);
  [research: compression-isolation](../research/compression-isolation-2026-09-28.md) (the
  slice); [flags](../../caraxes/runs/flags-2026-09-30/NOTE.md) (windows, pool, floors).

## What a guest can never do

- Map VRAM outside its slice, the device's private pages, or RAM it did not get registered.
- Choose a compressible page kind or write a comptag line outside its slice.
- Ring a channel that is not its own; a pool token or a guest token names only its channels.
- Run physical-mode copy work on the host GPU.
- Read or write the card's registers (`GPU_EXEC_REG_OPS` returns the three boot ids from
  the model and `NOACCESS` for everything else) or change the boot identity.
- Reach GSP-RM's bus, power, clock, ECC, NVLink, MIG, confidential-computing or profiler
  paths.
- See another VM's memory, or the desktop's, through any control the device forwards.

## What the rules do not give

- No QoS: budgets exist for BAR1 and mappings only, not for GPU time, channel count or RM
  work; a VA teardown of half a million mappings once stalled the host's `nvidia-smi` for
  20 s without any Xid. With graphics WFI a guest context can hold GR up to the host's
  4.29 s switch timeout, freezing the host desktop until Xid 109
  ([research: gr-preemption](../research/gr-preemption-2026-09-29.md)).
- A read of VA the shadow left unmapped can stall the host instead of faulting. A sparse
  range (an invalid, volatile entry in the guest's tables: the card reads zero) had no
  mirror until 2026-10-13. On Linux B with that shadow (e3560c64) the first case of
  `caraxes/tools/vk-sparse`, a GPU copy from an unbound region of a sparse buffer on guest
  chid 7, timed out in the guest, and the host logged no Xid 31 but Xid 109 (`CTX SWITCH
  TIMEOUT`, device pid 1708143, channel 0x32, Info 0x5c036: the switch from TSG 54 to host
  TSG 5 not acknowledged within the 4.29 s default); the host desktop froze for about 4 s
  (run L1, 11:04:02). With the mirror (8dbc9777, and b4e92960 in run L4) the same program
  passes 14 of 14 without a host line (run L2). The gap stays for the sparse VA the mirror leaves out, which is
  still unmapped on the host: a piece the host refuses (VA its own buffers hold), set B, VA
  outside the layout or above 2^47, past 4096 sparse objects per VA space, and the objects
  a sync replaces, until that sync ends ([vfio/memory-model.md](../vfio/memory-model.md)
  §8.3; L2 had none: 0 refused, 0 bytes left out). Why the copy stalled GR where a GR read
  of VA 0 on Windows takes a clean Xid 31 is open. Do not run `vk-sparse` against a device
  without the mirror. Records: `/mnt/vmstore/caraxes/runs-2026-10-13/sparse/`.
- Host VRAM outside the slice: the shadow VA spaces' page tables and the host GR contexts
  (about 450 MiB beside a 4 GiB Windows slice, P34). Under host VRAM pressure a shadow map
  got `NO_MEMORY` and the guest's own context took Xid 31, a failure a real card never has
  ([codec matrix](../../caraxes/runs/codec-2026-09-30/matrix.md), l2).
- Timing side channels: the host's non-stall notifier is host-wide, so an idle guest sees
  the desktop's completions as interrupts ([interrupts](interrupts.md)); the host API has no
  per-channel non-stall event. With compression on, the host's ZBC table is shared: a guest
  can learn whether a slot is free; each VM may use 4 entries beside the chip defaults, and
  an entry another tenant holds is counted and answered as a new one
  ([research: zbc-host-table](../research/zbc-host-table-2026-09-28.md)).
- No adversarial test yet: a fuzzing guest against the GSP dispatcher and the shadow filter,
  a hostile page-table writer and a doorbell storm are the missing tests.

## Leandro VirtIO's boundary

- The VM is the policy boundary; the guest kernel separates guest processes. The backend
  validates request sizes, pointer spans, descriptor metadata and memory ranges, resolves
  tokens to backend-owned FDs, charges a pin budget and blocks 34 controls and the
  capability-FD classes.
- Remaining risks named in [security.md](../virtio/security.md): foreign RM handles through DUP and
  UVM imports, unannotated pointer fields, backing-page release without a reference ledger,
  no partition of the card. Hostile-guest containment is not established.

## Depth

- [research/isolation-and-xids.md](../research/isolation-and-xids.md): the rules with their
  lines and every Xid with cause and fix.
- [vfio/parallel.md](../vfio/parallel.md): the parallelism proof (slots, pattern test,
  scrub, fail-closed teardown, the refused third VM).
- [vfio/memory-model.md](../vfio/memory-model.md) §3, §7.4: privilege and the fail-closed argument.
