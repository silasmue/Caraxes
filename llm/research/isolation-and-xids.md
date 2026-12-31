<!-- SPDX-License-Identifier: MIT -->
<!-- SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de> -->
# Isolation and Xids

Scope: the isolation rules a Leandro VFIO device enforces on the shared RTX 2070 (reservation, comptags, privilege, teardown, scrub) and the catalogue of every Xid recorded, with cause and fix.

### Xid catalogue

| Xid | Trigger | Cause | Fix | Evidence |
|---|---|---|---|---|
| 32 PBENTRY (`intr0 0x00040000`) | first doorbell of each CE mirror | BAR1 is write-combined, the PBDMA fetched stale VRAM | `Window::flush` (`sfence` + read-back) before every host doorbell and TLB invalidate | run: the e5b2 experiment; execution.md §2 |
| 32 DEVICE (`intr 0x00800000`) x6, guest Xid 154 | first push of 6 UVM CE mirrors | `SET_OBJECT(GP100_UVM_SW)` on subchannel 5, a class refused to the mirror (0x1b) | UVM-SW channels stay in software (`Mirror::eligible`) | run: the e5b2 experiment (a2); exec-formats.md §1.0 |
| 32 x8 | GR mirror with a narrowed RM-internal range | host `TURING_COMPUTE_A` alloc refused 0x51, channel scheduled with its CE object only | abandoned for the shadow VAS | run: the e5b2 experiment (b2b) |
| 38 (`0000c597`) x9 | first compute push on a host GR channel (c1, c2) | FECS loads the host-built context, which the guest root does not map | GR channels on a host-managed shadow VAS (D17 route 4) | run: the e5b2 experiment (b2, d-gr-c2); execution.md §6 |
| 31 CE2 FAULT_PDE | fresh CE copy destination | the guest's register TLB invalidate never reached the physical TLB | `MEM_OP MMU_TLB_INVALIDATE` of the guest PDB from a privileged device channel | run: the e5b2 experiment (d-ce-token) |
| 32 METHOD (`intr 0x00200000`) | the invalidator's `MEM_OP` | privileged method on a non-privileged channel | allocate that channel under `CAP_SYS_ADMIN` | run: the e5b2 experiment (d-ce-inval) |
| 32 HCE (`intr1 0x8`) / PBENTRY | first CE `LAUNCH_DMA` | the per-doorbell 20 ms poll diagnostic disturbed the datapath | diagnostic opt-in (`LVFIO_MIRROR_DIAG=1`) | run: the e5b2 experiment (d-ce-inval2, d-core-fast) |
| 31 GR FE FAULT_PDE | first GR push on the shadow VAS | set-A page not yet mirrored | dynamic set-A mirror with unmap-before-remap | run: the e5b2 experiment (d-gr-launch5) |
| 31 FAULT_PDE x17 | a second CUDA context (gpu gate robustness) | one shadow VAS mirrored the wrong context | one `ShadowSpace` per guest root | run: the e5b2 experiment; execution.md §6 |
| 31 PRIV_VIOLATION (`GPCCLIENT_PROP_0`) x2 | Weston GL at 1080p | the 3D class's global context buffers collided with set A | size-0 promoted buffers excluded from set A | run: the display-e experiment (e14-e17) |
| 13 3D-Z KIND Violation | GNOME on the NVIDIA EGL | depth/stencil kinds dropped in the shadow mappings | kinds 0x01-0x05 passed as `NVOS46_FLAGS_PAGE_KIND_OVERRIDE` | run: the display-e experiment (e18, e19) |
| 31 FAULT_PTE (PROP_0) | one in six GNOME starts | the trapped GPPut store reached VRAM before the shadow worker applied the invalidate's plan | GPPut barrier (`gp_put_barrier`) waits for pending plans; 0 Xid in 5 + 5 GNOME starts after | display-e.md §9; run: the display-page experiment |
| 31 CE2 FAULT_PTE (cuda-hostreg, 719) | pinned buffer on swiotlb rounding-margin pages | the guest's alias IOVAs were missing from the device's table, the filter refused the leaves | device follows the guest's alias (`DmaTable::aliases_of`); before 2 Xid, after 0 | run: llm/runs/xid31-hostreg-2026-09-24/; memory-model.md §2 |
| 31 GPC FAULT_PDE VIRT_WRITE | cuDNN step or `allocburn.py` writing fresh 2 MiB regions while GR is loaded | USERD in the BAR1 pool: the GPPut store does not trap and the host channel ran before the shadow had the invalidate's mappings | invalidates of untrapped-USERD roots are applied before the guest continues (`untrapped.rs`); 20 of 20 on both guests, 0 Xid | run: llm/runs/xid31-pool-2026-09-25/; bar1-pool.md §9 |
| 32 (CE) + 13 Class Mismatch | GA106 costume, libcuda's first push | `SET_OBJECT` 0xC7B5/0xC7C0 in the method stream against TU106 engines | none: needs pushbuffer rewrite, the ladder stops | run: the costume-ladder experiment |
| 31 (guest 719) | deliberate store to an unmapped address | intended fault; the device posts no RC event | none needed | run: llm/runs/coverage-2026-09-25/README.md |
| 109 | deliberate kill -9 with a kernel running | a 3.2 s TSG preempt, the host's ctx-switch timeout | none; the next process works | run: llm/runs/coverage-2026-09-25/README.md |
| guest 143 | GH100 costume, pure emulation | FSP boot poll reads Hopper's `NV_THERM_I2CS_SCRATCH` at 0x200BC, not GB20x's 0xAD00BC | `chips/gh100/boot.toml` overlay | run: the costume-ladder experiment |
| guest 119 + 154 | 595 guest, pure emulation, nvidia-smi's 67396-byte control | the device used the 610 `maxRpcSize` (65520, 595 has 65488) | `ElementLayout::max_rpc_size()` | run: llm/runs/guest-driver-2026-09-24/ |

