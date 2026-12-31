#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""CPU cost of a guest's work on the host and in the guest (group cpu of ../suite.sh).

cost.py record <out>            every 0.25 s the CPU time of the VMMs, the devices, virtiofsd and a native suite, until <out>.stop exists
cost.py show <name>=<out>,<marks>,<log> ...    one line per load and name; runs with the same name are averaged

<marks> is the folder with the suite's marks (its modification times are the host's clock), <log> the suite's output."""
import collections, json, os, re, statistics, sys, time

HZ = os.sysconf("SC_CLK_TCK")


def text(p):
    try:
        with open(p) as f:
            return f.read()
    except OSError:
        return ""


def threads(pid):
    for t in os.listdir(f"/proc/{pid}/task") if os.path.isdir(f"/proc/{pid}/task") else ():
        s, r = text(f"/proc/{pid}/task/{t}/stat"), text(f"/proc/{pid}/task/{t}/schedstat").split()
        if s and r:
            i = s.rindex(")")
            yield s[s.index("(") + 1:i], int(r[0]) / 1e9, int(s[i + 2:].split()[40]) / HZ


def sample():
    use, parent, cmd = collections.Counter(), {}, {}
    for p in filter(str.isdigit, os.listdir("/proc")):
        s = text(f"/proc/{p}/stat")
        if s:
            parent[p], cmd[p] = s[s.rindex(")") + 2:].split()[1], text(f"/proc/{p}/cmdline").split("\0")
    native = {p for p, c in cmd.items() if len(c) > 2 and c[1].endswith("suite.sh") and c[2] == "native"}
    for p, c in cmd.items():
        q = p
        while q in parent and q not in native:
            q = parent[q]
        b = os.path.basename(c[0])
        for name, run, guest in threads(p) if q in native or b.startswith(("cloud-hyperv", "vfio-user-nvgpu", "vhost-user-nvrm", "virtiofsd")) else ():
            if q in native:
                use["program"] += run
            elif b.startswith("cloud"):
                if name.startswith("vcpu"):
                    use["guest"] += guest
                    use["exits"] += run - guest
                else:
                    use["vmm"] += run
            elif b.startswith("virtiofsd"):
                use["files"] += run
            else:
                use["device"] += run
                use["device: " + re.sub(r"[-_ ]?\d+$", "", name)] += run
    v = [int(x) for x in text("/proc/stat").split("\n", 1)[0].split()[1:9]]
    use["host"] = (sum(v) - v[3] - v[4]) / HZ
    return time.time(), use


def record(out):
    with open(out, "w") as f:
        while not os.path.exists(out + ".stop"):
            f.write(json.dumps(sample()) + "\n")
            f.flush()
            time.sleep(0.25)


LONG = {"idle": 13, "context": 13, "copy": 6}
UNIT = {"start": ("program", None), "launch": ("launch", r"LAUNCH .*per_launch_us=([\d.]+)"), "launch-blocking": ("launch", r"LAUNCH .*per_launch_us=([\d.]+)"),
        "ml1": ("alloc+free", r"alloc_med"), "ml64": ("alloc+free", r"alloc_med"), "copy": ("GB", r"gbps=([\d.]+)"),
        "transformer": ("step", r": ([\d.]+) steps/s"), "resnet18-amp": ("image", r": ([\d.]+) images/s"), "ppo": ("step", r"steps/s:\s+([\d.]+)"),
        "rl": ("transfer", r"~(\d+)/s"), "llama-text": ("token", r"tg256 \|\s+([\d.]+)")}


def at(rows, t, key):
    """The counter at t, between two samples."""
    a = b = rows[0]
    for r in rows:
        a, b = b, r
        if r[0] >= t:
            break
    f = 0 if b[0] == a[0] else min(1, max(0, (t - a[0]) / (b[0] - a[0])))
    return a[1].get(key, 0) + f * (b[1].get(key, 0) - a[1].get(key, 0))


def rates(log):
    out, key = collections.defaultdict(list), None
    for l in text(log).replace("\r", "").splitlines():
        m = re.match(r"SUITE (\S+) rc", l)
        if m:
            key = re.sub(r"\.\d+$", "", m[1])
        elif key in UNIT and UNIT[key][1]:
            m = re.search(UNIT[key][1], l)
            if m and key in ("ml1", "ml64"):
                g = {k: float(v) for k, v in re.findall(r"(\w+)=([\d.]+)", l)}
                out[key].append(g["blocks"] * g["cycles"] / 12)
            elif m:
                out[key].append(1e6 / float(m[1]) if key.startswith("launch") else float(m[1]))
    return out


