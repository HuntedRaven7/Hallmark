#!/usr/bin/env python3
"""Verify that every Rune dependency in the Hallmark workspace uses one URL and one pinned rev.

Usage:
    python3 scripts/check_rune_pins.py [--rune-manifest rune-Cargo.toml]

When `--rune-manifest` is supplied (Rune's Cargo.toml at the pinned rev), this also checks
that Hallmark's `[patch.crates-io]` entries match Rune's own patch list exactly.
"""

import argparse
import sys
import tomllib
from pathlib import Path

DEP_TABLES = ("dependencies", "dev-dependencies", "build-dependencies")
RUNE_URL = "https://github.com/anomalyco/rune"


def norm_url(url: str) -> str:
    url = url.strip().rstrip("/")
    return url[:-4] if url.endswith(".git") else url


def is_rune_crate(name: str) -> bool:
    return name in ("rune", "rune-ui") or name.startswith(("rune-", "rune_"))


def git_lines(manifest: dict, prefix: str = ""):
    tables = [(name, manifest.get(name, {})) for name in DEP_TABLES]
    tables.append(("workspace.dependencies", manifest.get("workspace", {}).get("dependencies", {})))
    for cfg, target in manifest.get("target", {}).items():
        for name in DEP_TABLES:
            tables.append((f"target.{cfg}.{name}", target.get(name, {})))
    for source, entries in manifest.get("patch", {}).items():
        tables.append((f"patch.{source}", entries))
    for where, entries in tables:
        for key, spec in entries.items():
            if isinstance(spec, dict) and "git" in spec:
                yield f"{prefix}{where}", spec.get("package", key), norm_url(spec["git"]), spec.get("rev")


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--rune-manifest", type=Path, help="Rune's Cargo.toml at the pinned dev rev")
    args = parser.parse_args()

    root = Path(__file__).resolve().parent.parent
    problems = []
    manifests = {}
    for path in [root / "Cargo.toml"] + sorted(root.glob("crates/*/Cargo.toml")):
        with path.open("rb") as f:
            manifests[path.relative_to(root).as_posix()] = tomllib.load(f)

    lines = []
    for label, manifest in manifests.items():
        prefix = "" if label == "Cargo.toml" else f"{label}:"
        lines.extend(git_lines(manifest, prefix))

    rune_lines = [(w, n, u, r) for w, n, u, r in lines if is_rune_crate(n) or u == norm_url(RUNE_URL)]
    if not rune_lines:
        print("ERROR: no Rune git dependency found", file=sys.stderr)
        return 1

    for where, name, url, rev in rune_lines:
        if not rev:
            problems.append(f"{where}.{name}: missing `rev` (pin a dev rev)")
        if url != norm_url(RUNE_URL):
            problems.append(f"{where}.{name}: unexpected git URL {url}")

    pins = {(url, rev) for _, _, url, rev in rune_lines}
    if len(pins) != 1:
        problems.append(f"Rune git lines disagree: {sorted(pins)}")

    patched = {name for where, name, _, _ in rune_lines if where.endswith("patch.crates-io")}
    if args.rune_manifest:
        with args.rune_manifest.open("rb") as f:
            rune = tomllib.load(f)
        wanted = {spec.get("package", key) if isinstance(spec, dict) else key
                  for key, spec in rune.get("patch", {}).get("crates-io", {}).items()}
        for name in sorted(wanted - patched):
            problems.append(f"patch.crates-io.{name}: missing (Rune patches it at this rev)")
        for name in sorted(patched - wanted):
            problems.append(f"patch.crates-io.{name}: unexpected (Rune does not patch it at this rev)")

    lock_path = root / "Cargo.lock"
    if lock_path.is_file():
        with lock_path.open("rb") as f:
            lock = tomllib.load(f)
        sources = set()
        for package in lock.get("package", []):
            source = package.get("source", "")
            if not source.startswith("git+"):
                continue
            url, _, commit = source[4:].partition("#")
            if is_rune_crate(package.get("name", "")) or norm_url(url.split("?", 1)[0]) == norm_url(RUNE_URL):
                sources.add((norm_url(url.split("?", 1)[0]), commit))
        if not sources:
            problems.append("Cargo.lock: no Rune git package found")
        elif len(sources) > 1:
            problems.append(f"Cargo.lock: multiple Rune git sources (two copies of Rune): {sorted(sources)}")

    if problems:
        for problem in problems:
            print(f"ERROR: {problem}", file=sys.stderr)
        return 1
    print(f"OK: all {len(rune_lines)} Rune lines agree on {sorted(pins)[0]}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
