#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
# SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
"""Lay two outputs of `ctlsweep -d` side by side: the card's own answers on the host and the
device's answers in a guest (caraxes/tools/ctlsweep.c).

Usage: ctlsweep-cmp.py HOST GUEST [--all]
One line per request that differs: how (status, or the words that differ), the name, and where
the device's answer comes from. A request either side answers differently twice in a row
(`~`: counters, clocks, times) is counted and only shown with --all."""
import collections
import re
import sys


WHOLE = re.compile(r"no object|(0|0x[0-9a-f]+)(\t(0|0x[0-9a-f]+|~?(\d+:)?([0-9a-f]{2})*))?")


def rows(path):
    """(id, name) -> (provenance, status, answer). A line a kernel message was printed into (a
    guest's serial log) is named and left out."""
    out = {}
    for line in open(path):
        if line.startswith("0x"):
            f = line.rstrip("\n").split("\t")
            if len(f) < 7 or not WHOLE.fullmatch("\t".join(f[6:])):
                print("damaged", path, *f[:2])
                continue
            out[(int(f[0], 16), f[1])] = (f[5], f[6], f[7] if len(f) > 7 else "")
    return out


def words(dump):
    n, _, h = dump.lstrip("~").rpartition(":")
    b = int(h, 16).to_bytes(4, "little") if h == "0" or h.startswith("0x") else bytes.fromhex(h)
    b = b.ljust(int(n or len(b)), b"\0")
    return [b[i:i + 4][::-1].hex() for i in range(0, len(b), 4)]


def main():
    every = "--all" in sys.argv
    host, guest = (rows(p) for p in [a for a in sys.argv[1:] if a != "--all"][:2])
    count = collections.Counter()
    for k in sorted(host.keys() | guest.keys()):
        name = f"{k[0]:#010x} {k[1]}"
        if k not in host or k not in guest:
            count["only in the " + ("guest" if k in guest else "host")] += 1
            continue
        (prov, hs, hd), (_, gs, gd) = host[k], guest[k]
        if hs != gs:
            count["other status"] += 1
            print(f"status  {name}: host {hs}, guest {gs} [{prov}]")
        elif hd == gd:
            count["same"] += 1
        elif "~" in hd[:1] + gd[:1] and not every:
            count["moving"] += 1
        else:
            count["other answer"] += 1
            h, g = words(hd), words(gd)
            d = [f"[{i:#x}] {a}/{b}" for i, (a, b) in enumerate(zip(h, g)) if a != b]
            print(f"answer  {name}: {len(d)} word(s), host/guest {' '.join(d[:6])}{' ...' if len(d) > 6 else ''} [{prov}]")
    print("; ".join(f"{n} {k}" for k, n in count.most_common()))


if __name__ == "__main__":
    main()
