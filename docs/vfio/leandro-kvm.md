<!-- SPDX-License-Identifier: MIT -->
# `LEA_KVM=1`: BAR2 stores taken in KVM through `leandro_kvm`

The module and its interface: [host-module/leandro_kvm](../../host-module/leandro_kvm/README.md).
This page has what it changes for the guests. It is off by default and needs a VMM that binds the
windows.

## What it covers today

- **BAR2 stores**, posted: the vCPU puts the store into a ring and goes on.
- **Not the interrupt tree.** The device offers a window for it, but its page is mapped into the
  guest already, so Cloud Hypervisor refuses the window ("overlaps a mapped area").
- On Linux the guest writes BAR2 through a memfd (`CARAXES_BAR2_MEMFD=1`), so nothing is left for
  the module there. Windows runs without that memfd.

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

The last two columns of [cuda-suite-2026-12-23.md](cuda-suite-2026-12-23.md). As expected there is
no clear gain.
