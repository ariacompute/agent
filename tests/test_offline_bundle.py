"""Unit tests for the offline / air-gapped delivery helper.

Every external command is injected, so collect/load/install exercise both the
success and the failure path without Docker, pip or a network. A static guard
also pins the Dockerfile's offline branch.
"""

from __future__ import annotations

import contextlib
import importlib.util
import io
import json
import subprocess
import sys
import unittest
import zipfile
from pathlib import Path

MODULE_PATH = Path(__file__).resolve().parents[1] / "scripts" / "offline_bundle.py"
SPEC = importlib.util.spec_from_file_location("offline_bundle", MODULE_PATH)
assert SPEC is not None and SPEC.loader is not None
bundle = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = bundle
SPEC.loader.exec_module(bundle)

ROOT = Path(__file__).resolve().parents[1]


class FakeRunner:
    """Records argv, fabricates the files a real command would write."""

    def __init__(self, ids: dict[str, str] | None = None, fail_on: str | None = None):
        self.calls: list[tuple[list[str], bool]] = []
        self.ids = ids or {}
        self.fail_on = fail_on

    def __call__(self, argv, *, capture: bool = False, env: dict[str, str] | None = None):
        argv = [str(part) for part in argv]
        self.calls.append((argv, capture))
        if "--dump-default-config" in argv:
            assert env is not None and "DSH_HOME" in env
            staging = Path(env["DSH_HOME"])
            profile = staging / "profiles" / "sdk"
            profile.mkdir(parents=True, exist_ok=True)
            (profile / "cordis.patch.yml").write_text("[]\n", encoding="utf-8")
            (profile / "package.json").write_text('{"dependencies":{}}\n', encoding="utf-8")
        joined = " ".join(argv)
        if self.fail_on and self.fail_on in joined:
            raise subprocess.CalledProcessError(1, argv)
        if "pip" in argv and "download" in argv:
            dest = Path(argv[argv.index("--dest") + 1])
            dest.mkdir(parents=True, exist_ok=True)
            (dest / "deepseek_harness_runtime_bin-0.2.2-py3-none-manylinux_2_28_x86_64.whl").write_bytes(
                b"runtime wheel"
            )
        if argv[:2] == ["docker", "save"]:
            out = Path(argv[argv.index("-o") + 1])
            out.write_bytes(b"docker archive")
        if capture and argv[0].endswith("dsh"):
            return subprocess.CompletedProcess(argv, 0, stdout="")
        if capture:
            ref = argv[-1]
            if ref in self.ids:
                return subprocess.CompletedProcess(argv, 0, stdout=self.ids[ref] + "\n")
            raise subprocess.CalledProcessError(1, argv)
        return subprocess.CompletedProcess(argv, 0, stdout="")

    def commands(self) -> list[list[str]]:
        return [argv for argv, _ in self.calls]


def default_ids(images=None) -> dict[str, str]:
    return {
        image: f"sha256:{index:064x}"
        for index, image in enumerate(images or bundle.DEFAULT_IMAGES)
    }


