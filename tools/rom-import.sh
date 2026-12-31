#!/usr/bin/env bash
# SPDX-License-Identifier: MIT
set -eu
exec python3 -I - "$(readlink -f "$0")" "$@" <<'PYTHON'
"""Import the owner's RTX 2070 ROM. Never enable sysfs ROM reads implicitly."""
import argparse
import os
from pathlib import Path
import re
import json
import runpy
import struct
import sys
import tempfile


SCRIPT = Path(sys.argv.pop(1))
sys.argv[0] = str(SCRIPT)


def capture(address):
    if os.geteuid() or not re.fullmatch(r"[0-9a-f]{4}:[0-9a-f]{2}:[0-9a-f]{2}\.[0-7]", address):
        raise ValueError("--sysfs needs root and a PCI address dddd:bb:ss.f")
    dev = Path("/sys/bus/pci/devices") / address
    for name, value in (("vendor", 0x10de), ("device", 0x1f02)):
        if int((dev / name).read_text(), 16) != value:
            raise ValueError(f"{address} has the wrong {name} for the supported board")
    rom = dev / "rom"
    rom.write_bytes(b"1")
    try:
        return rom.read_bytes()
    finally:
        rom.write_bytes(b"0")


def u16(data, at):
    if at < 0 or at+2 > len(data):
        raise ValueError("truncated ROM field")
    return int.from_bytes(data[at:at+2], "little")


def chain(data):
    if len(data) > 1 << 20:
        raise ValueError("ROM exceeds the 1 MiB TU106 PROM window")
    offset = 0
    base = None
    while True:
        signature = data[offset:offset+2]
        if signature != b"\x55\xaa" and (not offset or signature not in (b"VN", b"\x77\xbb")):
            raise ValueError("expected PCI ROM signature")
        pci = offset + u16(data, offset+24)
        headers = (b"PCIR",) if signature == b"\x55\xaa" else (b"PCIR", b"NPDS", b"RGIS")
        if pci < offset+26 or data[pci:pci+4] not in headers:
            raise ValueError("missing PCI data signature")
        if data[pci+4:pci+8] != bytes.fromhex("de10021f"):
            raise ValueError("ROM must be for NVIDIA 10de:1f02")
        end = offset + 512 * u16(data, pci+16)
        size = u16(data, pci+10)
        if end > len(data) or size < 24 or pci+size > end:
            raise ValueError("invalid PCI image length")
        if sum(data[offset:end]) % 256:
            raise ValueError("bad ROM image checksum")
        if data[pci+20] == 0 and base is None and signature == b"\x55\xaa":
            base = data[offset:end], pci-offset, (pci-offset+size+15) & ~15
        offset = end
        if data[pci+21] & 128:
            break
    if data[end:].strip(b"\x00\xff"):
        raise ValueError("unexpected data after last PCI image")
    if base is None:
        raise ValueError("no x86 legacy image in PCI chain")
    return base, data[:end]


def identity(base, npde, sysfs):
    ids = None
    if (base[npde:npde+4] == b"NPDE" and u16(base, npde+6) >= 20
            and npde+20 <= len(base) and u16(base, npde+16) not in (0, 65535)):
        ids = u16(base, npde+16), u16(base, npde+18)
    if sysfs:
        dev = Path("/sys/bus/pci/devices")/sysfs
        physical = tuple(int((dev/k).read_text(), 16) for k in ("subsystem_vendor", "subsystem_device"))
        if ids and ids != physical:
            raise ValueError("ROM and PCI subsystem IDs disagree")
        ids = physical
    if not ids:
        raise ValueError("missing NPDE subsystem IDs, import directly with --sysfs")
    label = re.match(rb"[ -~]{3,64}", base[0x68:])
    name = label.group().decode().strip().split("/")[0].strip() if label else ""
    if not name:
        name = "RTX 2070 %04X:%04X" % ids
    version = re.search(rb"Version\s+([0-9a-f]{2}(?:\.[0-9a-f]{2}){4})\b", base, re.I)
    if version:
        return name, version[1].decode().upper(), ids
    bit = base.find(b"\xff\xb8BIT\x00")
    if bit >= 0 and bit+12 <= len(base):
        h, stride, count = base[bit+8:bit+11]
        for i in range(count):
            at = bit+h+stride*i
            if stride >= 6 and base[at:at+1] == b"B" and u16(base, at+2) >= 5:
                ptr = int.from_bytes(base[at+4:at+min(stride, 8)], "little")
                if ptr+5 <= len(base):
                    return name, ".".join(f"{b:02X}" for b in base[ptr:ptr+4][::-1]+base[ptr+4:ptr+5]), ids
    raise ValueError("missing VBIOS version string and BIT BIOS data")


def synthesize(data, base, pci, npde, dest):
    # The original capture's NPDE already points past the EFI image. Other
    # chains can terminate at the legacy image or include a real extension.
    # Only the synthetic PROM copy needs a continuation to our FWSEC image.
    synth = runpy.run_path(str(SCRIPT.parents[1]/"vfio/tools/synth-vbios.py"))
    short = bytearray(base)
    short[pci+21] &= 127
    if short[npde:npde+4] == b"NPDE":
        short[npde+8:npde+10] = (len(short)//512).to_bytes(2, "little")
        short[npde+10] &= 127
    short[-1] = (short[-1] - sum(short)) & 255
    for candidate in (data, bytes(short)):
        try:
            result = synth["generate"](candidate, dest, synth["APPID_FIRMWARE_SEC_LIC"])
            synth["verify"](result)
            return
        except (SystemExit, IndexError, struct.error, synth["DriverError"]) as exc:
            reason = str(exc)
    raise ValueError(f"cannot synthesize a TU106 PROM: {reason}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    source = parser.add_mutually_exclusive_group(required=True)
    source.add_argument("rom", type=Path, nargs="?")
    source.add_argument("--sysfs", metavar="PCI")
    parser.add_argument("--rom-dir", type=Path, default=Path.home()/".local/share/leandro")
    args = parser.parse_args()
    os.umask(0o077)
    data = capture(args.sysfs) if args.sysfs else args.rom.read_bytes()
    (base, pci, npde), images = chain(data)
    name, version, (vendor, device) = identity(base, npde, args.sysfs)
    win = bytearray(base)
    win[pci+21] |= 128
    # Match the qualified Windows image byte for byte, including its legacy
    # checksum. For other boards keep the modified image checksum valid.
    if (vendor, device, version) != (0x1458, 0x4011, "90.06.3D.00.76"):
        win[-1] = (win[-1] - sum(win)) & 255
    win.extend(b"\xff" * (len(data)-len(base)))
    args.rom_dir.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=args.rom_dir) as tmp:
        raw = Path(tmp)/"rom.bin"
        raw.write_bytes(data)
        (Path(tmp)/"rom-legacy.bin").write_bytes(win)
        synthesize(images, base, pci, npde, Path(tmp)/"synth-vbios.bin")
        (Path(tmp)/"board.toml").write_text(
            f'name = {json.dumps(name)}\nvbios_version = "{version}"\n'
            f'sub_vendor = {vendor}\nsub_device = {device}\nrom_size = {len(data)}\n')
        for file in Path(tmp).iterdir():
            file.chmod(0o600)
            file.replace(args.rom_dir/file.name)


if __name__ == "__main__":
    try:
        main()
    except (ValueError, OSError) as error:
        sys.exit(f"ROM import failed: {error}")
PYTHON
