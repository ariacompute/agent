#!/usr/bin/env python3
"""Build a substantive GitHub release body for a tag (v23 N23-5).

GitHub's "Full Changelog" one-liner tells a user nothing about what shipped.
This script prefers the `releasenotes.md` section written for the tag's version
and falls back to the commit subjects between the previous tag and this one, so
the release body always describes the change (and keeps the compare link as a
footer, not as the entire body).

Usage:
    python3 scripts/release_body.py <tag> [--root <repo>] [--out <path>]
"""

from __future__ import annotations

import argparse
import re
import subprocess
import sys
from pathlib import Path

COMPARE_BASE = "https://github.com/ariacompute/agent/compare"


def sections_from_release_notes(text: str) -> list[str]:
    """Split `releasenotes.md` into `## ...` sections (skipping the `#` title)."""
    parts = re.split(r"(?m)^## ", text)
    return [part.strip() for part in parts[1:]]


def notes_for_version(text: str, version: str) -> str | None:
    needle = re.compile(r"\bv" + re.escape(version) + r"\b")
    for section in sections_from_release_notes(text):
        if needle.search(section):
            return section
    return None


def previous_tag(root: Path, tag: str) -> str | None:
    proc = subprocess.run(
        ["git", "tag", "--sort=-v:refname"],
        cwd=root,
        text=True,
        capture_output=True,
        check=False,
    )
    if proc.returncode != 0:
        return None
    tags = proc.stdout.splitlines()
    if tag in tags:
        idx = tags.index(tag)
        return tags[idx + 1] if idx + 1 < len(tags) else None
    return tags[0] if tags else None


def commits_between(root: Path, previous: str | None, tag: str) -> list[str]:
    rev_range = f"{previous}..{tag}" if previous else tag
    proc = subprocess.run(
        ["git", "log", "--pretty=format:%s", rev_range],
        cwd=root,
        text=True,
        capture_output=True,
        check=False,
    )
    if proc.returncode != 0:
        return []
    return [line.strip() for line in proc.stdout.splitlines() if line.strip()]


def build_body(root: Path, tag: str) -> str:
    version = tag.lstrip("v")
    notes_path = root / "releasenotes.md"
    section = notes_for_version(notes_path.read_text(encoding="utf8"), version) if notes_path.is_file() else None
    previous = previous_tag(root, tag)
    lines = [f"## What's changed in {tag}", ""]
    if section:
        lines.extend(section.splitlines())
    else:
        subjects = commits_between(root, previous, tag)
        if subjects:
            lines.append("Changes in this release:")
            lines.append("")
            lines.extend(f"- {subject}" for subject in subjects)
        else:
            lines.append(f"See the {tag} tag for the changes in this release.")
    lines.append("")
    lines.append("---")
    compare = f"{COMPARE_BASE}/{previous}...{tag}" if previous else f"{COMPARE_BASE}/tags/{tag}"
    lines.append(f"**Full Changelog**: {compare}")
    return "\n".join(lines) + "\n"


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tag", help="release tag, e.g. v1.22.0")
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parents[1])
    parser.add_argument("--out", type=Path, help="write the body to this file instead of stdout")
    args = parser.parse_args()
    body = build_body(args.root, args.tag)
    if args.out:
        args.out.write_text(body, encoding="utf8")
    else:
        sys.stdout.write(body)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
