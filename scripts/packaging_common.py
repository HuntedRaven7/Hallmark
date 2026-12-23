#!/usr/bin/env python3
"""Shared deterministic helpers for Hallmark packaging scripts."""

import hashlib
import os
import shutil
import subprocess
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
APP_ID = "io.github.HuntedRaven7.Hallmark"
APP_NAME = "Hallmark"
BINARY_APP = "hallmark-app"
BINARY_CLI = "hallmark"
ICON_SIZES = (16, 32, 48, 64, 128, 256, 512)


def workspace_version() -> str:
    with (ROOT / "Cargo.toml").open("rb") as f:
        manifest = tomllib.load(f)
    return manifest["workspace"]["package"]["version"]


def clean_version(version: str) -> str:
    return version[1:] if version.startswith("v") else version


def epoch() -> int:
    value = os.environ.get("SOURCE_DATE_EPOCH")
    if value:
        return int(value)
    try:
        return int(
            subprocess.check_output(
                ["git", "-C", str(ROOT), "log", "-1", "--format=%ct"],
                text=True,
            ).strip()
        )
    except (subprocess.CalledProcessError, ValueError):
        return 0


def run(cmd: list[str], cwd: Path | None = None, env: dict[str, str] | None = None) -> None:
    print("+ " + " ".join(cmd), flush=True)
    subprocess.run(cmd, cwd=cwd, env=env, check=True)


def run_quiet(
    cmd: list[str],
    label: str,
    cwd: Path | None = None,
    env: dict[str, str] | None = None,
) -> None:
    """Run a command without echoing arguments that may contain credentials."""
    print(f"+ {label} (credentials hidden)", flush=True)
    try:
        subprocess.run(cmd, cwd=cwd, env=env, check=True)
    except subprocess.CalledProcessError as exc:
        raise SystemExit(f"ERROR: {label} failed with exit code {exc.returncode}") from None


def copy_file(src: Path, dst: Path, ts: int) -> None:
    dst.parent.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(src, dst)
    os.chmod(dst, 0o755 if src.stat().st_mode & 0o111 else 0o644)
    os.utime(dst, (ts, ts))


def write_text(path: Path, text: str, ts: int, mode: int = 0o644) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text, encoding="utf-8")
    os.chmod(path, mode)
    os.utime(path, (ts, ts))


def normalize_tree(root: Path, ts: int) -> None:
    """Give every file/directory in `root` a fixed mtime for reproducible archives."""
    paths = sorted(root.rglob("*"), key=lambda p: len(p.parts), reverse=True)
    for path in paths:
        os.utime(path, (ts, ts))


def stage_licenses(dest: Path, ts: int) -> None:
    """Copy Hallmark, Rune MIT and bundled-font OFL notices into `dest`."""
    copy_file(ROOT / "LICENSE", dest / "LICENSE", ts)
    copy_file(ROOT / "packaging" / "THIRD_PARTY_NOTICES.md", dest / "THIRD_PARTY_NOTICES.md", ts)
    for src in sorted((ROOT / "packaging" / "licenses").iterdir()):
        if src.is_file():
            copy_file(src, dest / "licenses" / src.name, ts)


def stage_symbolic_icons(dest: Path, ts: int) -> None:
    """Copy the original Apache-2.0 symbolic icon set into `dest`."""
    src = ROOT / "packaging" / "icons" / "symbolic"
    for asset in sorted(src.iterdir()):
        if asset.is_file():
            copy_file(asset, dest / asset.name, ts)


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def write_sha256sums(paths: list[Path], out: Path, base: Path, ts: int) -> None:
    lines = [
        f"{sha256_file(path)}  {path.relative_to(base).as_posix()}"
        for path in sorted(paths)
        if path.is_file()
    ]
    write_text(out, "\n".join(lines) + "\n", ts)
