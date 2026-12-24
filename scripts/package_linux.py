#!/usr/bin/env python3
"""Build Hallmark's .deb and AppImage (plus AppDir) from prebuilt Rust binaries.

Usage:
    python3 scripts/package_linux.py --bin-dir target/release --out-dir dist \
        [--version v0.0.1] [--appimagetool /path/to/appimagetool-x86_64.AppImage]

Licenses (Apache-2.0, Rune MIT, bundled fonts SIL OFL 1.1), the desktop entry
and generated icons are staged into every Linux package. File mtimes are pinned
to SOURCE_DATE_EPOCH for reproducible output.
"""

import argparse
import os
import shutil
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import packaging_common as common  # noqa: E402


DEBIAN_COPYRIGHT = """Format: https://www.debian.org/doc/packaging-manuals/copyright-format/1.0/
Upstream-Name: hallmark
Source: https://github.com/HuntedRaven7/Hallmark

Files: *
Copyright: 2026 Hallmark contributors
License: Apache-2.0
 Licensed under the Apache License, Version 2.0 (the "License");
 you may not use this file except in compliance with the License.
 You may obtain a copy of the License at
 .
 https://www.apache.org/licenses/LICENSE-2.0
 .
 On Debian systems, the complete text of the Apache License 2.0 can be
 found in /usr/share/common-licenses/Apache-2.0.

Files: usr/share/doc/hallmark/licenses/RUNE-MIT.txt
Copyright: 2026 Anomaly
License: MIT
 Permission is hereby granted, free of charge, to any person obtaining a copy
 of this software and associated documentation files (the "Software"), to deal
 in the Software without restriction, including without limitation the rights
 to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
 copies of the Software, and to permit persons to whom the Software is
 furnished to do so, subject to the following conditions:
 .
 The above copyright notice and this permission notice shall be included in all
 copies or substantial portions of the Software.
 .
 THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
 IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
 FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT.

Files: usr/share/doc/hallmark/licenses/OFL-1.1-*.txt
Copyright: 2016 The Inter Project Authors; 2017 IBM Corp. with Reserved Font Name "Plex"
License: OFL-1.1
 This Font Software is licensed under the SIL Open Font License, Version 1.1.
 This license is copied in the files usr/share/doc/hallmark/licenses/OFL-1.1-*.txt
 and is also available with a FAQ at https://openfontlicense.org
"""

APPRUN = """#!/bin/sh
# Hallmark AppImage entry point.
HERE="$(dirname "$(readlink -f "$0")")"
export LD_LIBRARY_PATH="$HERE/usr/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
export XDG_DATA_DIRS="$HERE/usr/share${XDG_DATA_DIRS:+:$XDG_DATA_DIRS}"
exec "$HERE/usr/bin/hallmark-app" "$@"
"""


APP_ID = "io.github.HuntedRaven7.Hallmark"


def stage_icons(share_icons: Path, usr: Path, ts: int) -> None:
    icons = common.ROOT / "packaging" / "icons"
    for size in common.ICON_SIZES:
        common.copy_file(
            icons / f"hallmark-{size}.png",
            share_icons / f"{size}x{size}/apps/{APP_ID}.png",
            ts,
        )
    common.stage_symbolic_icons(usr / "share" / "hallmark" / "icons" / "symbolic", ts)


def build_deb(root: Path, out: Path, version: str, arch: str, ts: int) -> Path:
    deb = root / "deb"
    usr = deb / "usr"
    common.copy_file(root / "bin" / common.BINARY_APP, usr / "bin" / common.BINARY_APP, ts)
    common.copy_file(root / "bin" / common.BINARY_CLI, usr / "bin" / common.BINARY_CLI, ts)
    common.copy_file(common.ROOT / "packaging" / "hallmark.desktop", usr / "share" / "applications" / "hallmark.desktop", ts)
    stage_icons(usr / "share" / "icons" / "hicolor", usr, ts)
    doc = usr / "share" / "doc" / "hallmark"
    common.stage_licenses(doc, ts)
    common.write_text(doc / "copyright", DEBIAN_COPYRIGHT, ts)

    installed_size = sum(p.stat().st_size for p in deb.rglob("*") if p.is_file()) // 1024
    control = f"""Package: hallmark
Version: {version}
Section: devel
Priority: optional
Architecture: {arch}
Installed-Size: {installed_size}
Depends: libxkbcommon0, libwayland-client0, libxkbcommon-x11-0, mesa-vulkan-drivers
Maintainer: Hallmark contributors <hallmark@users.noreply.github.com>
Homepage: https://github.com/HuntedRaven7/Hallmark
Description: Git and forge client centred on reviewing changes
 Hallmark is a desktop Git and forge client built around reviewing your own
 changes before you push, pull requests on GitHub/GitLab/Forgejo/Gitea, and
 work produced by coding agents. Built with the Rune UI framework.
"""
    common.write_text(deb / "DEBIAN" / "control", control, ts)
    common.normalize_tree(deb, ts)

    deb_path = out / f"hallmark_{version}_{arch}.deb"
    common.run(["dpkg-deb", "--build", "--root-owner-group", str(deb), str(deb_path)])
    return deb_path


