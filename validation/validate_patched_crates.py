#!/usr/bin/env python3
"""Verify Gloss's patched crates against their published crates.io bases.

Each directory under src-tauri/patched-crates must
  * be recorded in BASES.json with the exact crates.io checksum of its base,
  * have a matching [patch.crates-io] path entry in the workspace manifest,
  * carry `<base>+gloss.N` as its package version,
  * differ from the published bytes only in files listed in PATCHES.md.

With --diff it prints the per-file delta against the published tarball.
The published tarball is fetched from crates.io (or the local cargo cache)
and its sha256 is checked against BASES.json before any comparison.
"""
from __future__ import annotations

import argparse
import hashlib
import io
import json
import os
import re
import sys
import tarfile
import tomllib
import urllib.request
from pathlib import Path

CACHE = Path.home() / ".cargo/registry/cache"


def published_tarball(name: str, version: str, want: str) -> bytes:
    for cached in CACHE.glob(f"*/{name}-{version}.crate"):
        data = cached.read_bytes()
        if hashlib.sha256(data).hexdigest() == want:
            return data
    url = f"https://crates.io/api/v1/crates/{name}/{version}/download"
    request = urllib.request.Request(url, headers={"User-Agent": "gloss-patched-crates-gate/1.0"})
    with urllib.request.urlopen(request, timeout=60) as response:
        data = response.read()
    got = hashlib.sha256(data).hexdigest()
    if got != want:
        raise SystemExit(f"FAIL: {name} {version} published checksum {got} != recorded {want}")
    return data


def published_files(data: bytes, prefix: str) -> dict[str, bytes]:
    files: dict[str, bytes] = {}
    with tarfile.open(fileobj=io.BytesIO(data), mode="r:gz") as archive:
        for member in archive.getmembers():
            if member.isfile() and member.name.startswith(prefix + "/"):
                handle = archive.extractfile(member)
                if handle is None:
                    raise SystemExit(f"FAIL: unreadable tar member {member.name}")
                files[member.name[len(prefix) + 1:]] = handle.read()
    return files


def local_files(directory: Path) -> dict[str, bytes]:
    files: dict[str, bytes] = {}
    for path in sorted(directory.rglob("*")):
        if path.is_symlink():
            raise SystemExit(f"FAIL: symlink in patched crate: {path}")
        if path.is_file():
            files[path.relative_to(directory).as_posix()] = path.read_bytes()
    return files


def declared_changes(patches_md: Path) -> dict[str, set[str]]:
    """Map crate -> set of relative paths listed under its `## <crate>` heading."""
    declared: dict[str, set[str]] = {}
    current = None
    for line in patches_md.read_text().splitlines():
        heading = re.match(r"^## `?([a-z0-9-]+)`?", line)
        if heading:
            current = heading.group(1)
            declared.setdefault(current, set())
            continue
        item = re.match(r"^- `([^`]+)`", line)
        if item and current:
            declared[current].add(item.group(1))
    return declared


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root", nargs="?", type=Path, default=Path("."))
    parser.add_argument("--diff", action="store_true", help="print changed files per crate")
    args = parser.parse_args()
    root = args.root.resolve()
    patched = root / "src-tauri/patched-crates"
    bases = json.loads((patched / "BASES.json").read_text())["crates"]
    workspace = tomllib.loads((root / "Cargo.toml").read_text())
    patch_table = workspace.get("patch", {}).get("crates-io", {})
    patches_md = patched / "PATCHES.md"
    declared = declared_changes(patches_md) if patches_md.exists() else {}
    failures: list[str] = []

    recorded = {entry["name"] for entry in bases}
    on_disk = {p.name for p in patched.iterdir() if p.is_dir()}
    for extra in sorted(on_disk - recorded):
        failures.append(f"{extra}: directory not recorded in BASES.json")
    for missing in sorted(recorded - on_disk):
        failures.append(f"{missing}: recorded in BASES.json but directory missing")
    for name in sorted(set(patch_table) - recorded):
        failures.append(f"{name}: [patch.crates-io] entry without a recorded base")

    for entry in bases:
        name, version = entry["name"], entry["version"]
        directory = patched / name
        if not directory.is_dir():
            continue
        expected_path = f"src-tauri/patched-crates/{name}"
        if patch_table.get(name, {}).get("path") != expected_path:
            failures.append(f"{name}: [patch.crates-io] must point at {expected_path}")
        manifest = tomllib.loads((directory / "Cargo.toml").read_text())
        package_version = manifest["package"]["version"]
        if not re.fullmatch(re.escape(version) + r"\+gloss\.\d+", package_version):
            failures.append(f"{name}: version {package_version} is not {version}+gloss.N")
        if package_version != entry.get("patched_version"):
            failures.append(f"{name}: BASES.json patched_version disagrees with Cargo.toml")
        upstream = published_files(
            published_tarball(name, version, entry["crate_sha256"]), f"{name}-{version}"
        )
        local = local_files(directory)
        changed = sorted(
            path for path in set(upstream) | set(local) if upstream.get(path) != local.get(path)
        )
        # Cargo.toml always changes (version tag); .cargo_vcs_info.json and
        # .cargo_ok are publication metadata, not source.
        changed = [p for p in changed if p not in (".cargo_ok", ".cargo-ok")]
        allowed = declared.get(name, set()) | {"Cargo.toml"}
        undeclared = [p for p in changed if p not in allowed]
        for path in undeclared:
            failures.append(f"{name}: {path} differs from crates.io {version} but is not in PATCHES.md")
        unused = sorted(declared.get(name, set()) - set(changed))
        for path in unused:
            failures.append(f"{name}: PATCHES.md lists {path} but it is unchanged")
        if args.diff:
            print(f"{name} {version} -> {package_version}: {len(changed)} file(s) changed")
            for path in changed:
                print(f"    {path}")

    canonical = (root / "src-tauri/time_compat.rs").read_bytes()
    for copy in sorted((root / "src-tauri").glob("*/*/src/time_compat.rs")):
        if copy.read_bytes() != canonical:
            failures.append(f"{copy.relative_to(root)} differs from src-tauri/time_compat.rs")

    for failure in failures:
        print(f"FAIL: {failure}")
    if not failures:
        print(f"PASS: {len(bases)} patched crates match their crates.io bases plus declared changes")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
