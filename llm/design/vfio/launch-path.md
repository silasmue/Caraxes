<!-- SPDX-License-Identifier: MIT -->
# The launch path: where a short kernel's microseconds go

Written 2026-09-25 for the operator's direction of the morning: optimise the short kernel. The
morning matrix had it at 15 us per launch against 6 us native (2.5x), rlprobe stage 4 at 1.7x
and PPO at 0.67x ([benchmark.md](benchmark.md) "Morning matrix"). This document measures the
chain of one launch on the device side, names what changed, gives the numbers and the switches.
Code: `crates/vfio-user-nvgpu/src/launch.rs` (new), `poll.rs`, `channel.rs`, `ctrl.rs`,
`device.rs`, `fb.rs`, `mirror.rs` (the ring and the event loop only), `intr_page.rs`, `trace.rs`.
Records: `llm/runs/opt-launch-2026-09-25/`.

## Summary

1. **The device's share of a ring was 6.4 to 9.8 us at the median, and three uncached BAR1
   reads, a BAR1 flush and the notes made it.** One uncached read of the pool's USERD page
   through the device's BAR1 window costs 0.7 to 1.2 us on this host; a ring made five of them
   (`note_rung`, twice two for GPGet and GPPut) plus a flush read per window.
2. **`LVFIO_LAUNCH_FAST=1` halves it** without changing a ring's order: ring to host doorbell
   p50 6.4 to 3.0 us (launch loop), 9.8 to 3.7 us (rlprobe), 8.0 to 3.4 us (PPO); the work after
   the host doorbell 4.2 to 1.9 us.
