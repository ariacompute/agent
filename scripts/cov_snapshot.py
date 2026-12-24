#!/usr/bin/env python3
"""Keep docs/coverage.md's measured snapshot in sync with scripts/coverage.sh.

`scripts/coverage.sh --snapshot` writes the two-pass summary into the marked
block; `scripts/coverage.sh --check-snapshot` (also run by CI) fails when the
committed block no longer matches the current tree, so refreshing the numbers
never depends on remembering to edit a document (v25 N25-5, v27 N27-2).

Usage:
    python3 scripts/cov_snapshot.py update docs/coverage.md < summary.txt
    python3 scripts/cov_snapshot.py check  docs/coverage.md < summary.txt
"""

from __future__ import annotations

import sys
from pathlib import Path

START = "<!-- coverage-snapshot:start -->"
END = "<!-- coverage-snapshot:end -->"


def extract_block(doc: str) -> str:
    """Return the summary text inside the marked fenced block."""
    if START not in doc or END not in doc:
        raise ValueError("docs/coverage.md is missing the coverage-snapshot markers")
    start = doc.index(START) + len(START)
    end = doc.index(END, start)
    body = doc[start:end].strip()
    fence = "```text\n"
    if body.startswith(fence) and body.endswith("```"):
        return body[len(fence) : -3].strip()
    return body


def render_block(summary: str) -> str:
    return f"{START}\n```text\n{summary.strip()}\n```\n{END}"


def replace_block(doc: str, summary: str) -> str:
    if START not in doc or END not in doc:
        raise ValueError("docs/coverage.md is missing the coverage-snapshot markers")
    start = doc.index(START)
    end = doc.index(END, start) + len(END)
    return doc[:start] + render_block(summary) + doc[end:]


def main() -> int:
    if len(sys.argv) != 3 or sys.argv[1] not in ("update", "check"):
        print(__doc__.strip(), file=sys.stderr)
        return 2
    command, path = sys.argv[1], Path(sys.argv[2])
    doc = path.read_text(encoding="utf8")
    summary = sys.stdin.read().strip()
    try:
        current = extract_block(doc)
    except ValueError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1
    if command == "update":
        updated = replace_block(doc, summary)
        if not updated.endswith("\n"):
            updated += "\n"
        path.write_text(updated, encoding="utf8")
        return 0
    if current != summary:
        print(
            f"error: {path} has a stale coverage snapshot.\n"
            "       Run `just cov-snapshot` (./scripts/coverage.sh --snapshot) to refresh it.",
            file=sys.stderr,
        )
        return 1
    print("coverage snapshot is up to date.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
