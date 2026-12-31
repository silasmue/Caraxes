#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
# SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
"""The parts of pporl.py one by one, in us per call: where a small-call workload loses its time.

Usage: ppoparts.py [--n 1500]
"""
import argparse
import time

import numpy as np
import torch
from pporl import ActorCritic, VecCartPole
from meet import meet

p = argparse.ArgumentParser()
p.add_argument("--n", type=int, default=1500)
n = p.parse_args().n
dev = torch.device("cuda")
torch.manual_seed(1)
env, model = VecCartPole(), ActorCritic().to(dev)
obs = env.state.copy()
act = np.zeros(128, dtype=np.int64)
x = torch.from_numpy(obs).to(dev)
buf = torch.empty((256, 128, 4), device=dev)
sync = torch.cuda.synchronize
clock = time.perf_counter_ns


def part(name, f, reps=n, after=None):
    f(), sync()
    meet()
    t = np.empty(reps)
    for i in range(reps):
        a = clock()
        f()
        t[i] = clock() - a
        if after:
            after()
    q = np.percentile(t, [50, 90, 99]) / 1e3
    print(f"PART {name:24s} mean {t.mean() / 1e3:8.1f}  p50 {q[0]:8.1f}  p90 {q[1]:8.1f}  p99 {q[2]:8.1f} us", flush=True)


def burst():
    for _ in range(100):
        x.add_(0.0)


def step():
    g = torch.from_numpy(obs).to(dev)
    with torch.no_grad():
        a, logp, v = model.act(g)
    buf[0].copy_(g)
    env.step(a.cpu().numpy())


def forward():
    with torch.no_grad():
        model.act(x)


def update():
    logits, v = model(buf.reshape(-1, 4)[:4096])
    (logits.mean() + v.mean()).backward()


part("clock", clock)
part("python loop", lambda: sum(range(2000)))
part("simulation (CPU only)", lambda: env.step(act))
part("one launch, no wait", lambda: x.add_(0.0), after=sync)
part("one launch and wait", lambda: (x.add_(0.0), sync()))
part("wait with nothing to do", sync)
part("launch and wait after 3 ms", lambda: (x.add_(0.0), sync()), n // 5, after=lambda: time.sleep(0.003))
part("100 launches, no wait", burst, n // 10, after=sync)
part("100 launches and wait", lambda: (burst(), sync()), n // 10)
part("128 x 4 floats to the GPU", lambda: torch.from_numpy(obs).to(dev))
part("128 x 4 floats to the CPU", lambda: x.cpu())
part("policy forward, no wait", forward, after=sync)
part("policy forward and wait", lambda: (forward(), sync()))
part("rollout step", step)
part("update of 4096", lambda: (update(), sync()), n // 5)
