#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
# SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
"""gsp-classlist.py: the class database of one chip (`[classes]` of
crates/vfio-user-nvgpu/chips/<chip>/chip.toml, src/classes.rs), derived from one
open-gpu-kernel-modules tree alone. No card and no capture is needed.

The database is the union of three lists of src/nvidia/generated/g_gpu_class_list.c: the
generic list (gpuGetGenericClassList_IMPL), the chip's no-engine list
(gpuGetNoEngClassList_<CHIP>) and the chip's engine list
(gpuGetEngClassDescriptorList_<CHIP>). Class numbers come from
src/nvidia/generated/g_allclasses.h. Nothing here is typed as a number.

Prints the table as it stands in chip.toml: `source` with the tree's line ranges, `ids` in
ascending order with the class name of the list as a comment.

  --check FILE    compare with the [classes] table of a chip.toml: the ids and the text of
                  the `ids` block must be the same (exit 1 otherwise); a `source` that
                  differs is only reported
  --capture FILE  compare with a card's own class list: `class 0x....` lines
                  (caraxes/tools/lab-rm-query.rs output) or the GPU_GET_CLASSLIST_V2 row
                  of a recorded-controls.tsv. Every class of the card must be in the union
                  (exit 1 otherwise); the classes only the union has are printed with the
                  engine the list names for them, as a comment block for chip.toml
  --list          the chips the tree has lists for

Usage:
  python3 caraxes/tools/gsp-classlist.py --ogkm DIR --chip GB206 [--check FILE] [--capture FILE]

Python 3.11 or later, standard library only.
"""

import argparse
import os
import re
import sys
import tomllib

LIST_FILE = os.path.join("src", "nvidia", "generated", "g_gpu_class_list.c")
CLASS_FILE = os.path.join("src", "nvidia", "generated", "g_allclasses.h")
CLASSLIST_V2 = 0x800292


def read(path):
    with open(path, encoding="utf-8", errors="replace") as f:
        return f.read()


def driver_version(ogkm):
    m = re.search(r"^NVIDIA_VERSION\s*=\s*(\S+)", read(os.path.join(ogkm, "version.mk")), re.M)
    if not m:
        sys.exit("version.mk: no NVIDIA_VERSION")
    return m.group(1)


def class_numbers(ogkm):
    """Class name -> number, from the `#define NAME (0x...)` block of g_allclasses.h."""
    return {m.group(1): int(m.group(2), 16)
            for m in re.finditer(r"^#define\s+(\w+)\s+\(0x([0-9A-Fa-f]+)\)\s*$",
                                 read(os.path.join(ogkm, CLASS_FILE)), re.M)}


def functions(text):
    """Function name -> (first line, last line, [(class name, engine or None)]) for every
    class list of g_gpu_class_list.c. Lines are 1-based: the name's line to the closing brace."""
    out = {}
    for m in re.finditer(r"^(gpuGet\w+)\(OBJGPU \*pGpu, NvU32 \*pNumClassDescriptors\)\n\{\n"
                         r".*?\[\] = \{\n(.*?)\n    \};\n.*?^\}", text, re.M | re.S):
        first = text.count("\n", 0, m.start()) + 1
        last = text.count("\n", 0, m.end()) + 1
        rows = []
        for line in m.group(2).splitlines():
            e = re.fullmatch(r"\s*\{\s*(\w+)\s*,\s*(.+?)\s*\},?", line)
            n = re.fullmatch(r"\s*(\w+),?", line)
            if e:
                rows.append((e.group(1), e.group(2)))
            elif n:
                rows.append((n.group(1), None))
            elif line.strip():
                sys.exit("%s:%d: a class list line this tool does not read: %r"
                         % (LIST_FILE, first, line))
        out[m.group(1)] = (first, last, rows)
    return out


def chips(funcs):
    return sorted(n[len("gpuGetNoEngClassList_"):] for n in funcs
                  if n.startswith("gpuGetNoEngClassList_"))


