# SPDX-License-Identifier: MIT
# SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
"""The GPU on memory from malloc (HMM): writes, reads back on the CPU, twice, and the CPU's changes seen by the GPU."""
import time, numpy as np, cupy as cp
d = cp.cuda.Device(0)
print("pageable memory access:", d.attributes.get("PageableMemoryAccess"), "concurrent managed:", d.attributes.get("ConcurrentManagedAccess"))
assert d.attributes.get("PageableMemoryAccess") == 1, "no HMM here"
n = 16 << 20
a = np.empty(n, dtype=np.uint32); a[:] = np.arange(n, dtype=np.uint32)
g = cp.ndarray((n,), dtype=cp.uint32, memptr=cp.cuda.MemoryPointer(cp.cuda.UnownedMemory(a.ctypes.data, a.nbytes, a, 0), 0))
want = np.arange(n, dtype=np.uint32)
for r in range(1, 4):
    t = time.perf_counter(); g += r; cp.cuda.Stream.null.synchronize(); t = (time.perf_counter() - t) * 1e3
    want += r; ok = np.array_equal(a, want)
    a[::4097] ^= 5; want[::4097] ^= 5
    s = int(g.sum(dtype=cp.uint64)); ok2 = s == int(want.sum(dtype=np.uint64))
    print(f"round {r}: gpu wrote 64 MiB of malloc memory in {t:.1f} ms, cpu sees it: {ok}, gpu sees the cpu's: {ok2}")
    assert ok and ok2
print("hmm ok")
