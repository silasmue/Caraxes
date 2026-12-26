<!-- SPDX-License-Identifier: MIT -->
# `leandro_kvm` and what does the same without it

[`leandro_kvm`](../../host-module/leandro_kvm/README.md) answers register accesses inside KVM
(`LEA_KVM=1`, off by default). On 2026-12-26 every use of it was compared with a way that needs no
host module. None is left where the module is clearly faster. Nothing else of the device depends on
it: own page tables, the invalidate and doorbell pages, compression, the BAR1 pool and the time slices
never used it. Managed memory needs [`leandro_uvm`](managed-memory.md), another module.

| What the module does | Without it | Switch |
|---|---|---|
| Interrupt tree window | nothing: never used, Cloud Hypervisor refuses it because the page is mapped | - |
| BAR2 stores, posted (Windows; about 2 million per session, 5.9 million with Steel Nomad and Time Spy) | a trap through memory shared with the VMM instead of the socket | `CARAXES_BAR_SHMEM=1` |
| BAR2 flush reads (Linux) | the flush page is memory, a doorbell compares its own channel's pages ([rule 4](bar2-memfd.md)) | `CARAXES_BAR2_FLUSH_PAGE=memory` |
| GSP queue registers (Linux 615 and later) | loads from a page the guest only reads, the queue head as an eventfd of KVM | `CARAXES_GSP_PAGE=1`, `CARAXES_RPC_IOEVENTFD=1` (not with `CARAXES_HOST_CONTROL_OFFLOCK=1`, so not on Windows) |

## Measured

RTX 2070, driver 620.85.02, Cloud Hypervisor `a333137c5`, 8 vCPUs. The variants took turns, no new host
Xid.

**Windows**, devices between `8270ecc9` and `947b9391`, 5 GiB of video memory (Superposition 2.5 GiB):

| | Without the module | With it |
|---|---|---|
| Superposition 1080p medium, fps | 108.6, 108.7 | 108.2, 108.3 |
| Steel Nomad | 1936, 1913 | 1912, 1915 |
| Time Spy, total | 7394, 7441 | 7375, 7382 |
| Time Spy, graphics | 7968, 7987 | 7973, 7938 |
| Time Spy, CPU | 5253, 5365 | 5177, 5285 |

Time Spy ran on a quiet host. With builds on half of the CPUs its CPU score was about 4300 in three
of five runs, with and without the module.

**Linux**, medians. Allocations without `leandro_uvm`, two runs each:

| | Without | Without, flush page trapped | With the module |
|---|---|---|---|
| allocate / free 1 MiB, us | 57 / 78 | 101 / 134 | 63 / 92 |
| allocate / free 64 MiB, us | 101 / 147 | 173 / 252 | 122 / 170 |
| PPO, steps/s | 110 k, 109 k | 106 k, 113 k | 112 k, 110 k |

With `leandro_uvm` all three are equal: 50 / 44 us for 1 MiB.

A program's start, eight starts each. They scatter by 20 to 80 ms, so only `cuInit` is a clear
difference:

| ms | With the GSP page and the eventfd | Without both | With the module |
|---|---|---|---|
| `cuInit` | 8.6 | 11.0 | 7.3 |
| create the context | 99 | 120 | 114 |
| destroy it | 62 | 76 | 67 |

## Guests

All four ran without the module on 2026-12-26, device `947b9391`, with the switches of the table:

- nouveau with NVK and nova: the same checks pass as with the older binary.
- Linux 620 with `leandro_uvm`: 47 CUDA, PyTorch and managed-memory tests pass. `managed-oversub` runs the
  guest out of memory, with the module too. The host's four Xid 31 are the test that reads an illegal address.
- Windows without the eventfd: Superposition 110.3 fps (one run), no Xid.

## Tried and not taken

- **KVM's own coalesced MMIO** for the BAR2 stores (`KVM_REGISTER_COALESCED_MMIO`, branch
  `lane/coalesced-device`): Superposition 108.8 and 107.5 fps, no gain over the shared-memory traps.
- **BAR2 in host RAM on Windows** (`CARAXES_BAR2_MEMFD=1`): Steel Nomad 1906, Time Spy graphics 7487
  (one run). It stays off there.
- **A longer spin** of the shared-memory server (1 ms instead of 0.1 ms): no clear gain at a program's
  start.

## What only a module could do

- Take a store of any value without a wake-up of the device; a doorbell eventfd matches registered
  values only.
- Answer a register with a rule, such as write 1 to clear, in the kernel.

Neither makes the exit itself cheap: a doorbell answered in the kernel costs the guest 1.4 to 2.3 us
([launch path](launch-path.md#8-ppo-taken-apart-2026-12-23)).
