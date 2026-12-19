#!/usr/bin/env python3
"""Check a Central Portal deployment and the following Maven Central sync.

The vanniktech Gradle plugin's ``publishAndReleaseToMavenCentral`` stages the
artifacts in a local directory and uploads the bundle with
``publishingType=AUTOMATIC`` from a build service when the **build ends**; the
Portal validates and releases afterwards. A green Gradle step therefore only
proves that the bundle was accepted, and repo1 is the verdict, not the
deployment report.

Two Portal facts shape this gate:

* A freshly uploaded deployment carries **no components** until validation has
  parsed the bundle, while ``GET /deployments`` (not part of Sonatype's published
  Publisher API) only exposes components. Matching on the component purl/path
  alone is therefore blind exactly when this gate runs — the 1.18.0 release was
  reported as "no deployment" while three deployments for it were sitting in
  PENDING. ``POST /status?id=`` is documented and returns ``purls``, so the
  newest deployments are confirmed through it as well.
* Failing to look is not the same as failing to publish. A listing that cannot
  be read, or that does not show this version yet, is reported as a warning and
  the repo1 poll below decides — the release is fine as soon as the four files
  are served.
* A deployment that really is FAILED is different. The Portal rejects a bundle
  before validation parses it, so it has neither components nor purls; the
  newest deployment is still the one this job uploaded (one bundle per job,
  listing sorted by createTimestamp). It is identified through `POST /status`
  and its errors are surfaced immediately (1.19.0 reported five FAILED
  deployments with empty purls and no errors in the log).
* Not every FAILED deployment is a bad bundle. The Portal also blocks
  publishing when the organization has exhausted its monthly release count
  allowance, reported as a `common` error rather than a per-file validation
  error. That is an account quota, not something a new patch version fixes;
  bumping the version only spends more of the quota. It is reported as such,
  with the reset date and usage link from the Portal's own message.

``POST /status`` runs first whenever the deployment is identified, so a bundle
the Portal rejected fails the job immediately with the Portal's own validation
errors instead of a 30-minute CDN timeout.
"""

from __future__ import annotations

import argparse
import base64
import json
import os
import re
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from dataclasses import dataclass, field
from typing import Any, Callable

PORTAL_ROOT = "https://central.sonatype.com/api/v1/publisher"
CENTRAL_ROOT = "https://repo1.maven.org/maven2"
# How many distinct purls/paths a failed discovery quotes back. The listing
# endpoint is not part of Sonatype's public Publisher API, so when a match is not
# found the operator needs to see *what* came back to tell "not published yet"
# from "the response shape changed".
MAX_REPORTED_COMPONENTS = 5
# Deployments whose components are still empty are identified by asking
# `POST /status` about the newest few; a publishing job uploads exactly one
# bundle, so its deployment is at the top of the createTimestamp-desc listing.
MAX_CANDIDATES = 5
# Validation errors are keyed by bundle file paths and can be long; keep the
# bounded survey in the warning readable (the hard failure prints them in full).
MAX_ERROR_CHARS = 600
# A FAILED deployment is not always a bad bundle: Central Portal also refuses
# uploads when the publishing organization has spent its monthly release
# allowance. Sonatype phrases this as a `common` error, without a file path, so
# the usual "fix the POM and publish a new patch version" advice is wrong — a
# new release only spends more quota. Match the wording of that message.
QUOTA_MARKERS = (
    "monthly release count limit",
    "release count limit",
    "monthly release limit",
)
QUOTA_RESET_RE = re.compile(r"usage resets?\s+(\d{4}-\d{2}-\d{2})", re.IGNORECASE)
QUOTA_USAGE_RE = re.compile(r"https?://[^\s\"'},<>]+")
Opener = Callable[..., Any]


def summarise(values: list[str]) -> str:
    """A bounded, comma-separated list for an error message."""
    if not values:
        return "<none>"
    return ", ".join(values[:MAX_REPORTED_COMPONENTS])


