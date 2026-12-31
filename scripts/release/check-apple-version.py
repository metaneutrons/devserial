# SPDX-License-Identifier: GPL-3.0-or-later
"""Refuse to package a native app with a different Rust core version."""
import re
import sys
import tomllib
from pathlib import Path


def check(path, actual, expected):
    if actual != expected:
        raise SystemExit(f"{path}: expected {expected}, found {actual}")


package = tomllib.loads(Path("Cargo.toml").read_text())["package"]
name, version = package["name"], package["version"]
for path in ("Cargo.lock", "ios/rust/Cargo.lock"):
    crates = tomllib.loads(Path(path).read_text())["package"]
    local = [c["version"] for c in crates if c["name"] == name and "source" not in c]
    check(path, local, [version])

project = Path("ios/project.yml")
versions = re.findall(r'^\s*MARKETING_VERSION:\s*"([^"]+)"', project.read_text(), re.M)
check(project, versions, [version])
if len(sys.argv) > 1:
    check("release version", sys.argv[1].split("-")[0], version)
print(f"{name} {version}: Cargo, desktop and iOS locks, and Xcode agree")
