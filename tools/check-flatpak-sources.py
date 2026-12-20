#!/usr/bin/env python3
"""Check the Flatpak offline Cargo vendor list against Cargo.lock (Python 3.11+)."""

import json
import sys
import tomllib
from pathlib import Path

root = Path(__file__).resolve().parents[1]
packages = tomllib.loads((root / "Cargo.lock").read_text())["package"]
sources = json.loads((root / "packaging/flatpak/cargo-sources.json").read_text())

expected = {}
git = set()
for package in packages:
    source = package.get("source", "")
    if source.startswith("git+"):
        url, revision = source[4:].split("#")
        git.add((url.split("?")[0], revision))
    elif source:
        name = package["name"]
        crate = f"{name}-{package['version']}"
        expected[f"cargo/vendor/{crate}"] = (
            f"https://static.crates.io/crates/{name}/{crate}.crate",
            package["checksum"],
        )

archives = {s["dest"]: (s["url"], s["sha256"]) for s in sources if s["type"] == "archive"}
checksums = {
    s["dest"]: json.loads(s["contents"])["package"]
    for s in sources
    if s.get("dest-filename") == ".cargo-checksum.json"
}
checkouts = {(s["url"], s["commit"]) for s in sources if s["type"] == "git"}
errors = []
for dest in sorted(expected.keys() | archives.keys()):
    if dest not in expected:
        errors.append(f"obsolete archive {dest}")
    elif dest not in archives:
        errors.append(f"missing archive {dest}")
    elif expected[dest] != archives[dest] or expected[dest][1] != checksums.get(dest):
        errors.append(f"URL or checksum mismatch for {dest}")
if checkouts != git:
    errors.append(f"expected Git checkouts {sorted(git)}, got {sorted(checkouts)}")
if errors:
    print("\n".join(errors), file=sys.stderr)
    sys.exit("Regenerate cargo-sources.json as described in packaging/flatpak/dev.teleport.Teleport.yml")
print(f"Flatpak sources match Cargo.lock ({len(archives)} registry crates, {len(git)} Git sources)")
