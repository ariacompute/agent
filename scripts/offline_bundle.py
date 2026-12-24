#!/usr/bin/env python3
"""Offline / air-gapped delivery helpers for the DeepSeek Harness runtime.

Three flows share one manifest:

* ``wheels`` downloads the `deepseek-harness-sdk` wheel closure (including the
  platform wheel that carries the `dsh` executable).
* ``install-dsh`` / ``extract-runtime`` install that wheel closure on a host
  without network access, for ``DSH_SANDBOX=0``.
* ``collect`` / ``verify`` / ``load`` package the locally built images plus the
  wheels, then restore them on the target with ``docker load`` (never a pull).

The module is stdlib-only and every external command goes through an injected
``runner`` so the unit tests exercise both success and failure paths offline.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import zipfile
from datetime import datetime, timezone
from pathlib import Path
from typing import Callable, Iterable, Sequence

MANIFEST_NAME = "manifest.json"
IMAGES_TAR = "images.tar"
WHEELS_DIR = "wheels"
PLUGINS_DIR = "plugins"
RUNTIME_PACKAGE = "deepseek_harness_runtime"
RUNTIME_PREFIX = "deepseek-harness-sdk-runtime-"
SEED_PROFILE = "profiles/sdk"
SEED_SPECS_FILE = "plugin-specs.txt"

# The images a default deployment needs. `ariacompute/agent-cloud` is built from
# the workspace, the two dsh images are built locally, and the egress proxy is
# started by the control plane from `EGRESS_PROXY_IMAGE`. The names match the
# published `ariacompute/agent-*` images, so a connected host can pull instead of
# build (except the `:local` egress tag).
DEFAULT_IMAGES = (
    "ariacompute/agent-cloud",
    "ariacompute/agent-dsh-sandbox:latest",
    "ariacompute/agent-dsh-sandbox-base:latest",
    "ariacompute/agent-egress-proxy:local",
    "pgvector/pgvector:pg16",
    "nginx:stable-alpine",
    "alpine:latest",
)

Runner = Callable[..., subprocess.CompletedProcess]


class BundleError(RuntimeError):
    """A delivery error the CLI turns into ``error: ...`` and exit code 1."""


def _run(
    argv: Sequence[str],
    *,
    capture: bool = False,
    env: dict[str, str] | None = None,
) -> subprocess.CompletedProcess:
    return subprocess.run(
        list(argv),
        check=True,
        text=True,
        capture_output=capture,
        env=env,
    )


def _display(argv: Sequence[str]) -> str:
    return " ".join(str(part) for part in argv)


def _sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def _wheel_paths(directory: Path) -> list[Path]:
    if not directory.is_dir():
        return []
    return sorted(directory.glob("*.whl"))


def project_version(root: Path) -> str:
    """Read `[workspace.package] version` from Cargo.toml (no tomllib)."""
    text = (root / "Cargo.toml").read_text(encoding="utf-8")
    in_section = False
    for line in text.splitlines():
        stripped = line.strip()
        if stripped == "[workspace.package]":
            in_section = True
            continue
        if in_section and stripped.startswith("["):
            break
        if in_section:
            version = re.match(r'version\s*=\s*"([^"]+)"', stripped)
            if version:
                return version.group(1)
    raise BundleError("cannot read the workspace version from Cargo.toml")


def venv_bin(venv: Path, name: str) -> Path:
    """Path of a console script inside a venv (POSIX or Windows layout)."""
    windows = os.name == "nt"
    leaf = f"{name}.exe" if windows else name
    return venv / ("Scripts" if windows else "bin") / leaf


def _platform_list(platform: str | Sequence[str] | None) -> list[str]:
    """Normalise one tag or several into a list.

    ``pip download`` does **not** expand a newer manylinux tag into older ones,
    so a 2_28 target alone rejects dependencies published only as
    ``manylinux2014``/``2_17`` wheels. Both tags must be passed explicitly.
    """
    if platform is None:
        return []
    if isinstance(platform, str):
        return [platform] if platform else []
    return [entry for entry in platform if entry]


def download_wheels(
    out: Path,
    *,
    sdk: str = "deepseek-harness-sdk",
    platform: str | Sequence[str] | None = None,
    python_version: str | None = None,
    python: str = sys.executable,
    runner: Runner = _run,
) -> list[Path]:
    """Download the SDK closure (binary wheels only) into ``out``."""
    out.mkdir(parents=True, exist_ok=True)
    argv: list[str] = [
        python,
        "-m",
        "pip",
        "download",
        "--only-binary=:all:",
        "--dest",
        str(out),
        sdk,
    ]
    platforms = _platform_list(platform)
    if platforms:
        target_python = python_version or f"{sys.version_info.major}.{sys.version_info.minor}"
        for entry in platforms:
            argv += ["--platform", entry]
        argv += [
            "--implementation",
            "cp",
            "--python-version",
            target_python,
            "--abi",
            f"cp{target_python.replace('.', '')}",
        ]
    try:
        runner(argv)
    except subprocess.CalledProcessError as error:
        raise BundleError(f"pip download failed: {_display(argv)}") from error

    wheels = _wheel_paths(out)
    if not any(path.name.startswith("deepseek_harness_runtime_bin-") for path in wheels):
        raise BundleError(
            "the downloaded wheels contain no deepseek-harness-runtime-bin; "
            "pass --platform matching the target (for example manylinux_2_28_x86_64) "
            "and add --platform manylinux2014_x86_64 for dependencies published "
            "with older manylinux tags"
        )
    return wheels


def install_dsh(
    wheels: Path,
    venv: Path,
    *,
    sdk: str = "deepseek-harness-sdk",
    python: str = sys.executable,
    runner: Runner = _run,
) -> Path:
    """Create a venv and install the SDK strictly from ``wheels``."""
    if not _wheel_paths(wheels):
        raise BundleError(f"no wheels in {wheels}; run the `wheels` subcommand first")
    try:
        runner([python, "-m", "venv", str(venv)])
        pip = venv_bin(venv, "pip")
        runner(
            [
                str(pip),
                "install",
                "--no-index",
                "--find-links",
                str(wheels),
                sdk,
            ]
        )
    except subprocess.CalledProcessError as error:
        raise BundleError("offline dsh installation failed") from error

    dsh = venv_bin(venv, "dsh")
    if not dsh.is_file():
        raise BundleError(f"the installation did not produce {dsh}")
    if not os.access(dsh, os.X_OK):
        dsh.chmod(dsh.stat().st_mode | 0o111)
    return dsh


def _safe_extract(archive: zipfile.ZipFile, dest: Path) -> None:
    root = dest.resolve()
    for name in archive.namelist():
        target = (dest / name).resolve()
        if target != root and root not in target.parents:
            raise BundleError(f"wheel entry escapes the destination: {name}")
    archive.extractall(dest)


def extract_runtime(wheels: Path, dest: Path) -> Path:
    """Unpack the platform wheel and return the executable to use as `DSH_BIN`."""
    candidates = [
        path
        for path in _wheel_paths(wheels)
        if path.name.startswith("deepseek_harness_runtime_bin-")
    ]
    if not candidates:
        raise BundleError(f"no runtime wheel in {wheels}")
    dest.mkdir(parents=True, exist_ok=True)
    with zipfile.ZipFile(candidates[-1]) as archive:
        _safe_extract(archive, dest)

    runtime = dest / RUNTIME_PACKAGE / "runtime"
    executables = sorted(
        path
        for path in runtime.glob(f"{RUNTIME_PREFIX}*")
        if path.is_file() and not path.name.endswith("-rg")
    )
    if not executables:
        raise BundleError(f"the runtime wheel has no {RUNTIME_PREFIX}* executable")
    executable = executables[0]
    executable.chmod(executable.stat().st_mode | 0o111)
    return executable


def _seed_env(staging: Path, pnpm: str | None) -> dict[str, str]:
    """Allow-listed environment for `dsh plugin` package operations."""
    path = os.environ.get("PATH", "")
    if pnpm is not None:
        binary = Path(pnpm)
        if not binary.is_absolute() or not binary.is_file():
            raise BundleError(
                f"DSH_PLUGIN_PNPM_COMMAND must be an absolute path to an executable: {pnpm}"
            )
        path = f"{binary.parent}:{path}"
    env = {"DSH_HOME": str(staging), "PATH": path}
    for key in (
        "HOME",
        "DSH_PRIMARY_RUNTIME",
        "NODE_EXTRA_CA_CERTS",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "NO_PROXY",
    ):
        if os.environ.get(key):
            env[key] = os.environ[key]
    if os.environ.get("DSH_CA_CERT") and "NODE_EXTRA_CA_CERTS" not in env:
        env["NODE_EXTRA_CA_CERTS"] = os.environ["DSH_CA_CERT"]
    return env


def seed_plugins(
    *,
    seed_dir: Path,
    specs: Iterable[str],
    bin: str = "dsh",
    pnpm: str | None = None,
    runner: Runner = _run,
) -> Path:
    """Prepare a golden dsh `sdk` profile seed with external plugins (ADR-0030).

    Mirrors the Rust `prepare_seed` contract used by agent-cloud at boot, so an
    image build can bake the same seed into `/app/.aria/dsh-plugin-seed`.
    """
    selected = [part.strip() for raw in specs for part in raw.split(",") if part.strip()]
    if not selected:
        raise BundleError("no dsh plugin specs given")
    target = seed_dir / "profiles"
    if _published_seed_specs(seed_dir) == selected and _seed_profile_is_complete(seed_dir):
        return target
    seed_dir.mkdir(parents=True, exist_ok=True)
    staging = seed_dir / f".staging-{os.getpid()}"
    if staging.exists():
        shutil.rmtree(staging)
    staging.mkdir(parents=True)
    try:
        env = _seed_env(staging, pnpm)
        runner([bin, "--profile", "sdk", "--dump-default-config"], capture=True, env=env)
        for spec in selected:
            runner([bin, "plugin", "--profile", "sdk", "add", spec], capture=True, env=env)
        if not (staging / SEED_PROFILE / "cordis.patch.yml").is_file():
            raise BundleError(
                f"dsh profile initialization did not create {SEED_PROFILE}/cordis.patch.yml"
            )
        _publish_seed_profiles(seed_dir, staging)
        (seed_dir / SEED_SPECS_FILE).write_text(
            json.dumps(selected, separators=(",", ":")), encoding="utf-8"
        )
        return target
    except subprocess.CalledProcessError as error:
        detail = (error.stderr or error.stdout or "").strip()
        raise BundleError(f"dsh plugin seed failed: {detail or error}") from error
    except OSError as error:
        raise BundleError(f"dsh plugin seed failed: {error}") from error
    finally:
        if staging.exists():
            shutil.rmtree(staging)


def _published_seed_specs(seed_dir: Path) -> list[str] | None:
    """Return the `DSH_PLUGINS` spec list that built the published seed."""
    try:
        recorded = json.loads((seed_dir / SEED_SPECS_FILE).read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None
    if not isinstance(recorded, list) or not all(isinstance(item, str) for item in recorded):
        return None
    return recorded


def _seed_profile_is_complete(seed_dir: Path) -> bool:
    profile = seed_dir / SEED_PROFILE
    return (profile / "package.json").is_file() and (profile / "cordis.patch.yml").is_file()


def _publish_seed_profiles(seed_dir: Path, staging: Path) -> None:
    """Move the staging tree into place, restoring the old tree if the swap fails."""
    target = seed_dir / "profiles"
    trash = seed_dir / f".trash-{os.getpid()}"
    if trash.exists():
        shutil.rmtree(trash)
    had_previous = target.exists()
    if had_previous:
        target.rename(trash)
    try:
        (staging / "profiles").rename(target)
    except OSError:
        if had_previous:
            trash.rename(target)
        raise
    if had_previous:
        shutil.rmtree(trash, ignore_errors=True)


def collect(
    bundle: Path,
    *,
    images: Iterable[str] = DEFAULT_IMAGES,
    sdk: str = "deepseek-harness-sdk",
    platform: str | Sequence[str] | None = None,
    python_version: str | None = None,
    version: str | None = None,
    root: Path | None = None,
    plugins: Path | None = None,
    runner: Runner = _run,
    python: str = sys.executable,
) -> dict:
    """Download the wheels and `docker save` the image set into ``bundle``."""
    root = root or Path(__file__).resolve().parents[1]
    bundle.mkdir(parents=True, exist_ok=True)
    selected = list(dict.fromkeys(images))

    ids: list[dict[str, str]] = []
    for image in selected:
        argv = ["docker", "image", "inspect", "--format", "{{.Id}}", image]
        try:
            result = runner(argv, capture=True)
        except subprocess.CalledProcessError as error:
            raise BundleError(
                f"image `{image}` is not present locally; build or pull it first"
            ) from error
        ids.append({"ref": image, "id": (result.stdout or "").strip()})

    wheels_dir = bundle / WHEELS_DIR
    wheels = download_wheels(
        wheels_dir,
        sdk=sdk,
        platform=platform,
        python_version=python_version,
        python=python,
        runner=runner,
    )

    archive = bundle / IMAGES_TAR
    try:
        runner(["docker", "save", "-o", str(archive), *selected])
    except subprocess.CalledProcessError as error:
        raise BundleError("docker save failed") from error

    files: dict[str, dict[str, str]] = {IMAGES_TAR: {"sha256": _sha256(archive)}}
    if plugins is not None:
        if not plugins.is_dir():
            raise BundleError(f"dsh plugin bundle directory does not exist: {plugins}")
        dest = bundle / PLUGINS_DIR
        if dest.exists():
            shutil.rmtree(dest)
        dest.mkdir(parents=True)
        for item in sorted(plugins.iterdir()):
            target = dest / item.name
            if item.is_dir():
                shutil.copytree(item, target, symlinks=True)
            elif item.is_file():
                shutil.copy2(item, target)
        for path in sorted(dest.rglob("*")):
            if path.is_file():
                files[path.relative_to(bundle).as_posix()] = {"sha256": _sha256(path)}

    manifest = {
        "schema": 1,
        "version": version or project_version(root),
        "created_at": datetime.now(timezone.utc).isoformat(),
        "sdk": sdk,
        "platform": ",".join(_platform_list(platform)) or "host",
        "python_version": python_version
        or f"{sys.version_info.major}.{sys.version_info.minor}",
        "images": ids,
        "wheels": [
            {"name": path.name, "sha256": _sha256(path)} for path in wheels
        ],
        "files": files,
    }
    (bundle / MANIFEST_NAME).write_text(
        json.dumps(manifest, indent=2) + "\n", encoding="utf-8"
    )
    return manifest


def load_manifest(bundle: Path) -> dict:
    path = bundle / MANIFEST_NAME
    if not path.is_file():
        raise BundleError(f"no {MANIFEST_NAME} in {bundle}")
    try:
        return json.loads(path.read_text(encoding="utf-8"))
    except json.JSONDecodeError as error:
        raise BundleError(f"{MANIFEST_NAME} is not valid JSON: {error}") from error


def verify(bundle: Path) -> dict:
    """Check every file the manifest promises; no Docker required."""
    manifest = load_manifest(bundle)
    files = manifest.get("files") or {}
    for name in files:
        path = bundle / name
        if not path.is_file():
            raise BundleError(f"missing bundle file: {name}")
        expected = files[name].get("sha256")
        if expected and _sha256(path) != expected:
            raise BundleError(f"checksum mismatch for {name}")
    for wheel in manifest.get("wheels") or []:
        path = bundle / WHEELS_DIR / wheel["name"]
        if not path.is_file():
            raise BundleError(f"missing wheel: {wheel['name']}")
        if _sha256(path) != wheel["sha256"]:
            raise BundleError(f"checksum mismatch for wheels/{wheel['name']}")
    return manifest


def load(bundle: Path, *, runner: Runner = _run) -> dict:
    """Verify and `docker load` the bundle, then confirm every image exists."""
    manifest = verify(bundle)
    archive = bundle / IMAGES_TAR
    try:
        runner(["docker", "load", "-i", str(archive)])
    except subprocess.CalledProcessError as error:
        raise BundleError("docker load failed") from error
    for image in manifest.get("images") or []:
        ref = image.get("ref")
        try:
            runner(["docker", "image", "inspect", "--format", "{{.Id}}", ref], capture=True)
        except subprocess.CalledProcessError as error:
            raise BundleError(f"image `{ref}` is still missing after load") from error
    return manifest


def _parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="offline_bundle.py",
        description="Package and restore the dsh runtime for intranet / air-gapped hosts.",
    )
    sub = parser.add_subparsers(dest="command", required=True)

    wheels = sub.add_parser("wheels", help="download the dsh wheel closure")
    wheels.add_argument("--out", type=Path, required=True)
    wheels.add_argument("--sdk", default="deepseek-harness-sdk")
    wheels.add_argument(
        "--platform",
        action="append",
        help="target platform tag; repeat it (pip does not expand manylinux)",
    )
    wheels.add_argument("--python-version")

    install = sub.add_parser("install-dsh", help="install dsh into a venv offline")
    install.add_argument("--wheels", type=Path, required=True)
    install.add_argument("--venv", type=Path, required=True)
    install.add_argument("--sdk", default="deepseek-harness-sdk")

    extract = sub.add_parser("extract-runtime", help="unpack the dsh executable")
    extract.add_argument("--wheels", type=Path, required=True)
    extract.add_argument("--dest", type=Path, required=True)

    collect_cmd = sub.add_parser("collect", help="download wheels and docker-save images")
    collect_cmd.add_argument("--bundle", type=Path, required=True)
    collect_cmd.add_argument("--image", action="append", dest="images")
    collect_cmd.add_argument("--sdk", default="deepseek-harness-sdk")
    collect_cmd.add_argument(
        "--platform",
        action="append",
        help="target platform tag; repeat it (pip does not expand manylinux)",
    )
    collect_cmd.add_argument("--python-version")
    collect_cmd.add_argument("--version")
    collect_cmd.add_argument(
        "--plugins",
        type=Path,
        help="directory of local dsh plugin bundles to include in the offline bundle",
    )

    seed_cmd = sub.add_parser(
        "dsh-plugin-seed", help="prepare a golden dsh profile seed with external plugins"
    )
    seed_cmd.add_argument("--seed-dir", type=Path, required=True)
    seed_cmd.add_argument("--plugins", required=True, help="comma-separated dsh plugin specs")
    seed_cmd.add_argument("--bin", default="dsh")
    seed_cmd.add_argument("--pnpm", help="absolute path to an offline pnpm executable")

    for name, help_text in (
        ("verify", "check the bundle checksums"),
        ("load", "docker-load the bundle on the target host"),
    ):
        command = sub.add_parser(name, help=help_text)
        command.add_argument("--bundle", type=Path, required=True)

    return parser


def main(argv: Sequence[str] | None = None, *, runner: Runner = _run) -> int:
    args = _parser().parse_args(argv)
    try:
        if args.command == "wheels":
            paths = download_wheels(
                args.out,
                sdk=args.sdk,
                platform=args.platform,
                python_version=args.python_version,
                runner=runner,
            )
            print(f"downloaded {len(paths)} wheels into {args.out}")
        elif args.command == "install-dsh":
            dsh = install_dsh(
                args.wheels, args.venv, sdk=args.sdk, runner=runner
            )
            print(f"DSH_BIN={dsh}")
        elif args.command == "extract-runtime":
            executable = extract_runtime(args.wheels, args.dest)
            print(f"DSH_BIN={executable}")
        elif args.command == "collect":
            images = args.images or DEFAULT_IMAGES
            manifest = collect(
                args.bundle,
                images=images,
                sdk=args.sdk,
                platform=args.platform,
                python_version=args.python_version,
                version=args.version,
                plugins=args.plugins,
                runner=runner,
            )
            print(
                f"bundle {args.bundle}: {len(manifest['images'])} images, "
                f"{len(manifest['wheels'])} wheels"
            )
        elif args.command == "dsh-plugin-seed":
            target = seed_plugins(
                seed_dir=args.seed_dir,
                specs=args.plugins.split(","),
                bin=args.bin,
                pnpm=args.pnpm,
                runner=runner,
            )
            print(f"DSH_PLUGIN_SEED={target}")
        elif args.command == "verify":
            manifest = verify(args.bundle)
            print(f"bundle {args.bundle} is complete ({manifest.get('version')})")
        elif args.command == "load":
            manifest = load(args.bundle, runner=runner)
            print(
                f"loaded {len(manifest.get('images') or [])} images from {args.bundle}"
            )
    except BundleError as error:
        print(f"error: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