- Xid 38 is not defined in the open headers, which jump from 36 to 39 [615 tree: src/common/sdk/nvidia/inc/nverror.h:54-55].
- The guest kernel sets "OS reboot required" when a UVM-owned channel gets an RC, which is the guest Xid 154 of a2 [615 tree: src/nvidia/src/kernel/gpu/rc/kernel_rc_notification.c:256-262; llm/design/vfio/gsp-plan/events.md §R5].
- The device's own RC watchdog raises Xid 45 (`ROBUST_CHANNEL_PREEMPTIVE_REMOVAL`) on stalled guest GR channels, a device choice with no host engine reset [615 tree: src/common/sdk/nvidia/inc/nverror.h:61; llm/design/vfio/gsp-plan/d-device-model.md §Round 2].
- Guest-side Xids stay in the guest: `LOG_OOB_XID` is journaled with sanitized text and nothing goes to the host's OOB log [llm/design/vfio/gsp-plan/d-device-model.md §Round 2].

### Contained to the device pid

- A GSP-reported Xid is built inside GSP-RM and printed verbatim by the kernel RM with `pid=` and `name=` of the channel's owner, here `name=vfio-user-nvgpu` [615 tree: src/nvidia/src/kernel/gpu/gsp/kernel_gsp.c:849-883; llm/design/vfio/exec-formats.md §1.3; llm/design/vfio/display-e.md preamble].
- "Contained" means every host Xid line names the device process's pid, lands on that VM's own mirror channels, and leaves the host desktop working [llm/design/vfio/execution.md §6; docs/vfio/experiments.md §E5b part 2 (g)].
- Exception detail lines (ESR, "Class ... Mismatch") may carry the pid of whatever process was current in the interrupt path, or none: 24 of 40 lines in the GA106 run [run: the costume-ladder experiment].
- The P20 checker counts Xid containment per device, and a Xid on a device outside the pair under test counts as "not contained" [llm/design/vfio/parallel.md §3a, §8.4].
- Every host Xid of the untrapped-GPPut reproductions was on the device's own pid (615 pid 2861668, 610 pid 2951267), and the host watch saw no other kernel line [run: llm/runs/xid31-pool-2026-09-25/; llm/design/vfio/bar1-pool.md §9].
- The host desktop is judged by a host watch sampling host `nvidia-smi` (max 0.087 s over 70 samples on two VMs) [run: llm/runs/mapping-2026-09-24/].
- Host impact without any Xid is possible: 732088 refused host BAR1 mappings from a window leak, and a half-million-mapping VA teardown that timed out host `nvidia-smi` after 20 s and restarted the desktop's electron GPU process [llm/design/vfio/parallel.md §2.3, §2.4].

## Consequence for Leandro VFIO

- Every new run collects the host Xid lines since its start and compares them with the device pid, and stops at the first Xid outside it.
- A Xid on the device pid is a device bug with a VM-local blast radius; the fix goes into the mapping or ordering path, never into a host-side reset.
- Host resources without quota (BAR1, RM mappings, GPU lock time) need per-device budgets, because they break the desktop without raising a Xid.
- The reservation relies on the host's scrub on free, so a host with `RmDisableScrubOnFree` set is outside the supported configuration.

## Open

- The device does not yet refuse to reserve when `RmDisableScrubOnFree` is set, because an unprivileged client cannot read the key [llm/design/vfio/parallel.md §4b].
- There is no QoS: budgets exist for BAR1 only, not for time, channels or RM work [llm/design/vfio/parallel.md §6].
- Malicious guests are untested; every isolation run used the stock driver [llm/design/vfio/parallel.md §6].
- Idle interrupt forwarding runs at 331 MSIs per second from other VMs' work, and progress-gated forwarding is still in the backlog [llm/design/vfio/coverage-map.md §4 row 9].
- The 8 DMA addresses vm1's device refused in the mapping-tree concurrency check have no known source [llm/design/vfio/parallel.md §8.4].
- The third-VM refusal was not repeated on the mapping tree [llm/design/vfio/parallel.md §8.4].
- The VRAM store should close its BAR1 windows before the reservation is freed (two `RM_UNMAP_MEMORY` returned 0x33 after it) [llm/design/vfio/parallel.md §8.4].
- Holding only invalidate plans that map something new would recover the free cost of the untrapped-USERD rule (cuMemFree 64 MiB 791 to 2402 us) and is not built [llm/design/vfio/bar1-pool.md §9].
- What a stalled watchdog channel sends once `RmRcWatchdog` is on, including Xid 10 for a stalled vblank, is unmeasured (Q7) [llm/design/vfio/gsp-plan/d-device-model.md §8 Q7].
