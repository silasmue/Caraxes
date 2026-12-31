# SPDX-License-Identifier: MIT
"""What the scripts that make and start guests share."""
import hashlib
from pathlib import Path
import shutil
import urllib.request

# Directory and suffix of OVMF: Arch, Debian and Ubuntu.
OVMF = (("/usr/share/edk2-ovmf/x64", ".4m", "OVMF_CODE.secboot.4m.fd"),
        ("/usr/share/edk2/x64", ".4m", "OVMF_CODE.secboot.4m.fd"),
        ("/usr/share/OVMF", "_4M", "OVMF_CODE_4M.secboot.fd"))


def firmware(secure=False):
    """The UEFI firmware and the template of its variables."""
    for directory, suffix, secboot in OVMF:
        code = Path(directory)/(secboot if secure else f"OVMF_CODE{suffix}.fd")
        template = Path(directory)/f"OVMF_VARS{suffix}.fd"
        if code.is_file() and template.is_file():
            return code, template
    raise ValueError("install OVMF (Arch: edk2-ovmf, Debian and Ubuntu: ovmf)")


def download(url, path, sha256=None):
    """`url` in `path`, unless a good copy is there already."""
    def good():
        if not sha256:
            return True
        with path.open("rb") as f:
            return hashlib.file_digest(f, "sha256").hexdigest() == sha256
    if path.is_file() and good():
        return path
    path.parent.mkdir(parents=True, exist_ok=True)
    print("Downloading", url, flush=True)
    part = path.with_name(path.name + ".part")
    with urllib.request.urlopen(url, timeout=30) as r, part.open("wb") as f:
        shutil.copyfileobj(r, f, 1 << 20)
    part.replace(path)
    if not good():
        raise ValueError(f"{path} does not match its checksum")
    return path


def need_space(directory, gib):
    if shutil.disk_usage(directory).free < gib << 30:
        raise ValueError(f"needs {gib} GiB of free disk space in {directory}")
