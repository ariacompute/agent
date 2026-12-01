#!/usr/bin/env python3
"""Check a Central Portal deployment and the following Maven Central sync.

The vanniktech Gradle plugin's publishAndReleaseToMavenCentral uploads a bundle
with publishingType=AUTOMATIC and exits before Portal validation finishes. A
green Gradle step therefore only proves that the bundle was accepted; repo1 is
the final CDN, not the deployment report. This gate asks the Portal for the
deployment state first (and prints its validation errors on FAILED), then waits
for the four consumable files to appear on repo1.
"""

from __future__ import annotations

import argparse
import base64
import json
import os
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from dataclasses import dataclass, field
from typing import Any, Callable

PORTAL_ROOT = "https://central.sonatype.com/api/v1/publisher"
CENTRAL_ROOT = "https://repo1.maven.org/maven2"
Opener = Callable[[urllib.request.Request, float], Any]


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
    portal_attempts: int = 90
    portal_interval: float = 10.0
    discovery_attempts: int = 10
    discovery_interval: float = 10.0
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
            with self.opener(request, self.settings.http_timeout) as response:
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

    def find_deployment(self, sleep: Callable[[float], None]) -> str:
        expected_path = f"{self.settings.central_dir}/"
        for attempt in range(1, self.settings.discovery_attempts + 1):
            for deployment in self.list_deployments():
                components = deployment.get("deploymentComponents") or []
                if not isinstance(components, list):
                    continue
                matches = any(
                    isinstance(component, dict)
                    and (
                        component.get("purl") == self.settings.target_purl
                        or component.get("path") == expected_path
                    )
                    for component in components
                )
                deployment_id = deployment.get("deploymentId")
                if matches and deployment_id:
                    return str(deployment_id)
            if attempt < self.settings.discovery_attempts:
                sleep(self.settings.discovery_interval)
        raise GateError(
            f"No Central Portal deployment for {self.settings.target_purl} after "
            f"{self.settings.discovery_attempts} attempts; check "
            "https://central.sonatype.com/publishing/deployments"
        )

    def status(self, deployment_id: str) -> tuple[str, dict[str, Any]]:
        query = urllib.parse.urlencode({"id": deployment_id})
        payload = self._request("POST", f"{PORTAL_ROOT}/status?{query}")
        errors = payload.get("errors") or {}
        if not isinstance(errors, dict):
            errors = {"errors": errors}
        return str(payload.get("deploymentState") or ""), errors

    def wait_until_published(
        self, deployment_id: str, sleep: Callable[[float], None]
    ) -> None:
        last_state = ""
        for attempt in range(1, self.settings.portal_attempts + 1):
            state, errors = self.status(deployment_id)
            if state != last_state:
                print(
                    f"Central Portal deployment {deployment_id}: {state or '<unknown>'}",
                    flush=True,
                )
                last_state = state
            if state == "PUBLISHED":
                return
            if state == "FAILED":
                details = json.dumps(errors, ensure_ascii=False, sort_keys=True)
                raise GateError(
                    f"Central Portal deployment {deployment_id} entered {state}: "
                    f"validation or publishing failed: {details}; see "
                    f"https://central.sonatype.com/publishing/deployments"
                )
            if attempt < self.settings.portal_attempts:
                sleep(self.settings.portal_interval)
        waited = int(self.settings.portal_attempts * self.settings.portal_interval)
        raise GateError(
            f"Central Portal deployment {deployment_id} stayed in {last_state or '<unknown>'} "
            f"after {waited}s; see https://central.sonatype.com/publishing/deployments"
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
                with open_url(request, settings.http_timeout) as response:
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
        "The Portal reported PUBLISHED, so this is CDN sync; check the deployment "
        "report before re-uploading an immutable version."
    )


def run(
    settings: Settings,
    portal: Portal | None = None,
    sleep: Callable[[float], None] = time.sleep,
    registry_opener: Opener | None = None,
) -> None:
    gate = portal or Portal(settings)
    deployment_id = gate.find_deployment(sleep)
    print(
        f"Central Portal deployment for {settings.target_purl}: {deployment_id}",
        flush=True,
    )
    gate.wait_until_published(deployment_id, sleep)
    check_registry(settings, opener=registry_opener, sleep=sleep)


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--version", required=True)
    parser.add_argument("--group", default="com.ariacompute")
    parser.add_argument("--artifact", default="agent")
    parser.add_argument("--namespace", default=None)
    parser.add_argument("--portal-attempts", type=int, default=90)
    parser.add_argument("--portal-interval", type=float, default=10.0)
    parser.add_argument("--discovery-attempts", type=int, default=10)
    parser.add_argument("--discovery-interval", type=float, default=10.0)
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
        portal_attempts=args.portal_attempts,
        portal_interval=args.portal_interval,
        discovery_attempts=args.discovery_attempts,
        discovery_interval=args.discovery_interval,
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
