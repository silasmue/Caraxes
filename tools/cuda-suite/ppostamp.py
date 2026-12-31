#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
# SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
"""ppostamp.py <seconds>: the parts of a PPO step in turn, a short burst of each, with the time of day: 'S <end> <part> <us per call>'."""
import sys, time
import numpy as np, torch
from pporl import ActorCritic, VecCartPole
from meet import meet
dev = torch.device("cuda"); torch.manual_seed(1); env, model = VecCartPole(), ActorCritic().to(dev); obs = env.state.copy()
x = torch.from_numpy(obs).to(dev); buf = torch.empty((256, 128, 4), device=dev); sync = torch.cuda.synchronize; clock = time.perf_counter_ns; act = np.zeros(128, dtype=np.int64); big = np.zeros(8 << 20, dtype=np.uint8)
def burst():
    for _ in range(100): x.add_(0.0)
def forward():
    with torch.no_grad(): model.act(x)
def step():
    g = torch.from_numpy(obs).to(dev)
    with torch.no_grad(): a, logp, v = model.act(g)
    buf[0].copy_(g); env.step(a.cpu().numpy())
def update():
    logits, v = model(buf.reshape(-1, 4)[:4096]); (logits.mean() + v.mean()).backward(); sync()
parts = [("python", lambda: sum(range(2000)), 400, None), ("simulation", lambda: env.step(act), 150, None), ("memory", lambda: big[::64].sum(), 60, None), ("launches", burst, 30, sync), ("launch+wait", lambda: (x.add_(0.0), sync()), 300, None),
         ("forward", forward, 40, sync), ("to-cpu", lambda: x.cpu(), 150, None), ("step", step, 60, None), ("update", update, 40, None)]
for _, f, _, _ in parts: f(); sync()
meet(); end = time.time() + float(sys.argv[1])
while time.time() < end:
    for n, f, k, after in parts:
        t = 0
        for _ in range(k):
            a = clock(); f(); t += clock() - a
            if after: after()
        print(f"S {time.time():.3f} {n} {t / k / 1e3:.1f}", flush=True)
