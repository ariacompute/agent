"""Contract tests for the generated coverage snapshot (v25 N25-5, v27 N27-2)."""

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


class CoverageSnapshotTest(unittest.TestCase):
    def test_marked_block_is_present_and_not_a_placeholder(self):
        doc = DOC.read_text(encoding="utf8")
        block = cov_snapshot.extract_block(doc)
        self.assertIn("lines measured:", block)
        self.assertIn("lines included:", block)
        self.assertNotIn("pending:", block)

    def test_update_and_check_roundtrip(self):
        summary = "lines measured: 10/10 (100.00%)\nlines included: 10/10 (100.00%)"
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "coverage.md"
            path.write_text("# Gate\n\n" + cov_snapshot.render_block("old numbers") + "\n", encoding="utf8")
            updated = subprocess.run(
                [sys.executable, str(SCRIPT), "update", str(path)],
                input=summary,
                text=True,
                capture_output=True,
            )
            self.assertEqual(updated.returncode, 0, updated.stderr)
            self.assertEqual(cov_snapshot.extract_block(path.read_text(encoding="utf8")), summary)
            good = subprocess.run(
                [sys.executable, str(SCRIPT), "check", str(path)],
                input=summary,
                text=True,
                capture_output=True,
            )
            self.assertEqual(good.returncode, 0, good.stderr)
            stale = subprocess.run(
                [sys.executable, str(SCRIPT), "check", str(path)],
                input="lines measured: 11/11 (100.00%)",
                text=True,
                capture_output=True,
            )
            self.assertEqual(stale.returncode, 1)
            self.assertIn("stale coverage snapshot", stale.stderr)


if __name__ == "__main__":
    unittest.main()
