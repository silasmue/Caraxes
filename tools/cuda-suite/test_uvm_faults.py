# SPDX-License-Identifier: MIT
# SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
"""Managed memory, one case per run: what the CPU and the GPU see of each other's writes.

    test_uvm_faults.py pingpong|sparse|threads|copy|speed|where|over|illegal|after

Every case checks each word. `illegal` reads an address nobody mapped and passes when CUDA
reports it; `after` is a plain run that must work afterwards.

Needs: cupy, numpy.
"""

import ctypes
import os
import sys
import threading
import time

import cupy as cp
import numpy as np

rt = cp.cuda.runtime


class Managed:
    """`n` words of managed memory, seen by both sides."""

    def __init__(self, n, dtype=np.uint32):
        self.bytes = n * np.dtype(dtype).itemsize
        self.ptr = rt.mallocManaged(self.bytes)
        raw = (ctypes.c_uint8 * self.bytes).from_address(self.ptr)
        self.cpu = np.frombuffer(raw, dtype=dtype)
        mem = cp.cuda.UnownedMemory(self.ptr, self.bytes, owner=None)
        self.gpu = cp.ndarray((n,), dtype=dtype, memptr=cp.cuda.MemoryPointer(mem, 0))


try:
    from meet import meet
except ImportError:
    def meet():
        pass


def check(what, got, want):
    bad = int((np.asarray(got) != want).sum())
    if bad:
        raise SystemExit(f"FAIL: {what}: {bad} words wrong")


def sync():
    cp.cuda.Stream.null.synchronize()


def pingpong():
    n = 4 << 20
    m = Managed(n)
    want = np.arange(n, dtype=np.uint32)
    m.cpu[:] = want
    for i in range(6):
        t = time.perf_counter()
        m.gpu += 1
        sync()
        gpu = time.perf_counter() - t
        want += 1
        t = time.perf_counter()
        check(f"round {i}, CPU reads", m.cpu, want)
        cpu = time.perf_counter() - t
        m.cpu[i::7] += 3
        want[i::7] += 3
        print(f"round {i}: GPU {gpu * 1e3:.1f} ms, CPU {cpu * 1e3:.1f} ms")
    print(f"pingpong ok, {m.bytes >> 20} MiB")


