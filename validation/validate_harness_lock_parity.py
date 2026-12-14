#!/usr/bin/env python3
"""Lock parity: every registry package in each harness lock must exist with the
same (version, source, checksum) in the root lock (the rule
validation/turbo_quant_harness/build.rs enforces), and the advisory crates must
be the remediated versions. Also reports any version drift vs the pre-change
harness lock so nothing moved unintentionally."""
import subprocess
import sys
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
root = {(p["name"], p["version"]): p for p in tomllib.loads((ROOT / "Cargo.lock").read_text())["package"]}
bad = 0
for h in ("native_harness", "turbo_quant_harness"):
    lock_path = ROOT / "validation" / h / "Cargo.lock"
    pk = tomllib.loads(lock_path.read_text())["package"]
    missing = [f"{p['name']} {p['version']}" for p in pk if p.get("source") and (
        (p["name"], p["version"]) not in root
        or root[(p["name"], p["version"])].get("checksum") != p.get("checksum"))]
    names = {p["name"]: p["version"] for p in pk}
    old = subprocess.run(["git", "show", f"HEAD:validation/{h}/Cargo.lock"], cwd=ROOT,
                         capture_output=True, text=True).stdout
    old_v = {p["name"]: p["version"] for p in tomllib.loads(old)["package"]} if old else {}
    drift = sorted(f"{n} {old_v[n]} -> {names[n]}" for n in names if n in old_v and old_v[n] != names[n])
    print(f"== {h}: registry pkgs not in root lock: {missing or 'none'}")
    print(f"   chrono={names.get('chrono')} rusqlite={names.get('rusqlite')} "
          f"libsqlite3-sys={names.get('libsqlite3-sys')} zip={names.get('zip')} jiff={names.get('jiff')}")
    print(f"   version drift vs HEAD ({len(drift)}): {drift}")
    bad += len(missing) + (names.get("chrono") is not None)
sys.exit(1 if bad else 0)
