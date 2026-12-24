<!-- SPDX-License-Identifier: MIT -->
<!-- SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de> -->
# Managed memory on demand (`LEA_UVM=1`)

`cudaMallocManaged`, `cudaMemPrefetch` and `cudaMemAdvise` in a Linux guest, with the guest's own unmodified
nvidia-uvm. Off by default. It needs the host module
[leandro_uvm](../../host-module/leandro_uvm/README.md), own page tables (`LEA_OWN_TABLES=1`) and a device
binary with `CAP_SYS_ADMIN`. Tested on 2026-12-23: RTX 2070, driver 620, Linux guest.

## How a fault runs

1. A shader touches a page the tables do not map. The card reports a replayable fault, and
   `leandro_uvm` hands it to the device.
2. The device writes it into the guest's fault buffer and raises the guest's fault interrupt.
3. The guest's nvidia-uvm copies the page, writes its page tables and asks for a replay.
4. The device puts the change into its own tables on the card and closes the fault. The shader goes on.

- An access the guest does not repair is given to it again. One it cancels ends the channel on the card,
  with an Xid 31 on the host, as natively. A fault nobody answers ends its channel after 2 s.
- The copies of nvidia-uvm's own channels run on the device's copy engine, also those to and from guest RAM.

- The guest reads the buffer up to PUT and writes GET in the invalidate page, without a trap. PUT there must
  never go back: nvidia-uvm would wait for entries all the way round its ring, with its fault handler stopped.
  Until 2026-12-24 the reactor's scan could put an old PUT back when the device moved it at that moment. That
  ended one of three full test runs. With the moment made 20 us longer 3 of 3 runs hung, and with the
  corrected scan none of 3 (772,000 faults).
- A packet the card wrote before nvidia-uvm unmapped the page is dropped: the device keeps for a second which
  leaves its walks lost, and compares the packet's time. The guest would otherwise see an access to freed memory
  and cancel it, with a wrong Xid 31.
- nvidia-uvm replays once more before it cancels, to see whether the access is still there. The device then gives
  back only what is still not mapped.
- The guest waits for every step, so no thread of the device may wait for a CPU: a ring that runs takes new faults
  itself, a small change of the tables is applied by the thread that planned it, and the threads of the device
  and the vCPUs ask for time slices of 100 us (`sched_runtime` of sched(7), no privilege needed).
- What the GPU uses is in the card's memory, as natively: 512 MiB of managed memory took 512 MiB of it and ran
  at the speed of `cudaMalloc` memory (321 to 364 GB/s against 322).

## What was tested

The managed-memory tests, repeated illegal accesses, threads and the CUDA, PyTorch and `uvm_migration` tests pass, also with
[`leandro_kvm`](leandro-kvm.md) loaded.

**More than the card has:** 3,648 MiB on 1,845 MiB, written, changed three times and read by the GPU, every word
right, no Xid. A pass took 22 to 24 s (0.16 GB/s) on a host with twice as much work as cores; there is no
quiet or native value to compare. The guest's RAM has to hold it: 5,632 MiB on 4,911 MiB ended with the guest
out of memory at 6 GiB of RAM and passed at 9 GiB.

| 256 MiB | guest | natively |
|---|---|---|
| first touch by the GPU | 230 to 290 ms | 72 ms |
| changed again by the GPU | 305 to 330 ms | 94 to 97 ms |
| read by the CPU | 200 to 265 ms | 155 to 207 ms |
| prefetch | 30 ms | 21 ms |

The guest's values are from the second round on; the first round of a program takes 650 to 840 ms.

**Start and end of a CUDA program** (`bench-cu init`, four in a row, the first one cold; 2026-12-24, host load 3 to 6):

| | guest | natively |
|---|---|---|
| `cuInit`, first / later | 127 / 29 to 33 ms | 117 / 29 to 30 ms |
| context created | 158 to 194 ms | 124 to 130 ms (first 190) |
| context destroyed | 132 to 172 ms | 67 to 78 ms |

- Before, a context took 760 to 890 ms to end: `leandro_uvm` let go of its 20 channels one by one, each after
  20 ms of quiet.
- `cuInit` took 95 to 200 ms: nvidia-uvm looks for a free range of physical addresses as large as the VRAM, and
  Cloud Hypervisor's PCI window left none. It then took everything down and registered the card once more. Give
  the guest `--memory ...,hotplug_size=64G` (tools/caraxes-vm.sh does): that keeps the range free and costs no
  memory. Without it the GPU still reaches memory from `malloc`, but nvidia-uvm cannot move it to the VRAM.

## Limits

- **An open fault keeps every other context off the graphics engine**, the desktop and other VMs too. Page
  faults of one guest are short, but a guest that never answers can stop the card for up to 2 s.
- Killing a program with open faults leaves an Xid 31 on the host.
- Faults of copy engines are not served.
- Not tested on Windows, nouveau or nova guests, which do not use it.