def summarise_errors(errors: dict[str, Any]) -> str:
    """A bounded rendering of Portal validation errors for a survey line."""
    text = json.dumps(errors, ensure_ascii=False, sort_keys=True)
    if len(text) > MAX_ERROR_CHARS:
        return text[:MAX_ERROR_CHARS] + "..."
    return text


def flatten_errors(errors: Any) -> str:
    """Every Portal error string, joined, regardless of the payload shape."""
    if isinstance(errors, dict):
        return " ".join(flatten_errors(value) for value in errors.values())
    if isinstance(errors, (list, tuple)):
        return " ".join(flatten_errors(value) for value in errors)
    return str(errors)


def quota_block_detail(errors: dict[str, Any]) -> str | None:
    """Actionable detail when the Portal blocked publishing over org quota.

    ``None`` means the FAILED deployment is an ordinary validation rejection and
    keeps the existing "invalid bundle" reporting. A quota block is an account
    condition: the bundle is fine and the release simply has to wait for the
    quota to reset (or for the plan to be upgraded), so the operator must not be
    told to bump the version and try again.
    """
    text = flatten_errors(errors).strip()
    if not any(marker in text.lower() for marker in QUOTA_MARKERS):
        return None
    parts = [
        "Central Portal blocked publishing because the Sonatype organization has "
        "reached its monthly release count limit — this is an account quota, "
        "NOT a validation defect in the uploaded bundle"
    ]
    reset = QUOTA_RESET_RE.search(text)
    if reset:
        parts.append(f"usage resets {reset.group(1)}")
    usage = QUOTA_USAGE_RE.search(text)
    if usage:
        parts.append(f"check usage at {usage.group(0).rstrip('.,;')}")
    parts.append(
        "Do not bump the version or re-upload — that will not lift the quota; "
        "wait for the reset, reduce the release frequency, or upgrade the "
        f"Sonatype plan. Portal said: {text}"
    )
    return "; ".join(parts)


def normalise_purl(value: str) -> str:
    """A purl without qualifiers or fragment, so `?type=aar` still matches."""
    base = value.split("#", 1)[0].split("?", 1)[0].strip()
    return base.rstrip("/").lower()


def normalise_path(value: str) -> str:
    """A bundle path without `./`, without a leading slash, ending in `/`."""
    path = value.replace("\\", "/").strip()
    while path.startswith("./"):
        path = path[2:]
    path = path.lstrip("/")
    if path and not path.endswith("/"):
        path += "/"
    return path


class GateError(RuntimeError):
    """A publish gate failure with an actionable, human-readable message."""


@dataclass(frozen=True)
class Settings:
    namespace: str
    group: str
    artifact: str
    version: str
    username: str = field(default="", repr=False)
    password: str = field(default="", repr=False)
    deployment_id: str = ""
    portal_attempts: int = 90
    portal_interval: float = 10.0
    discovery_attempts: int = 30
    discovery_interval: float = 10.0
    candidate_count: int = MAX_CANDIDATES
    registry_attempts: int = 60
    registry_interval: float = 30.0
    http_timeout: float = 20.0

    @property
    def target_purl(self) -> str:
        return f"pkg:maven/{self.group}/{self.artifact}@{self.version}"

    @property
    def central_dir(self) -> str:
        return f"{self.group.replace('.', '/')}/{self.artifact}/{self.version}"

    def artifacts(self) -> tuple[tuple[str, str], ...]:
        base = f"{CENTRAL_ROOT}/{self.central_dir}"
        stem = f"{self.artifact}-{self.version}"
        return (
            ("pom", f"{base}/{stem}.pom"),
            ("aar", f"{base}/{stem}.aar"),
            ("sources", f"{base}/{stem}-sources.jar"),
            ("javadoc", f"{base}/{stem}-javadoc.jar"),
        )


