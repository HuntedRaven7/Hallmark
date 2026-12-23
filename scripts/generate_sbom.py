#!/usr/bin/env python3
"""Generate a deterministic CycloneDX 1.5 SBOM from Cargo.lock.

No external tools are required; all content comes from the checked-in Cargo.lock,
Cargo.toml and SOURCE_DATE_EPOCH so repeated builds on any OS produce the same JSON.

Usage:
    python3 scripts/generate_sbom.py --out dist/Hallmark-sbom.json [--version v0.0.1]
"""

import argparse
import datetime
import json
import os
import subprocess
import tomllib
import uuid
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


def epoch() -> int:
    value = os.environ.get("SOURCE_DATE_EPOCH")
    if value:
        return int(value)
    return int(
        subprocess.check_output(
            ["git", "-C", str(ROOT), "log", "-1", "--format=%ct"], text=True
        ).strip()
    )


def purl(name: str, version: str, source: str = "") -> str:
    base = f"pkg:cargo/{name}@{version}"
    if source.startswith("git+"):
        _, _, commit = source.partition("#")
        url = source[4:].split("?", 1)[0].removesuffix(".git")
        return f"{base}?vcs_url=git+{url}@{commit}"
    return base


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--version", default="")
    args = parser.parse_args()

    with (ROOT / "Cargo.toml").open("rb") as f:
        manifest = tomllib.load(f)
    with (ROOT / "Cargo.lock").open("rb") as f:
        lock = tomllib.load(f)

    version = (args.version or manifest["workspace"]["package"]["version"]).lstrip("v")
    ts = epoch()
    timestamp = datetime.datetime.fromtimestamp(ts, datetime.timezone.utc).isoformat().replace("+00:00", "Z")

    workspace_names = {p["name"] for p in lock["package"] if "source" not in p}
    components = []
    for pkg in sorted(lock["package"], key=lambda p: (p["name"], p["version"])):
        if pkg["name"] in workspace_names:
            continue
        entry = {
            "bom-ref": purl(pkg["name"], pkg["version"], pkg.get("source", "")),
            "type": "library",
            "name": pkg["name"],
            "version": pkg["version"],
            "purl": purl(pkg["name"], pkg["version"], pkg.get("source", "")),
        }
        if pkg.get("checksum"):
            entry["hashes"] = [{"alg": "SHA-256", "content": pkg["checksum"]}]
        if pkg.get("source", "").startswith("git+"):
            entry["properties"] = [{"name": "hallmark:source", "value": pkg["source"]}]
        components.append(entry)

    known = {purl(p["name"], p["version"], p.get("source", "")): p for p in lock["package"]}
    by_name_version: dict[tuple[str, str], list[str]] = {}
    by_name: dict[str, list[str]] = {}
    for ref, pkg in known.items():
        by_name_version.setdefault((pkg["name"], pkg["version"]), []).append(ref)
        by_name.setdefault(pkg["name"], []).append(ref)

    dependencies = []
    for ref, pkg in sorted(known.items()):
        if pkg["name"] in workspace_names:
            continue
        deps = []
        for dep in pkg.get("dependencies", []):
            parts = dep.split()
            if len(parts) >= 2:
                deps.extend(by_name_version.get((parts[0], parts[1]), []))
            elif parts and len(by_name.get(parts[0], [])) == 1:
                deps.extend(by_name[parts[0]])
        if deps:
            dependencies.append({"ref": ref, "dependsOn": sorted(set(deps))})

    bom = {
        "bomFormat": "CycloneDX",
        "specVersion": "1.5",
        "serialNumber": "urn:uuid:" + str(uuid.uuid5(uuid.NAMESPACE_URL, f"hallmark/{version}/{ts}")),
        "version": 1,
        "metadata": {
            "timestamp": timestamp,
            "tools": [{"vendor": "Hallmark", "name": "scripts/generate_sbom.py"}],
            "component": {
                "bom-ref": f"pkg:generic/Hallmark@{version}",
                "type": "application",
                "name": "Hallmark",
                "version": version,
                "purl": f"pkg:generic/Hallmark@{version}",
                "licenses": [{"license": {"id": "Apache-2.0"}}],
                "properties": [
                    {"name": "hallmark:rune_rev", "value": "c62320682976b6886bfdcc3145913c95ab4bb96e"},
                    {"name": "hallmark:bundled_font_license", "value": "OFL-1.1"},
                ],
            },
        },
        "components": components,
        "dependencies": dependencies,
    }
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(json.dumps(bom, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    print(f"Created {args.out} ({len(components)} components)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
