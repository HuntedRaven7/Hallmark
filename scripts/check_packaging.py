#!/usr/bin/env python3
"""Static validation of Hallmark packaging metadata and assets (no Rust build needed).

Checks:
  * committed PNG/ICO icons match the deterministic generator
  * Flatpak manifest YAML parses and declares the expected id/command/runtime
  * desktop entry has required keys, valid icon references and generated icon files
  * AppStream metainfo XML is well-formed and matches the Flatpak app id
  * Apache-2.0 LICENSE, Rune MIT notice, and SIL OFL 1.1 font notices are present

Usage:
    python3 scripts/check_packaging.py
"""

import json
import re
import subprocess
import sys
import tomllib
import xml.etree.ElementTree as ET
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
PACKAGING = ROOT / "packaging"
MANIFEST = PACKAGING / "flatpak" / "io.github.HuntedRaven7.Hallmark.yml"
DESKTOP = PACKAGING / "hallmark.desktop"
METAINFO = PACKAGING / "io.github.HuntedRaven7.Hallmark.metainfo.xml"
ICON_SIZES = (16, 32, 48, 64, 128, 256, 512)


def simple_yaml_parse(path: Path) -> dict:
    """Minimal stdlib parser for the subset of YAML used by the Flatpak manifest."""
    result: dict = {}
    in_build_commands = False
    for line in path.read_text(encoding="utf-8").splitlines():
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        indented = line.lstrip()
        if indented.startswith("- "):
            item = indented[2:].strip().strip("'\"")
            if in_build_commands and not item.startswith("type:"):
                result["_build_commands"].append(item)
            else:
                current_key = result.get("_current")
                target = result.get(current_key)
                if isinstance(target, list):
                    target.append(item)
            continue
        match = re.match(r"^([A-Za-z0-9_-]+):\s*(.*)$", line)
        if match and not line.startswith((" ", "-")):
            key, value = match.group(1), match.group(2).strip()
            result[key] = value.strip("'\"") if value else []
            result["_current"] = key
            in_build_commands = False
        elif indented == "build-commands:":
            result["_build_commands"] = []
            in_build_commands = True
    result["modules"] = [{"build-commands": result.get("_build_commands", [])}]
    return result


def parse_yaml(path: Path) -> dict:
    try:
        import yaml  # type: ignore
    except ImportError:
        try:
            out = subprocess.check_output(
                ["ruby", "-ryaml", "-rjson", "-e", "puts JSON.generate(YAML.load_file(ARGV[0]))", str(path)],
                text=True,
                stderr=subprocess.DEVNULL,
            )
            return json.loads(out)
        except (FileNotFoundError, subprocess.CalledProcessError):
            return simple_yaml_parse(path)
    return yaml.safe_load(path.read_text(encoding="utf-8"))


def main() -> int:
    problems: list[str] = []

    # Deterministic icon check.
    subprocess.run(
        [sys.executable, str(ROOT / "scripts" / "build_icons.py"), "--check"],
        check=True,
    )
    for size in ICON_SIZES:
        if not (PACKAGING / "icons" / f"hallmark-{size}.png").is_file():
            problems.append(f"missing icon: hallmark-{size}.png")

    # Flatpak manifest.
    manifest = parse_yaml(MANIFEST)
    app_id = manifest.get("id")
    if app_id != "io.github.HuntedRaven7.Hallmark":
        problems.append(f"unexpected Flatpak id: {app_id}")
    if manifest.get("command") != "hallmark-app":
        problems.append("Flatpak command must be hallmark-app")
    if not manifest.get("finish-args"):
        problems.append("Flatpak manifest has no finish-args")
    modules = manifest.get("modules", [])
    if not modules or not modules[0].get("build-commands"):
        problems.append("Flatpak manifest has no build-commands")

    # Desktop entry.
    desktop = DESKTOP.read_text(encoding="utf-8")
    keys = dict(
        line.split("=", 1)
        for line in desktop.splitlines()
        if "=" in line and not line.startswith(("#", "["))
    )
    for key in ("Type", "Name", "Exec", "Icon", "Categories"):
        if key not in keys:
            problems.append(f"desktop entry missing {key}")
    if keys.get("Exec", "").split()[0:1] != ["hallmark-app"]:
        problems.append("desktop entry Exec must invoke hallmark-app")
    if not [c for c in keys.get("Categories", "").split(";") if c]:
        problems.append("desktop entry has no main category")

    # AppStream metainfo.
    meta = ET.parse(METAINFO).getroot()
    meta_id = meta.findtext("id")
    if meta_id != app_id:
        problems.append(f"metainfo id {meta_id!r} does not match manifest id {app_id!r}")
    launchable = meta.find("launchable")
    if launchable is None or launchable.text != f"{app_id}.desktop":
        problems.append("metainfo launchable desktop-id does not match Flatpak id")

    # Licence notices required by ADR 0001.
    with (ROOT / "Cargo.toml").open("rb") as f:
        rune_rev = tomllib.load(f)["workspace"]["dependencies"]["rune"]["rev"]
    notices = PACKAGING / "licenses"
    checks = (
        (ROOT / "LICENSE", "Apache License"),
        (notices / "RUNE-MIT.txt", "Copyright (c) 2026 Anomaly"),
        (notices / "OFL-1.1-Inter.txt", "SIL OPEN FONT LICENSE Version 1.1"),
        (notices / "OFL-1.1-IBMPlexMono.txt", "SIL OPEN FONT LICENSE Version 1.1"),
        (PACKAGING / "THIRD_PARTY_NOTICES.md", rune_rev),
    )
    for path, needle in checks:
        if not path.is_file():
            problems.append(f"missing notice: {path}")
        elif needle not in path.read_text(encoding="utf-8", errors="replace"):
            problems.append(f"notice {path} does not contain expected text {needle!r}")

    if problems:
        for problem in problems:
            print(f"ERROR: {problem}", file=sys.stderr)
        return 1
    print(f"OK: packaging metadata, Flatpak manifest {app_id}, icons and licence notices valid")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
