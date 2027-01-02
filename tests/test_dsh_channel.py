"""Contract tests for the dsh npm release-channel gate (v38 N38-1)."""

from __future__ import annotations

import importlib.util
import json
import re
import subprocess
import sys
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "scripts" / "check_dsh_channel.py"
ALLOWLIST = ROOT / ".github" / "dsh-prerelease-allowlist.json"

spec = importlib.util.spec_from_file_location("check_dsh_channel", SCRIPT)
channel = importlib.util.module_from_spec(spec)
spec.loader.exec_module(channel)


class DshChannelTest(unittest.TestCase):
    def test_current_pin_is_an_allowed_alpha_channel(self):
        dist_tags = {"latest": "0.4.0-rc.2", "next": "0.4.0-rc.2", "alpha": "0.4.1-alpha.2"}
        status, message = channel.check(
            dist_tags,
            (ROOT / "Dockerfile").read_text(encoding="utf8"),
            (ROOT / "scripts" / "offline_bundle.py").read_text(encoding="utf8"),
            json.loads(ALLOWLIST.read_text(encoding="utf8")),
        )
        self.assertEqual(status, "allowed_prerelease", message)
        self.assertIn("::warning::", message)
        self.assertIn("release notes", message)

    def test_pin_equal_to_latest_is_stable(self):
        dist_tags = {"latest": "0.4.1-alpha.2", "alpha": "0.4.1-alpha.2"}
        status, message = channel.check(
            dist_tags,
            (ROOT / "Dockerfile").read_text(encoding="utf8"),
            (ROOT / "scripts" / "offline_bundle.py").read_text(encoding="utf8"),
            {"allowed_prereleases": []},
        )
        self.assertEqual(status, "stable", message)
        self.assertNotIn("::warning::", message)

    def test_unapproved_prerelease_fails(self):
        dist_tags = {"latest": "0.4.0-rc.2", "alpha": "0.4.1-alpha.2"}
        status, message = channel.check(
            dist_tags,
            (ROOT / "Dockerfile").read_text(encoding="utf8"),
            (ROOT / "scripts" / "offline_bundle.py").read_text(encoding="utf8"),
            {"allowed_prereleases": []},
        )
        self.assertEqual(status, "error")
        self.assertIn("::error::", message)

    def test_stage_or_offline_bundle_drift_fails(self):
        dockerfile = (ROOT / "Dockerfile").read_text(encoding="utf8")
        offline = (ROOT / "scripts" / "offline_bundle.py").read_text(encoding="utf8")
        dist_tags = {"latest": "0.4.1-alpha.2", "alpha": "0.4.1-alpha.2"}
        allowlist = {"allowed_prereleases": []}
        status, message = channel.check(
            dist_tags,
            dockerfile.replace("@deepseek-ai/dsh@0.4.1-alpha.2", "@deepseek-ai/dsh@0.4.0-rc.2", 1),
            offline,
            allowlist,
        )
        self.assertEqual(status, "error")
        self.assertIn("disagree", message)
        status, message = channel.check(
            dist_tags,
            dockerfile,
            offline.replace("0.4.1-alpha.2", "0.4.0-rc.2"),
            allowlist,
        )
        self.assertEqual(status, "error")
        self.assertIn("offline_bundle.py", message)

    def test_cli_accepts_dist_tags_json_and_rejects_unpublished_pins(self):
        tags = json.dumps({"latest": "0.4.0-rc.2", "alpha": "0.4.1-alpha.2"})
        good = subprocess.run(
            [sys.executable, str(SCRIPT), "--dist-tags", tags],
            text=True,
            capture_output=True,
        )
        self.assertEqual(good.returncode, 0, good.stderr)
        self.assertIn("::warning::", good.stdout)
        bad = subprocess.run(
            [sys.executable, str(SCRIPT), "--dist-tags", '{"latest": "0.4.0-rc.2"}'],
            text=True,
            capture_output=True,
        )
        self.assertEqual(bad.returncode, 1)
        self.assertIn("not published", bad.stdout)

    def test_release_workflow_gates_every_publishing_job(self):
        workflow = (ROOT / ".github" / "workflows" / "release.yml").read_text(encoding="utf8")
        self.assertIn("python3 scripts/check_dsh_channel.py", workflow)
        self.assertIn("npm view @deepseek-ai/dsh dist-tags --json", workflow)
        for job in ["build", "images", "publish-packages"]:
            header = re.search(rf"^  {job}:\n(?:.+\n)*?    needs:.*$", workflow, re.MULTILINE)
            self.assertIsNotNone(header, f"missing needs for {job}")
            self.assertIn("dsh-channel", header.group(0))


if __name__ == "__main__":
    unittest.main()
