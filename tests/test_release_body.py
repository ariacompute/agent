"""Contract tests for the generated GitHub release body (v23 N23-5)."""

from __future__ import annotations

import importlib.util
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "scripts" / "release_body.py"

spec = importlib.util.spec_from_file_location("release_body", SCRIPT)
release_body = importlib.util.module_from_spec(spec)
spec.loader.exec_module(release_body)


class ReleaseBodyTest(unittest.TestCase):
    def test_tag_without_release_notes_uses_commit_subjects(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)

            def git(*args: str) -> None:
                subprocess.run(["git", *args], cwd=root, check=True, capture_output=True, text=True)

            git("init", "-q")
            git("config", "user.name", "Test")
            git("config", "user.email", "test@example.com")
            (root / "file.txt").write_text("one\n", encoding="utf8")
            git("add", "file.txt")
            git("commit", "-q", "-m", "previous release commit")
            git("tag", "v1.21.0")
            (root / "file.txt").write_text("two\n", encoding="utf8")
            git("add", "file.txt")
            git("commit", "-q", "-m", "fix(mcp): close the v25 assessment findings across the agenthub MCP bridge")
            git("tag", "v1.22.0")
            body = release_body.build_body(root, "v1.22.0")

        self.assertIn("## What's changed in v1.22.0", body)
        self.assertIn("fix(mcp): close the v25 assessment findings across the agenthub MCP bridge", body)
        # The compare link is a footer, not the entire body.
        self.assertIn("**Full Changelog**: https://github.com/ariacompute/agent/compare/v1.21.0...v1.22.0", body)
        self.assertGreater(len(body.splitlines()), 5)

    def test_tag_with_release_notes_uses_the_matching_section(self):
        body = release_body.build_body(ROOT, "v1.21.0")
        self.assertIn("Read-only agentskill MCP tools pass the sandbox policy", body)
        self.assertIn("v1.21.0 lets the seven read-only agentmem tools", body)
        self.assertNotIn("v1.20.0 makes dsh runtime pools", body)

    def test_release_workflow_populates_the_body(self):
        workflow = (ROOT / ".github" / "workflows" / "release.yml").read_text(encoding="utf8")
        self.assertIn("Populate release body", workflow)
        self.assertIn("python3 scripts/release_body.py", workflow)
        self.assertIn("gh release edit", workflow)


if __name__ == "__main__":
    unittest.main()
