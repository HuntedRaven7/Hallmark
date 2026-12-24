#!/usr/bin/env python3
"""Static validation of Hallmark packaging metadata and assets (no Rust build needed).

Checks:
  * committed PNG/ICO/ICNS icons match the deterministic generator
  * original symbolic SVGs are recolorable (currentColor), sharp and token-bound
  * Flatpak manifest YAML parses and declares the expected id/command/runtime
  * desktop entry has required keys, valid icon references and generated icon files
  * AppStream metainfo XML is well-formed and matches the Flatpak app id
  * Apache-2.0 LICENSE, Rune MIT notice, and SIL OFL 1.1 font notices are present
  * third-party notices document original Apache-2.0 icons and CC-BY-SA obligations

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
SYMBOLIC = PACKAGING / "icons" / "symbolic"
HEX_COLOR = re.compile(r"#[0-9a-fA-F]{3,8}\b")


def theme_token_fields() -> set[str]:
    """Read the exact ThemeTokens field names from theme.rs (no Rust build needed)."""
    source = (ROOT / "crates" / "hallmark-app" / "src" / "theme.rs").read_text(encoding="utf-8")
    start = source.index("theme_tokens![")
    end = source.index("];", start)
    return set(
        re.findall(
            r"^\s*\((\w+),\s*(?:ThemeColor|f32|FontStack)(?:,\s*[A-Za-z0-9_]+)?\)",
            source[start:end],
            re.MULTILINE,
        )
    )


def check_symbolic_icons(problems: list[str]) -> int:
    subprocess.run(
        [sys.executable, str(ROOT / "scripts" / "build_symbolic_icons.py"), "--check"],
        check=True,
    )
    fields = theme_token_fields()
    manifest = json.loads((SYMBOLIC / "manifest.json").read_text(encoding="utf-8"))
    if manifest.get("license") != "Apache-2.0" or manifest.get("recolor") != "currentColor":
        problems.append("symbolic manifest must declare Apache-2.0 and currentColor recoloring")
    if manifest.get("view_box") != "0 0 16 16":
        problems.append("symbolic manifest must declare a 0 0 16 16 viewBox")
    entries = manifest.get("icons", [])
    if len(entries) < 40:
        problems.append(f"symbolic icon set is unexpectedly small ({len(entries)} icons)")
    seen: set[str] = set()
    for entry in entries:
        name = entry["name"]
        seen.add(name)
        path = SYMBOLIC / entry["file"]
        if entry["file"] != f"{name}.svg":
            problems.append(f"symbolic file name mismatch for {name}: {entry['file']}")
        if entry["token"] not in fields:
            problems.append(f"symbolic icon {name} references unknown ThemeTokens field {entry['token']!r}")
        try:
            root = ET.parse(path).getroot()
        except (ET.ParseError, OSError) as err:
            problems.append(f"invalid symbolic SVG {path.name}: {err}")
            continue
        if root.attrib.get("viewBox") != "0 0 16 16":
            problems.append(f"symbolic SVG {path.name} must use viewBox='0 0 16 16'")
        if root.attrib.get("stroke") != "currentColor":
            problems.append(f"symbolic SVG {path.name} must stroke currentColor")
        try:
            stroke_width = float(root.attrib.get("stroke-width", "0"))
        except ValueError:
            stroke_width = 0.0
        if stroke_width < 1.25:
            problems.append(f"symbolic SVG {path.name} has a hairline stroke-width")
        text = path.read_text(encoding="utf-8")
        if HEX_COLOR.search(text):
            problems.append(f"symbolic SVG {path.name} contains a hardcoded color")
        if "SPDX-License-Identifier: Apache-2.0" not in text:
            problems.append(f"symbolic SVG {path.name} is missing the Apache-2.0 SPDX header")
        for elem in root.iter():
            tag = elem.tag.rsplit("}", 1)[-1]
            if tag == "image":
                problems.append(f"symbolic SVG {path.name} embeds a raster image")
            if "href" in elem.attrib and not elem.attrib["href"].startswith("#"):
                problems.append(f"symbolic SVG {path.name} has an external reference")
            width = elem.attrib.get("stroke-width")
            if width is not None:
                try:
                    if float(width) < 1.25:
                        problems.append(f"symbolic SVG {path.name} has a hairline element stroke")
                except ValueError:
                    problems.append(f"symbolic SVG {path.name} has an invalid stroke-width")
    for path in sorted(SYMBOLIC.glob("*.svg")):
        if path.stem not in seen:
            problems.append(f"symbolic SVG {path.name} is missing from manifest.json")
    return len(entries)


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

    # Deterministic app icon check (PNG, ICO, ICNS and SVG parity).
    subprocess.run(
        [sys.executable, str(ROOT / "scripts" / "build_icons.py"), "--check"],
        check=True,
    )
    for size in ICON_SIZES:
        if not (PACKAGING / "icons" / f"hallmark-{size}.png").is_file():
            problems.append(f"missing icon: hallmark-{size}.png")
    for name in ("hallmark.ico", "hallmark.icns", "hallmark.svg"):
        if not (PACKAGING / "icons" / name).is_file():
            problems.append(f"missing icon: {name}")
    app_svg = (PACKAGING / "icons" / "hallmark.svg").read_text(encoding="utf-8")
    for color in ("#2c001e", "#5e2750", "#e95420", "#fafafa"):
        if color not in app_svg.lower():
            problems.append(f"hallmark.svg does not match the refreshed ADR 0007 palette ({color})")

    icon_count = check_symbolic_icons(problems)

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
    if keys.get("Icon") != app_id:
        problems.append(f"desktop entry Icon {keys.get('Icon')!r} does not match app id {app_id!r}")
    if keys.get("StartupWMClass") != "Hallmark":
        problems.append("desktop entry StartupWMClass must match the Hallmark window class")

    # AppStream metainfo.
    meta = ET.parse(METAINFO).getroot()
    meta_id = meta.findtext("id")
    if meta_id != app_id:
        problems.append(f"metainfo id {meta_id!r} does not match manifest id {app_id!r}")
    icon = meta.find("icon")
    if icon is None or icon.attrib.get("type") != "stock" or icon.text != app_id:
        problems.append("metainfo stock icon does not match the desktop entry icon")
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

    # ADR 0007 / #141 licensing boundary for icons.
    notices_text = (PACKAGING / "THIRD_PARTY_NOTICES.md").read_text(encoding="utf-8")
    for needle in (
        "original Apache-2.0 works",
        "Yaru",
        "No verbatim CC-BY-SA 4.0 Yaru SVGs",
        "CC-BY-SA 4.0",
        "ShareAlike",
    ):
        if needle not in notices_text:
            problems.append(f"THIRD_PARTY_NOTICES.md must document {needle!r}")

    if problems:
        for problem in problems:
            print(f"ERROR: {problem}", file=sys.stderr)
        return 1
    print(
        f"OK: packaging metadata, Flatpak manifest {app_id}, "
        f"PNG/ICO/ICNS + {icon_count} symbolic icons and licence notices valid"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
