"""Contract tests for the generated coverage snapshot (v25 N25-5, v27 N27-2, v35 N35-4)."""

from __future__ import annotations

import importlib.util
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "scripts" / "cov_snapshot.py"
DOC = ROOT / "docs" / "coverage.md"

spec = importlib.util.spec_from_file_location("cov_snapshot", SCRIPT)
cov_snapshot = importlib.util.module_from_spec(spec)
spec.loader.exec_module(cov_snapshot)


def two_pass_summary(
    included: int = 1000,
    measured: int = 1000,
    artifacts: int = 0,
    fingerprint: str | None = None,
) -> str:
    """Mirror the two-pass `scripts/coverage.sh` summary fed to cov_snapshot.py."""
    pass_lines = []
    for index, label in enumerate(
        (
            "workspace under coverage (default features)",
            "workspace with the web feature explicitly on (feature-gated lines)",
        ),
        start=1,
    ):
        pass_lines.extend(
            [
                f"==> pass {index}/2: {label}",
                f"lines measured: {measured}/{measured + artifacts} "
                f"({100.0 * measured / (measured + artifacts):.2f}%)",
            ]
        )
        if artifacts:
            pass_lines.append(
                f"closing-delimiter artifacts (this run): {artifacts} (no statement; not counted)"
            )
        pass_lines.extend(
            [
                f"lines included: {included}/{included} (100.00%)",
                "OK: every included line is covered (or explicitly excluded).",
            ]
        )
    fp = fingerprint if fingerprint is not None else cov_snapshot.source_fingerprint()
    pass_lines.append(f"source fingerprint: {fp}")
    return "\n".join(pass_lines)


class CoverageSnapshotTest(unittest.TestCase):
    def test_marked_block_is_present_and_not_a_placeholder(self):
        doc = DOC.read_text(encoding="utf8")
        block = cov_snapshot.extract_block(doc)
        self.assertIn("lines measured:", block)
        self.assertIn("lines included:", block)
        self.assertNotIn("pending:", block)
        self.assertIn("==> pass 1/2:", block)
        self.assertIn("==> pass 2/2:", block)

    def run_script(self, command: str, path: Path, stdin: str) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [sys.executable, str(SCRIPT), command, str(path)],
            input=stdin,
            text=True,
            capture_output=True,
        )

    def test_update_and_check_roundtrip(self):
        summary = two_pass_summary()
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "coverage.md"
            path.write_text("# Gate\n\n" + cov_snapshot.render_block("old numbers") + "\n", encoding="utf8")
            updated = self.run_script("update", path, summary)
            self.assertEqual(updated.returncode, 0, updated.stderr)
            self.assertEqual(cov_snapshot.extract_block(path.read_text(encoding="utf8")), summary)
            good = self.run_script("check", path, summary)
            self.assertEqual(good.returncode, 0, good.stderr)
            stale = self.run_script("check", path, two_pass_summary(included=2000, measured=2000))
            self.assertEqual(stale.returncode, 1)
            self.assertIn("stale coverage snapshot", stale.stderr)

    def test_check_tolerates_toolchain_line_drift(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "coverage.md"
            path.write_text("# Gate\n\n" + cov_snapshot.render_block(two_pass_summary()) + "\n", encoding="utf8")
            drifted = two_pass_summary(included=1050, measured=1050, artifacts=50)
            good = self.run_script("check", path, drifted)
            self.assertEqual(good.returncode, 0, good.stderr)
            stale = self.run_script("check", path, two_pass_summary(included=1300, measured=1300))
            self.assertEqual(stale.returncode, 1)
            self.assertIn("stale coverage snapshot", stale.stderr)

    def test_check_fails_when_source_fingerprint_changes(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "coverage.md"
            path.write_text("# Gate\n\n" + cov_snapshot.render_block(two_pass_summary()) + "\n", encoding="utf8")
            # Same totals, but a `.rs` file changed: the tolerance must NOT
            # absorb a real source edit (v38 N38-5).
            changed = two_pass_summary(fingerprint="deadbeefdeadbeef")
            stale = self.run_script("check", path, changed)
            self.assertEqual(stale.returncode, 1)
            self.assertIn("source fingerprint changed", stale.stderr)
            missing = self.run_script("check", path, two_pass_summary().replace("source fingerprint: ", ""))
            self.assertEqual(missing.returncode, 1)
            self.assertIn("exactly one source fingerprint", missing.stderr)

    def test_committed_snapshot_tracks_current_rust_sources(self):
        block = cov_snapshot.extract_block(DOC.read_text(encoding="utf8"))
        self.assertIn(f"source fingerprint: {cov_snapshot.source_fingerprint()}", block)

    def test_check_fails_closed_on_incomplete_or_red_summary(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "coverage.md"
            path.write_text("# Gate\n\n" + cov_snapshot.render_block(two_pass_summary()) + "\n", encoding="utf8")
            single_pass = "\n".join(two_pass_summary().splitlines()[:5])
            missing_pass = self.run_script("check", path, single_pass)
            self.assertEqual(missing_pass.returncode, 1)
            self.assertIn("two complete passes", missing_pass.stderr)
            red = two_pass_summary().replace("1000/1000 (100.00%)", "999/1000 (99.90%)")
            not_included = self.run_script("check", path, red)
            self.assertEqual(not_included.returncode, 1)
            self.assertIn("not a 100% included-line pass", not_included.stderr)


if __name__ == "__main__":
    unittest.main()
