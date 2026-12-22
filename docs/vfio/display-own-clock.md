<!-- SPDX-License-Identifier: MIT -->
<!-- SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de> -->
# The display on its own clock and lock (plan, 2026-09-29)

Status: stages 1-3 coded on win-ch-2026-09-29 (§7), not yet measured on a guest. Evidence:
windows-findings.md step 10 (C61).

## 1. Why

- Windows TDRs as a VSync timeout: dxgkrnl waits for flip 0x4B, the KMD keeps reporting 0x4A.
- The display clock's catch-up waits for the device mutex: p99 524 ms, max 821 ms (C61); the
  catch-up itself p99 63 us. The holders: mirror builds (a new GR channel, 495 ms right before the
  timeout), shadow full walks (250-290 ms per VAS), paging doorbells.
- The guest's ISR reads (interrupt tree, display status) trap into the same mutex, so no vblank
  is reported while it is held, whatever the clock does.
- The card: the display engine latches, writes its records and raises its interrupt on its own
  clock; an ISR register read never waits for another engine's work.

## 2. Pieces

1. **Display core behind its own mutex** (`Arc<Mutex<DisplayCore>>`, "display lock"):
   - `Engine` (heads, windows, interrupt status, the ticker's work), the channels' PUT/GET, the
     kick walk, ASSY/ARMED state, the instance memory base, the auto dump's state.
   - `Display` (NV0073/NV5070/NVC370/NVC372 controls, DP/EDID, display object allocation,
     hotplug events) stays in the boot model and holds an `Arc` of the core.
2. **Guest memory for the core:** pushbuffers and sysmem records (Windows' notifiers) are read and
   written without the device mutex. `GuestMemory` is `!Sync` today (raw pointers, `Cell`
   counters); the core gets a read-mostly shared view of the same mappings (`Arc`'d regions,
   atomic counters), swapped under the device mutex at DMA map, unmap and registration.
3. **FB records without the device mutex:** RAMHT/context DMA objects (instance memory), FB
   semaphores and notifiers (Windows' acquire/release records at fb 0xf8f80000), resolved at
   `UPDATE`.
   - Record pages are pinned when resolved, under the device mutex where the FB store's
     translation lives (BAR1 pool remap, BAR2 memfd backing): the core keeps a small window
     per 2 MiB region used by records (one or two), admitted by the host BAR1 floor.
   - A translation change of a pinned page (a pool move, a BAR2 bind or unbind) is told to the
     core under the device mutex (it takes the display lock briefly) and the page is re-pinned.
   - Surface dumps (MBs, not time-critical) keep using the FB store under the device mutex.
4. **Trapped-access routing before the device mutex** (`SharedDevice::region_read/write`):
   - display registers (FE interrupt status, channel pages, ARMED/ASSY, the caps page, core
     PIO) go to the core under the display lock only;
   - the interrupt page's trapped tree stores (exact mode) go to `IntrPage` (its own lock);
   - the MSI re-arm (`NV_XVE_CYA_2`) goes to `IntrShared` (lock-free), trapped or ioeventfd.
   With the interrupt page (exact mode) and these routes the Windows ISR never waits for the
   device mutex.
5. **The ticker** runs the core's catch-up under the display lock only and raises through
   `IntrShared` (lock-free). It never takes the device mutex.

## 3. Lock order

- device mutex -> display lock -> record-window lock. Leaf locks: `IntrPage` state,
  `IntrShared` delivery.
- Code holding the display lock never takes the device mutex (the ticker, the routed accesses,
  `FePage` scans).
- Device-mutex code may take the display lock briefly: controls, channel allocation, FLR (a new
  core), DMA map changes, pinned-page translation changes.
- The shadow worker, invgate and the pool's barrier never take the display lock.

## 4. The four guests

- Linux B (615, display page + kick page): the reactor's `FePage` and `ChanPage` scans call into
  the core under the display lock instead of the device mutex; semantics unchanged; vblank and
  flips no longer wait for mirror builds (SotTR's Min-FPS-0 stalls share this cause).
- nova, vm10 (no scanout on the model): only the routing check on each trapped access.
- Windows: interrupt page in exact mode plus the routes; no stall of vblank or flip completion
  behind device work.

## 5. Stages and tests

1. Routing for `IntrPage` trapped stores and the MSI re-arm (small): unit tests with a held
   device mutex (a routed access completes).
2. Shared guest-memory view (medium): tests for swap at DMA map/unmap.
3. Display core split and its routing, record pages pinned (large): the engine's tests unchanged
   plus a held-device-mutex test (a tick latches, writes FINISHED, raises).
4. Four-guest gate; Windows: desktop soak with the long holders present (before invgate's async
   builds land) and without.

## 6. Open

- Record pages that move under the pool while a flip is pending: re-pin before the latch reads
  the acquire (the pool's install happens under the device mutex, which tells the core first).
- BAR2 memfd pages: the record window reads VRAM; unsynced BAR2 bytes of the KMD (a CPU reset of
  a record) must be merged as `FakeFb::read` does, so the pin carries the memfd view of that page.

## 7. As built (2026-09-29)

- **Stage 1** (1355def5): the interrupt page's trapped stores and the MSI re-arm are routed before
  the device mutex (device.rs `Routes`).
- **Stage 2** (f2795e86): guest memory is reached through a published view (guestmem.rs
  `MemView`), republished at every map, unmap and registration.
- **Stage 3:**
  - Record I/O goes through a trait (engine.rs `RecordIo`). `DeviceIo` is the FB store under the
    device mutex; `CoreIo` (display/core_path.rs) is the view plus the pinned FB record windows.
    A latch whose acquire, previous release, notifier or owed FINISHED is not reachable on the
    path writes nothing and waits.
  - `Display::engine` is `Arc<Mutex<Engine>>`, the display lock.
  - Record windows (core_path.rs `RecordPins`): a window `UPDATE` that resolves a semaphore or
    notifier in FB maps its 2 MiB region once (at most 4) through the VRAM store
    (fb.rs `share_record_window`, `SharedWindow`). The store serves that range from the same
    window. With the BAR1 pool or the BAR2 memfd on, a region is granted
    while none of its pages is pooled, a replica's home or behind BAR2 (fb.rs
    `share_record_window`); before one becomes so (the pool's move or replica, the memfd's
    load of the page) the window is taken back under the device lock (`RecordRevoke`: the
    windows' write lock waits out a running tick) and the region stays on the device path.
    Fixed BAR1 passthrough keeps FB records on the device path. Counted: the display line's
    "window(s) taken back".
  - The ticker's driver tries the device mutex. When it is held, the tick runs without it
    (`DisplayRoute::tick`) and returns whether the clock raises the line for this tick, once.
  - Routed registers: `Engine::handles` offsets (FE interrupt status, enables, head state, scan
    position) are read and written under the display lock only. The display page keeps its own
    path.
  - Device: the engine is published in `DisplaySlot` at start and after every reset. A reset
    first unpublishes it, waits out a running tick and clears the old record windows; the shutdown
    clears them before the FB store's.
  - Counted in the exit summary: "without the device mutex: N clock ticks, N register reads,
    N register writes, N FB record window(s), N region(s) left to the device path".
- **Not yet:** display channel kicks (`PUT` writes: the pushbuffer walk and `UPDATE`) and the
  core PIO pages still take the device mutex.

## 8. Waking on time, and who takes the flips (2026-12-22)

Host: Ryzen 7 3800X (16 threads), Linux 7.3, no privileges. No run on the card yet, so both
switches are off: `CARAXES_CLOCK_SLICE_US` and `CARAXES_CLOCK_KICKS`.

**The statistic.** `ticks fired late` also counted ticks that had passed with nothing to do and
were caught up when work came. In the six `dir` runs of 2026-12-22 that is up to 236 of 495 ticks
"1 ms late" (calculated: ticks minus flips). They are counted apart now, and `late` is measured
against the wake-up the thread had planned.

**The clock thread alone.** A standalone program with the clock's wait, 1500 ticks of 16.67 ms per
row and run, two runs, load 27 to 34, some CPU pressure 23 to 25 %:

| Wait | p50 us | p99 us | later than 1 ms | CPU per tick us |
|---|---|---|---|---|
| as today (`park_timeout`) | 72 / 66 | 2056 / 1559 | 36 / 31 | 12.3 / 9.0 |
| timer slack 1 ns | 21 / 15 | 1158 / 1204 | 17 / 19 | 12.4 / 8.5 |
| slack, slice 0.1 ms | 22 / 16 | 101 / 45 | 3 / 1 | 12.6 / 9.6 |
| slack, 100 us early and spin | - | 1773 / 1302 | - | 81 to 86 |
| slack, slice, 60 us early and spin | - | 75 / 38 | 4 / 3 | 51 to 52 |
| slack, slice, 100 us early and spin | - | 130 / 74 | 5 / 0 | 87 to 92 |
| slack, slice, two threads | - | 35 / 33 | 0 / 0 | 17 to 23 |

- The delay is the queue for a CPU, not the timer. A short slice is an early deadline for the
  fair scheduler (EEVDF), so the thread goes to the front of the queue. Its share stays the same.
- The spin costs five to seven times the CPU and does not shorten the tail: not built.
- Two threads on different CPUs, the first one ticks, had the best tail: not built, an idea.
- The slice must cover the work after the wake-up. With 400 us of work (three runs of 1800 ticks,
  load 47 to 49, some pressure 58 to 69 %) the work was done more than 1 ms late 726 times without
  a slice, 588, 499, 229 and 204 times with 0.1, 0.3, 0.5 and 1 ms. With 60 us of work: 274
  without, 31, 35 and 33 with 0.1, 0.3 and 0.5 ms. Hence 500 us.
- `poll.rs` `wake_promptly` sets both on the clock thread only. A kernel that has no slice per
  thread, or another scheduling policy, leaves a line in the log and the old wait.

**The path of a flip.** The real clock, reactor, interrupt page and kick page with a guest thread
in the same process, no VM, no card (engine.rs `measure_the_flip_path`; a kick holds the device for
200 us). Four runs per row, 10 s each, about 2400 frames, alternating, load 25 to 86, some
pressure 12 to 86 %. The guest writes its flip 5 or 13 ms after the interrupt.

| Slice | Direct | Clock takes flips | Flip at | Reactor waits/s | Reactor + clock CPU ms/s | Ticks later than 1 ms | Missed frames | Interrupt p50 us |
|---|---|---|---|---|---|---|---|---|
| 0 | off | off | 5 ms | 724 | 47.2 + 3.1 | 181 of 2185 | 237 | 310 |
| 0 | on | off | 5 ms | 637 | 37.9 + 3.2 | 337 of 2050 | 368 | 130 |
| 0 | on | on | 5 ms | 120 | 14.4 + 17.3 | 316 of 2127 | 269 | 130 |
| 500 | off | off | 5 ms | 758 | 47.6 + 3.4 | 21 of 2309 | 110 | 210 |
| 500 | on | off | 5 ms | 814 | 46.2 + 4.0 | 18 of 2313 | 112 | 68 |
| 500 | on | on | 5 ms | 124 | 14.3 + 17.8 | 119 of 2330 | 62 | 68 |
| 0 | off | off | 13 ms | 754 | 46.0 + 2.9 | 172 of 1968 | 485 | 322 |
| 0 | on | off | 13 ms | 690 | 39.5 + 3.3 | 307 of 2064 | 410 | 122 |
| 0 | on | on | 13 ms | 114 | 13.8 + 14.3 | 266 of 1850 | 488 | 166 |
| 500 | off | off | 13 ms | 643 | 40.4 + 2.9 | 38 of 1975 | 498 | 264 |
| 500 | on | off | 13 ms | 658 | 39.3 + 3.2 | 19 of 2033 | 414 | 62 |
| 500 | on | on | 13 ms | 110 | 14.1 + 14.5 | 313 of 1884 | 473 | 104 |

- About one MSI per flip in every row (0.99 to 1.03 per run) and at most 0.07 pended again.
- No interrupt was lost: a second series of 36 rows (load 57 to 74, about 20500 flips) asked the
  display for a completion without its interrupt whenever the guest waited for 100 ms.
- The slice cut the late ticks from 8 to 16 % to 1 to 2 % while the clock only ticks, at no CPU cost.
- The direct completion halved the median interrupt delay or better.
- With the clock taking the flips, the reactor woke about 120 instead of 700 times per second, and
  both threads together used about 30 instead of 50 ms of CPU per second. The clock then does the
  work of the kick, and above a load of 60 it was late more often (up to 173 of 318 ticks in one
  run). At 5 ms fewer frames were missed, at 13 ms about as many. The rows ran under different
  load, so small differences in missed frames mean nothing.
- Why three looks per frame: a single look 1 ms before the tick made the clock late at the tick
  itself (93 of 3551 against 15 of 3576), because the work just before it had used up its share.
  Handing the flips to the reactor in the last millisecond missed more frames (88 to 90 of 2400
  against 31 to 37).

**A guest without the card.** Linux 7.3 with driver 620.85.02 in pure emulation (`--display`, no
interrupt page), 2 x 600 page flips per run (`kmsflip`), same device binary, seven runs each,
alternating, load 11 to 53:

| Slice | Ticks later than 1 ms | Clock p50 | Frame interval, mean / median of the 14 series |
|---|---|---|---|
| 0 | 140 of 8357 (1.7 %) | 63 to 127 us | 19.6 / 19.8 ms |
| 500 | 46 of 8397 (0.5 %) | 15 to 31 us | 20.5 / 19.5 ms |

- All 16800 flips completed, none timed out. The clock came on time more often, but the guest's
  frames did not get better: here its vCPUs and the trapped accesses are late, not the clock. So
  the slice stays off until a run on the card shows a gain in the frames.
- The clock raised 1218 to 1344 times for about 1210 flips. A device from before 2026-12-22 raised
  2380 times in the same test.
