# SPDX-License-Identifier: MIT
# SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
"""meet(): with PAR programs at a time, wait until the other one has come to the same place (see src/meet.h)."""
import os, time
_k = 0


def meet():
    global _k
    d, key, me = (os.environ.get(x) for x in ("MEET", "MEETKEY", "ID"))
    if not d or not key or not me:
        return
    _k += 1
    open(f"{d}/{key}.{_k}.{me}", "w").close()
    other, t = f"{d}/{key}.{_k}.{'b' if me == 'a' else 'a'}", time.monotonic()
    while not os.path.exists(other):
        if time.monotonic() - t > 20:
            print(f"MEET {key}.{_k} alone", flush=True)
            return
        time.sleep(0.0003)
