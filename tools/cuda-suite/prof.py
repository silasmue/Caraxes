# SPDX-License-Identifier: MIT
# prof.py <script> [args]: the script under torch.profiler, from its meet() on; prints the CUDA calls and the operators by their own CPU time
import os, runpy, sys, time
import torch
from torch.profiler import ProfilerActivity as A, profile
import meet
sys.argv = sys.argv[1:]
sys.path.insert(0, os.path.dirname(os.path.abspath(sys.argv[0])))
acts = [A.CPU] if os.environ.get("PROF_CPU") else [A.CPU, A.CUDA]
p = profile(activities=acts)
state = {}
def begin():
    p.start(); state["t"] = time.perf_counter()
meet.meet = begin
try:
    runpy.run_path(sys.argv[0], run_name="__main__")
except SystemExit:
    pass
wall = time.perf_counter() - state["t"]
p.stop()
rows = sorted(p.key_averages(), key=lambda e: -e.self_cpu_time_total)
total = sum(e.self_cpu_time_total for e in rows)
print(f"PROF wall {wall:.2f} s, own CPU time of all rows {total / 1e6:.2f} s")
for e in rows[:26]:
    print(f"PROF {e.self_cpu_time_total / 1e3:10.1f} ms {e.count:8d} x {e.self_cpu_time_total / max(1, e.count):9.1f} us  {e.key[:60]}")
dev = sorted((e for e in p.events() if e.device_type.name == "CUDA"), key=lambda e: e.time_range.start)
by = {}
for e in dev:
    n, t, m = by.get(e.name, (0, 0.0, 0.0)); d = e.time_range.end - e.time_range.start
    by[e.name] = (n + 1, t + d, max(m, d))
print(f"PROF card: {len(dev)} pieces, busy {sum(v[1] for v in by.values()) / 1e6:.2f} s")
for k, (n, t, m) in sorted(by.items(), key=lambda kv: -kv[1][1])[:16]:
    print(f"PROF card {t / 1e3:9.1f} ms {n:7d} x {t / n:9.1f} us, longest {m:9.1f} us  {k[:90]}")
gaps, last = [], None
for e in dev:
    if last and e.time_range.start > last.time_range.end:
        gaps.append((e.time_range.start - last.time_range.end, last.name[:44], e.name[:44]))
    if not last or e.time_range.end > last.time_range.end:
        last = e
print(f"PROF gaps: {sum(g[0] for g in gaps) / 1e6:.2f} s in {len(gaps)}; the longest:")
for g in sorted(gaps, reverse=True)[:10]:
    print(f"PROF gap {g[0]:9.1f} us  after {g[1]}  before {g[2]}")
