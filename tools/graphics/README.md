<!-- SPDX-License-Identifier: MIT -->
<!-- SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de> -->
# Vulkan compute unit timing

`vk-unit-timing` is an original, headless TU106/NVIDIA Vulkan diagnostic. Build
it with `build.sh /absolute/output/vk-unit-timing`; the script embeds both
locally compiled SPIR-V shaders in the executable. `--self-test` runs only CPU
arithmetic, timestamp-wrap and calibration-capability checks. No Vulkan API is
called by that mode.

Examples for an owner-controlled native/guest harness:

```sh
vk-unit-timing --mode alu --iterations 256 --samples 7 --warmup 2 --seconds 120
vk-unit-timing --mode stream --mib 64 --samples 7 --warmup 2 --seconds 120
```

ALU transforms 65,536 device-local words with 32, 256 or 1024 runtime loop
iterations. Stream reads and writes two device-local 16 or 64 MiB buffers;
one host-coherent staging buffer is used only for upload and full verification.
Stream's reported logical byte count is one read plus one write per element,
not measured DRAM traffic. The GPU interval brackets an explicit write-order
barrier and pre-recorded compute dispatch with TOP/BOTTOM timestamp queries.
JSONL keeps warmups and measured
samples separate and reports CPU submit, fence wait, query retrieval, GPU ticks
and elapsed time. Upload, preconditioning and complete output readback happen
outside the measured command buffer. Every word is checked against a CPU
reference. Exit status 0 requires all samples and exact verification.

Add `--calibrate` to record CPU endpoints and raw CPU/GPU clock pairs before and
after each sample. It requires `VK_KHR_calibrated_timestamps` or the EXT fallback,
with both DEVICE and Linux CLOCK_MONOTONIC domains. Each pair includes API-call
brackets and `max_deviation_ns`. Calibration is off by default and fails explicitly
when unsupported. Assess uncertainty, drift, timestamp wrap and calibration age
before correlating endpoints. Guest CLOCK_MONOTONIC still needs a separate mapping
to the host backend clock; these rows do not establish a latency split.

Per-job wall/GPU time must stay under one second; fences have a ten-second
failure bound. A 120-second maximum alarm and internal deadline bound the
process, while an external harness should also apply its own timeout. One run
does not establish sustained FPS, physical DRAM bandwidth, clock equivalence,
or a depth-rendering result.

## Desktop latency beside a busy VM

`vk-frame-latency [seconds] [iterations] [Hz]` (`build.sh /absolute/output/vk-frame-latency`)
runs on the host. Like a compositor it submits a little GPU work at every frame of a 60 Hz
screen (1000 iterations: about 1 ms on an idle RTX 2070) and prints how long the work took
and how many frames missed their period.

## Vulkan per-draw timing

`vk-draw-timing` (`build.sh /absolute/output/vk-draw-timing`) is the Linux counterpart of
`tools/windows/d3d11-draw-timing.ps1`. A frame is 0, 250, 500 or 1000 small indexed draws into
an offscreen image; the result per arm is the least-squares slope of the GPU timestamps over
the number of draws. The same binary runs natively and in a guest (glibc 2.34, Vulkan 1.3,
the NVIDIA driver); a whole run takes about 5 s natively.

```sh
vk-draw-timing                       # 64 quads (3.84 KiB) per draw, 8 frames per point
vk-draw-timing --quads 16 --only host-
```

An arm's name is memory, data and what happens between two draws:

- memory: `vram`, `bar` (video memory the CPU can write), `host` (coherent), `host-cached`;
- data: `own` (every draw fetches its own vertices and indices) or `shared` (all fetch the
  first draw's, so only a cache that keeps guest RAM makes it cheap);
- between draws: `plain`, `uniform` (the draw's data from a uniform buffer instead of push
  constants), `pipeline` (two pipelines in turn), `pass` (a render pass per draw),
  `depth-near` and `depth-far` (full-image layers, nearest first or last: early depth and ZCULL).

Host-visible data is rewritten before every frame and every pixel is compared with the CPU's
result, so stale cache lines show as `wrong_pixels`. Exit 0 needs all arms exact. `--self-test`
checks the arithmetic without Vulkan.

`guest-memory.c` is an `LD_PRELOAD` library that gives a native program the memory attributes
the emulated device gives a guest, and changes nothing else. `GUEST_MEMORY` is a comma list:
`volatile` (the default; system memory without GPU caching, `CARAXES_SYSMEM_GPU_CACHE=0`) and
`uncompressed` (`CARAXES_COMPRESSION=off`). With it a game tells natively what each attribute
costs it:

```sh
cc -O2 -Wall -shared -fPIC -o /absolute/guest-memory.so tools/graphics/guest-memory.c
LD_PRELOAD=/absolute/guest-memory.so vk-draw-timing
GUEST_MEMORY=volatile,uncompressed LD_PRELOAD=/absolute/guest-memory.so vk-draw-timing
```

Medians of a run, driver 620.85.02, us per draw or layer (22 December 2026; the graphics clock
moved between 1410 and 1710 MHz, so a row varies by about 25 percent between runs):

| Arm | native | `volatile` | `uncompressed` |
|---|---|---|---|
| `vram-own`, `vram-shared` (`plain`) | 0.052 to 0.053 | 0.043 to 0.053 | 0.050 (`shared`) |
| `host-own-plain` | 0.30 | 0.47 to 0.53 | not run |
| `host-shared-plain` | 0.053 to 0.054 | 1.64 to 1.89 | not run |
| `host-cached-shared-plain` | 0.054 | 1.40 to 2.06 | not run |
| `host-shared-uniform` | 0.055 | 1.52 to 1.80 | not run |
| `vram-shared-depth-near` | 1.29 to 1.56 | 1.38 to 1.70 | 3.24 |
| `vram-shared-depth-far` | 14.0 to 17.2 | 15.6 to 18.4 | 22.0 |

## Offline Nsight GPU-metrics summary

`nsys-device-map.py` is an importable, pure parser for saved Nsight device help
and the two-column PCI BDF/UUID inventory. It joins by BDF, validates the complete
device namespace and selects a unique supported target. Leading help indentation
may be four spaces or one tab. It executes no tools and provides no freshness,
process ownership or runtime attestation. CPU checks:

```sh
python3 -B tools/graphics/test_nsys_device_map.py -v
```

Export an owned Nsight Systems report to SQLite, then summarize it without
modifying the export:

```sh
nsys export --type=sqlite --output=/absolute/capture.sqlite /absolute/capture.nsys-rep
python3 tools/graphics/nsys-metrics-summary.py /absolute/capture.sqlite > /absolute/summary.json
```

`--device-index 0` is the default; `--start-ns` and `--end-ns` select inclusive
Nsight event timestamps. The analyzer requires an unambiguous device and metric
group, joins on both `typeId` and `metricId`, and checks the captured metric-set
definition in `StringIds` before reporting any values. It applies each embedded
submetric multiplier, including TU10x clock MHz and graphics PCIe GB/s, while
keeping NVIDIA's original metric names and units. Missing or ambiguous unit
definitions fail the analysis. JSON includes sample cadence, gaps, invalid-value
counts, coverage and diagnostics. These counters cover the whole physical GPU;
the summary does not attribute activity to a guest or subtract an idle baseline.

## Linux idle CPU census

`idle-census.py --seconds 60 --threads` reads guest CPU, process/thread and
interrupt counters from `/proc`. On the host, restrict process rows with
repeated `--pid` arguments using exact VM/backend PIDs from the owner harness.
Redirect JSON to a fresh evidence file. It does not access the GPU or change
services. Duration is bounded to 1–120 seconds; `100%` means one CPU.

Compare headless idle before and after a verified GPU job with GNOME Wayland
idle. Keep guest CPU separate from host reader spinning and steal time.
See [the idle diagnostic plan](../../docs/research/idle-and-host-timeline-2026-10-09.md)
for attribution limits and optional host ioctl timestamps.

CPU-only accounting checks:

```sh
python3 -m unittest discover -s tools/graphics -p test_idle_census.py -v
```