@dataclass(frozen=True)
class DeploymentReport:
    """What `POST /status?id=` says about one deployment."""

    deployment_id: str
    state: str
    purls: tuple[str, ...] = ()
    errors: dict[str, Any] = field(default_factory=dict)

    def carries(self, purl: str) -> bool:
        wanted = normalise_purl(purl)
        return any(normalise_purl(candidate) == wanted for candidate in self.purls)

    def describes_target(self, settings: Settings) -> bool:
        """Whether this report can be tied to the version being published.

        A bundle rejected by validation has no purls yet, but Portal errors are
        keyed by the bundle's file paths (``com/ariacompute/agent/1.19.0/...``)
        or file stems (``agent-1.19.0.pom``), so they identify the version too.
        """
        if self.carries(settings.target_purl):
            return True
        stem = f"{settings.artifact}-{settings.version}"
        directory = f"{settings.central_dir}/"
        blob = json.dumps(self.errors, ensure_ascii=False)
        return stem in blob or directory in blob

    def is_our_rejection(self, settings: Settings, newest: bool) -> bool:
        """Whether a FAILED report belongs to the upload this job just made.

        Besides an explicit purl/error match, the newest non-PUBLISHED candidate
        is the one this job uploaded: the listing is sorted by createTimestamp
        descending and a publishing job uploads exactly one bundle. A validation
        failure before parsing leaves both purls and components empty, so without
        this fallback a rejected bundle looks like "no deployment" and the job waits
        for repo1 in vain (v1.19.0: five newest deployments FAILED, all with
        purls=<none>, their errors never printed).
        """
        if self.state != "FAILED":
            return False
        if self.describes_target(settings):
            return True
        return newest and not self.purls

    def describe(self) -> str:
        description = (
            f"{self.deployment_id} {self.state or '<unknown>'} "
            f"purls={summarise(list(self.purls))}"
        )
        if self.state == "FAILED" and self.errors:
            description += f" errors={summarise_errors(self.errors)}"
        return description


