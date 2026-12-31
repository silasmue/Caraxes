<!-- SPDX-License-Identifier: MIT -->
# vm4-615 signalling-path latency matrix (2026-09-25/26)

Question: does the per-frame latency while streaming (display kicks down to about 10 per second,
Sunshine frame processing 55-96 ms in the poollock night run) come from the device's signalling
paths: (a) the interrupt page, (b) the doorbell reactor's wait mode, (c) the MSI re-arm path?

## Table

Kicks = `W bar0 0x00696000` per second in the window. Streaming values are w3/w5 (idle) and
w4/w6 (cursor). Sunshine latency: min of the minima / max of the maxima / mean of the averages
over w3-w6, one 20 s report per window. Guest sy/st and device threads (sum of `top -H` %, doorbell
reader + vfio-user thread) are means over w3-w6. Reactor stats are the device's exit summary
(the whole session).

| Configuration | Kicks/s idle (w1) | Kicks/s streaming idle | Cursor test kicks/s: no client / streaming | Sunshine latency min/max/avg ms | Guest sy / st % (irq/s) | Device threads % (doorbell, vfio-user) | Flip warnings | Reactor stats (session) |
|---|---|---|---|---|---|---|---|---|
| c1 baseline | 31.2 | 9.0 / 0.0 | 24.6 (with Sunshine; 62.4 after Sunshine hung) / 21.2, 24.8 | 17.8 / 219.2 / 53.8 (83.5, 58.1, 35.6, 37.8) | 7.0 / 1.8 (10233) | 86 (40, 45) | 0 | hybrid, reader 21 % of a core; lock wait p99 185 ms; intr page 1.06 M scans, MSIs 262k raise / 142k re-arm / 517 watchdog; 16440 invalidates held, 30.8 s, longest 102 ms |
| c2 interrupt page off (and display page) | 0.0 | - | **0.0** / - | - (no stream) | - | 90 (2, 86) | 0 | **display stalls**: guest soft lockup in `RmIsrBottomHalf` (15x), gnome-shell, nvidia-modeset and Sunshine hung; 13932 pool polls over 2 ms |
| c3 spin | 39.9 | 6.1 / 16.3 | 58.3 / 17.1, 13.5 | 22.5 / 461.8 / 69.5 (117.6, 51.7, 54.9, 53.7) | 8.2 / 8.2 (9622) | 128 (81, 46) | 0 | spin, reader 86 % of a core; lock wait p99 94 ms; 0.99 M scans, MSIs 123k / 172k / 1240; 11439 held, 25.4 s, longest 90 ms |
| c4 interrupt page off + spin | 0.0 | - | **0.0** / - | - (no stream) | - | 182 (97, 84) | 0 | same stall as c2 (5 soft lockups); reader 96 % |
| c5 baseline + re-arm ioeventfd off (re-arm traps) | 14.3 | 11.6 / 14.1 | 50.4 / 8.5, 8.3 | 27.7 / 229.9 / 77.2 (80.7, 84.5, 60.6, 82.9) | 10.2 / 6.5 (8907) | 90 (37, 51) | 1 | hybrid 23 %; lock wait p99 105 ms; 0.47 M scans, MSIs 104k / 98k / 1869; 10910 held, 23.6 s, longest 130 ms |
| c6 baseline, repeat | 10.7 | 12.4 / 0.0 | 37.6 / 18.3, 12.8 | 20.2 / 223.7 / 56.5 (71.1, 45.7, 38.9, 70.3) | 4.2 / 3.0 (8290) | 88 (35, 52) | 2 | hybrid 25 %; lock wait p99 5.0 s (one stall, around the failed first connect); 0.68 M scans, MSIs 151k / 113k / 797; 13577 held, 28.3 s, longest 77 ms |

Streaming idle kicks depend on screen content: 0.0 means a static desktop with no damage. The
cursor rows are the comparable load.

### Notifier to handler

- The trace cannot give the time from a host notifier firing to its MSI write:
  - The event thread's `host notifier ... fired` notes are queued. They reach the trace at the next
    traced event, not when they fire.
  - Page mode writes the MSI from the reactor without a trace line.
- Proxy (`tools/ana.py`): the time from a flushed `fired ... MSI` note to the next MSI re-arm, the
  guest's end of the ISR (eventfd E line, or trapped `W 0x88704` in c5). It includes the queueing
  delay.

| Cell | p50 / p90 / p99 over the streaming windows |
|---|---|
| c1 | 2.5-3.4 / 5.8-7.9 / 15-19 ms |
| c3 spin | 2.8-4.8 / 9.3-24.8 / 21-61 ms |
| c5 re-arm trapped | 2.8-3.8 / 7.9-10.9 / 22-30 ms |
| c6 | 2.9-3.4 / 6.0-9.8 / 14-28 ms |

- No configuration brings this into the sub-millisecond range. An interrupt's handling takes
  milliseconds end to end in every cell.
