<!-- SPDX-License-Identifier: MIT -->
# Shadow host RM calls per census operation

Trace: `census-trace.txt.xz`. Per repetition; plans are the shadow sync lines in the window, teardowns the incremental VAS teardowns that finished in it.

| operation | reps | plans | apply ms | map: n (ms) | unmap: n (ms) | object alloc: n (ms) | object free: n (ms) | invalidate: n (ms) | gather alloc: n (ms) | gather free: n (ms) | RM calls | regions reused / pooled | teardowns: calls (ms) |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| cuCtxCreate | 5 | 20.0 | 66.8 | 122.6 (8.5) | 0.0 (0.0) | 87.0 (7.6) | 1.0 (0.2) | 0.0 (0.0) | 17.0 (45.6) | 0.0 (0.0) | 227.6 | 0.0 / 0.0 | 35.8 (1.5) |
| cuCtxDestroy | 5 | 16.0 | 6.7 | 0.0 (0.0) | 60.8 (2.5) | 0.0 (0.0) | 3.4 (0.4) | 0.0 (0.0) | 0.0 (0.0) | 14.8 (1.7) | 79.0 | 0.0 / 45.6 | 50.0 (2.3) |
| cuMemAlloc_1M | 20 | 0.5 | 0.2 | 0.5 (0.0) | 0.0 (0.0) | 0.5 (0.2) | 0.0 (0.0) | 0.0 (0.0) | 0.0 (0.0) | 0.0 (0.0) | 1.0 | 0.0 / 0.0 | - |
| cuMemFree_1M | 20 | 0.6 | 0.4 | 0.1 (0.0) | 0.5 (0.3) | 0.1 (0.0) | 0.0 (0.0) | 0.0 (0.0) | 0.0 (0.0) | 0.0 (0.0) | 0.6 | 0.0 / 0.5 | - |
| cuMemAlloc_64M | 10 | 0.9 | 3.9 | 28.8 (1.6) | 0.0 (0.0) | 28.8 (2.2) | 0.0 (0.0) | 0.0 (0.0) | 0.0 (0.0) | 0.0 (0.0) | 57.6 | 0.0 / 0.0 | - |
| cuMemFree_64M | 10 | 1.0 | 5.9 | 3.2 (0.1) | 28.8 (2.0) | 3.2 (0.1) | 23.4 (3.6) | 0.0 (0.0) | 0.0 (0.0) | 0.0 (0.0) | 58.6 | 0.0 / 5.4 | - |
| cuMemHostAlloc_1M | 10 | 0.5 | 0.8 | 0.8 (0.1) | 3.2 (0.1) | 0.4 (0.1) | 3.6 (0.3) | 0.0 (0.0) | 0.2 (0.2) | 0.0 (0.0) | 8.2 | 0.0 / 0.0 | - |
| cuMemFreeHost_1M | 10 | 0.5 | 0.6 | 0.2 (0.0) | 0.4 (0.4) | 0.1 (0.0) | 0.2 (0.1) | 0.0 (0.0) | 0.0 (0.0) | 0.1 (0.0) | 1.0 | 0.0 / 0.3 | - |
| cuMemHostRegister_1M | 10 | 1.0 | 5.1 | 2.3 (1.3) | 0.1 (0.0) | 0.5 (0.5) | 0.4 (0.0) | 0.0 (0.0) | 0.4 (3.2) | 0.1 (0.0) | 3.8 | 0.4 / 0.1 | - |
| cuMemHostUnregister_1M | 10 | 1.1 | 0.2 | 0.1 (0.0) | 1.4 (0.1) | 0.1 (0.0) | 0.3 (0.0) | 0.0 (0.0) | 0.0 (0.0) | 0.4 (0.0) | 2.3 | 0.0 / 0.8 | - |
| outside every window (total) | 0 | 31.0 | 157.6 | 124.0 (13.4) | 29.0 (2.7) | 112.0 (12.5) | 25.0 (6.5) | 0.0 (0.0) | 44.0 (113.8) | 7.0 (0.6) | 341.0 | 1.0 / 10.0 | 188.0 (51.3) |

## Every context window

| operation | rep | window ms | plans | apply ms | maps | unmaps | object alloc / free | invalidates | RM calls | teardowns |
|---|---|---|---|---|---|---|---|---|---|---|
| cuCtxCreate | 1 | 524.6 | 20 | 20.2 | 131 | 0 | 87 / 1 | 0 | 221 | 0 |
| cuCtxDestroy | 1 | 100.5 | 16 | 4.6 | 0 | 70 | 0 / 4 | 0 | 76 | 1 |
| cuCtxCreate | 2 | 312.1 | 20 | 117.2 | 100 | 0 | 87 / 1 | 0 | 223 | 0 |
| cuCtxDestroy | 2 | 104.5 | 16 | 9.2 | 0 | 50 | 0 / 1 | 0 | 83 | 0 |
| cuCtxCreate | 3 | 217.3 | 20 | 25.8 | 144 | 0 | 87 / 1 | 0 | 237 | 1 |
| cuCtxDestroy | 3 | 107.1 | 16 | 4.6 | 0 | 68 | 0 / 5 | 0 | 77 | 1 |
| cuCtxCreate | 4 | 309.1 | 20 | 128.3 | 94 | 0 | 87 / 1 | 0 | 219 | 0 |
| cuCtxDestroy | 4 | 108.0 | 16 | 10.6 | 0 | 48 | 0 / 1 | 0 | 82 | 0 |
| cuCtxCreate | 5 | 224.0 | 20 | 42.7 | 144 | 0 | 87 / 1 | 0 | 238 | 1 |
| cuCtxDestroy | 5 | 137.5 | 16 | 4.7 | 0 | 68 | 0 / 6 | 0 | 77 | 1 |
