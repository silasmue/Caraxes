<!-- SPDX-License-Identifier: GPL-2.0-only OR MIT -->
<!-- SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de> -->
# leandro_uvm: compute channels and page faults on page tables of our own

An optional host module and an experiment. A process that writes its own GPU page tables needs two
things only the kernel can give it:

- **Graphics and compute channels.** The RM schedules them in an externally owned VA space only after
  `nvUvmInterfaceBindChannelResources()`. nvidia.ko exports that family of calls for nvidia-uvm; this
  module makes them for our channels.
- **Page faults.** There is one replayable fault buffer, and nvidia-uvm owns it. Return probes on the
  two functions that parse a packet hand on the faults of our channels.

nvidia.ko and nvidia-uvm stay unmodified, and CUDA on the host goes on using them: a fault of a channel
that is not ours costs one lookup in a small hash table. The probes exist only while a session does. A
session holds the caller's `/dev/nvidia-uvm` open, so nvidia-uvm cannot be unloaded under them.

## Build, load, run, remove

```
make                            # for the loaded driver; needs its sources and Module.symvers (DKMS)
make check                      # compares the shared structures with the loaded nvidia-uvm (pahole)
sudo modprobe nvidia-uvm
sudo insmod leandro_uvm.ko      # -ENOEXEC: built for another driver version, see dmesg
sudo rmmod leandro_uvm          # refused while a program has /dev/leandro_uvm open
```

The probe, from the repository:

```
cargo build --release --example uvm-probe
sudo setcap cap_sys_admin+p <target dir>/release/examples/uvm-probe
<target dir>/release/examples/uvm-probe --go      # at most 30 s, one PASS or FAIL line per step
```

Two more runs: `--go --preempt` measures whether an open fault keeps the graphics engine from other
contexts; `--go --stop-open` stops a channel with an open fault, with the price below.

A driver or kernel update needs a new build. nvidia.ko cannot be unloaded while the module is loaded.

**A bug in a kernel module can freeze or corrupt the whole host.** Save your work first.

## Interface

`leandro_uvm.h` describes it. One open file is one VA space with its channels and faults. The order:

1. `/dev/nvidia-uvm`: `UVM_INITIALIZE`, `UVM_REGISTER_GPU`. That starts the fault buffer.
2. RM: a VA space with `IS_EXTERNALLY_OWNED | ENABLE_PAGE_FAULTING`, then
   `NV0080_CTRL_CMD_DMA_SET_PAGE_DIRECTORY`, before the first channel.
3. RM: TSG, channel, and its compute or 3D object. The object allocates the context buffers.
4. `LUVM_ATTACH` (needs `CAP_SYS_ADMIN`), then `LUVM_RETAIN` for each channel.
5. `LUVM_PTES` for each context buffer; write them into the tables, invalidate the TLB.
6. `LUVM_BIND` with the VAs, below 2^40. Then `GPFIFO_SCHEDULE` and work.
7. For each fault from `read()`: map the page, invalidate the TLB, `LUVM_REPAIRED`.
8. `LUVM_STOP`, `LUVM_RELEASE`, and only then free the channel and the tables. The release returns at
   once: the module gives the RM the instance block back when no packet of the channel can be left (20 ms
   without one), for all released channels together. Closing the file waits for that.

Closing the file does step 8 for all channels, also when the process was killed. A fault that stays
open for `timeout_ms` stops its channel.

**Before a stop, close the open faults.** The RM cannot preempt a channel whose shader waits for a
page; it gives up after 4.1 s, with an Xid. So, for each open fault: map a scratch page there,
invalidate the TLB, `LUVM_ACK`; go on until the channel's work has ended, then `LUVM_STOP`. The timeout
and the closing of the file cannot do this for the caller, because the module does not know the page
tables. They are only a fallback, and cost the 4.1 s.

**Ownership.** All handles are the caller's own. The RM lets a kernel client duplicate an object only
if its client belongs to the current process (`cliresShareCallback_IMPL`), and that is all
nvidia-uvm relies on; it ignores `rmCtrlFd`. The module also refuses every process but the one that
attached.

## Faults

nvidia-uvm does not know our channels. It takes their faults for stale ones, flushes the buffer and
replays. The access then faults again, until the page is there. So no replay of our own is needed:
after the repair the next one succeeds. While a fault is open this has a price:

- nvidia-uvm's bottom half (kernel thread `UVM GPU1 BH`) keeps running, on up to one CPU.
- The flush also throws away faults of other CUDA programs that use managed memory. They fault
  again, so nothing is lost, but they may wait until ours is repaired. Programs without managed
  memory, and the desktop, do not use this buffer.

A rate limit would need a change in nvidia-uvm: a probe handler must not sleep, and a busy wait would
hold up the others as well. The remedy is a quick repair, and the timeout for a caller that hangs.

Only shader accesses and GCC (instructions, constants) fault replayably. For copy engines and host
methods the record lacks `LUVM_F_REPLAYABLE`. nvidia-uvm drops such a fault of an unknown channel, and
the engine waits: map the page and send `CLEAR_FAULTED` with `clear_faulted_token`, or stop the
channel. Faults of the graphics front end, such as an inline write, go to the RM, which ends the
channel (Xid 31).

After `LUVM_ACK` a packet that was already under way can report the same page once more. The card
writes such packets in bursts of hundreds and nvidia-uvm reads them up to milliseconds later, so say
`LUVM_REPAIRED` with the GPU's clock instead: packets of older accesses are then only counted.

## Risks

| What | What you would see |
|---|---|
| Context buffers not or wrongly mapped at `LUVM_BIND`. The module cannot check it. | Xid 31 or 44 on our channel, perhaps a reset of the graphics engine, which the desktop shares |
| Stopping a channel with an open fault: the preemption times out | a stop of 4.1 s, Xid 109 and then Xid 31 on our channel |
| A fault that stays open: "replayable faults prevent the execution of other channels" (nvidia-uvm, `uvm_gpu_non_replayable_faults.c`) | the desktop and other VMs stand still until the repair (measured with `--preempt`); after about 4 s Xid 109 on our channel |
| A packet that arrives more than 20 ms after the stop, when another program has the instance block already. nvidia-uvm flushes the buffer here, which is not open to us. | `faults of stopped channel ... still arrive`; at worst nvidia-uvm ends a CUDA program for a fault it did not cause |
| Suspend with an open session | not handled; close the sessions first |

## What is verified

- In the source of 620.85.02: every call above, its order, and what nvidia-uvm does with an unknown
  instance pointer. In the build: the layouts of the shared structures.
- In a run (RTX 2070, 620.85.02, 2026-12-23), all 11 steps of the probe:
  - The bound context loads: 10 context buffers, 6844 KiB. Front end and shaders run on our tables.
  - Repair, median of 64 faults, from the packet: read here after 40 us, repaired after 77 us, shader
    done after 129 us. The longest took 9.9 ms.
  - An open fault repeats 57,815 times a second. No fault was dropped.
  - A stop with an open fault took 4.1 s: Xid 109, then Xid 31, both on our channel. A new channel
    worked right after it.
- An open fault keeps every other context off the graphics engine, in WFI and in CILP mode alike
  (`--preempt`, same day): next to a fault left open for 298 ms, none of a neighbour's 298 releases
  finished before the repair; without a fault their median is 399 us. So a caller must repair
  fast, and must end a channel whose fault nobody repairs.

## Limits

- Instance blocks are not told apart by GPU: one NVIDIA GPU per host.
- The RM's PTEs contain physical addresses, hence `CAP_SYS_ADMIN` for `LUVM_ATTACH`.