class Portal:
    def __init__(self, settings: Settings, opener: Opener | None = None) -> None:
        self.settings = settings
        self.opener: Opener = opener or urllib.request.urlopen

    def _request(self, method: str, url: str) -> dict[str, Any]:
        token = base64.b64encode(
            f"{self.settings.username}:{self.settings.password}".encode("utf-8")
        ).decode("ascii")
        request = urllib.request.Request(
            url,
            method=method,
            headers={
                "Authorization": f"Bearer {token}",
                "Accept": "application/json",
            },
        )
        path = urllib.parse.urlsplit(url).path
        try:
            with self.opener(request, timeout=self.settings.http_timeout) as response:
                raw = response.read().decode("utf-8", "replace")
        except urllib.error.HTTPError as exc:
            detail = exc.read().decode("utf-8", "replace").strip()
            raise GateError(
                f"Central Portal {method} {path} returned HTTP {exc.code}: {detail}"
            ) from exc
        except urllib.error.URLError as exc:
            raise GateError(
                f"Central Portal {method} {path} failed: {getattr(exc, 'reason', exc)}"
            ) from exc
        if not raw:
            return {}
        try:
            payload = json.loads(raw)
        except json.JSONDecodeError as exc:
            raise GateError(
                f"Central Portal {method} {path} returned invalid JSON: {exc}"
            ) from exc
        if not isinstance(payload, dict):
            raise GateError(f"Central Portal {method} {path} returned a non-object JSON")
        return payload

    def list_deployments(self) -> list[dict[str, Any]]:
        query = urllib.parse.urlencode(
            {
                "namespace": self.settings.namespace,
                "size": "50",
                "sortField": "createTimestamp",
                "sortDirection": "desc",
            }
        )
        payload = self._request("GET", f"{PORTAL_ROOT}/deployments?{query}")
        deployments = payload.get("deployments")
        if not isinstance(deployments, list):
            raise GateError("Central Portal deployments response has no deployments list")
        return deployments

    def status(self, deployment_id: str) -> DeploymentReport:
        query = urllib.parse.urlencode({"id": deployment_id})
        payload = self._request("POST", f"{PORTAL_ROOT}/status?{query}")
        raw_purls = payload.get("purls")
        purls = (
            tuple(str(purl) for purl in raw_purls if str(purl).strip())
            if isinstance(raw_purls, list)
            else ()
        )
        errors = payload.get("errors") or {}
        if not isinstance(errors, dict):
            errors = {"errors": errors}
        return DeploymentReport(
            deployment_id=str(payload.get("deploymentId") or deployment_id),
            state=str(payload.get("deploymentState") or ""),
            purls=purls,
            errors=errors,
        )

    def _match_components(
        self,
        deployments: list[dict[str, Any]],
        seen_purls: list[str],
        seen_paths: list[str],
        expected_path: str,
    ) -> str | None:
        """The deployment id whose components carry this purl (or path)."""
        for deployment in deployments:
            deployment_id = deployment.get("deploymentId")
            components = deployment.get("deploymentComponents") or []
            if not isinstance(components, list):
                continue
            for component in components:
                if not isinstance(component, dict):
                    continue
                purl = component.get("purl")
                path = component.get("path")
                if isinstance(purl, str) and purl not in seen_purls:
                    seen_purls.append(purl)
                if isinstance(path, str) and path not in seen_paths:
                    seen_paths.append(path)
                if not deployment_id:
                    continue
                # Report which half matched: a `path` hit on a purl we did not
                # expect (or the reverse) is what a Portal contract change would
                # look like.
                if isinstance(purl, str) and normalise_purl(purl) == normalise_purl(
                    self.settings.target_purl
                ):
                    where = "purl"
                elif (
                    expected_path
                    and isinstance(path, str)
                    and normalise_path(path).startswith(expected_path)
                ):
                    # A directory entry or any file inside the version directory.
                    where = "path"
                else:
                    continue
                print(
                    f"Central Portal deployment for {self.settings.target_purl}: "
                    f"{deployment_id} (matched {where})",
                    flush=True,
                )
                return str(deployment_id)
        return None

    def _match_status(
        self,
        deployments: list[dict[str, Any]],
        survey: list[str],
    ) -> str | None:
        """The id of a deployment that lists our purl in `POST /status`.

        A just-uploaded deployment has no components yet (validation has not
        parsed the bundle), so the newest ones are asked directly; `status` is a
        documented endpoint and returns `purls` as soon as the bundle is parsed.
        A FAILED deployment is returned as well, so `wait_until_published` can
        surface the Portal's validation errors instead of a repo1 timeout — a
        rejected bundle has no purls to match, so it needs the newest-deployment
        fallback in `is_our_rejection`.
        """
        candidates = deployments[: self.settings.candidate_count]
        first_candidate = True
        for deployment in candidates:
            deployment_id = deployment.get("deploymentId")
            state = str(deployment.get("deploymentState") or "")
            if not deployment_id:
                continue
            if state == "PUBLISHED":
                # A published deployment for this version would have components,
                # so it was already handled by the component match.
                continue
            try:
                report = self.status(str(deployment_id))
            except GateError as exc:
                print(
                    f"Central Portal deployment {deployment_id} status failed: {exc}",
                    flush=True,
                )
                continue
            entry = report.describe()
            if entry not in survey:
                survey.append(entry)
            if report.is_our_rejection(self.settings, newest=first_candidate):
                print(
                    f"Central Portal deployment {report.deployment_id} is FAILED; "
                    "reporting the Portal's errors",
                    flush=True,
                )
                return report.deployment_id
            if report.carries(self.settings.target_purl):
                print(
                    f"Central Portal deployment for {self.settings.target_purl}: "
                    f"{report.describe()} (matched status purls)",
                    flush=True,
                )
                return report.deployment_id
            first_candidate = False
        return None

    def find_deployment(self, sleep: Callable[[float], None]) -> str | None:
        """The deployment id of this version, or ``None`` when it is not there.

        Returning ``None`` is **not** a failure: the upload may still be
        validating, the undocumented listing may lag, or it may be unreadable.
        ``run`` then lets the repo1 poll decide, and the survey printed here is
        what tells the operator which of those happened. A deployment the Portal
        already marked FAILED is returned (not treated as "not there"), so its
        validation errors are surfaced rather than waiting for repo1 in vain.
        """
        expected_path = normalise_path(self.settings.central_dir)
        attempts = self.settings.discovery_attempts
        listing_errors: list[str] = []
        seen_purls: list[str] = []
        seen_paths: list[str] = []
        survey: list[str] = []
        scans = 0
        for attempt in range(1, attempts + 1):
            try:
                deployments = self.list_deployments()
            except GateError as exc:
                listing_errors.append(str(exc))
                print(
                    f"Central Portal deployment listing attempt {attempt}/{attempts} "
                    f"failed: {exc}",
                    flush=True,
                )
            else:
                scans += 1
                matched = self._match_components(
                    deployments, seen_purls, seen_paths, expected_path
                )
                if matched is not None:
                    return matched
                matched = self._match_status(deployments, survey)
                if matched is not None:
                    return matched
            if attempt < attempts:
                sleep(self.settings.discovery_interval)
        if scans == 0:
            reason = listing_errors[-1] if listing_errors else "no response"
            print(
                "::warning::Central Portal deployment listing is unavailable after "
                f"{attempts} attempts ({reason}); this is not the same as 'no "
                "deployment for this version' — GET /deployments or its response "
                "shape may have changed. This is a warning, not a failure: the "
                "repo1 poll below is the verdict.",
                flush=True,
            )
        else:
            print(
                "::warning::Central Portal does not list "
                f"{self.settings.target_purl} after {attempts} attempts; a fresh "
                "deployment has no components until validation has parsed the "
                f"bundle (saw purls: {summarise(seen_purls)}; "
                f"paths: {summarise(seen_paths)}; newest deployments: "
                f"{'; '.join(survey) if survey else '<none>'}). The repo1 poll "
                "below is the verdict; the deployment report is at "
                "https://central.sonatype.com/publishing/deployments",
                flush=True,
            )
        return None

    def wait_until_published(
        self, deployment_id: str, sleep: Callable[[float], None]
    ) -> None:
        last_state = ""
        report = DeploymentReport(deployment_id=deployment_id, state="")
        for attempt in range(1, self.settings.portal_attempts + 1):
            report = self.status(deployment_id)
            if report.state != last_state:
                print(
                    f"Central Portal deployment {deployment_id}: "
                    f"{report.state or '<unknown>'}",
                    flush=True,
                )
                last_state = report.state
            if report.state == "PUBLISHED":
                return
            if report.state == "FAILED":
                quota_detail = quota_block_detail(report.errors)
                if quota_detail:
                    raise GateError(
                        f"Central Portal deployment {deployment_id} is FAILED: "
                        f"{quota_detail}; see "
                        "https://central.sonatype.com/publishing/deployments"
                    )
                details = json.dumps(report.errors, ensure_ascii=False, sort_keys=True)
                raise GateError(
                    f"Central Portal deployment {deployment_id} entered "
                    f"{report.state}: validation or publishing failed: {details}; "
                    f"see https://central.sonatype.com/publishing/deployments"
                )
            if attempt < self.settings.portal_attempts:
                sleep(self.settings.portal_interval)
        waited = int(self.settings.portal_attempts * self.settings.portal_interval)
        raise GateError(
            f"Central Portal deployment {deployment_id} stayed in "
            f"{last_state or '<unknown>'} after {waited}s; see "
            "https://central.sonatype.com/publishing/deployments"
        )


