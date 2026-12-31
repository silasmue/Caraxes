#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""table.py NAME=FILE[,FILE...]...: one table from the BENCH lines of `cucheck --bench`; the share is that of the first
column, 100 % is as fast. Several files of one name count with the median. `--self-test` checks the arithmetic."""
import re, statistics, sys

LINE = re.compile(r"BENCH (\S+)\s+(\S+) (\S+)\s+\[")


def read(text):
    return {n: (float(v), u) for n, v, u in LINE.findall(text)}


def merge(runs):
    names = {n: u for r in runs for n, (_, u) in r.items()}
    return {n: (statistics.median(r[n][0] for r in runs if n in r), u) for n, u in names.items()}


def share(base, v, unit):
    return 100 * (v / base if unit.endswith("/s") else base / v)


def table(cols):
    names = {n: u for _, c in cols for n, (_, u) in c.items()}
    out = ["| | unit | " + " | ".join(k for k, _ in cols) + " |", "|---|---|" + "---:|" * len(cols)]
    for n, u in names.items():
        first = cols[0][1].get(n)
        cells = []
        for i, (_, c) in enumerate(cols):
            if n not in c:
                cells.append("-")
            else:
                v = c[n][0]
                cells.append(f"{v:.3g}" if v < 1000 else f"{v:,.0f}")
                if i and first and v and first[0]:
                    cells[-1] += f" ({share(first[0], v, u):.0f} %)"
        out.append(f"| {n} | {u} | " + " | ".join(cells) + " |")
    return "\n".join(out)


def self_test():
    a = read("BENCH launch   6.5 us   [6 7] n=3\nBENCH triad   380 GB/s   [1 2] n=2\nnoise\n")
    b = read("BENCH launch   13 us   [6 7] n=3\nBENCH triad   190 GB/s   [1 2] n=2\nBENCH only-here  1 ms  [1 1] n=1")
    t = table([("native", merge([a, a])), ("VM", merge([b]))])
    assert "| launch | us | 6.5 | 13 (50 %) |" in t and "| triad | GB/s | 380 | 190 (50 %) |" in t and "| only-here | ms | - | 1 |" in t, t
    print("ok")


if __name__ == "__main__":
    if sys.argv[1:] == ["--self-test"]:
        self_test()
    elif not sys.argv[1:]:
        sys.exit(__doc__)
    else:
        print(table([(k, merge([read(open(f, errors="replace").read().replace("\r", "")) for f in v.split(",")]))
                     for k, v in (a.split("=", 1) for a in sys.argv[1:])]))
