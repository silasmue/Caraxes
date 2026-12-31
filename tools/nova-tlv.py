#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
# SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
"""Convert the r570.144 GSP firmware of linux-firmware to the TLV files nova-core of Linux 7.4 loads.

Input: the .bin.zst files of nvidia/<chip>/gsp. Output: *.tlv and gsp.bin (Documentation/gpu/nova/core/tlv.rst).
Usage: nova-tlv.py <in dir> <out dir> [version]
"""
import struct, subprocess, sys, pathlib

src, dst = pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2])
ver = sys.argv[3] if len(sys.argv) > 3 else "570.144"
chip = src.parent.name
family = {"gb206": "gb20x", "gh100": "gh100", "ga106": "ga10x", "ad106": "ad10x"}.get(chip, "tu10x")
sig_section = ".fwsignature_" + family


def load(name):
    with open(src / f"{name}-{ver}.bin.zst", "rb") as f:
        return subprocess.run(["zstd", "-dc"], check=True, stdin=f, stdout=subprocess.PIPE).stdout


def u32(b, o, n=1):
    v = struct.unpack_from(f"<{n}I", b, o)
    return v if n > 1 else v[0]


def tlv(blocks):
    out = b"NVFW"
    for tag, val in blocks:
        if isinstance(val, int):
            val = struct.pack("<I", val)
        elif isinstance(val, str):
            val = val.encode("ascii")
        assert len(tag) == 4 and tag.isupper() or any(c.isdigit() for c in tag)
        out += tag.encode() + struct.pack("<I", len(val)) + val + bytes(-len(val) % 4)
    return out


def container(b):
    magic, _, size, hdr, data, dsize = u32(b, 0, 6)
    assert magic == 0x10DE, hex(magic)
    return hdr, b[data:data + dsize]


def booter(kind):
    b = load(f"booter_{kind}")
    hdr, blob = container(b)
    sig_off, sig_size, patch_loc, patch_sig, meta, _, num_sig, lh, _ = u32(b, hdr, 9)
    fuse, engine, ucode = u32(b, meta, 3)
    code_off, code_size, data_off, data_size, napps = u32(b, lh, 5)
    a0off, a0size = u32(b, lh + 20, 2)
    n = u32(b, num_sig)
    assert sig_size % n == 0 and napps >= 1
    start = sig_off + u32(b, patch_sig)
    v = dict(DAOF=data_off, DASZ=data_size, CDOF=code_off, CDSZ=code_size, PLOC=u32(b, patch_loc), FUSE=fuse,
             ENID=engine, UCID=ucode, A0CO=a0off, A0CS=a0size, NSIG=n)
    print(f"booter_{kind}: blob {len(blob)} sigs {n}x{sig_size // n}", {k: hex(x) for k, x in v.items()})
    return tlv([("VERS", ver), *v.items(), ("SIGN", b[start:start + sig_size]), ("BLOB", blob)])


def gsp_bootloader():
    b = load("bootloader")
    hdr, blob = container(b)
    d = u32(b, hdr, 14)
    v = dict(CDOF=d[12], DAOF=d[10], MFOF=d[8], APPV=d[7])
    print(f"gsp_bootloader: blob {len(blob)} desc v{d[0]}", {k: hex(x) for k, x in v.items()})
    return tlv([("VERS", ver), *v.items(), ("BLOB", blob)])


def gen_bootloader():
    b = load("gen_bootloader")
    hdr, blob = container(b)
    start, _, code_off, code_size, _, _ = u32(b, hdr, 6)
    blob = blob[code_off:]
    print(f"gen_bootloader: blob {len(blob)} code {code_size:#x} start tag {start:#x}")
    return tlv([("VERS", ver), ("CDSZ", code_size), ("STRT", start), ("BLOB", blob)])


def sections(e):
    # FMC is ELF32, GSP-RM is ELF64.
    assert e[:4] == b"\x7fELF" and e[4] in (1, 2)
    if e[4] == 1:
        shoff, sizes, fmt = u32(e, 32), 46, "<6I"
    else:
        shoff, sizes, fmt = struct.unpack_from("<Q", e, 40)[0], 58, "<IIQQQQ"
    esz, num, strx = struct.unpack_from("<3H", e, sizes)
    sh = [struct.unpack_from(fmt, e, shoff + i * esz) for i in range(num)]
    names = e[sh[strx][4]:sh[strx][4] + sh[strx][5]]
    return {names[s[0]:names.index(b"\0", s[0])].decode(): e[s[4]:s[4] + s[5]] for s in sh if s[1] != 8}


def gsp():
    s = sections(load("gsp"))
    note = s.get(".note.gnu.build-id", b"")
    bid = note[16:].hex() if note else "0" * 40
    print("gsp:", {k: len(x) for k, x in s.items()}, "build id", bid)
    return s[".fwimage"], tlv([("VERS", s[".fwversion"].rstrip(b"\0").decode()), ("SIGN", s[sig_section]), ("BLID", bid),
                               ("SIZE", len(s[".fwimage"])), ("FILE", "gsp.bin")])


dst.mkdir(parents=True, exist_ok=True)
image, meta = gsp()
files = {"gsp.bin": image, "gsp.tlv": meta, "gsp_bootloader.tlv": gsp_bootloader()}
if family in ("gb20x", "gh100"):
    f = sections(load("fmc"))
    files["fmc.tlv"] = tlv([("VERS", ver), ("HASH", f["hash"]), ("PKEY", f["publickey"]),
                             ("SIGN", f["signature"]), ("BLOB", f["image"])])
else:
    files.update({"booter_load.tlv": booter("load"), "booter_unload.tlv": booter("unload")})
    if family == "tu10x":
        files["gen_bootloader.tlv"] = gen_bootloader()
for name, data in files.items():
    (dst / name).write_bytes(data)
    if name.endswith(".tlv"):  # walk it again the way tlv.rs does
        p, tags = data[4:], []
        while p:
            t, n = p[:4].decode("ascii"), u32(p, 4)
            assert len(p) >= 8 + n + (-n % 4)
            tags.append(t)
            p = p[8 + n + (-n % 4):]
        assert "VERS" in tags and len(set(tags)) == len(tags)
        print(f"  {name}: {len(data)} bytes, {' '.join(tags)}")