def check_registry(
    settings: Settings,
    opener: Opener | None = None,
    sleep: Callable[[float], None] = time.sleep,
) -> None:
    open_url: Opener = opener or urllib.request.urlopen
    base = f"{CENTRAL_ROOT}/{settings.central_dir}/"
    for attempt in range(1, settings.registry_attempts + 1):
        missing: list[str] = []
        for name, url in settings.artifacts():
            request = urllib.request.Request(url, method="HEAD")
            try:
                with open_url(request, timeout=settings.http_timeout) as response:
                    status = getattr(response, "status", None)
                    if status is None:
                        status = response.getcode()
            except urllib.error.HTTPError as exc:
                status = exc.code
            except urllib.error.URLError:
                status = 0
            if status != 200:
                missing.append(f"{name} (HTTP {status})")
        if not missing:
            print(f"OK: {base} carries the pom, aar, sources and javadoc", flush=True)
            return
        print(
            f"Maven Central attempt {attempt}/{settings.registry_attempts}: "
            f"still missing {', '.join(missing)}",
            flush=True,
        )
        if attempt < settings.registry_attempts:
            sleep(settings.registry_interval)
    waited = int(settings.registry_attempts * settings.registry_interval)
    raise GateError(
        f"{base} is still incomplete after {waited}s: {', '.join(missing)}. "
        f"{settings.target_purl} is not consumable: either the Portal rejected "
        "the bundle (check the deployment report — validation errors name the "
        "offending file), the organization exhausted its monthly release quota, "
        "or it never released. Central versions are immutable: a validation "
        "rejection needs a new patch version, while a quota block needs the "
        "quota to reset or the plan to be upgraded — re-uploading the same "
        "version helps in neither case; see "
        "https://central.sonatype.com/publishing/deployments"
    )