def stage_appdir(root: Path, version: str, ts: int) -> Path:
    appdir = root / "AppDir"
    usr = appdir / "usr"
    common.copy_file(root / "bin" / common.BINARY_APP, usr / "bin" / common.BINARY_APP, ts)
    common.copy_file(root / "bin" / common.BINARY_CLI, usr / "bin" / common.BINARY_CLI, ts)
    common.copy_file(common.ROOT / "packaging" / "hallmark.desktop", appdir / "hallmark.desktop", ts)
    common.copy_file(common.ROOT / "packaging" / "hallmark.desktop", usr / "share" / "applications" / "hallmark.desktop", ts)
    stage_icons(usr / "share" / "icons" / "hicolor", usr, ts)
    icon256 = common.ROOT / "packaging" / "icons" / "hallmark-256.png"
    common.copy_file(icon256, appdir / f"{APP_ID}.png", ts)
    common.copy_file(icon256, appdir / ".DirIcon", ts)
    doc = usr / "share" / "doc" / "hallmark"
    common.stage_licenses(doc, ts)
    common.write_text(doc / "copyright", DEBIAN_COPYRIGHT, ts)
    common.write_text(appdir / "AppRun", APPRUN, ts, mode=0o755)
    common.normalize_tree(appdir, ts)
    return appdir


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--bin-dir", type=Path, required=True)
    parser.add_argument("--out-dir", type=Path, required=True)
    parser.add_argument("--version", default=common.workspace_version())
    parser.add_argument("--arch", default="amd64", choices=("amd64", "arm64"))
    parser.add_argument("--appimagetool", type=Path, help="appimagetool AppImage binary")
    args = parser.parse_args()

    version = common.clean_version(args.version)
    ts = common.epoch()
    args.out_dir.mkdir(parents=True, exist_ok=True)
    work = args.out_dir / "_linux-build"
    if work.exists():
        shutil.rmtree(work)
    work.mkdir(parents=True)

    for name in (common.BINARY_APP, common.BINARY_CLI):
        src = args.bin_dir / name
        if not src.is_file():
            raise SystemExit(f"ERROR: missing binary {src}")
        common.copy_file(src, work / "bin" / name, ts)

    artifacts: list[Path] = [build_deb(work, args.out_dir, version, args.arch, ts)]
    appdir = stage_appdir(work, version, ts)
    if args.appimagetool:
        appimage_arch = "x86_64" if args.arch == "amd64" else "aarch64"
        # appimagetool passes `-mkfs-time` to mksquashfs; newer mksquashfs rejects
        # combining that with SOURCE_DATE_EPOCH. Instead, AppDir mtimes are
        # normalised to `ts` (which appimagetool uses as the squashfs timestamp),
        # producing byte-identical AppImages across runs.
        env = {k: v for k, v in os.environ.items() if k != "SOURCE_DATE_EPOCH"}
        env["ARCH"] = appimage_arch
        out_appimage = args.out_dir / f"Hallmark-{version}-{appimage_arch}.AppImage"
        common.run(
            [
                str(args.appimagetool),
                "--appimage-extract-and-run",
                "--no-appstream",
                str(appdir),
                str(out_appimage),
            ],
            env=env,
        )
        artifacts.append(out_appimage)
    else:
        print("AppImage: appimagetool not supplied; AppDir staged at", appdir)

    for path in artifacts:
        print(f"Created {path}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