class OfflineBundleTest(unittest.TestCase):
    def test_project_version_reads_the_workspace_section(self) -> None:
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "Cargo.toml").write_text(
                "[workspace]\nmembers = []\n\n"
                "[workspace.package]\nversion = \"9.9.9\"\nedition = \"2021\"\n\n"
                "[workspace.dependencies]\nserde = \"1\"\n",
                encoding="utf-8",
            )
            self.assertEqual(bundle.project_version(root), "9.9.9")

    def test_project_version_missing_section_is_an_error(self) -> None:
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "Cargo.toml").write_text("[workspace]\n", encoding="utf-8")
            with self.assertRaisesRegex(bundle.BundleError, "Cargo.toml"):
                bundle.project_version(root)

    def test_download_wheels_passes_the_offline_flags(self) -> None:
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "wheels"
            runner = FakeRunner()
            paths = bundle.download_wheels(
                out,
                platform="manylinux_2_28_x86_64",
                python_version="3.11",
                runner=runner,
            )
            self.assertEqual(len(paths), 1)
            argv = runner.commands()[0]
            self.assertIn("--only-binary=:all:", argv)
            self.assertIn("--platform", argv)
            self.assertIn("manylinux_2_28_x86_64", argv)
            self.assertIn("--python-version", argv)
            self.assertIn("3.11", argv)
            self.assertIn("cp311", argv)

    def test_download_wheels_repeats_every_platform_tag(self) -> None:
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            runner = FakeRunner()
            bundle.download_wheels(
                Path(tmp) / "wheels",
                platform=["manylinux_2_28_x86_64", "manylinux2014_x86_64"],
                python_version="3.11",
                runner=runner,
            )
            argv = runner.commands()[0]
            # pip does not expand 2_28 into older tags, so both are emitted.
            self.assertEqual(argv.count("--platform"), 2)
            self.assertIn("manylinux_2_28_x86_64", argv)
            self.assertIn("manylinux2014_x86_64", argv)

    def test_download_wheels_requires_the_platform_runtime_wheel(self) -> None:
        import tempfile

        class NoRuntime(FakeRunner):
            def __call__(self, argv, *, capture: bool = False):
                self.calls.append(([str(p) for p in argv], capture))
                return subprocess.CompletedProcess(argv, 0, stdout="")

        with tempfile.TemporaryDirectory() as tmp:
            with self.assertRaisesRegex(bundle.BundleError, "--platform"):
                bundle.download_wheels(
                    Path(tmp) / "wheels", platform="manylinux_2_28_aarch64", runner=NoRuntime()
                )

    def test_install_dsh_is_strictly_offline_and_returns_the_console_script(self) -> None:
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            wheels = Path(tmp) / "wheels"
            wheels.mkdir()
            (wheels / "deepseek_harness_sdk-0.2.2-py3-none-any.whl").write_bytes(b"wheel")
            venv = Path(tmp) / "venv"
            (venv / "bin").mkdir(parents=True)
            dsh = bundle.venv_bin(venv, "dsh")
            dsh.write_text("#!/bin/sh\n", encoding="utf-8")

            runner = FakeRunner()
            result = bundle.install_dsh(wheels, venv, runner=runner)
            self.assertEqual(result, dsh)
            self.assertTrue(dsh.is_file())
            pip_call = runner.commands()[-1]
            self.assertIn("--no-index", pip_call)
            self.assertIn("--find-links", pip_call)
            self.assertIn(str(wheels), pip_call)

    def test_install_dsh_refuses_an_empty_wheel_directory(self) -> None:
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            with self.assertRaisesRegex(bundle.BundleError, "no wheels"):
                bundle.install_dsh(Path(tmp) / "empty", Path(tmp) / "venv", runner=FakeRunner())

    def _runtime_wheel(self, directory: Path, *, traversal: bool = False) -> Path:
        directory.mkdir(parents=True, exist_ok=True)
        wheel = directory / "deepseek_harness_runtime_bin-0.2.2-py3-none-manylinux_2_28_x86_64.whl"
        with zipfile.ZipFile(wheel, "w") as archive:
            archive.writestr(
                "deepseek_harness_runtime/runtime/deepseek-harness-sdk-runtime-linux-x64",
                b"elf",
            )
            archive.writestr(
                "deepseek_harness_runtime/runtime/deepseek-harness-sdk-runtime-linux-x64-rg",
                b"rg",
            )
            if traversal:
                archive.writestr("../escaped.txt", b"nope")
        return wheel

    def test_extract_runtime_finds_the_executable(self) -> None:
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            wheels = Path(tmp) / "wheels"
            self._runtime_wheel(wheels)
            executable = bundle.extract_runtime(wheels, Path(tmp) / "runtime")
            self.assertTrue(executable.is_file())
            self.assertFalse(executable.name.endswith("-rg"))
            self.assertTrue(executable.stat().st_mode & 0o111)

    def test_extract_runtime_rejects_a_missing_wheel_and_a_traversing_archive(self) -> None:
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            with self.assertRaisesRegex(bundle.BundleError, "no runtime wheel"):
                bundle.extract_runtime(Path(tmp) / "empty", Path(tmp) / "out")

            wheels = Path(tmp) / "wheels"
            self._runtime_wheel(wheels, traversal=True)
            with self.assertRaisesRegex(bundle.BundleError, "escapes"):
                bundle.extract_runtime(wheels, Path(tmp) / "out2")

    def test_default_images_are_the_published_agent_images(self) -> None:
        agent = [
            image
            for image in bundle.DEFAULT_IMAGES
            if image.startswith("ariacompute/agent-")
        ]
        self.assertEqual(
            agent,
            [
                "ariacompute/agent-cloud",
                "ariacompute/agent-dsh-sandbox:latest",
                "ariacompute/agent-dsh-sandbox-base:latest",
                "ariacompute/agent-egress-proxy:local",
            ],
        )
        # Third-party dependencies keep their upstream names.
        self.assertIn("pgvector/pgvector:pg16", bundle.DEFAULT_IMAGES)
        self.assertIn("nginx:stable-alpine", bundle.DEFAULT_IMAGES)
        self.assertIn("alpine:latest", bundle.DEFAULT_IMAGES)

    def test_collect_requires_every_image_and_writes_the_manifest(self) -> None:
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            runner = FakeRunner(ids={"ariacompute/agent-cloud": "sha256:abc"})
            manifest = bundle.collect(
                Path(tmp),
                images=["ariacompute/agent-cloud"],
                version="1.2.3",
                runner=runner,
            )
            self.assertEqual(manifest["version"], "1.2.3")
            self.assertEqual(manifest["images"], [{"ref": "ariacompute/agent-cloud", "id": "sha256:abc"}])
            self.assertTrue((Path(tmp) / "manifest.json").is_file())
            self.assertTrue((Path(tmp) / "images.tar").is_file())
            self.assertTrue(manifest["wheels"])
            saved = runner.commands()[-1]
            self.assertEqual(saved[:2], ["docker", "save"])

    def test_collect_names_a_missing_image(self) -> None:
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            runner = FakeRunner(ids={})
            with self.assertRaisesRegex(bundle.BundleError, "ariacompute/agent-cloud"):
                bundle.collect(
                    Path(tmp), images=["ariacompute/agent-cloud"], version="1.2.3", runner=runner
                )

    def _collected(self, tmp: Path) -> tuple[Path, FakeRunner]:
        root = tmp / "bundle"
        runner = FakeRunner(ids=default_ids(["ariacompute/agent-cloud"]))
        bundle.collect(root, images=["ariacompute/agent-cloud"], version="1.2.3", runner=runner)
        return root, runner

    def test_verify_rejects_a_corrupted_archive(self) -> None:
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            root, _ = self._collected(Path(tmp))
            with (root / "images.tar").open("ab") as handle:
                handle.write(b"tampered")
            with self.assertRaisesRegex(bundle.BundleError, "checksum mismatch"):
                bundle.verify(root)

    def test_load_verifies_before_calling_docker(self) -> None:
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            root, _ = self._collected(Path(tmp))
            with (root / "images.tar").open("ab") as handle:
                handle.write(b"tampered")
            runner = FakeRunner(ids=default_ids(["ariacompute/agent-cloud"]))
            with self.assertRaisesRegex(bundle.BundleError, "checksum mismatch"):
                bundle.load(root, runner=runner)
            self.assertFalse(any(argv[:2] == ["docker", "load"] for argv in runner.commands()))

    def test_load_restores_and_confirms_every_image(self) -> None:
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            root, _ = self._collected(Path(tmp))
            runner = FakeRunner(ids=default_ids(["ariacompute/agent-cloud"]))
            manifest = bundle.load(root, runner=runner)
            self.assertEqual(manifest["images"][0]["ref"], "ariacompute/agent-cloud")
            commands = runner.commands()
            self.assertTrue(any(argv[:2] == ["docker", "load"] for argv in commands))
            self.assertTrue(
                any(argv[:3] == ["docker", "image", "inspect"] for argv in commands)
            )

    def test_load_reports_an_image_that_is_still_missing(self) -> None:
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            root, _ = self._collected(Path(tmp))
            runner = FakeRunner(ids={})
            with self.assertRaisesRegex(bundle.BundleError, "still missing"):
                bundle.load(root, runner=runner)

    def test_cli_dispatches_and_maps_errors_to_exit_one(self) -> None:
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            runner = FakeRunner()
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                code = bundle.main(
                    ["wheels", "--out", str(Path(tmp) / "wheels")], runner=runner
                )
            self.assertEqual(code, 0)
            self.assertIn("downloaded 1 wheels", out.getvalue())

            errors = io.StringIO()
            with contextlib.redirect_stderr(errors):
                code = bundle.main(
                    ["verify", "--bundle", str(Path(tmp) / "absent")], runner=runner
                )
            self.assertEqual(code, 1)
            self.assertIn("error:", errors.getvalue())

    def test_the_dockerfile_exposes_the_offline_branch(self) -> None:
        dockerfile = (ROOT / "Dockerfile").read_text(encoding="utf-8")
        self.assertIn("ARG DSH_OFFLINE", dockerfile)
        self.assertIn("ARG DSH_BASE_IMAGE", dockerfile)
        self.assertIn("COPY vendor/dsh-wheels /opt/wheels", dockerfile)
        self.assertIn("--no-index", dockerfile)
        self.assertTrue((ROOT / "Dockerfile.sandbox-base").is_file())

    def test_seed_plugins_runs_dsh_in_order_and_publishes_the_profile(self) -> None:
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            runner = FakeRunner()
            seed_dir = Path(tmp) / "seed"
            target = bundle.seed_plugins(
                seed_dir=seed_dir,
                specs=["file:/opt/dsh-plugins/a", " @scope/b@1 ", ""],
                bin="/opt/dsh/bin/dsh",
                runner=runner,
            )
            self.assertEqual(target, seed_dir / "profiles")
            self.assertTrue((target / "sdk" / "cordis.patch.yml").is_file())
            self.assertEqual(
                runner.commands(),
                [
                    ["/opt/dsh/bin/dsh", "--profile", "sdk", "--dump-default-config"],
                    ["/opt/dsh/bin/dsh", "plugin", "--profile", "sdk", "add", "file:/opt/dsh-plugins/a"],
                    ["/opt/dsh/bin/dsh", "plugin", "--profile", "sdk", "add", "@scope/b@1"],
                ],
            )
            self.assertFalse(list(seed_dir.glob(".staging-*")))

    def test_seed_plugins_reuses_matching_seed_and_rebuilds_on_changed_specs(self) -> None:
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            seed_dir = Path(tmp) / "seed"
            first = FakeRunner()
            bundle.seed_plugins(seed_dir=seed_dir, specs=["@scope/a@1"], runner=first)
            self.assertEqual(len(first.commands()), 2)
            marker = (seed_dir / "plugin-specs.txt").read_text(encoding="utf-8")
            self.assertEqual(json.loads(marker), ["@scope/a@1"])
            reused = FakeRunner()
            target = bundle.seed_plugins(
                seed_dir=seed_dir, specs=[" @scope/a@1 ", ""], runner=reused
            )
            self.assertEqual(target, seed_dir / "profiles")
            self.assertEqual(reused.commands(), [])
            changed = FakeRunner()
            bundle.seed_plugins(seed_dir=seed_dir, specs=["@scope/b@1"], runner=changed)
            self.assertEqual(len(changed.commands()), 2)
            # A matching marker with an incomplete profile rebuilds.
            (seed_dir / "profiles" / "sdk" / "package.json").unlink()
            rebuilt = FakeRunner()
            bundle.seed_plugins(seed_dir=seed_dir, specs=["@scope/b@1"], runner=rebuilt)
            self.assertEqual(len(rebuilt.commands()), 2)
            # An unreadable marker also rebuilds instead of trusting the tree.
            (seed_dir / "plugin-specs.txt").write_text("not json", encoding="utf-8")
            corrupt = FakeRunner()
            bundle.seed_plugins(seed_dir=seed_dir, specs=["@scope/b@1"], runner=corrupt)
            self.assertEqual(len(corrupt.commands()), 2)
            self.assertFalse(list(seed_dir.glob(".staging-*")))
            self.assertFalse(list(seed_dir.glob(".trash-*")))

    def test_seed_plugins_fails_closed_on_empty_specs_and_bad_pnpm(self) -> None:
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            seed_dir = Path(tmp) / "seed"
            with self.assertRaisesRegex(bundle.BundleError, "no dsh plugin specs"):
                bundle.seed_plugins(seed_dir=seed_dir, specs=[",", " "], runner=FakeRunner())
            with self.assertRaisesRegex(bundle.BundleError, "absolute path"):
                bundle.seed_plugins(
                    seed_dir=seed_dir, specs=["pkg@1"], pnpm="pnpm", runner=FakeRunner()
                )

    def test_collect_archives_local_plugin_bundles_with_checksums(self) -> None:
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            plugins = Path(tmp) / "plugins-src"
            (plugins / "my-plugin").mkdir(parents=True)
            (plugins / "my-plugin" / "package.json").write_text('{"name":"my-plugin"}\n', encoding="utf-8")
            bundle_dir = Path(tmp) / "bundle"
            runner = FakeRunner(ids=default_ids(["ariacompute/agent-cloud"]))
            manifest = bundle.collect(
                bundle_dir,
                images=["ariacompute/agent-cloud"],
                version="1.2.3",
                plugins=plugins,
                runner=runner,
            )
            key = "plugins/my-plugin/package.json"
            self.assertIn(key, manifest["files"])
            self.assertEqual(bundle.verify(bundle_dir)["files"][key], manifest["files"][key])
            (bundle_dir / key).write_text("tampered", encoding="utf-8")
            with self.assertRaisesRegex(bundle.BundleError, "checksum mismatch"):
                bundle.verify(bundle_dir)
            with self.assertRaisesRegex(bundle.BundleError, "does not exist"):
                bundle.collect(
                    bundle_dir,
                    images=["ariacompute/agent-cloud"],
                    version="1.2.3",
                    plugins=Path(tmp) / "absent",
                    runner=runner,
                )


if __name__ == "__main__":
    unittest.main()