def database(ogkm, chip):
    """(source text, {id: name}, {id: [engine, ...]}) of `chip`."""
    funcs = functions(read(os.path.join(ogkm, LIST_FILE)))
    names = ["gpuGetGenericClassList_IMPL", "gpuGetNoEngClassList_" + chip,
             "gpuGetEngClassDescriptorList_" + chip]
    for n in names:
        if n not in funcs:
            sys.exit("%s has no %s; chips: %s" % (LIST_FILE, n, " ".join(chips(funcs))))
    numbers = class_numbers(ogkm)
    ids, engines = {}, {}
    for n in names:
        for cls, eng in funcs[n][2]:
            if cls not in numbers:
                sys.exit("%s: class %s of %s has no number" % (CLASS_FILE, cls, n))
            ids.setdefault(numbers[cls], cls)
            if eng is not None:
                engines.setdefault(numbers[cls], []).append(eng)
    ranges = ", ".join("%d-%d" % funcs[n][:2] for n in names)
    source = ("g_gpu_class_list.c:%s of %s (generic, %s no-engine and engine lists)"
              % (ranges, driver_version(ogkm), chip))
    return source, ids, engines


def ids_block(ids):
    return "ids = [\n%s]\n" % "".join("    0x%04X, # %s\n" % (i, ids[i]) for i in sorted(ids))


def check(path, source, ids):
    text = read(path)
    table = tomllib.loads(text).get("classes")
    if table is None:
        sys.exit("%s: no [classes] table" % path)
    have = text[text.index("\n[classes]\n"):]
    start = have.index("\nids = [\n") + 1
    block = have[start:have.index("\n]\n", start) + 3]
    bad = 0
    if sorted(table["ids"]) != sorted(ids):
        only_file = sorted(set(table["ids"]) - set(ids))
        only_tree = sorted(set(ids) - set(table["ids"]))
        print("%s: ids differ: only in the file %s, only in the tree %s"
              % (path, ["0x%04X" % i for i in only_file], ["0x%04X" % i for i in only_tree]))
        bad = 1
    elif block != ids_block(ids):
        print("%s: the same %d ids, but the text of the ids block differs (order or names)"
              % (path, len(ids)))
        bad = 1
    else:
        print("%s: the ids block is the tree's, byte for byte (%d classes)" % (path, len(ids)))
    if table.get("source") != source:
        print("note: source differs\n  file: %s\n  tree: %s" % (table.get("source"), source))
    return bad


def captured(path):
    """The class numbers of a card's own list."""
    text = read(path)
    got = {int(x, 16) for x in re.findall(r"^class (0x[0-9A-Fa-f]+)\s*$", text, re.M)}
    if got:
        return got
    for line in text.splitlines():
        f = line.split("\t")
        if len(f) >= 4 and not line.startswith("#") and int(f[0], 16) == CLASSLIST_V2 \
                and int(f[1], 16) == 0:
            raw = bytes.fromhex(f[3].split(":")[-1])
            n = int.from_bytes(raw[:4], "little")
            return {int.from_bytes(raw[4 + 4 * i:8 + 4 * i].ljust(4, b"\0"), "little")
                    for i in range(n)}
    sys.exit("%s: neither `class 0x....` lines nor a GPU_GET_CLASSLIST_V2 row" % path)


def compare(path, ids, engines):
    card = captured(path)
    outside = sorted(card - set(ids))
    if outside:
        print("%s: the card lists classes outside the union: %s"
              % (path, " ".join("0x%04X" % i for i in outside)))
        return 1
    over = sorted(set(ids) - card)
    print("# %s: the card lists %d of the %d classes. Only in the union:" % (path, len(card), len(ids)))
    for i in over:
        eng = ", ".join(dict.fromkeys(engines.get(i, ["no-engine list"])))
        print("#   0x%04X %s (%s)" % (i, ids[i], eng))
    return 0


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--ogkm", required=True, help="an open-gpu-kernel-modules tree")
    ap.add_argument("--chip", help="the chip, as the tree names it (TU106, GB206)")
    ap.add_argument("--check", metavar="FILE", help="a chip.toml to compare with")
    ap.add_argument("--capture", metavar="FILE", help="a card's own class list to compare with")
    ap.add_argument("--list", action="store_true", help="list the tree's chips")
    a = ap.parse_args()
    if a.list:
        print(" ".join(chips(functions(read(os.path.join(a.ogkm, LIST_FILE))))))
        return 0
    if not a.chip:
        ap.error("--chip is required")
    source, ids, engines = database(a.ogkm, a.chip.upper())
    rc = 0
    if a.check:
        rc |= check(a.check, source, ids)
    if a.capture:
        rc |= compare(a.capture, ids, engines)
    if not a.check and not a.capture:
        sys.stdout.write("[classes]\nsource = \"%s\"\n%s" % (source, ids_block(ids)))
    return rc


if __name__ == "__main__":
    sys.exit(main())
