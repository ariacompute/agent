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

import re
import sys
from pathlib import Path

START = "<!-- coverage-snapshot:start -->"
END = "<!-- coverage-snapshot:end -->"
INCLUDED = re.compile(r"lines included: (\d+)/(\d+) \(([\d.]+)%\)")
# Relative tolerance for compiler / cargo-llvm-cov drift in the included-line
# total (v35 N35-4). The exact `lines measured` and `closing-delimiter
# artifacts` counts move with the codegen of the toolchain even when coverage
# itself is still 100%, so they are not part of the contract; a stale snapshot
# after real code changes is still caught by the total-line tolerance.
TOTAL_TOLERANCE_RATIO = 0.02
TOTAL_TOLERANCE_MIN = 100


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


def contract(summary: str) -> tuple[list[str], list[int]]:
    """Extract the toolchain-independent coverage contract from a two-pass summary.

    Returns (canonical_lines, included_totals). Fails closed when either pass is
    missing or does not report 100% inclusion, so a truncated or red run can
    never satisfy `--check-snapshot`.
    """
    lines = [line.strip() for line in summary.splitlines() if line.strip()]
    canonical: list[str] = []
    totals: list[int] = []
    for line in lines:
        if line.startswith("==> pass "):
            canonical.append(line)
        elif line.startswith("lines included: "):
            match = INCLUDED.fullmatch(line)
            if not match or match.group(1) != match.group(2) or match.group(3) != "100.00":
                raise ValueError(f"not a 100% included-line pass: {line}")
            canonical.append("lines included: 100.00%")
            totals.append(int(match.group(1)))
        elif line.startswith("OK: "):
            canonical.append(line)
    if len([line for line in canonical if line.startswith("==> pass ")]) != 2 or len(totals) != 2:
        raise ValueError("coverage snapshot must contain two complete passes")
    return canonical, totals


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
    try:
        current_contract, current_totals = contract(current)
        summary_contract, summary_totals = contract(summary)
    except ValueError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1
    if current_contract != summary_contract:
        print(
            f"error: {path} has a stale coverage snapshot.\n"
            "       Run `just cov-snapshot` (./scripts/coverage.sh --snapshot) to refresh it.",
            file=sys.stderr,
        )
        return 1
    for pass_index, (committed, measured) in enumerate(
        zip(current_totals, summary_totals), start=1
    ):
        tolerance = max(TOTAL_TOLERANCE_MIN, int(measured * TOTAL_TOLERANCE_RATIO))
        if abs(committed - measured) > tolerance:
            print(
                f"error: {path} has a stale coverage snapshot (pass {pass_index}: "
                f"committed {committed} included lines vs measured {measured}, "
                f"tolerance {tolerance}).\n"
                "       Run `just cov-snapshot` (./scripts/coverage.sh --snapshot) to refresh it.",
                file=sys.stderr,
            )
            return 1
    print("coverage snapshot is up to date.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
