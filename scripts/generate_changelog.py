#!/usr/bin/env python3
"""Generate a deterministic Conventional Commits changelog for a release tag.

Usage:
    python3 scripts/generate_changelog.py --tag v0.0.1 --out dist/CHANGELOG.md
    python3 scripts/generate_changelog.py --tag v0.1.0 --from v0.0.1 --out CHANGELOG.md
"""

import argparse
import datetime
import os
import re
import subprocess
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

GROUPS = (
    ("Breaking Changes", ()),
    ("Added", ("feat",)),
    ("Fixed", ("fix",)),
    ("Changed", ("perf", "refactor", "style")),
    ("Documentation", ("docs",)),
    ("Build and CI", ("build", "ci")),
    ("Other Changes", ("test", "chore", "revert", "deps")),
)

CONVENTIONAL = re.compile(r"^(?P<type>[a-z]+)(?:\((?P<scope>[^)]+)\))?(?P<bang>!)?:\s+(?P<subject>.+)$")


def git(*args: str, quiet: bool = False) -> str:
    return subprocess.check_output(
        ["git", "-C", str(ROOT), *args],
        text=True,
        stderr=subprocess.DEVNULL if quiet else None,
    ).strip()


def previous_tag(tag: str | None) -> str | None:
    target = f"{tag}^{{}}" if tag else "HEAD"
    try:
        if tag:
            return git("describe", "--tags", "--abbrev=0", "--exclude", tag, target)
        return git("describe", "--tags", "--abbrev=0", target)
    except subprocess.CalledProcessError:
        return None


def exists(rev: str) -> bool:
    try:
        git("rev-parse", "--verify", f"{rev}^{{commit}}", quiet=True)
        return True
    except subprocess.CalledProcessError:
        return False


def commits(since: str | None, until: str | None) -> list[tuple[str, str, str]]:
    end = until if until and exists(until) else "HEAD"
    start = since if since and exists(since) else None
    rev = f"{start}..{end}" if start else end
    raw = git("log", "--format=%h%x1f%s%x1f%b%x1e", rev)
    result = []
    for record in raw.split("\x1e"):
        record = record.strip("\n")
        if not record:
            continue
        parts = record.split("\x1f", 2)
        if len(parts) == 3:
            result.append((parts[0], parts[1], parts[2]))
    return result


def release_date(until: str | None) -> str:
    epoch = os.environ.get("SOURCE_DATE_EPOCH")
    if epoch:
        return datetime.datetime.fromtimestamp(int(epoch), datetime.timezone.utc).date().isoformat()
    rev = until if until and exists(until) else "HEAD"
    return git("log", "-1", "--format=%cs", rev)


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--tag", help="release tag (e.g. v0.1.0); defaults to Cargo.toml version")
    parser.add_argument("--from", dest="since", help="previous tag; auto-detected when omitted")
    parser.add_argument("--all", action="store_true", help="include all history (no previous tag)")
    parser.add_argument("--out", type=Path, help="write changelog to this file")
    args = parser.parse_args()

    tag = args.tag
    if not tag:
        import tomllib
        with (ROOT / "Cargo.toml").open("rb") as f:
            tag = "v" + tomllib.load(f)["workspace"]["package"]["version"]

    since = None if args.all else (args.since or previous_tag(tag))
    entries: dict[str, list[str]] = {name: [] for name, _ in GROUPS}
    for short_sha, subject, body in commits(since, tag):
        match = CONVENTIONAL.match(subject)
        entry = f"- {subject} (`{short_sha}`)"
        if match and match.group("bang"):
            entries["Breaking Changes"].append(entry)
        elif "BREAKING CHANGE:" in body:
            entries["Breaking Changes"].append(entry)
        elif match and match.group("type") in {t for _, types in GROUPS for t in types}:
            for name, types in GROUPS:
                if match.group("type") in types:
                    entries[name].append(entry)
                    break
        else:
            entries["Other Changes"].append(entry)

    lines = [f"## {tag} ({release_date(tag)})", ""]
    if since:
        lines.append(f"Changes since `{since}`:")
    else:
        lines.append("Initial release notes:")
    lines.append("")
    if not any(entries.values()):
        lines.append("- No Conventional Commits in this range.")
    for name, _ in GROUPS:
        if entries[name]:
            lines.extend([f"### {name}", "", *entries[name], ""])
    text = "\n".join(lines).rstrip() + "\n"
    if args.out:
        args.out.parent.mkdir(parents=True, exist_ok=True)
        args.out.write_text(text, encoding="utf-8")
    else:
        print(text, end="")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
