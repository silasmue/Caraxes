# SPDX-License-Identifier: MIT
# SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
"""third_party.py OUT CARGO_TOML...: the licences of every crate built into the released programs, each text once."""
import json
from pathlib import Path
import subprocess
import sys

NAMES = ("licen", "copying", "notice", "copyright")
crates, texts = {}, {}
for manifest in sys.argv[2:]:
    data = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--locked", "--format-version", "1", "--filter-platform", "x86_64-unknown-linux-gnu",
         "--manifest-path", manifest]))
    root = Path(data["workspace_root"])
    for package in data["packages"]:
        folder = Path(package["manifest_path"]).parent
        own = package["source"] is None and package["license"] == "MIT"
        if own or (package["name"], package["version"]) in crates:
            continue
        found = [f for place in (folder, folder/"LICENSES") if place.is_dir() for f in sorted(place.iterdir())
                 if f.is_file() and (place != folder or f.name.lower().startswith(NAMES))]
        if not found and folder.is_relative_to(root):
            found = sorted(f for f in (root/"LICENSES").glob("*") if f.is_file())
        crates[package["name"], package["version"]] = (package["license"] or "see its text",
                                                       package["repository"] or "")
        for file in found:
            text = file.read_text(errors="replace").strip()
            texts.setdefault(text, []).append(f"{package['name']} {package['version']}: {file.name}")
with open(sys.argv[1], "w") as out:
    out.write("Third-party code in the programs of this archive\n\n")
    for (name, version), (licence, url) in sorted(crates.items()):
        out.write(f"{name} {version} | {licence} | {url}\n")
    for text, users in texts.items():
        out.write("\n" + "=" * 80 + "\n" + "\n".join(sorted(set(users))) + "\n" + "-" * 80 + "\n" + text + "\n")
print(len(crates), "crates,", len(texts), "texts")