def copy():
    """cudaMemcpy on managed memory whose pages are on the other side: the copy engine's faults."""
    n = 2 << 20
    a, b = Managed(n), Managed(n)
    want = np.arange(n, dtype=np.uint32) * 3
    a.cpu[:] = want
    dev = cp.zeros(n, dtype=np.uint32)
    kind = rt.memcpyDefault
    rt.memcpy(dev.data.ptr, a.ptr, a.bytes, kind)
    sync()
    check("managed to device", dev.get(), want)
    print("managed to device ok", flush=True)
    rt.memcpy(b.ptr, dev.data.ptr, b.bytes, kind)
    sync()
    check("device to managed", b.cpu, want)
    print("device to managed ok", flush=True)
    rt.memcpy(b.ptr, a.ptr, a.bytes // 2, kind)
    rt.memset(b.ptr + a.bytes // 2, 0x5A, a.bytes // 2)
    sync()
    check("managed to managed", b.cpu[: n // 2], want[: n // 2])
    check("memset", b.cpu[n // 2 :], 0x5A5A5A5A)
    print("copy ok")


def threads():
    """Four streams on memory of their own, while the CPU works on it too."""
    n, bad = 1 << 20, []

    def run(k):
        with cp.cuda.Device(0), cp.cuda.Stream() as s:
            m = Managed(n)
            want = np.arange(n, dtype=np.uint32) + k
            m.cpu[:] = want
            for _ in range(5):
                m.gpu *= 3
                s.synchronize()
                want *= 3
                if (m.cpu != want).any():
                    bad.append(k)
                m.cpu += 1
                want += 1

    ts = [threading.Thread(target=run, args=(k,)) for k in range(4)]
    for t in ts:
        t.start()
    for t in ts:
        t.join()
    if bad:
        raise SystemExit(f"FAIL: threads {sorted(set(bad))} read wrong words")
    print("threads ok")


def sparse():
    """One word in each 64 KiB of 1 GiB, from the GPU: many single faults."""
    n, step = 256 << 20, 16 << 10
    m = Managed(n)
    t = time.perf_counter()
    m.gpu[::step] = cp.arange(n // step, dtype=np.uint32)
    sync()
    dt = time.perf_counter() - t
    check("words", m.cpu[::step], np.arange(n // step, dtype=np.uint32))
    print(f"sparse ok, {n // step} touches in {dt * 1e3:.0f} ms")


def speed():
    """How fast 256 MiB move: first touch, back to the CPU, to the GPU again, and by prefetch."""
    n = 64 << 20
    m = Managed(n)
    rounds = {}

    def timed(what, f):
        meet()
        t = time.perf_counter()
        f()
        sync()
        rounds.setdefault(what, []).append(time.perf_counter() - t)

    for i in range(3):
        fresh = Managed(n)
        timed("first touch by the GPU", lambda: fresh.gpu.fill(7))
        timed("read by the CPU", lambda: check("fill", fresh.cpu, 7))
        rt.free(fresh.ptr)
        timed("filled by the CPU", lambda: m.cpu.fill(i))
        timed("changed by the GPU", lambda: m.gpu.__iadd__(1))
        timed("read by the CPU again", lambda: check("add", m.cpu, i + 1))
        timed("prefetch to the GPU", lambda: rt.memPrefetchAsync(m.ptr, m.bytes, 0, 0))
        timed("changed where it is", lambda: m.gpu.__iadd__(1))
        check("after the prefetch", m.cpu, i + 2)
    for what, t in rounds.items():
        print(f"speed {what}: " + " ".join(f"{x * 1e3:.1f}" for x in t) + " ms")
    print("speed ok, 256 MiB")


def changed():
    """Nothing but changes by the GPU of what the CPU wrote."""
    turns(("changed",))


def turns(what=("changed", "first touch")):
    """First touch and change by the GPU in turn, 256 MiB each: what a fault round costs."""
    n = 64 << 20
    m = Managed(n)
    took = {w: [] for w in what}

    def timed(what, f):
        meet()
        t = time.perf_counter()
        f()
        sync()
        took[what].append((time.perf_counter() - t) * 1e3)

    for i in range(14):
        m.cpu.fill(i)
        timed("changed", lambda: m.gpu.__iadd__(1))
        if "first touch" in what:
            fresh = Managed(n)
            timed("first touch", lambda: fresh.gpu.fill(7))
            rt.free(fresh.ptr)
    check("add", m.cpu, i + 1)
    for what, t in took.items():
        t = sorted(t[2:])
        print(f"turns {what}: {t[0]:.1f} {t[len(t) // 4]:.1f} {t[len(t) // 2]:.1f} {t[-1]:.1f} ms")
    print("turns ok, min, quarter, median, max of 12")


def where():
    """Whether managed memory the GPU used is in its memory: as fast there as cudaMalloc's, and
    counted as used."""
    n = 128 << 20
    base = cp.zeros(n, dtype=np.uint32)
    m = Managed(n)
    m.cpu[:] = 1

    def rate(a):  # the desktop shares the card: long enough to find it alone
        n, best, end = 0, 1e9, time.perf_counter() + 0.3
        while time.perf_counter() < end:
            t = time.perf_counter()
            a += 1
            sync()
            best = min(best, time.perf_counter() - t)
            n += 1
        return 2 * a.nbytes / best / 1e9, n

    plain, _ = rate(base)
    free = rt.memGetInfo()[0]
    m.gpu += 1  # by faults
    sync()
    taken = (free - rt.memGetInfo()[0]) >> 20
    faults, n = rate(m.gpu)
    check("managed", m.cpu, 2 + n)  # moves it back to the CPU
    rt.memPrefetchAsync(m.ptr, m.bytes, 0, 0)
    sync()
    fetched, _ = rate(m.gpu)
    print(f"where: cudaMalloc {plain:.0f} GB/s, managed after faults {faults:.0f}, after a prefetch {fetched:.0f}; "
          f"{taken} MiB of the card's memory taken for {m.bytes >> 20} MiB")
    if min(faults, fetched) < 0.9 * plain or taken < 0.9 * (m.bytes >> 20):
        raise SystemExit("FAIL: managed memory is not on the card")
    print("where ok")


def over():
    """More managed memory than the card has (OVER times as much, 2 without it): the GPU goes
    through all of it several times, so each block is pushed out and comes back. In a guest only:
    natively it would take the card from the desktop."""
    free, total = rt.memGetInfo()
    block = 64 << 20
    k = int(total * float(os.environ.get("OVER", "2"))) // block
    blocks = [Managed(block // 4) for _ in range(k)]
    print(f"over: {k * block >> 20} MiB on a card with {total >> 20} MiB, {free >> 20} free", flush=True)
    ramp = cp.arange(block // 4, dtype=np.uint32)
    for i, m in enumerate(blocks):
        m.gpu[:] = ramp + cp.uint32(i)
    sync()
    print("over: written", flush=True)
    for r in range(3):
        t = time.perf_counter()
        for m in blocks:
            m.gpu += 1
        sync()
        dt = time.perf_counter() - t
        print(f"over: pass {r} in {dt:.2f} s, {k * block / dt / 1e9:.2f} GB/s", flush=True)
    order = np.random.default_rng(1).permutation(k)
    for i in order:
        bad = int((blocks[i].gpu != ramp + cp.uint32(i + 3)).sum())
        if bad:
            raise SystemExit(f"FAIL: block {i}: {bad} words wrong, seen by the GPU")
    print("over: every word right, seen by the GPU", flush=True)
    want = np.arange(block // 4, dtype=np.uint32)
    for i in order[::4]:
        check(f"block {i}, seen by the CPU", blocks[i].cpu, want + np.uint32(i + 3))
    print("over ok")


def illegal():
    k = cp.RawKernel('extern "C" __global__ void f(unsigned *o, unsigned *p) { o[0] = p[0]; }', "f")
    o = cp.zeros(1, dtype=np.uint32)
    t = time.perf_counter()
    try:
        k((1,), (1,), (o, np.uint64(0x123456789000)))
        sync()
    except Exception as e:
        print(f"illegal ok after {time.perf_counter() - t:.2f} s: {type(e).__name__}: {str(e)[:90]}", flush=True)
        os._exit(0)
    raise SystemExit("FAIL: a read of an unmapped address went through")


def after():
    a = cp.arange(1 << 20, dtype=np.uint32)
    if int((a.astype(np.uint64) * 2).sum()) != (1 << 20) * ((1 << 20) - 1):
        raise SystemExit("FAIL: wrong sum")
    print("after ok")


if __name__ == "__main__":
    {f.__name__: f for f in (pingpong, copy, threads, sparse, speed, turns, changed, where, over, illegal, after)}[sys.argv[1]]()
