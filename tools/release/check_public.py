# SPDX-License-Identifier: MIT
"""Screen source files. LEANDRO_PRIVATE_WORDS points to one regex per line."""
import argparse
import os
from pathlib import Path
import re
import subprocess
import sys
from urllib.parse import unquote, urlsplit

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--export", type=Path)
args = parser.parse_args()
patterns = [r"-----BEGIN (?:OPENSSH |RSA |EC )?PRIVATE KEY-----",
            r"ssh-(?:rsa|ed25519) AAAA[A-Za-z0-9+/]{20}", r"/[m]nt/[^\s]+",
            r"(?<![\w.])192[.]168[.](?!77[.]5\b)\d+[.]\d+\b",
            r"\bGPU-[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}\b",
            r"/home/(?!leandro/|fixtureuser/)[a-zA-Z0-9_-]+/"]
if os.getenv("LEANDRO_PRIVATE_WORDS"):
    patterns.extend(line.strip() for line in Path(os.environ["LEANDRO_PRIVATE_WORDS"])
                    .read_text().splitlines() if line.strip() and not line.startswith("#"))
private = re.compile("|".join(f"(?:{p})" for p in patterns), re.I)
if args.export:
    os.chdir(args.export)
    files = {f for f in Path(".").rglob("*") if f.is_file() or f.is_symlink()}
else:
    files = {Path(os.fsdecode(f)) for f in subprocess.check_output(
        ["git", "ls-files", "-z"]).split(b"\0") if f}
targets = files | {parent for f in files for parent in f.parents}
source = set(".rs .c .h .cc .cpp .hpp .cu .sh .bash .py .ps1 .nix .ptx .vert .frag .comp .toml .yml .yaml .md .cmd .bat".split())
failed = False


def error(message):
    global failed
    print(f"{path}: {message}", file=sys.stderr)
    failed = True


def links(text):
    fence = None
    for line in text.splitlines():
        mark = re.match(r"^\s*(`{3,}|~{3,})", line)
        if mark:
            if not fence:
                fence = mark[1]
            elif mark[1].startswith(fence):
                fence = None
            continue
        if fence:
            continue
        line = re.sub(r"`[^`]*`", "", line)
        for match in re.finditer(r"(?:\]\(\s*|^\s*\[(?!\^)[^]]+\]:\s*)(<[^>]+>|(?:[^\s()]+|\([^()]*\))+)", line):
            yield match[1].strip("<>")


for path in sorted(files):
    name = str(path)
    if path.is_symlink() or not path.is_file():
        error("missing file or symbolic link")
        continue
    if path.stat().st_size > 1_000_000:
        error("larger than 1 MB")
        continue
    data = path.read_bytes()
    if (re.search(r"\.(rom|fw|fd|efi|img|qcow2|iso|vbi[o]s|cubin|fatbin)$", name, re.I)
            or (path.suffix.lower() == ".bin" and not re.fullmatch(
                r"crates/(dp-sink/tests/transcripts/guest-dp-monitor.edid|vfio-user-nvgpu/tests/fixtures/guest-615\.71\.09/(cmd-queue-first-page|gmcapi-gsp-init-slot0|gsp-arguments-cached|libos-init-args|queue-page-table|wpr-meta))\.bin", name))
            or data.startswith((b"\x55\xaa", b"\x7fELF", b"MZ"))):
        error("unexpected binary or firmware")
    text = data.decode("utf-8", "replace")
    screened = text.replace("GPU-" + "00000000-0000-0000-0000-000000000000", "")
    if name == "tools/graphics/test_nsys_device_map.py":
        screened = re.sub(r"GPU-(?:[0-9a-f]{8}-2222-3333-4444-555555555555|aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee)", "", screened)
    if private.search(name) or private.search(screened):
        error("private pattern")
    if not name.startswith("vendor/") and (path.suffix in source or path.name in {"Makefile", ".gitignore"}
                                            or (path.suffix == ".patch" and not name.startswith("patches/"))
                                            or data.startswith(b"#!")):
        if not re.search(r"(?m)^\s*(?:#|//|/\*|<!--|rem)\s*SPDX-License-Identifier: \S+", "\n".join(text.splitlines()[:20])):
            error("missing SPDX header")
    if path.suffix.lower() == ".md":
        for href in links(text):
            url = urlsplit(href)
            if url.scheme or url.netloc or not url.path:
                continue
            target = Path(os.path.normpath(path.parent / unquote(url.path)))
            if target not in targets:
                error(f"unresolved link {href}")
sys.exit(int(failed))
