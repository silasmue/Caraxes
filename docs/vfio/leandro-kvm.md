<!-- SPDX-License-Identifier: MIT -->
# `LEA_KVM=1`: register accesses answered in KVM through `leandro_kvm`

The module and its interface: [host-module/leandro_kvm](../../host-module/leandro_kvm/README.md).
This page has what it changes for the guests. It is off by default and needs a VMM that binds the
windows.

## What it covers today

- **BAR2 stores**, posted: the vCPU puts the store into a ring and goes on. Without the BAR2 memfd only,
  so for Windows.
- **BAR2 flush reads** (module version 3), with the memfd, so for Linux. The guest reads this page after it
  changed page tables, 5.5 times for a 64 MiB block allocated and freed. A read costs about 2 us instead of
  25 to 30.
- **The GSP queues' registers**, while the queues are linked. For every message to the GSP the driver stores two
  of them and reads two, each once a trap. The stores are posted, the reads answered from memory. A message takes
  21 us instead of 141 (median of the 383 messages of an empty CUDA program; 14 of the difference come from
  [the BAR2 rule](bar2-memfd.md), not from the window); `cuInit` went from 25 to 14 ms.
  Drivers with the 615 transport and later. Not with `CARAXES_RPC_IOEVENTFD=1`.
- **Not the interrupt tree.** The device offers a window for it, but its page is mapped into the
  guest already, so Cloud Hypervisor refuses the window ("overlaps a mapped area").

## What only the module can do

Every guest runs without it, only slower.

- **Answer a read in the kernel.** KVM's own shortcut, the ioeventfd, takes stores only.
- **Take a store of any value.** Doorbell ioeventfds match values registered at start, at most 253. That is
  enough for Linux; Windows rings others too.
- **Registers with a rule**, such as write 1 to clear.

It does not make an exit cheap: a doorbell answered in the kernel still costs the guest 1.4 to 2.3 us
([launch path](launch-path.md#8-ppo-taken-apart-2026-12-23)).

## Windows

Measured 2026-12-23: RTX 2070, driver 620.85.02, 8 vCPUs, 5 GiB of video memory, device `e4954fd8`,
Cloud Hypervisor `f728fd311`, quiet host, no new host Xid. **One run per value**, so differences of
a few percent can be noise.

| 3DMark | without the module | with the module |
|---|---|---|
| Time Spy: total / graphics / CPU | 6,512 / 7,181 / 4,263 | 6,743 / 7,466 / 4,356 |
| Time Spy Extreme: total / graphics / CPU | 3,231 / 3,433 / 2,426 | 3,294 / 3,532 / 2,387 |
| Steel Nomad | 1,746 | 1,771 |

The device took 5.3 million BAR2 stores in the Time Spy Extreme run and 5.9 million in the run with
Steel Nomad and Time Spy. The ring was full 7 times in each.

## Linux

- Without the memfd there is no gain ([CUDA suite](cuda-suite-2026-12-23.md), last two columns).
- With the memfd and version 3 allocating and freeing is faster, about half of the gain in
  [memory-free](../research/memory-free-2026-12-23.md#the-same-evening).
- Together with `leandro_uvm` ([managed memory](managed-memory.md)) 43 of 43 CUDA and UVM tests pass.
