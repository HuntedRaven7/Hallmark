#!/usr/bin/env python3
"""E2E smoke check for an installed Hallmark executable.

Checks `--version` (works in lean release packages) and, when `--headless` is
passed, renders a PNG snapshot and element tree with Rune's headless tooling and
validates them with scripts/check_smoke.py and scripts/check_shell.py.

Usage:
    python3 scripts/verify_package.py --binary /usr/bin/hallmark-app [--version 0.0.1] \
        [--headless] [--work-dir out/smoke]
"""

import argparse
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--version", dest="expected", default="")
    parser.add_argument("--headless", action="store_true")
    parser.add_argument("--work-dir", type=Path, default=ROOT / "smoke")
    args = parser.parse_args()

    if not args.binary.is_file():
        raise SystemExit(f"ERROR: installed binary not found: {args.binary}")

    result = subprocess.run([str(args.binary), "--version"], capture_output=True, text=True, check=True)
    output = (result.stdout + result.stderr).strip()
    if not re.search(r"\d+\.\d+\.\d+", output):
        raise SystemExit(f"ERROR: unexpected --version output: {output!r}")
    if args.expected and args.expected.lstrip("v") not in output:
        raise SystemExit(f"ERROR: expected version {args.expected} in {output!r}")
    print(f"OK: {args.binary} --version -> {output}", flush=True)

    cli = args.binary.with_name("hallmark")
    if cli.is_file() or cli.with_suffix(".exe").is_file():
        cli_path = cli if cli.is_file() else cli.with_suffix(".exe")
        cli_out = subprocess.check_output([str(cli_path)], text=True).strip()
        print(f"OK: {cli_path.name} -> {cli_out}", flush=True)

    if args.headless:
        args.work_dir.mkdir(parents=True, exist_ok=True)
        png = args.work_dir / "diff.png"
        tree = args.work_dir / "tree.json"
        subprocess.run(
            [str(args.binary), "--snap", str(png), "--settle", "--size", "900x640"],
            check=True,
        )
        subprocess.run(
            [str(args.binary), "--tree", str(tree), "--settle"],
            check=True,
        )
        subprocess.run(
            [sys.executable, str(ROOT / "scripts" / "check_smoke.py"), str(png), str(tree)],
            check=True,
        )
        subprocess.run(
            [sys.executable, str(ROOT / "scripts" / "check_shell.py"), str(tree)],
            check=True,
        )
        print("OK: installed package passed headless PNG + element-tree smoke", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
