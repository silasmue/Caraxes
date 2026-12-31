# SPDX-License-Identifier: MIT
# cpuops.py: what single PyTorch and Python steps cost the CPU, in ns (median of 60 rounds). The same file runs on Linux and Windows.
import statistics, sys, time
import torch
torch.set_num_threads(1)
clock = time.perf_counter_ns
def cost(name, step, n, sync=None):
    out = []
    for _ in range(60):
        t = clock()
        for _ in range(n): step()
        out.append((clock() - t) / n)
        if sync: sync()
    out.sort()
    print(f"CPUOP {name:24s} {statistics.median(out):10.1f} ns  [{out[3]:.1f} {out[-4]:.1f}]", flush=True)
a, b = torch.ones(8, 8), torch.ones(8, 8)
p = torch.ones(8, 8, requires_grad=True)
d = {i: i for i in range(1000)}
big = list(range(1 << 20)); at = [(i * 7919 * 64) & ((1 << 20) - 1) for i in range(1000)]
def loop():
    s = 0
    for i in range(1000): s += i & 7
def look():
    for i in range(1000): d[i]
def far():
    for i in at: big[i]
def grad():
    (p * a).sum().backward()
cost("python-loop-1000", loop, 20)
cost("dict-1000", look, 20)
cost("far-list-1000", far, 20)
cost("call", lambda: None, 5000)
cost("view", lambda: a.view(64), 2000)
cost("transpose", lambda: a.t(), 2000)
cost("empty", lambda: torch.empty(8, 8), 2000)
cost("add-8x8", lambda: torch.add(a, b), 1000)
cost("matmul-8x8", lambda: torch.matmul(a, b), 500)
cost("backward", grad, 100)
if torch.cuda.is_available():
    x = torch.ones(64, device="cuda"); y = torch.ones(8, 8, device="cuda"); w = torch.cuda.synchronize
    x.add_(1); w()
    cost("cuda-view", lambda: y.view(64), 2000)
    cost("cuda-empty", lambda: torch.empty(64, device="cuda"), 1000)
    cost("cuda-launch", lambda: x.add_(1), 100, w)
    cost("cuda-launch-and-wait", lambda: (x.add_(1), w()), 50)
    cost("cuda-item", lambda: x[0].item(), 50)
