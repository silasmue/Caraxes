<!-- SPDX-License-Identifier: MIT -->
# Shadow host RM calls per census operation

Trace: `census-trace.txt.xz`. Per repetition; plans are the shadow sync lines in the window, teardowns the incremental VAS teardowns that finished in it.

| operation | reps | plans | apply ms | map: n (ms) | unmap: n (ms) | object alloc: n (ms) | object free: n (ms) | invalidate: n (ms) | gather alloc: n (ms) | gather free: n (ms) | RM calls | regions reused / pooled | teardowns: calls (ms) |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| cuCtxCreate | 5 | 20.0 | 79.3 | 118.0 (12.6) | 0.0 (0.0) | 87.0 (12.3) | 1.0 (0.4) | 0.0 (0.0) | 18.0 (49.0) | 0.0 (0.0) | 224.0 | 0.0 / 0.0 | 18.0 (6.2) |
| cuCtxDestroy | 5 | 16.0 | 16.3 | 0.0 (0.0) | 64.6 (10.5) | 0.0 (0.0) | 2.0 (0.4) | 0.0 (0.0) | 0.0 (0.0) | 15.8 (3.1) | 82.4 | 0.0 / 47.0 | 52.0 (3.2) |
| cuMemAlloc_1M | 20 | 0.5 | 0.4 | 0.5 (0.2) | 0.0 (0.0) | 0.5 (0.2) | 0.0 (0.0) | 0.0 (0.0) | 0.0 (0.0) | 0.0 (0.0) | 1.0 | 0.0 / 0.0 | - |
| cuMemFree_1M | 20 | 0.6 | 0.2 | 0.1 (0.0) | 0.5 (0.2) | 0.1 (0.0) | 0.0 (0.0) | 0.0 (0.0) | 0.0 (0.0) | 0.0 (0.0) | 0.6 | 0.0 / 0.5 | - |
| cuMemAlloc_64M | 10 | 0.8 | 3.7 | 25.6 (2.3) | 0.0 (0.0) | 25.6 (1.3) | 0.0 (0.0) | 0.0 (0.0) | 0.0 (0.0) | 0.0 (0.0) | 51.2 | 0.0 / 0.0 | - |
| cuMemFree_64M | 10 | 1.1 | 8.1 | 6.4 (2.2) | 28.8 (2.0) | 6.4 (1.5) | 23.4 (2.3) | 0.0 (0.0) | 0.0 (0.0) | 0.0 (0.0) | 65.0 | 0.0 / 5.4 | - |
| cuMemHostAlloc_1M | 10 | 0.5 | 0.9 | 0.7 (0.1) | 3.2 (0.1) | 0.4 (0.0) | 3.6 (0.5) | 0.0 (0.0) | 0.1 (0.2) | 0.0 (0.0) | 8.0 | 0.0 / 0.0 | - |
| cuMemFreeHost_1M | 10 | 0.6 | 1.8 | 0.2 (0.0) | 0.9 (1.6) | 0.1 (0.0) | 0.1 (0.1) | 0.0 (0.0) | 0.0 (0.0) | 0.1 (0.0) | 1.4 | 0.0 / 0.5 | - |
| cuMemHostRegister_1M | 10 | 0.9 | 0.3 | 1.7 (0.1) | 0.0 (0.0) | 0.4 (0.0) | 0.4 (0.0) | 0.0 (0.0) | 0.1 (0.0) | 0.0 (0.0) | 2.6 | 0.5 / 0.0 | - |
| cuMemHostUnregister_1M | 10 | 1.0 | 0.6 | 0.1 (0.0) | 1.2 (0.4) | 0.1 (0.0) | 0.2 (0.0) | 0.0 (0.0) | 0.0 (0.0) | 0.0 (0.0) | 1.6 | 0.0 / 0.8 | - |
| outside every window (total) | 0 | 32.0 | 178.3 | 118.0 (22.7) | 30.0 (2.6) | 113.0 (21.2) | 27.0 (2.1) | 0.0 (0.0) | 44.0 (122.3) | 7.0 (0.9) | 339.0 | 0.0 / 11.0 | 275.0 (72.9) |

## Every context window

| operation | rep | window ms | plans | apply ms | maps | unmaps | object alloc / free | invalidates | RM calls | teardowns |
|---|---|---|---|---|---|---|---|---|---|---|
| cuCtxCreate | 1 | 282.3 | 20 | 17.9 | 129 | 0 | 87 / 1 | 0 | 219 | 0 |
| cuCtxDestroy | 1 | 172.8 | 16 | 10.0 | 0 | 78 | 0 / 2 | 0 | 82 | 1 |
| cuCtxCreate | 2 | 401.8 | 20 | 123.9 | 102 | 0 | 87 / 1 | 0 | 225 | 0 |
| cuCtxDestroy | 2 | 143.5 | 16 | 7.9 | 0 | 47 | 0 / 2 | 0 | 81 | 1 |
| cuCtxCreate | 3 | 314.6 | 20 | 49.3 | 129 | 0 | 87 / 1 | 0 | 225 | 0 |
| cuCtxDestroy | 3 | 116.5 | 16 | 12.4 | 0 | 76 | 0 / 2 | 0 | 84 | 1 |
| cuCtxCreate | 4 | 352.3 | 20 | 131.5 | 96 | 0 | 87 / 1 | 0 | 221 | 0 |
| cuCtxDestroy | 4 | 133.0 | 16 | 13.9 | 0 | 48 | 0 / 1 | 0 | 82 | 0 |
| cuCtxCreate | 5 | 417.8 | 20 | 74.2 | 134 | 0 | 87 / 1 | 0 | 230 | 1 |
| cuCtxDestroy | 5 | 128.6 | 16 | 37.1 | 0 | 74 | 0 / 3 | 0 | 83 | 0 |