def run(out, marks, log):
    rows = [json.loads(l) for l in text(out).splitlines()]
    m = {f[5:]: os.stat(f"{marks}/{f}").st_mtime for f in os.listdir(marks) if f.startswith("mark.")}
    clock = next(f for f in os.listdir(marks) if f.startswith("clock."))
    off, guest = os.stat(f"{marks}/{clock}").st_mtime - float(clock[6:]), []
    for l in text(f"{marks}/gstat").splitlines():
        v = [float(x) for x in l.replace("cpu", "").split()]
        if len(v) > 8:
            guest.append((v[0] + off, {"user": (v[1] + v[2]) / HZ, "system": (v[3] + v[6] + v[7]) / HZ}))
    rate, res = rates(log), {}
    keys = sorted({k for r in (rows[0], rows[-1], rows[len(rows) // 2]) for k in r[1]})
    for name, t in m.items():
        key, k = name.rsplit(".", 1)
        base, k = re.sub(r"\.\d+$", "", key), int(k)
        if base == "start":
            if name != "start.1":
                continue
            a, b, r = t, m["start.9"], None
            r = 8 / (b - a)
        elif base != "copy" and k != 1:  # only copy has sections of its own
            continue
        else:
            a, b = t + 0.7, t + LONG.get(base, 12) - 0.5
            if base == "llama-text":  # a mark a repetition, the last one behind them
                b = max(v for n, v in m.items() if n.startswith("llama-text."))
            r = rate[base][k - 1] if len(rate[base]) >= k else None
        d = {x: (at(rows, b, x) - at(rows, a, x)) / (b - a) for x in keys}
        d.update({"in " + x: (at(guest, b, x) - at(guest, a, x)) / (b - a) for x in ("user", "system")} if guest else {})
        res[base + ({1: " up", 2: " down", 3: " on the card", 4: " up, pageable", 5: " down, pageable"}[k] if base == "copy" else "")] = (r, d)
    return res


def show(args):
    runs = collections.defaultdict(list)
    for a in args:
        n, f = a.split("=", 1)
        runs[n].append(run(*f.split(",")))
    parts = ["guest", "exits", "vmm", "device", "files", "program"]
    print(f"{'load':18s} {'':8s} {'rate':>10s} | host, % of a core: {' '.join(f'{p:>7s}' for p in parts)}     sum    rest | in it: user system | CPU us per unit")
    for load in next(iter(runs.values()))[0]:
        for n, rs in runs.items():
            v = [r[load] for r in rs if load in r]
            if not v:
                continue
            mean = lambda k: statistics.mean(d.get(k, 0) for _, d in v)
            idle = statistics.mean(r["idle"][1]["host"] - sum(r["idle"][1].get(p, 0) for p in parts) for r in rs)
            s, rate = sum(mean(p) for p in parts), [r for r, _ in v if r]
            rate = statistics.mean(rate) if rate else None
            print(f"{load:18s} {n:8s} {rate if rate else 0:10.1f} |                   {' '.join(f'{100 * mean(p):7.1f}' for p in parts)} {100 * s:7.1f} {100 * (mean('host') - s - idle):7.1f} |"
                  f"        {100 * mean('in user'):6.1f} {100 * mean('in system'):6.1f} | {f'{1e6 * s / rate:12.1f} per {UNIT[load.split()[0]][0]}' if rate else ''}")
        for n, rs in runs.items():
            t = collections.Counter()
            for r in rs:
                for k, x in r.get(load, (0, {}))[1].items():
                    if k.startswith("device: "):
                        t[k[8:]] += 100 * x / len(rs)
            if t:
                print(f"{'':18s} {n:8s}   device threads: " + ", ".join(f"{k} {x:.1f}" for k, x in t.most_common(5) if x >= 0.2))


if len(sys.argv) > 2 and sys.argv[1] == "record":
    record(sys.argv[2])
elif len(sys.argv) > 2 and sys.argv[1] == "show":
    show(sys.argv[2:])
else:
    sys.exit(__doc__)