3. **1000 back-to-back launches (`bench-cu launch`): interval p50 18.9 to 13.4 us, the
   synchronize wait 14.1 to 9.3 us**, three interleaved reps each on a loaded host. The launch
   call itself (4.0 to 5.5 us, the guest's pushbuffer and GPPut stores and the doorbell exit) is
   unchanged.
4. **What remains is outside the device's ring**: the guest's launch call (about 4.5 us) and,
   in the synchronize wait, about 6 us from the host doorbell to the guest seeing the semaphore
   (the physical GPU's fetch and run at P5/P8 clocks, and the host scheduling the mirror's TSG
   among the other clients' work). The completion interrupt is not on the path: libcuda's auto
   (spin) wait never asks for one (158 host events within 1 ms of a host doorbell against
   9106 rings).
5. **rlprobe and PPO did not move measurably** under this morning's host load (load average
   5 to 27, three other VMs with GR work); see §5. The interrupt gate (`LVFIO_INTR_GATE_MS`,
   backlog item 5) holds foreign interrupts while the VM is idle; the adaptive hybrid window
   (`LVFIO_DOORBELL_POLL_ADAPT_US`) did not pay off.

## 1. Method

`LVFIO_LAUNCH_TIMING=1` (launch.rs) times each step of a ring into a fixed histogram
(100 ns buckets to 100 us, then 10 us to 10 ms) and prints one `launch timing:` line per step in
the exit summary. Off, every hook is one relaxed load. The steps:

| Step | From, to | Where |
|---|---|---|
| lock | `epoll_wait` returned (a trapped doorbell: its message arrived), Device mutex held | device.rs `spawn_token_reader_hooked`, `SharedDevice::region_write` |
| dispatch | mutex held, the shadow doorbell entered (token to channel, BAR2 memfd check, `note_rung`, notes) | mirror.rs:815 |
| ran-ahead check | `note_ran_ahead`: GPGet and GPPut of USERD | mirror.rs:819 |
| plan | lazy flush and shadow re-sync planning | mirror.rs:830 |
| worker wait | `wait_all`: the ordering barrier | mirror.rs:834 |
| BAR1 flush | `FakeFb::flush` | mirror.rs:836 |
| USERD read | GPPut for the forward record | mirror.rs:842 |
| host doorbell write | the store to the host's doorbell page | mirror.rs:1935 |
| tail | host doorbell to the end of the ring (error scan, notes, trace) | launch.rs `end` |
| ring to host doorbell (sum) | `epoll_wait` returned to the host doorbell | launch.rs `host_doorbell` |
| host doorbell to the next host event | the oldest host doorbell no event answered yet to the next host non-stall event (events with none waiting are counted apart) | mirror.rs `event_loop`, launch.rs `host_event` |
| host event to raise | the event to `IntrShared::raise` done | mirror.rs `event_loop` |
| raise to MSI | the raise to the MSI eventfd write by the interrupt page's reactor | intr_page.rs:686 |

The reactor also counts the rings whose `epoll_wait` had blocked (the scheduler wake-up lies
before `seen` and is not in the histograms) and the host events by the age of the last host
doorbell (item 5's population). Trapped doorbells (every Windows doorbell under QEMU) are rings
too since 2026-09-29, counted apart. Until then the host-event step took the age of the last
host doorbell, which on Windows put every sample in the overflow bucket (P36: p10 = max =
15.8 s): most of its events answer no doorbell (channels fetching GPPut from USERD, the KMD's
own events).

The guest side: `bench-cu launch 1000` (vfio/tools/bench-cu.c, metric `launch1k` of
`bench-run.sh`) launches the 1000-cycle spin kernel 1000 times, each followed by
`cuCtxSynchronize` (nvprobe 4's loop), and reports percentiles of the launch call, the
synchronize wait and the interval. It was built on the host against cuda.h 13.4 (glibc symbols up
to 2.38) and staged as `bench-cu-launch` beside the guest-built `bench-cu`, so the P13 metrics
keep their binary.

Setup (`env.sh`): vm5, 610 guest, 1 GiB at slot 2, the host-execution environment and the
recommended windows (interrupt page, token pool 64, hybrid reactor 200 us, BAR1 pool 32 MiB,
BAR2 memfd, MSI re-arm ioeventfd, lazy plans). A is the frozen before-binary
(`vfio-user-nvgpu-launch-before-7095b3c`, the recommended configuration plus timing); B is
`vfio-user-nvgpu-launch-after-25c164b` with `LVFIO_LAUNCH_FAST=1
LVFIO_DOORBELL_POLL_ADAPT_US=2000 LVFIO_INTR_GATE_MS=50`. The host was busy all morning (other
agents' vm0, vm1, vm2, vm3 and vm7, load average 5 to 27), so `ab.sh` interleaves A and B per
rep, each in fresh VM lives: `launch` (short-auto, launch1k, copy), `rl`, and `ppo` (60 s).
`vfio/tools/launch-chain.py RUN` makes the tables below from the kept device logs.

## 2. The chain, before and after

Medians over three reps of each step's p50 (`ab/chain.md`; `launch` lives, which the launch loops
dominate, and `rl` lives):

| Step, p50 us | A launch | B launch | A rl | B rl | A ppo | B ppo |
|---|---|---|---|---|---|---|
| lock | 0.6 | 0.6 | 0.5 | 0.6 | 0.6 | 0.6 |
| dispatch | 1.2 | **0.1** | 1.6 | **0.1** | 1.5 | **0.2** |
| ran-ahead check | 1.5 | **0.9** | 2.5 | **1.4** | 2.0 | **1.1** |
| plan | 0.2 | 0.2 | 0.2 | 0.2 | 0.2 | 0.2 |
| worker wait | 0.1 | 0.1 | 0.1 | 0.1 | 0.1 | 0.1 |
| BAR1 flush | 1.4 | **0.1** | 2.3 | **0.1** | 1.5 | **0.1** |
| USERD read | 1.5 | **0.8** | 2.5 | **1.2** | 2.0 | **1.1** |
| host doorbell write | 0.1 | 0.1 | 0.1 | 0.1 | 0.1 | 0.2 |
| **ring to host doorbell** | **6.4** | **3.0** | **9.8** | **3.7** | **8.0** | **3.4** |
| tail after the host doorbell | 4.2 | **1.9** | 4.2 | **1.9** | 4.8 | **2.0** |
| rings after a blocking wait | 807 of 9106 | 269 of 8931 | 1232 of 77280 | 662 of 82420 | 33833 of 844935 | 14415 of 875695 |

The before series (`before/chain.md`, per-metric lives, first half of the morning) has the same
shape with the reads slower (ring to host doorbell 8.9 us in short-auto, 9.4 us in rlprobe).

The launch loop as the guest sees it (`bench-cu launch 1000`, p50 per rep):

| | A rep 1 / 2 / 3 | B rep 1 / 2 / 3 | A median | B median |
|---|---|---|---|---|
| interval | 19.45 / 18.94 / 18.20 | 12.33 / 15.05 / 13.37 | 18.94 | **13.37** |
| launch call | 5.49 / 4.23 / 4.02 | 4.57 / 4.91 / 3.94 | 4.23 | 4.57 |
| synchronize wait | 13.74 / 14.64 / 14.10 | 7.66 / 10.01 / 9.33 | 14.10 | **9.33** |
| interval p99 | 79 / 43 / 339 | 54 / 62 / 188 | | |

Reading the chain of one launch (B, p50):
- **Launch call, 4.6 us (guest):** libcuda writes the pushbuffer (guest RAM), the GPFIFO entry
  and GPPut (the pool, write-combined BAR1) and rings the pool token; the doorbell write exits to
  KVM, which signals the ioeventfd (1.2 to 1.4 us, doorbell-token-pool.md (b)). Not changed here.
- **Eventfd to the reactor, under 0.2 us:** at a 13 us rhythm the hybrid reactor is inside its
  200 us window, one `epoll_wait(0)` per 170 ns (doorbell-poll.md).
- **The device's ring, 3.0 us** (was 6.4): one uncached qword read for the ran-ahead check, the
  plan and barrier (0.3 us), the flush skipped, one uncached read of GPPut, the host doorbell.
- **Host doorbell to the guest seeing the semaphore, about 6 us:** the synchronize wait minus the
  ring. It holds the PBDMA's fetch of the GPFIFO entry and the pushbuffer, the 1000-cycle kernel
  (1.0 to 2.4 us at the 420 to 960 MHz graphics clocks the `# gpu` lines of the records show at
  the start of each run, P8 or P5), the
  semaphore release to guest RAM and libcuda's spin seeing it; and, with other VMs on the card,
  the host's time-slicing of the mirror's TSG. Native pays the fetch, the kernel and the release
  too; its 6 us per launch (closing series) is launch call plus wait.
- The synchronize wait fell by 4.8 us while the ring fell by 3.4 us; the rest lies within the
  reps' spread (7.7 to 10.0 us in B) or in the shorter tail, which holds the Device lock and the
  reactor's core.

The completion side (`host event` steps): the host's non-stall notifier reaches the event thread,
which raises the vector in 2 to 4 us; the interrupt page's reactor writes the MSI 11 to 15 us
after the raise at the median (a blocked reactor's wake-up; p90 in the hundreds of us when the
vector is still pending in the page and the MSI waits for the guest's ack, intr-page.md §3). In
the launch lives only 145 to 158 host events came within 1 ms of a host doorbell, against about
9000 rings: the launches ask for no completion interrupt, and 80 % of the events are other
clients' work on the engine (backlog item 5).

### 2a. The per-submission chain of rlprobe and PPO

The step "host doorbell to the next ring" (`ab/chain.md`) is the device's view of the guest's
rhythm: from one host doorbell to the next guest doorbell of any channel.

| p50 us | A rl | B rl | A ppo | B ppo |
|---|---|---|---|---|
| ring to host doorbell | 9.8 | 3.7 | 8.0 | 3.4 |
| tail after the host doorbell | 4.2 | 1.9 | 4.8 | 2.0 |
| host doorbell to the next ring | 7.5 | 13.5 | 11.8 | 17.9 |
| one ring cycle (sum) | 17.3 | 17.2 | 19.6 | 21.3 |
| rings per life | 77280 | 82420 | 844935 | 875695 |

- rlprobe submits about 50 rings per environment step (82420 rings for 1437 H2D and 1437 D2H of
  stage 4 plus stages 0 to 3), one every 17 us inside a step, in A and in B alike. In A the
  device was busy 14 of those 17 us (ring plus tail) and the next doorbell waited in its eventfd;
  in B it is busy 5.6 us and then waits 13.5 us for the guest. The cycle is set by the guest
  (PyTorch's dispatch, libcuda's pushbuffer and GPPut stores, the doorbell exit), not by the
  device, which is why stage 4 did not move.
- PPO is the same at a coarser grain (14000 rings per second, a 20 us cycle).
- Per step, the chain around the rings is the H2D of the observation (a pageable copy: libcuda's
  staging buffer and a copy-engine submission), the forward kernels, the sample, and the D2H of
  `.item()` with its synchronize, which waits for the GPU's completion of everything before it.
  `vfio/tools/stepchain.py` (metric `stepchain`) times these phases one by one in the guest;
  §7 has its numbers.

## 3. What changed (`LVFIO_LAUNCH_FAST=1`)

Each cut keeps a ring's order: plans applied (`wait_all`), BAR1 flush, GPPut read, host
doorbell.

| Cut | Code | Saves (p50) | Ordering argument |
|---|---|---|---|
| GPGet and GPPut of USERD as one aligned qword (0x88, 0x8C) for the ran-ahead check | mirror.rs:655 `userd_ring`, launch.rs:529 `userd_pair` | 0.6 to 1.1 us | the same two dwords, now from one bus read, so also a consistent pair |
| GPPut alone for the forward record | mirror.rs:676 `userd_put` | 0.7 to 1.3 us | the same read, after the flush, as before |
| No `note_rung` read under the token pool | channel.rs:398 | about 1 us of dispatch | `gp_put_seen` is read only by `Registry::pending`, the token-less reader's, which the pool excludes (main.rs:358) |
| BAR1 flush only after a device store | fb.rs:632 `VramStore::flush`, launch.rs:372 `flush_needed` | 1.3 to 2.2 us | the flush drains the device's own write-combine buffers; skipped only when the device stored nothing through a window since the last flush (the store sets the flag, fb.rs `VramStore::write`). The guest's pool stores never were in the device's buffers; the GPPut read that follows is a read of the same VRAM through the same BAR |
| The ring's notes: the pool note formatted after the host doorbell, the redundant `doorbell ioeventfd` note dropped, one trace flush per ring | ctrl.rs:253, device.rs:588, trace.rs `events` | dispatch 1.1 us, tail 2.3 us | notes only; the census's two counted notes (`doorbell token ... (eventfd)`, `doorbell: guest chid`) stay |

Flushes in B: 455 to 1636 done, 78426 to 1473543 skipped per life (the done ones are the
device's own stores: pool moves, memfd syncs, token hand-outs).

Tests (`cargo test -p vfio-user-nvgpu`, both variants): `fb::fast_flush_never_skips_a_device_store`
(a store is always drained before the next doorbell; only an empty flush is skipped; switch off,
every flush runs), `launch::flush_gate_skips_only_an_empty_flush`,
`launch::userd_pair_splits_the_qword`, `channel::pending_follows_gpput_on_both_paths` (the read is
skipped only with the pool on), `launch::a_ring_records_its_steps_in_order`. The switch is read
per thread in tests (`set_fast_here`), so no test leaks it into another.

### 3a. The lean evidence (`LVFIO_LAUNCH_FAST=2`)

After the cuts of §3 the ran-ahead check is still 0.9 to 1.4 us of the ring (one uncached qword
read of USERD). It is evidence only: it counts doorbells whose host channel already fetched
entries past the last forward, and it logs the ones with plans pending (untrapped.rs `HoldStats`);
nothing in the ring depends on it. `2` skips its read when no plan is pending (mirror.rs:695,
launch.rs:346 `evidence_needed`): the logged lines and the pending count stay exact, only the
total count stops covering doorbells without plans. The forward record (GPPut after the barrier
and the flush) is still read at every ring, so the next pending doorbell compares against a fresh
value. Test: `launch::lean_evidence_reads_whenever_plans_are_pending`.

### 3b. The direct completion (`LVFIO_INTR_DIRECT`, on with the interrupt page)

§2 measured the raise-to-MSI step at 11 to 18 us p50 (83 us in B's PPO lives): the event thread
set the pending bit, wrote the interrupt page reactor's wake eventfd, and the reactor, often
blocked after its hybrid window, woke, scanned the page and wrote the MSI. Since 2026-12-22 the
raise runs that same scan on the event thread (intr.rs:94, `IntrShared::attach_direct`): the
vector is folded into the page, the page stores are fenced, then the MSI eventfd is written, as
the reactor does it (intr_page.rs `scan_racing`). The page's mutex orders the two scanners;
whichever takes the raised flag writes the page and the MSI, and the other finds nothing.
Rules and tests:
- nothing is reported before the host reported it: the direct scan runs only inside a raise,
  and a scan without a raise writes no MSI;
- the page shows the vector before the MSI is written, and a raise while the vector is still
  pending costs no second MSI (`intr_page::direct_completion_orders_the_page_before_the_msi`);
- racing the reactor's scan, every raise ends with exactly one MSI and the vector in the page
  (`intr_page::direct_completion_racing_the_reactor_loses_nothing`, 2000 rounds);
- four raising threads against the reactor's scan, in both delivery modes (tagged tree, exact
  read-only tree): each raise is served once
  (`intr_page::direct_completions_of_many_threads_are_served_once_each`);
- after its MSI a raise still wakes the reactor when the guest answers with stores that do not
  trap (a tagged tree, or another polled page: `IntrPage::polled`). Without that wake the ack was
  seen up to 1 ms late. With an exact tree and no polled page nothing wakes;
- the display clock raises once per tick (engine.rs `Engine::tick_io`). It used to raise in the
  catch-up and again after it. The reactor merged the two; the direct completion folded the first
  at once, so the guest's ack pended the second again, with a second MSI for almost every tick
  (848 to 894 for 919 flips, three runs of 2026-12-22, against 54 to 102 without the direct
  completion). `engine::a_tick_raises_once_for_all_its_causes`;
- `0` turns it off; `1` is refused without the page (`direct_requested`); a dropped page falls
  back to the wake.

This is also the MSI coalescing the brief asked for: while the guest has not acked a vector, the
page already drops the second MSI (intr-page.md §3), so a guest that is polling its semaphore
and has not taken the first interrupt gets no second one.

## 4. The interrupt gate (`LVFIO_INTR_GATE_MS`, backlog item 5)

The host's non-stall notifiers are engine-wide: the desktop's and the other VMs' GR work raise
this guest's vector too. The gate (launch.rs `Gate`, mirror.rs `event_loop`) holds an event that
comes while this device wrote no host doorbell for ten holds, and delivers every held vector
together once the hold has passed since the first, or at once with the next event inside the hot
window. Rules, each in `launch::gate_delays_foreign_events_and_never_loses_one`:
- nothing is delivered before the host reported it (the gate only delays);
- nothing held is lost: every held vector is delivered at most one hold late (the event thread's
  poll timeout is the hold's remainder);
- a vector outside the 64-bit mask is never held; RC events are never gated.

This is "forward only on progress" in its safe form: the device cannot see a completion (the
semaphore is guest memory it does not watch), so it cannot drop an event, only delay the ones
that come while it has no recent work of its own. A kernel longer than ten holds that the guest
waits on with a blocking synchronize gets its completion up to one hold late. With a 50 ms hold:
181 to 1058 events held per launch life, 573 to 2187 per rlprobe life, delivered in 23 to 268
releases; MSIs for raises per launch life 774 to 1547 (A) against 620 to 757 (B). The idle rate
(55 per second, trap census) was not measured separately.

## 5. What did not pay, and the loaded host

- **The adaptive hybrid window** (`LVFIO_DOORBELL_POLL_ADAPT_US`, poll.rs `Wait`): after an
  event the reactor spins for 1.5 times the longest of the last 8 gaps below the cap. rlprobe's
  blocking wake-ups were 1.6 % of its rings in A already (1232 of 77280) and fell to 0.8 %; PPO's
  from 4.0 % to 1.6 %; the reactor's CPU rose with it (PPO device CPU 27 to 37 s in A, 32 to 49 s
  in B). No guest metric improved beyond the noise; `ab-rl-noadapt/` repeats rlprobe with the
  fast path and the gate but without the window; it was stopped at the first agent's cut-off
  after one A life and is not used (`ab-rl-noadapt/stopped.txt`). Keep it off.
- **rlprobe stage 4:** A 2.4 s [2.2-3.0], B 2.7 s [2.6-3.0]; transfers per second 1192 against
  1052. The ring is 6 us shorter, but a step of rlprobe waits on its H2D and D2H copies, whose
  time the host's GR and copy engine sharing sets this morning (vm3's device used 5 to 30 s of CPU
  in the same minutes).
- **PPO (60 s):** A 16223 and 34093, B 8800 and 42747 steps per second, at load averages of 11
  to 27; not a comparison. Its rings per second (14000) make the per-ring cut worth about 5 %
  of a core.
- **Copy:** unchanged within the known bimodality (h2d pinned 1 MiB 4.7 to 10.9 GB/s in A,
  6.0 to 6.1 in B; the link state, benchmark.md "Morning matrix").
- **P24, polling GPPut in memory instead of the eventfd:** with the pool, GPPut lives in VRAM
  behind BAR1, and each poll would be an uncached read of 0.7 to 1.2 us per channel per
  iteration, against 170 ns for one `epoll_wait(0)` over all 64 tokens. Not built; it needs a
  USERD in guest RAM (doorbell-poll.md "Next step").
- **Batching host rings:** a wakeup that carries several tokens rings each once; two advances of
  one channel within one wakeup were not seen often enough to matter (the eventfd counts them as
  one event). §2a shows why a window would not help either: in B the device waits 13 to 18 us
  per ring for the guest, so a second advance of the same channel inside one ring is rare, and
  holding the first to wait for it would add its wait to every launch.
- **The tail after the host doorbell (1.9 us in B), not built:** it is the pool note's
  formatting in ctrl.rs and the trace write, one `write` of the buffered notes per ring
  (trace.rs `events`). A 91-byte `write` to a file on /var/lib/leandro costs 1.36 us p50 on this host
  (1.11 us on /tmp; measured from Python, so an upper bound). The tail does not delay the launch
  whose doorbell it follows; it delays only a ring that arrives during it, and §2a shows the next
  ring arriving 13 to 18 us later. Deferring the flush would move the write off the reactor at
  the price of trace lines that lag behind the guest; not worth it at these rhythms.

## 6. Switches

| Variable | Default | Meaning |
|---|---|---|
| `LVFIO_LAUNCH_TIMING` | off | `1`: the per-step histograms of §1 in the exit summary (`launch timing:` lines) |
| `LVFIO_LAUNCH_FAST` | off | `1`: the cuts of §3; the exit summary adds `launch fast: BAR1 flushes N done, M skipped`. Recommended on |
| `LVFIO_INTR_GATE_MS` | off | a hold of 1 to 1000 ms: the gate of §4, hot for ten holds after a host doorbell; the device log gets `intr gate:` at the end |
| `LVFIO_LAUNCH_FAST=2` | off | `1` plus the lean evidence of §3a; the `launch fast:` line adds the skipped ran-ahead reads |
| `LVFIO_INTR_DIRECT` | on with the interrupt page | the direct completion of §3b, `0` off; the `intr page` summary adds `intr page direct: N raise(s)` |
| `LVFIO_EARLY_RING` | on | `0`: every doorbell of a pool token takes the full path (§7) |
| `LVFIO_DOORBELL_POLL_ADAPT_US` | off | hybrid only, at least the idle time: the adaptive spin window's cap (§5); `doorbell poll` shows the last window |

Records: `before/` (the first series, per metric, stopped after rlprobe's second rep when the load
made a serial comparison useless), `ab/` (the interleaved A/B), `ab-rl-noadapt/`,
`gate-after/` (the cuda gate with B's switches), each with `setup.txt`, `hostwatch.txt` and
`host-xid.txt`. Scripts: `env.sh`, `bench.sh`, `ab.sh`, `gate.sh`, `stop.sh`.

## 7. The early ring (`LVFIO_EARLY_RING`, 2026-12-23)

A full ring takes the device lock and checks what stands between the guest's doorbell and the
card. In a loop of short kernels nothing does. So a full ring that found nothing arms its token
slot, and the reactor writes the slot's next doorbells to the card before it takes the lock
(`early.rs`). `0` turns it off.

- **Armed when** no plan is deferred or being applied, no root is held, no ring or build waits,
  the channel is built and simply rung, its USERD is the guest's own page, no BAR1 replica of its
  memory exists, and its BAR2 pages were compared less than 10 ms ago by a guest whose flush the
  device sees ([bar2-memfd.md](bar2-memfd.md) §3 rule 4).
- **Disarmed by** anybody who takes the device lock: every trapped access, every RPC, every
  invalidate, the display clock. So nothing takes it without need: the MSI re-arm after each
  interrupt did, and cost PPO 60 % of its full rings (17,026 of them in one run, 6,635 without). Asked again at each ring: a flush owed and posted doorbells,
  which arrive without the lock.
- **Excluded from holds.** A holder first announces itself, then waits for a ring under way; a
  ring first announces itself, then looks for a holder. So a ring is either complete before the
  holder's first action or takes the full path. Test: `early::no_early_ring_lands_inside_a_hold`.
- **Bound:** 10 ms, then one ring takes the full path and counts those before it
  (`doorbell(s) forwarded (N early)`).
- **Tokens that are not the pool's (Windows, 2026-12-29).** Each pool token has a slot; any other
  token is named when its full ring found nothing, up to 32 at a time, the oldest goes first. The
  USERDs of its channels are private: the ring copies the guest's GPPut into the host's page before
  the doorbell, under the channel's own lock (`UserdSlot::submit`), and writes no doorbell when
  there is nothing new. A channel in a migration, not ready, or with a GPPut outside its ring takes
  the full path.
  - Such a token often names two channels. The guest reads the host's token from its notifier page
    and rings with it, and its ChID is a guest channel's too (`route_token`): 470,629 of 567,456
    doorbells in one run. All channels of the token must allow the early ring, then all ring.
- **Doorbells written over each other.** The page holds one word, so of two doorbells within about
  a microsecond the first is lost, and the follow-up scan found it 50 us to 1 ms later. For a guest
  with private USERDs every GPPut lies in RAM. So the reactor looks at those of the channels in use
  after each doorbell, and again 1, 2, 4 ... 1024 us later (`ByToken::beside`), rings what is armed,
  and takes the device lock only when another channel waits.

## 8. PPO taken apart (2026-12-23)

PPO starts many short kernels and copies a few bytes in between. A quiet host, RTX 2070, a Linux guest,
native and guest in turn, two or three runs each:

| | native | small pages | huge pages |
|---|---|---|---|
| PPO, steps/s, trapped doorbell | 105,800 | 68,800 (65 %) | 78,900 (75 %, one run) |
| PPO, steps/s, doorbell page | 105,800 | 83,000 (78 %) | 98,500 (93 %) |
| RL, transfers/s, doorbell page | 2,417 | 1,940 (80 %) | 2,117 (88 %) |

Medians in us; the guest has huge pages, one run of each:

| | native | trapped doorbell | doorbell page |
|---|---|---|---|
| one kernel started | 6.9 | 10.6 | 6.5 |
| one kernel started and waited for | 12.4 | 16.3 | 11.8 |
| 100 kernels started and waited for | 583 | 893 | 567 |
| 512 bytes to the GPU | 12.3 | 16.3 | 12.8 |
| 512 bytes back | 10.8 | 14.6 | 10.9 |
| a kernel after 3 ms of rest | 57 to 154 | 191 | 186 |
| policy forward | 527 | 729 | 569 |

Four causes, in the order of their size:

- **The exit.** A trapped start costs about 4 us more than a native one. The exit alone is 1.4 us on an idle
  host and 2.0 to 2.3 on a busy one; the device rings the card 0.5 us later. The doorbell page
  (`LVFIO_USERMODE_PAGE=1`, [intr-page.md](intr-page.md) §12.2) has none: the guest stores the doorbell to
  memory and the reactor rings the card.
- **Small pages under the guest's RAM.** The device pins the RAM before the guest touches it, and without
  `MADV_HUGEPAGE` its faults left 60 % in 4 KiB pages. The CPU ran 10 % slower in PPO (0.80 instead of 0.87
  instructions per cycle, half again as many page walks), also in code that never touches the card. Now
  90 % is huge. Needs `shmem_enabled` at `advise` or more on the host, which is the kernel's default on Arch.
  On a full host the kernel moves pages around for each huge one: 6 GiB took 10 s, and the guest's driver
  gave up on its first invalidate. So the search may cost 0.5 s in all; the rest gets small pages, and the
  log says so (`registrar.rs` `Prefault`).
- **The reactor's core took the clock.** While the reactor polls, the other cores of its L3 stayed at 3.3 GHz.
  Shared with the reactor, the guest's core ran at 3.13 GHz instead of 3.89, and PPO at 85,000 to 89,000
  steps/s instead of 102,000 to 105,000. Which case a run got was the scheduler's choice, hence the scatter
  between runs. The reactor now rests in `MWAITX` between two looks (`nap.rs`): a store to the doorbell wakes
  it, about a microsecond is the longest rest. Then both placements give 3.88 GHz and 101,000 to 103,000. Only on
  AMD so far; elsewhere it polls as before.

| vCPUs and reactor | polling | resting |
|---|---|---|
| on different L3 caches | 104,900 / 102,400 | 101,000 |
| on the same L3 cache | 87,500 / 85,200 | 103,300 |

  (Steps/s within one run, the host moving the vCPUs every 3 s. Confirmed with the reactor on either half.)
- **A reactor asleep.** After 200 us of rest it looked once per millisecond, so a kernel after 3 ms of rest
  took about 390 us, and one burst in ten 600 us longer. For 10 ms after the last work it now looks each 30 us.

What is left of the page's weak points: the reactor has to run. On a host with more work than cores it lost
its core for milliseconds. It has a short time slice now; not measured again under load.

### Two at a time (2026-12-27)

Two VMs with 8 vCPUs each, or two native programs, on 8 cores with 16 threads and two L3 of 16 MiB; the desktop
drew two 2560x1440 screens at 144 Hz on the same card. PPO, sums in steps/s. The condition changed every 4 s in one
long run, forth and back, so all rows of a column saw the same host:

| the VMs' threads run | run 1 | run 2 | run 3 | run 4 | run 5 | run 6 |
|---|---|---|---|---|---|---|
| where the scheduler puts them | 118,400 | 109,000 | 123,900 | 122,000 | 122,500 | 122,800 |
| off the reactors' CPUs | 122,600 | 126,100 | | | | |
| off the reactors' cores | 123,300 | 127,700 | | | | |
| each VM on three cores of its own | 134,000 | 137,000 | 141,400 | 130,500 | | |
| the same, cores from both L3 | | | 128,800 | 132,600 | | |
| each VM on an L3 of its own, off the reactors' CPUs | | | 140,500 | 132,300 | 140,400 | 140,800 |

Two native programs: 161,800, 162,300 and 165,000.

- **An L3 for each VM brings 13 %**, from 76 % of twice native to 85 %. A reactor does not leave its CPU, and the
  scheduler puts vCPUs there: reactors waited 9 to 18 % of the time, with an L3 each 3 to 7 %. The rest of the gain
  is that a VM's threads stay near their data; how much of it is the L3 itself is open (runs 3 and 4 disagree).
- **The device does it itself** (`vmcpus.rs`), as long as two VMs work on the card at the same time. A VM that works
  alone keeps the whole CPU, one with more vCPUs than an L3 has CPUs too, and threads that a manager pinned keep
  their masks.
- **With that rule in the device**, new and old in turns, two runs each of the suite's `par` group: PPO 124,100 and
  125,400 against 110,900 and 115,400 (134,200 against 121,500 and 117,800 in longer runs), RL 2,680 and 2,710
  against 2,360 and 2,450 transfers/s, memory first touched by the GPU 255 and 306 ms against 327 and 344. Training,
  llama.cpp, copies and allocations stay within 3 %. A single launch with its wait takes 180 and 210 us against 149
  and 120: the two VMs now take strict turns on the card, as two native programs do (241 us).
- **15 % are still open**; one VM alone lacks 6 %. The parts of a step in two VMs with an L3 each, against two native
  programs (`tools/cuda-suite/ppostamp.py`): pure Python 27 us against 25, 100 launches 645 against 547, a forward
  pass of the policy with its wait for the card 820 against 570, an update 1,090 against 820.

No cause, each tried in turns:

- how long the reactor looks before it sleeps: 5 ms instead of 200 us gave 141,000 and 139,400;
- the second ring of each doorbell (`AGAIN`): without it 138,900 and 139,300;
- the doorbell page: trapped doorbells gave 101,900 and 98,700 where the page gave 97,500 to 119,700;
- the time slice: 2 ms gave 116,200 and 109,300;
- `nvidia-smi` once per second and VM, as the test script calls it: 115,700 and 118,300 with it.

Huge pages are not settled. With two VMs most of the guests' RAM was in small pages, but the VM with fewer huge
ones was often the faster of its pair.

## 9. Late work at a doorbell

Built on 2026-12-23 (`latework.rs`), always on; [first numbers](#first-numbers) below. The
[target](target-architecture.md#the-rule-that-makes-the-data-lane-possible) is a doorbell at which
nothing is left to do. This line shows how far a guest is from it. It is in the exit summary and in the
live state dump (`echo state > <state dir>/device-ctl`), so a benchmark can take it before and after:

`late work: looked_at=… guest=… poller=… again=… early=… gp_put_held=… software=… repeated=…; clean=… compared=… late=… late_us=… other_us=…; found deferred=R/N …; compared bar2=R/N bar1=R/N tables=R/N; unnamed: named_after=… never_named=… open=…`

| Field | Meaning |
|---|---|
| `looked_at` | rings of host channels that went through the device: the guest's (`guest`), submissions only the USERD poller found (`poller`), rings the device starts itself for a channel switched on again or whose root is named again (`again`) |
| `early` | rings that went to the card without a look; what they would have found is not known |
| `gp_put_held` | trapped GPPut stores that planned or waited for page tables, so the ring after them found that work done |
| `software` | rings of channels the device runs itself; they are in no other field |
| `repeated` | rings the poller or a software channel repeats for a submission that waits already; in no other field either |
| `clean`, `compared`, `late` | `looked_at` split: nothing to do, only comparisons without a result, late work. With table pages in BAR2 every ring compares them (`tables`), so `clean` stays near 0 |
| `late_us`, `other_us` | time from the dispatch to the end of the ring, for the late ones and the others; the memory hand-over before the dispatch is not in it |
| `found` | per kind `rings/amount`, the kinds below |
| `named_after`, `never_named`, `open` | what followed an `unnamed` change: an invalidate of the root; a ring more than 100 ms later, or the root's end, without one; nothing yet |

| Kind | Late work | Target item |
|---|---|---|
| `deferred` | invalidates put off by `ALLOC_LAZY`, planned at the ring | 1 |
| `unnamed` | page tables changed and no invalidate had named it (counted as `deferred` when both met) | 1 |
| `set_b` | the ranges of the host's own context buffers changed | 1 |
| `unapplied` | plans still in the worker, the ring waits | 1 |
| `bar2`, `flush` | pages the BAR2 memfd kept from VRAM; a flush that was still owed | 2 |
| `bar1` | pages of BAR1 replicas carried home | 2 |
| `build` | the host channel was built, or its build was under way | 3 |
| `userd` | the submission was copied into the private USERD | 4 |
| `held` | the ring was held for another reason: a page move, a disabled or quarantined channel, a changed root (item 5), a context the guest has not promoted yet (item 3) | 5, 3 |

`unnamed` decides item 1, and only 0 proves it, in a run whose every ring is looked at
(`LVFIO_EARLY_RING=0`). The two fields after it are hints: a guest that writes tables and rings before
it invalidates makes `named_after` grow, one that never invalidates `never_named`, but the invalidate
that followed need not be the change's own.

Not counted: a held ring forwarded later (its first look counted), and the looks when a channel group is
switched on again or the pool moves a page.

### First numbers

2026-12-23, RTX 2070, one Linux guest, the short CUDA tests of the suite (its group `c`), every ring
looked at (`LVFIO_EARLY_RING=0`), one run each:

| | Default | Own page tables, no `ALLOC_LAZY` |
|---|---|---|
| rings looked at | 31,096 | 31,541 |
| of them with nothing late | 98.0 % | 98.2 % |
| `build` | 400 | 400 |
| `flush`, `bar2` | 166, 50 | 175, 71 |
| `deferred` | 131 | 0 |
| `unapplied` | 12 | 7 |
| `unnamed`, all named by an invalidate afterwards | 10 | 8 |
| `set_b`, `bar1`, `userd`, `held` | 0 | 0 |

- With own page tables no ring plans anything any more. What is left on Linux is the channel built at its
  first ring (step 5 of the [roadmap](../roadmap.md)) and the BAR2 memfd (step 4).
- Not measured: Windows, nouveau and nova.

## 10. Windows (2026-12-30)

Windows drives the card through WDDM: allocations, frees and page moves are command buffers on a paging channel that
the device runs itself, and a finished kernel is an interrupt more often than on Linux. Two binaries in turns
(new, old, new) on one guest image, 8 vCPUs, the host desktop on 2x 2560x1440. One run each; ranges are repeats within it:

| | before | after | after, again |
|---|---|---|---|
| managed memory, 128 MiB to the card, ms | 363 | 163 | 152 |
| managed memory, 128 MiB back to the host, ms | 1,505 | 1,316 | 1,340 |
| allocate and free 64 MiB, us | 4,400 | 3,875 | 3,919 |
| allocate and free 1 MiB, us | 469 | 460 | 452 |
| launch and wait, us | 13.7 to 15.6 | 13.6 to 15.8 | 12.0 to 15.8 |
| launch and sleep, us | 29.7 to 30.4 | 24.8 to 29.0 | 25.7 to 28.5 |
| PPO, steps/s | 35,856 | 37,735 | 37,025 |
| RL, transfers/s | 949 | 962 | 967 |

What changed between the two:

- **One look per 64 KiB page** (`fb.rs`, `translate_pages`): the device translated each 4 KiB of a range alone.
  Planning the free of 64 MiB went from 500 to 158 us.
- **Small copies in a row are one push** (`channel.rs`, `CeBatch`): a page move is one `LAUNCH_DMA` per 4 KiB, up to
  256 in a segment, and each was a push of its own with its own wait. The batch ends before any other method.
- **Copies the guest calls pipelined run beside each other** (`devce.rs`, `Op::Copy`): the push made each wait for the
  one before. This came after the table; in turns again (new, old, new): 128 MiB of managed memory to the card 138 and
  132, 173 and 184, 142 and 162 ms, a copy of 4 KiB to the card 12.6, 30.3, 12.0 us.
- **An enable store re-arms only what it may have enabled** (`intr_page.rs`, [intr-page.md](intr-page.md) §3): each
  unmask at the top sent an MSI for a vector whose MSI was still on its way. MSIs per interrupt went from 2.02 to 1.31.

What is left, from the flight recorder (`LVFIO_FLIGHT`), `tools/windows/etwprof` and `tools/kvmstat`:

- **Back to the host** a 64 KiB fault takes 650 to 800 us, of which the device has 70. 80 % of the time is one loop of the Windows
  driver that copies from memory without a CPU cache: 16 bytes per load, about 130 ns each. The card has long finished then. Whether
  the driver does so on the real card too, or because of an answer of ours, native Windows has to tell.
- **Launch and wait has two states**, one per start of the VM and with every build: 12 us or 31 us. In the slow one
  the device sees about 60,000 fewer doorbells and 16,000 more interrupt acknowledges. Likely, but not proven: the
  launching thread runs on vCPU 0 then, which has all interrupts.
- **Allocate and free:** the device is busy for about half of the time, spread over many small steps; no single one is
  worth 5 % any more. Two later attempts (builds 14 and 15) brought nothing measurable: 1 MiB in turns 476 and 463,
  458 and 453, 493 and 469 us with the newer, the older and the newer build.
- **Free of 64 MiB:** 1.6 ms is the card filling the memory at 41 GB/s, because Windows clears what it frees.
- **Interrupts:** all of them land on vCPU 0. One takes about 30 us in `dxgkrnl` and 30 us more in deferred calls. With
  14,400 a second vCPU 0 is half busy, and a program whose launching thread runs there waits.
- **Exits:** vCPU 0 leaves the guest about 300,000 times a second in PPO, some 16 times per interrupt. KVM handles
  nearly all of them itself (`mmio_exits`, the device's part, are 16,000). Likely, but not measured: writes to CR8. KVM
  catches each of them while an interrupt waits that the current priority holds back (`svm_update_cr8_intercept`), and
  that is the state of a service routine that has queued its deferred call. With `kvm_amd avic=1` it catches none
  (`avic.c`). The host has it off, KVM's default before Zen 4; not tried.
- PPO and RL are mostly work of the guest's CPU: steps that never touch the card are 1.2 to 2 times slower than on Linux.

## Default since 2026-09-29

`LVFIO_LAUNCH_FAST=2` (fast ring path plus the lean evidence) is the default; `=1` keeps the
full ran-ahead evidence and `=0` turns the fast path off. It ran every Linux and Windows gate of
the night of 2026-09-28 without an Xid and took the short kernel from 20 to 13 us
(`llm/runs/night-2026-09-28/README.md`), one step toward one universal configuration.
