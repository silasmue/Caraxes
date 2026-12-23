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

- 85.5 s of the 120.5 s are the device's reactor thread. It took 2,525,541 doorbells and rang
  95.5 % of them early, without looking for other work: the full ring at most 1 ms before had found none.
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
| 1 | **Page tables** | a `MEM_OP` in software waits for every root it names. A register invalidate waits only for roots with an untrapped GPPut (`Mirror::shadow_invalidated`); the others are planned there and waited for at the doorbell, with `ALLOC_LAZY=1` planned there too | every invalidate, by register or by `MEM_OP`, is applied before the guest is told it is done: for the root it names, or for all roots with a scheduled host channel | a `MEM_OP` that a channel runs on the card is invisible to the device, so such a channel must stay in software. That Windows never relies on the doorbell alone is not proven |
| 2 | **Bytes in BAR1 and BAR2** | copies that are compared and merged before the ring | two guest mappings of one VRAM page reach the same page; BAR2 stores arrive by address or in VRAM | a vfio-user message that re-points an area at runtime; it does not exist |
| 3 | **The host channel** | built at the first doorbell | built when the guest schedules the channel; the RPC is answered after the build, because the host RM clears a USERD in guest RAM and would wipe an early GPPut | are all inputs known at that RPC? `prepare_deferred_context` builds one without a doorbell, but only for Windows' compute channels with a private USERD |
| 4 | **The submission itself** | Windows: the host channel has a private USERD; GPPut is copied into it at the ring, and a 1 ms thread looks for submissions that came without one (`SHADOW_USERD=1`) | the host channel uses the guest's USERD | ring migration on Windows needs the private one today |
| 5 | **Withdrawing a channel** | rings are held at the doorbell: page moves in the BAR1 pool, a changed page-table root, a quarantined or stale channel | the channel's entry in the doorbell table is switched to "hold and tell" and rings under way are drained before the move, the change, the recovery or the free; the device replays what was held | none of it is built |

Item 1 needs a fast apply. Page tables the device writes itself (`LEA_OWN_TABLES=1`, integ) take
about 100 us for 16,384 entries; through the host RM one mapping takes about 32 us. CUDA, Vulkan
and nouveau pass on them, and Windows completed Steel Nomad.

- **Built on 2026-12-23, not run on a card:** with own page tables the rule holds for every root with
  a host channel, and `ALLOC_LAZY` is not used (`untrapped::roots_to_hold`). The look at the doorbell
  stays and counts what it still finds.
- **Removed mappings are waited for too.** A variant that let them go on
  ([bar1-pool.md](bar1-pool.md) §9.1) was built once and is not taken: the guest gives freed pages to
  another process once the invalidate is done, and the old one could still reach them.
- **The scope matters.** Holding invalidates behind other roots' work once kept a game on its loading
  screen for 20 minutes ([execution.md](execution.md) §8.1).
- **A host on the RM path is too slow for this rule.** It keeps the lazy plans and rings through the
  device.

After a channel was taken off the card and put back, the device rings it once itself: such a
channel does not look at its ring again on its own.

## The doorbell

The guest writes a token, `runlist << 16 | channel`. The runlists of guest and host agree; the
channel numbers do not, and the card has one number space for everybody. So one table per VM says
what a token means: **ring host token X**, **hold and tell the device**, or **tell the device**, for
channels the device runs in software. The table is the design; the route is exchangeable:

| Route | Cost | Works for | Isolation |
|---|---|---|---|
| **Userspace** (built: ioeventfds and the early ring, integ) | a KVM exit, 1.2 to 2.7 us with up to 64 registered tokens and 7.2 us at the last of 253, then 0.5 to 0.8 us to the card while the thread polls; a sleeping thread costs little CPU but about 10 us per launch | every guest; the early ring only Linux, because Windows rings its own tokens and needs the copy of item 4 | a guest rings only its own channels |
| **In the kernel** | the same KVM exit, no thread | every guest | a guest rings only its own channels |
| **The card's page, writable** | no exit | no stock guest completely, see below | a guest can ring any channel on the card |

- **The kernel route is the target.** It needs no thread, keeps the isolation rule and still tells the
  device about software channels. Two ways, neither built for the doorbell:
  - **A hook on the wait queue of today's ioeventfds**, as `VFIO_DEVICE_IOEVENTFD` does for a register of
    its own. KVM and Cloud Hypervisor stay unchanged, and without it the userspace route simply goes on.
    It comes first. It covers only the values registered at start, at most 253: enough for Linux, while
    Windows rang about 500 times per second outside them (Heaven, 2026-09-30).
  - **A window of `leandro_kvm`**, which sees every value; its posted store costs 1.75 us.