def run(
    settings: Settings,
    portal: Portal | None = None,
    sleep: Callable[[float], None] = time.sleep,
    registry_opener: Opener | None = None,
) -> None:
    gate = portal or Portal(settings)
    deployment_id = settings.deployment_id or gate.find_deployment(sleep)
    if deployment_id:
        gate.wait_until_published(deployment_id, sleep)
    else:
        print(
            "Central Portal: no deployment identified for this version yet; "
            "continuing to the repo1 poll, which is the verdict.",
            flush=True,
        )
    check_registry(settings, opener=registry_opener, sleep=sleep)


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--version", required=True)
    parser.add_argument("--group", default="com.ariacompute")
    parser.add_argument("--artifact", default="agent")
    parser.add_argument("--namespace", default=None)
    parser.add_argument(
        "--deployment-id",
        default="",
        help="Skip discovery and watch this Central Portal deployment id.",
    )
    parser.add_argument("--portal-attempts", type=int, default=90)
    parser.add_argument("--portal-interval", type=float, default=10.0)
    parser.add_argument("--discovery-attempts", type=int, default=30)
    parser.add_argument("--discovery-interval", type=float, default=10.0)
    parser.add_argument("--candidate-count", type=int, default=MAX_CANDIDATES)
    parser.add_argument("--registry-attempts", type=int, default=60)
    parser.add_argument("--registry-interval", type=float, default=30.0)
    parser.add_argument("--http-timeout", type=float, default=20.0)
    return parser.parse_args(argv)


def settings_from_args(args: argparse.Namespace) -> Settings:
    username = os.environ.get("SONATYPE_USERNAME", "")
    password = os.environ.get("SONATYPE_PASSWORD", "")
    if not username or not password:
        raise GateError(
            "SONATYPE_USERNAME and SONATYPE_PASSWORD must be set to query the "
            "Central Portal deployment status"
        )
    return Settings(
        namespace=args.namespace or args.group,
        group=args.group,
        artifact=args.artifact,
        version=args.version,
        username=username,
        password=password,
        deployment_id=args.deployment_id,
        portal_attempts=args.portal_attempts,
        portal_interval=args.portal_interval,
        discovery_attempts=args.discovery_attempts,
        discovery_interval=args.discovery_interval,
        candidate_count=args.candidate_count,
        registry_attempts=args.registry_attempts,
        registry_interval=args.registry_interval,
        http_timeout=args.http_timeout,
    )


def main(argv: list[str] | None = None) -> int:
    try:
        settings = settings_from_args(parse_args(argv))
        run(settings)
    except GateError as exc:
        print(f"::error::{exc}", file=sys.stderr, flush=True)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
