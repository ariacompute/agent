#!/usr/bin/env python3
"""Guard the pinned dsh npm runtime channel before a release (v38 N38-1).

Since v1.x the released images, binaries and air-gap offline bundle have
carried the `npm dist-tags.latest` dsh runtime. Starting with `0.4.1-alpha.2`
the pin intentionally follows the `alpha` tag instead, so the invariant is now
"latest, or an explicit prerelease allowlist entry documented in the release
notes". This script makes that policy machine-decidable:

* every `ARG DSH_NPM_SPEC` stage in `Dockerfile` and `DEFAULT_DSH_SPEC` in
  `scripts/offline_bundle.py` must pin the same version;
* that version must exist in npm's `dist-tags`;
* if it is `latest`, the check passes as `stable`;
* otherwise it must appear in `.github/dsh-prerelease-allowlist.json` with a
  matching dist-tag and a reason, and the release emits a warning reminding
  the maintainer to disclose the prerelease runtime in the release notes.

Usage:
    python3 scripts/check_dsh_channel.py \
        --dist-tags "$(npm view @deepseek-ai/dsh dist-tags --json)"
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
DOCKERFILE = ROOT / "Dockerfile"
OFFLINE_BUNDLE = ROOT / "scripts" / "offline_bundle.py"
ALLOWLIST = ROOT / ".github" / "dsh-prerelease-allowlist.json"

SPEC_RE = re.compile(r"@deepseek-ai/dsh@([A-Za-z0-9][A-Za-z0-9.+-]*)")
ARG_RE = re.compile(r"^\s*ARG\s+DSH_NPM_SPEC\s*=\s*(\S+)\s*$", re.MULTILINE)
DEFAULT_RE = re.compile(r"^\s*DEFAULT_DSH_SPEC\s*=\s*[\"']([^\"']+)[\"']\s*$", re.MULTILINE)


def dockerfile_pins(body: str) -> list[str]:
    """Return the dsh version pinned by every `ARG DSH_NPM_SPEC` stage."""
    specs = ARG_RE.findall(body)
    versions = []
    for spec in specs:
        match = SPEC_RE.search(spec)
        if not match:
            raise ValueError(f"ARG DSH_NPM_SPEC has no dsh version: {spec}")
        versions.append(match.group(1))
    return versions


def offline_bundle_pin(body: str) -> str | None:
    """Return the dsh version in `DEFAULT_DSH_SPEC`, if present."""
    match = DEFAULT_RE.search(body)
    if not match:
        return None
    spec = SPEC_RE.search(match.group(1))
    return spec.group(1) if spec else None


def tags_for(dist_tags: dict[str, str], version: str) -> list[str]:
    return sorted(tag for tag, value in dist_tags.items() if value == version)


def check(
    dist_tags: dict[str, str],
    dockerfile: str,
    offline_bundle: str,
    allowlist: dict,
) -> tuple[str, str]:
    """Return (status, message) with status in stable / allowed_prerelease / error."""
    pins = dockerfile_pins(dockerfile)
    if not pins:
        return ("error", "::error::Dockerfile has no ARG DSH_NPM_SPEC pin")
    versions = set(pins)
    if len(versions) != 1:
        return (
            "error",
            f"::error::Dockerfile dsh stages disagree on the pinned version: {sorted(versions)}",
        )
    pin = pins[0]
    offline = offline_bundle_pin(offline_bundle)
    if offline is not None and offline != pin:
        return (
            "error",
            f"::error::scripts/offline_bundle.py pins dsh {offline} but Dockerfile pins {pin}",
        )
    tags = tags_for(dist_tags, pin)
    if not tags:
        return (
            "error",
            f"::error::pinned dsh {pin} is not published under any npm dist-tag "
            f"({json.dumps(dist_tags, sort_keys=True)})",
        )
    if "latest" in tags:
        return ("stable", f"dsh pin {pin} matches npm dist-tags.latest")
    entries = allowlist.get("allowed_prereleases", [])
    for entry in entries:
        if entry.get("version") == pin and set(entry.get("tags", [])) & set(tags):
            reason = str(entry.get("reason", "")).strip()
            if reason:
                return (
                    "allowed_prerelease",
                    f"::warning::dsh pin {pin} is on npm dist-tag(s) {tags}, not latest "
                    f"({dist_tags.get('latest')}). Allowed by "
                    ".github/dsh-prerelease-allowlist.json; the release notes must state "
                    f"that this release carries a prerelease dsh runtime. Reason: {reason}",
                )
    return (
        "error",
        f"::error::dsh pin {pin} is on npm dist-tag(s) {tags} != latest "
        f"({dist_tags.get('latest')}) and has no explicit allowlist entry. "
        "Either pin npm dist-tags.latest, or add an entry with a reason to "
        ".github/dsh-prerelease-allowlist.json and document the prerelease runtime "
        "in the release notes.",
    )


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--dist-tags",
        required=True,
        help="npm view @deepseek-ai/dsh dist-tags --json",
    )
    parser.add_argument("--dockerfile", type=Path, default=DOCKERFILE)
    parser.add_argument("--offline-bundle", type=Path, default=OFFLINE_BUNDLE)
    parser.add_argument("--allowlist", type=Path, default=ALLOWLIST)
    args = parser.parse_args()
    try:
        dist_tags = json.loads(args.dist_tags)
        if not isinstance(dist_tags, dict) or not all(
            isinstance(k, str) and isinstance(v, str) for k, v in dist_tags.items()
        ):
            raise ValueError("dist-tags must be a JSON object of string -> string")
        status, message = check(
            dist_tags,
            args.dockerfile.read_text(encoding="utf8"),
            args.offline_bundle.read_text(encoding="utf8"),
            json.loads(args.allowlist.read_text(encoding="utf8")),
        )
    except (ValueError, OSError, json.JSONDecodeError) as exc:
        print(f"::error::dsh channel check failed: {exc}", file=sys.stderr)
        return 1
    print(message)
    return 0 if status != "error" else 1


if __name__ == "__main__":
    raise SystemExit(main())