- **The gain over the early ring is CPU, not latency:** short CUDA kernels start every 8.7 us now,
  5.6 natively ([CUDA suite](cuda-suite-2026-12-23.md)). The route saves at most the 0.5 to 0.8 us
  after the exit. The exit itself, 1.4 to 2.3 us, stays, and it is most of what PPO loses
  ([launch path](launch-path.md#8-ppo-taken-apart-2026-12-23), measured on 2026-12-23).
- **The writable page has no exit.** It is the only way to a native start, and a candidate for the
  compute and graphics channels of a Linux guest once a ring leaves the device nothing to do (steps 4
  and 5). `USERMODE_PAGE=gpu` maps the same page read-only today. One page serves all channels of a
  guest, and in no stock guest can all of them use it, so the others need another way to be seen:

| Guest | Why not |
|---|---|
| Windows, nouveau | they ring the token of their own channel number |
| Linux, nvidia-uvm and the kernel's copy channels | they run in software; the device must see their rings. 615's nvidia-uvm also keeps a copy of the token from channel creation |
| Linux, libcuda, GL and Vulkan, nvidia-modeset | they read the token from an entry of the channel's notifier, where the host RM or the device puts the host's. The entry differs per client, some channels have no notifier, and the guest RM writes its own token there when the client asks for it, which the device does not see |
| Every guest, the video engines | the video libraries ring their own token |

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
  off by default). The interrupt tree is not covered: Cloud Hypervisor refuses its window because the
  page is already mapped. Its page: [leandro-kvm.md](leandro-kvm.md).
- **What it must beat** is not the trapped state but the mapped pages: with a writable tree, the
  display status and the card's clock as pages, a Windows guest's vCPU 0 went from 13,000 to 15,000
  exits per second down to 1,300 to 2,300 (Superposition, 2026-12-22, two runs). No wrapper uses that set yet.

## The interrupt lane

Injection already is an irqfd, and with `INTR_DIRECT` the thread that receives the host's event
raises the vector itself. An irqfd fed directly by the card's driver is not possible here:

- the host RM offers no eventfd for its events;
- the vector must be in the guest's interrupt tree before the MSI, and all vectors share one MSI;
- events are per engine, not per VM: the desktop's reach every guest. In a Windows boot that hung on
  2026-09-29, 128,200 of 129,504 came while the guest had no doorbell waiting.

What can still go is the guest's acknowledgements out of the reactor, which needs the tree's owner
to raise and acknowledge in one place. With `leandro_kvm` that is the kernel. One wake-up of the
device per host event stays.

## What each shortcut becomes

| Today | Replaced by | Needs |
|---|---|---|
| **Data** | | |
| `DOORBELL_TOKENS`, guest-token ioeventfds, `EARLY_RING` (integ) | the doorbell table; its userspace route stays as the fallback | items 1 to 5 |
| `USERMODE_PAGE=1` (our memory, polled) | nothing, delete | no wrapper uses it; 40 % slower on 2026-09-28, fixed since but not measured again |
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
| `LOCAL_IRQ`, `BAR_SHMEM` | nothing, delete | the writable tree has no exit at all; `BAR_SHMEM` made single accesses cheaper and gave no frames in single runs, for `LOCAL_IRQ` no gain is shown |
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
- **Late work:** what a doorbell still finds, counted by kind
  ([launch-path.md](launch-path.md#9-late-work-at-a-doorbell)): changes no invalidate had named, plans
  not yet applied, changed BAR1 or BAR2 bytes, builds, held rings. Before a route skips the look, every
  kind must be 0 on every guest, except `held`, which the table catches, and `unnamed` changes an
  invalidate followed. On Linux 98 % of the rings find nothing
  ([first numbers](launch-path.md#first-numbers)); the other guests are not measured.
- **64 MiB allocated and freed:** under 0.5 ms (natively 0.16; 4.4 on the morning of 2026-12-23, 0.40 that night).
  - An estimated 1.1 ms does not depend on the size: waiting for the device and the host driver 570 us,
    comparing tables 260, trapped registers 240. Own page tables alone do not remove it.
  - The rest grew with the size: with colour compression the guest scrubs what it frees, and the device
    did its own bookkeeping for that page by page under its lock, 3 ms per 64 MiB. Since 2026-12-23 it
    works in ranges ([execution.md](execution.md) §9.7). The copy engine needs 0.9 ms per 64 MiB, and the
    guest does not wait for it.
- **PPO against native:** above 0.8 (0.62 on 2026-12-23).
- Every step passes Linux, Windows, nouveau with NVK and nova with one binary. Leandro VirtIO stays the
  yardstick, and the better choice for many Linux VMs on one card.
