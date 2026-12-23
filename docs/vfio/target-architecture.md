<!-- SPDX-License-Identifier: MIT -->
# Target architecture: three lanes

Where Leandro VFIO is going, as of 2026-12-23. The model is a real SR-IOV virtual function: the
guest sees one PCI device, its data path touches the card without a host process, and the host only
sets up, checks and answers requests. The order of the work is in the [roadmap](../roadmap.md#next).

Nothing here is built unless a line says so. Switches are named without their `CARAXES_` prefix.
"integ" marks code of 2026-12-23 that is on the integration branch and not yet on `main`.

![The three lanes](figures/three-lanes.svg)

| Lane | Carries | Rule | Host CPU per use |
|---|---|---|---|
| **Data** | doorbell, VRAM through BAR1, guest RAM, the card's clock | the guest reaches the card or real memory; nothing is copied or compared behind it | none, or one KVM exit |
| **Control** | registers, page-table changes, GSP RPCs, channel set-up | one mechanism owns the state of every register; an operation is finished when the guest is told so | bounded, off the data path |
| **Interrupt** | the card's events to the guest's vectors | the thread that learns of the event completes the interrupt, injection is a KVM irqfd | one wake-up |

The vfio-user socket stays for set-up and as the fallback for whatever no lane covers.

## Why

The same CUDA suite in one Linux guest, 2026-12-23, CPU time of the host processes from their
systemd units:

| | CPU time | Run time | Cores |
|---|---:|---:|---:|
| Leandro VirtIO (three processes) | 14.9 s | 496 s | 0.03 |
| Leandro VFIO | 120.5 s | 407 s | 0.30 |

- 85.5 s of the 120.5 s are the device's reactor thread. It took 2,525,541 doorbells, and 95.5 %
  of them needed nothing but the ring.
- The same thread applied about 163,000 guest stores to the interrupt page. **It goes away only
  when the doorbells and the interrupt page both leave it**, not with the doorbells alone.
- VirtIO is cheap because its guest rings the card's own page. Its guest driver is ours, so it can
  be told the host's channel numbers. A stock driver cannot.

## The rule that makes the data lane possible

**At a doorbell nothing is left to do.** A host channel that is still loaded fetches a new GPPut
without any doorbell, so for channels whose GPPut store does not trap this is already a
correctness rule today ([untrapped.rs](../../crates/vfio-user-nvgpu/src/untrapped.rs)). The target
applies it to every channel. Four things must then be finished earlier, and a fifth must be possible:

| # | Finished before the doorbell | Today | Target | Open |
|---|---|---|---|---|
| 1 | **Page tables** | the invalidate waits only for roots with an untrapped GPPut (`Mirror::shadow_invalidated`); the rest is caught up at the doorbell, with `ALLOC_LAZY=1` on purpose | every invalidate, by register or by `MEM_OP`, is applied before the guest is told it is done: for the root it names, or for all roots with a scheduled host channel | does Windows always send an invalidate? With the BAR2 memfd, 54 host Xid 31 came from entries no plan had seen ([windows-findings](../research/windows-findings.md)) |
| 2 | **Bytes in BAR1 and BAR2** | copies that are compared and merged before the ring | two guest mappings of one VRAM page reach the same page; BAR2 stores arrive by address or in VRAM | a vfio-user message that re-points an area at runtime; it does not exist |
| 3 | **The host channel** | built at the first doorbell | built when the guest schedules the channel; the RPC is answered after the build, because the host RM clears a USERD in guest RAM and would wipe an early GPPut | are all inputs known at that RPC? `prepare_deferred_context` already builds one without a doorbell |
| 4 | **The submission itself** | Windows: the host channel has a private USERD, a 1 ms thread copies GPPut (`SHADOW_USERD=1`) | the host channel uses the guest's USERD | ring migration on Windows needs the private one today |
| 5 | **Withdrawing a channel** | rings are held at the doorbell: page moves in the BAR1 pool, a changed page-table root, a quarantined or stale channel | the channel's entry in the doorbell table is switched to "hold and tell" and rings under way are drained before the move, the change, the recovery or the free; the device replays what was held | none of it is built |

Item 1 needs a fast apply. Page tables the device writes itself (`LEA_OWN_TABLES=1`, integ) take
about 100 us for 16,384 entries; through the host RM one mapping takes about 32 us. CUDA, Vulkan
and nouveau pass on them, and Windows completed Steel Nomad. A plan that only removes mappings
need not be waited for at all ([bar1-pool.md](bar1-pool.md) §9.1, built once, not ported). The scope
matters: holding invalidates behind other roots' work once kept a game on its loading screen for 20
minutes ([execution.md](execution.md) §8.1). A host on the RM path is too slow for this rule; it keeps the
lazy plans and rings through the device.

After a channel was taken off the card and put back, the device rings it once itself: such a
channel does not look at its ring again on its own.

## The doorbell

The guest writes a token, `runlist << 16 | channel`. The runlists of guest and host agree; the
channel numbers do not, and the card has one number space for everybody. So one table per VM says
what a token means: **ring host token X**, **hold and tell the device**, or **tell the device**, for
channels the device runs in software. The table is the design; the route is exchangeable:

| Route | Cost | Works for | Isolation |
|---|---|---|---|
| **Userspace** (built: ioeventfds and the early ring, integ) | a KVM exit of 1.2 to 2.7 us, then 0.5 to 0.8 us to the card while the thread polls; a sleeping thread costs little CPU but about 10 us per launch | Linux today; Windows once item 4 is done | a guest rings only its own channels |
| **In the kernel** | the same KVM exit, no thread | every guest | a guest rings only its own channels |
| **The card's page, writable** | no exit | no stock guest completely, see below | a guest can ring any channel on the card |

- **The kernel route is the target.** It needs no thread, keeps the isolation rule and still tells the
  device about software channels. Two ways, neither built for the doorbell: hook the wait queue of the
  ioeventfds that exist already, as `VFIO_DEVICE_IOEVENTFD` does for a register of its own, or a window
  of `leandro_kvm`, whose posted store costs 1.75 us. **The hook comes first:** KVM and Cloud Hypervisor
  stay unchanged, and without it the userspace route simply goes on.
- **The gain over the early ring is CPU, not latency:** short CUDA kernels start every 8.8 to
  9.8 us now, 7.1 us natively.
- **The writable page is not planned.** `USERMODE_PAGE=gpu` maps the same page read-only today and
  writable would need little code, but one page serves all channels of a guest, and in no stock guest
  can all of them use it:

| Guest | Why not |
|---|---|
| Windows, nouveau | they compute the token from their own channel number |
| Linux, nvidia-uvm and the kernel's copy channels | they run in software; the device must see their rings. 615's nvidia-uvm also keeps a copy of the token from channel creation |
| Linux, libcuda, GL and Vulkan, nvidia-modeset | they read the token from the channel's notifier entry, where the host RM puts the host's. The guest RM writes its own there when the client asks for the token, and the device does not see that |

  Host channel numbers can be requested (`NVOS04_FLAGS_CHANNEL_USERD_INDEX_PAGE_FIXED`, no privilege
  check found in 615 and 620, not tried), but not made equal to the guest's: both count from 1, and
  the desktop holds the low ones.

**Software channels belong to the control lane.** On Windows the kernel driver's paging channel
carries the page-table changes and their invalidates; the device must see each of its rings. The
same holds for nvidia-uvm in a Linux guest, which the UVM work will make active.

## The control lane: one mechanism

Today each register page has a module of its own with its own idea of write-1-to-clear, busy bits
and wake-ups. The target is one description per word and two back ends:

| Kind of word | Examples | Behaviour |
|---|---|---|
| value | GSP status, display state | read from shared memory |
| write 1 to clear, set and clear pairs | interrupt tree, display acks | applied where the store is taken |
| posted store | BAR2, window PUT, GSP queue head | queued in order, the device is woken |
| request | MMU invalidate trigger, BAR2 flush read | the read waits until the device is done; never a plain page, on which the guest would run into its 4 s limit |

- **Userspace back end, the default:** mapped pages, ioeventfds, the socket for the rest. No host module.
- **`leandro_kvm`, optional:** the same table answered inside KVM. Built for BAR2 stores only (integ,
  off by default, a long run under load still owed). The interrupt tree is not covered: Cloud Hypervisor refuses its window because the
  page is already mapped.
- **What it must beat** is not the trapped state but the mapped pages: with a writable tree, the
  display status and the card's clock as pages, a Windows guest's vCPU 0 went from 13,000 to 15,000
  exits per second down to about 1,000 to 2,300 (Superposition, 2026-12-22). No wrapper uses that set yet.

## The interrupt lane

Injection already is an irqfd, and with `INTR_DIRECT` the thread that receives the host's event
raises the vector itself. An irqfd fed directly by the card's driver is not possible here:

- the host RM offers no eventfd for its events;
- the vector must be in the guest's interrupt tree before the MSI, and all vectors share one MSI;
- events are per engine, not per VM: in one Windows run 128,200 of 129,504 had no work of the guest behind them.

What can still go is the guest's acknowledgements out of the reactor, which needs the tree's owner
to raise and acknowledge in one place. With `leandro_kvm` that is the kernel. One wake-up of the
device per host event stays.

## What each shortcut becomes

| Today | Replaced by | Needs |
|---|---|---|
| **Data** | | |
| `DOORBELL_TOKENS`, guest-token ioeventfds, `EARLY_RING` (integ) | the doorbell table; its userspace route stays as the fallback | items 1 to 5 |
| `USERMODE_PAGE=1` (our memory, polled) | nothing, delete | no wrapper uses it; 40 % slower on 2026-09-28 |
| `USERMODE_PAGE=gpu` (the card's page, read-only) | always on, for the clock | the four-guest gate |
| `SHADOW_USERD` and its 1 ms thread | the guest's own USERD | item 4 |
| BAR1 replicas (one VRAM page mapped twice) | both mappings reach one page | the re-point message and a Cloud Hypervisor change; no more host BAR1 |
| BAR1 pool page moves | stay, as the fallback for pages that cannot stay in the pool | host BAR1 is 256 MiB for everybody |
| `BAR2_MEMFD` with its compare, `BAR2_FLUSH_PAGE` | VRAM like the BAR1 pool, or the store log of the control lane | Windows is slower with the memfd; nouveau's flush is not seen |
| **Control** | | |
| `ALLOC_LAZY`, the re-plan and the wait at the doorbell | the held invalidate for every root | item 1; contradicts any direct doorbell |
| shadow through host RM calls, gathers, mapping budgets | own page tables; the RM path stays for hosts that refuse `CAP_SYS_ADMIN` | gate on all guests, a test of the address filter |
| host channel at the first doorbell, `DEFERRED_CONTEXT` hold | build at the schedule RPC, schedule after the context is promoted | item 3 |
| `INVALIDATE_PAGE`, `RPC_IOEVENTFD` | words of the kinds "request" and "posted store" | the common description |
| `DISPLAY_PAGE=1`, `ro`, `exact-ro`, `DISPLAY_WINDOW_RO`, `DISPLAY_SINGLE_ACK` | one display window: status readable, PUT posted, acks write-1-to-clear | `ro` lacks the posted PUT, which Linux needs (vkmark 6520 to 1651) |
| `LOCAL_IRQ`, `BAR_SHMEM` | nothing, delete | both made single accesses cheaper and gave no frames |
| **Interrupt** | | |
| read-only and writable tree page | one tree with exact behaviour | a long Windows run |
| `INTR_DIRECT`, `INTR_TAGGED_REARM`, `MSI_REARM_IOEVENTFD` | fixed behaviour, no switches | the four-guest gate |
| `INTR_GATE_MS` | nothing, delete | no measured change; it relies on seeing doorbells |

Three uses of the per-channel doorbell count must change with a route the device does not see; one of
them decides whether a graphics channel is taken off the engine step by step before it is freed
(`leave_graphics`).

## What stays ours without SR-IOV

- **Page tables.** The card checks no guest addresses. The filter does, and with own page tables
  it is the only check.
- **BAR1** is one window of 256 MiB for the host and all guests.
- **The TLB invalidate and the interrupt registers** exist once and are never given to a guest.
- **The doorbell** takes any token from anybody, so it is rung for the guest, not by the guest.

On a card with usable virtual functions the hardware can take over these four; the lanes stay the same.

## How it is measured

- **Host CPU per VM**, in cores, beside every benchmark. Goal: the 0.03 of VirtIO in the CUDA suite.
- **Late work:** what a doorbell still finds, counted apart: changes no invalidate had named, plans not
  yet applied, changed BAR1 or BAR2 bytes, builds, held rings. All must be 0 before a route skips the
  work. Not built.
- **64 MiB allocated, used and freed:** under 0.5 ms (3.0 to 3.8 ms on 2026-12-23, natively 0.2 to 0.3).
  About 1.1 ms of it does not depend on the size: waiting for the device and the host driver 570 us,
  comparing tables 260, trapped registers 240. Own page tables alone do not reach the goal.
- **PPO against native:** above 0.8 (0.62 on 2026-12-23).
- Every step passes Linux, Windows, nouveau with NVK and nova with one binary. Leandro VirtIO stays the
  yardstick, and the better choice for many Linux VMs on one card.
