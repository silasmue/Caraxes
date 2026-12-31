<!-- SPDX-License-Identifier: MIT -->
# Shadow host RM calls per census operation

Trace: `census-trace.txt.xz`. Per repetition; plans are the shadow sync lines in the window, teardowns the incremental VAS teardowns that finished in it.

| operation | reps | plans | apply ms | map: n (ms) | unmap: n (ms) | object alloc: n (ms) | object free: n (ms) | invalidate: n (ms) | gather alloc: n (ms) | gather free: n (ms) | RM calls | regions reused / pooled | teardowns: calls (ms) |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| cuCtxCreate | 5 | 20.8 | 681.1 | 7414.4 (211.4) | 0.4 (0.2) | 87.0 (6.2) | 12.2 (449.9) | 0.0 (0.0) | 0.0 (0.0) | 0.0 (0.0) | 7514.0 | 0.0 / 0.4 | 53.8 (11.2) |
| cuCtxDestroy | 5 | 15.2 | 22.5 | 0.0 (0.0) | 49.8 (6.5) | 0.0 (0.0) | 6.0 (14.0) | 0.0 (0.0) | 0.0 (0.0) | 0.0 (0.0) | 55.8 | 0.0 / 31.4 | - |
| cuMemAlloc_1M | 20 | 0.5 | 0.1 | 0.5 (0.0) | 0.0 (0.0) | 0.5 (0.1) | 0.0 (0.0) | 0.0 (0.0) | 0.0 (0.0) | 0.0 (0.0) | 1.0 | 0.0 / 0.0 | - |
| cuMemFree_1M | 20 | 0.5 | 0.1 | 0.1 (0.0) | 0.5 (0.1) | 0.1 (0.0) | 0.0 (0.0) | 0.0 (0.0) | 0.0 (0.0) | 0.0 (0.0) | 0.6 | 0.0 / 0.5 | - |
| cuMemAlloc_64M | 10 | 1.0 | 3.6 | 28.8 (1.8) | 0.1 (0.0) | 28.8 (1.7) | 0.0 (0.0) | 0.0 (0.0) | 0.0 (0.0) | 0.0 (0.0) | 57.7 | 0.0 / 0.1 | - |
| cuMemFree_64M | 10 | 1.0 | 3.6 | 3.2 (0.1) | 28.8 (1.1) | 3.2 (0.1) | 23.4 (2.2) | 0.0 (0.0) | 0.0 (0.0) | 0.0 (0.0) | 58.6 | 0.0 / 5.4 | - |
| cuMemHostAlloc_1M | 10 | 0.5 | 1.1 | 15.5 (0.6) | 3.2 (0.1) | 0.4 (0.1) | 3.6 (0.3) | 0.0 (0.0) | 0.0 (0.0) | 0.0 (0.0) | 22.7 | 0.0 / 0.0 | - |
| cuMemFreeHost_1M | 10 | 0.5 | 0.6 | 3.4 (0.1) | 0.1 (0.0) | 0.1 (0.0) | 0.4 (0.5) | 0.0 (0.0) | 0.0 (0.0) | 0.0 (0.0) | 4.0 | 0.0 / 0.1 | - |
| cuMemHostRegister_1M | 10 | 1.0 | 1.1 | 10.9 (0.6) | 0.0 (0.0) | 0.8 (0.1) | 0.5 (0.2) | 0.0 (0.0) | 0.0 (0.0) | 0.0 (0.0) | 12.2 | 0.1 / 0.0 | - |
| cuMemHostUnregister_1M | 10 | 1.0 | 0.6 | 0.1 (0.0) | 1.3 (0.3) | 0.1 (0.0) | 0.3 (0.1) | 0.0 (0.0) | 0.0 (0.0) | 0.0 (0.0) | 1.8 | 0.0 / 0.7 | - |
| outside every window (total) | 0 | 32.0 | 554.0 | 17959.0 (512.0) | 23.0 (0.6) | 113.0 (9.7) | 26.0 (12.3) | 0.0 (0.0) | 0.0 (0.0) | 0.0 (0.0) | 18121.0 | 0.0 / 10.0 | 80.0 (43.0) |

## Every context window

| operation | rep | window ms | plans | apply ms | maps | unmaps | object alloc / free | invalidates | RM calls | teardowns |
|---|---|---|---|---|---|---|---|---|---|---|
| cuCtxCreate | 1 | 524.8 | 20 | 33.4 | 701 | 0 | 87 / 1 | 0 | 789 | 0 |
| cuCtxDestroy | 1 | 129.5 | 16 | 24.7 | 0 | 74 | 0 / 5 | 0 | 79 | 0 |
| cuCtxCreate | 2 | 774.3 | 20 | 490.3 | 16973 | 0 | 87 / 1 | 0 | 17061 | 1 |
| cuCtxDestroy | 2 | 183.7 | 14 | 20.8 | 0 | 17 | 0 / 5 | 0 | 22 | 0 |
| cuCtxCreate | 3 | 1096.2 | 22 | 1076.2 | 927 | 1 | 87 / 29 | 0 | 1044 | 1 |
| cuCtxDestroy | 3 | 128.3 | 16 | 13.4 | 0 | 69 | 0 / 8 | 0 | 77 | 0 |
| cuCtxCreate | 4 | 838.0 | 20 | 517.7 | 17165 | 0 | 87 / 1 | 0 | 17253 | 1 |
| cuCtxDestroy | 4 | 265.2 | 14 | 24.1 | 0 | 15 | 0 / 5 | 0 | 20 | 0 |
| cuCtxCreate | 5 | 1409.4 | 22 | 1287.7 | 1306 | 1 | 87 / 29 | 0 | 1423 | 1 |
| cuCtxDestroy | 5 | 154.2 | 16 | 29.3 | 0 | 74 | 0 / 7 | 0 | 81 | 0 |
