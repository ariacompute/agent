"""Unit tests for the Maven Central publish gate.

These tests inject the Portal and repo1 HTTP clients and a no-op clock, so both
success and failure paths run offline: Portal PUBLISHED -> CDN files present,
Portal FAILED -> validation errors surfaced, a deployment whose components are
not parsed yet (identified through `POST /status` purls), an unreadable listing
that must not be reported as "not published", deployment missing, CDN timeout,
and authentication failure.
"""

from __future__ import annotations

import contextlib
import importlib.util
import io
import json
import os
import sys
import unittest
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path
from unittest.mock import patch

MODULE_PATH = Path(__file__).resolve().parents[1] / "scripts" / "check_maven_central.py"
SPEC = importlib.util.spec_from_file_location("check_maven_central", MODULE_PATH)
assert SPEC is not None and SPEC.loader is not None
central_gate = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = central_gate
SPEC.loader.exec_module(central_gate)


class FakeResponse:
    def __init__(self, body: bytes = b"", status: int = 200) -> None:
        self.body = body
        self.status = status

    def read(self) -> bytes:
        return self.body

    def __enter__(self) -> "FakeResponse":
        return self

    def __exit__(self, *_: object) -> bool:
        return False


class FakeOpener:
    # urllib.request.urlopen(url, data=None, timeout=...) takes timeout by
    # keyword; keep this fake keyword-only so a positional timeout regresses.
    def __init__(self, handler) -> None:
        self.handler = handler
        self.calls: list[urllib.request.Request] = []

    def __call__(self, request: urllib.request.Request, *, timeout: float):
        self.calls.append(request)
        return self.handler(request, timeout=timeout)


def json_response(payload: object) -> FakeResponse:
    return FakeResponse(json.dumps(payload).encode("utf-8"))


def query(request: urllib.request.Request) -> dict[str, list[str]]:
    return urllib.parse.parse_qs(urllib.parse.urlsplit(request.full_url).query)


def http_error(request: urllib.request.Request, code: int, body: bytes = b"") -> Exception:
    return urllib.error.HTTPError(
        request.full_url, code, "error", {}, io.BytesIO(body)
    )


def settings(**overrides: object) -> central_gate.Settings:
    values: dict[str, object] = {
        "namespace": "com.ariacompute",
        "group": "com.ariacompute",
        "artifact": "agent",
        "version": "1.14.0",
        "username": "portal-user",
        "password": "portal-pass",
        "portal_attempts": 3,
        "portal_interval": 0,
        "discovery_attempts": 2,
        "discovery_interval": 0,
        "candidate_count": 3,
        "registry_attempts": 2,
        "registry_interval": 0,
        "http_timeout": 1,
    }
    values.update(overrides)
    return central_gate.Settings(**values)  # type: ignore[arg-type]


def component(version: str, *, path_prefix: str = "", purl_suffix: str = "") -> dict:
    return {
        "purl": f"pkg:maven/com.ariacompute/agent@{version}{purl_suffix}",
        "path": f"{path_prefix}com/ariacompute/agent/{version}/",
    }


def deployment_list(
    *,
    version: str = "1.14.0",
    state: str = "PUBLISHED",
    component_version: str | None = None,
    path_version: str | None = None,
    path_prefix: str = "",
    purl_suffix: str = "",
    extra: tuple[dict, ...] = (),
) -> dict:
    """The undocumented `GET /deployments` payload.

    `component_version` is what the components carry; `""` means the deployment
    was just uploaded and validation has not parsed the bundle yet.
    """
    components: list[dict] = []
    if component_version is None:
        component_version = version
    if path_version is None:
        path_version = component_version
    if component_version:
        components.append(
            {
                "purl": f"pkg:maven/com.ariacompute/agent@{component_version}{purl_suffix}",
                "path": f"{path_prefix}com/ariacompute/agent/{path_version}/",
            }
        )
    deployments = [
        {
            "deploymentId": "dep-1",
            "deploymentName": "com.ariacompute-11111111",
            "deploymentState": state,
            "deploymentComponents": components,
        }
    ]
    deployments.extend(extra)
    return {"deployments": deployments}


def no_sleep(_: float) -> None:
    return None


class MavenCentralGateTest(unittest.TestCase):
    def test_published_deployment_then_registry_files_succeeds(self) -> None:
        gate_settings = settings()
        states = iter(["VALIDATING", "PUBLISHED"])

        def portal_handler(request: urllib.request.Request, *, timeout: float):
            if request.method == "GET":
                return json_response(deployment_list())
            return json_response({"deploymentState": next(states), "errors": {}})

        registry_calls = 0

        def registry_handler(request: urllib.request.Request, *, timeout: float):
            nonlocal registry_calls
            registry_calls += 1
            if registry_calls <= len(gate_settings.artifacts()):
                raise http_error(request, 404)
            return FakeResponse()

        portal_opener = FakeOpener(portal_handler)
        registry_opener = FakeOpener(registry_handler)
        with contextlib.redirect_stdout(io.StringIO()) as output:
            central_gate.run(
                gate_settings,
                portal=central_gate.Portal(gate_settings, portal_opener),
                sleep=no_sleep,
                registry_opener=registry_opener,
            )
        self.assertEqual(registry_calls, 2 * len(gate_settings.artifacts()))
        self.assertIn("dep-1", output.getvalue())
        self.assertIn("carries the pom, aar, sources and javadoc", output.getvalue())

    def test_failed_validation_surfaces_portal_errors(self) -> None:
        gate_settings = settings()
        errors = {"agent-1.14.0.aar.asc": ["invalid signature"]}

        def portal_handler(request: urllib.request.Request, *, timeout: float):
            if request.method == "GET":
                return json_response(deployment_list())
            return json_response({"deploymentState": "FAILED", "errors": errors})

        with contextlib.redirect_stdout(io.StringIO()):
            with self.assertRaises(central_gate.GateError) as caught:
                central_gate.run(
                    gate_settings,
                    portal=central_gate.Portal(gate_settings, FakeOpener(portal_handler)),
                    sleep=no_sleep,
                    registry_opener=FakeOpener(
                        lambda request, *, timeout: self.fail("registry must not be queried")
                    ),
                )
        message = str(caught.exception)
        self.assertIn("invalid signature", message)
        self.assertIn("FAILED", message)
        self.assertIn("validation or publishing failed", message)
        self.assertNotIn("account quota", message)
        self.assertNotIn("upload succeeded", message)

    def test_a_pending_deployment_is_matched_through_its_status_purls(self) -> None:
        """A fresh bundle has no components; `POST /status` carries the purls."""
        gate_settings = settings()
        # The newest deployment is the one this job just uploaded: components are
        # still empty, and its purl only shows up in the status report.
        listing = deployment_list(
            version="1.14.0",
            state="PENDING",
            component_version="",
            extra=(
                {
                    "deploymentId": "dep-old",
                    "deploymentName": "com.ariacompute-22222222",
                    "deploymentState": "PUBLISHED",
                    "deploymentComponents": [component("1.13.9")],
                },
            ),
        )

        def portal_handler(request: urllib.request.Request, *, timeout: float):
            if request.method == "GET":
                return json_response(listing)
            if query(request).get("id") == ["dep-old"]:
                return json_response({"deploymentState": "PUBLISHED", "purls": []})
            if query(request).get("id") == ["dep-1"]:
                return json_response(
                    {
                        "deploymentId": "dep-1",
                        "deploymentState": "PUBLISHED",
                        "purls": [
                            "pkg:maven/com.ariacompute/agent@1.14.0?type=aar",
                            "pkg:maven/com.ariacompute/agent@1.13.9",
                        ],
                        "errors": {},
                    }
                )
            return json_response({"deploymentState": "PUBLISHED", "errors": {}})

        with contextlib.redirect_stdout(io.StringIO()) as output:
            central_gate.run(
                gate_settings,
                portal=central_gate.Portal(gate_settings, FakeOpener(portal_handler)),
                sleep=no_sleep,
                registry_opener=FakeOpener(lambda request, *, timeout: FakeResponse()),
            )
        self.assertIn("dep-1", output.getvalue())
        self.assertIn("matched status purls", output.getvalue())

    def test_a_missing_deployment_does_not_fail_before_asking_repo1(self) -> None:
        gate_settings = settings()
        opener = FakeOpener(
            lambda request, *, timeout: json_response(deployment_list(version="1.13.9"))
        )
        with contextlib.redirect_stdout(io.StringIO()) as output:
            central_gate.run(
                gate_settings,
                portal=central_gate.Portal(gate_settings, opener),
                sleep=no_sleep,
                registry_opener=FakeOpener(lambda request, *, timeout: FakeResponse()),
            )
        printed = output.getvalue()
        # The listing is not the verdict: repo1 served the files, so this passes.
        self.assertIn("does not list", printed)
        self.assertIn("repo1 poll below is the verdict", printed)
        self.assertIn("carries the pom, aar, sources and javadoc", printed)
        # One listing per attempt, and no status call for a PUBLISHED deployment.
        self.assertEqual(len(opener.calls), gate_settings.discovery_attempts)

    def test_a_missing_deployment_quotes_what_the_listing_returned(self) -> None:
        """The list endpoint is undocumented; the warning must show what came back."""
        gate_settings = settings()
        opener = FakeOpener(
            lambda request, *, timeout: json_response(deployment_list(version="1.13.9"))
        )

        def registry_missing(request: urllib.request.Request, *, timeout: float):
            raise http_error(request, 404)

        with contextlib.redirect_stdout(io.StringIO()) as output:
            with self.assertRaises(central_gate.GateError) as caught:
                central_gate.run(
                    gate_settings,
                    portal=central_gate.Portal(gate_settings, opener),
                    sleep=no_sleep,
                    registry_opener=FakeOpener(registry_missing),
                )
        message = str(caught.exception)
        self.assertIn("still incomplete", message)
        self.assertNotIn("No Central Portal deployment", message)
        printed = output.getvalue()
        self.assertIn("::warning::", printed)
        self.assertIn("saw purls:", printed)
        self.assertIn("agent@1.13.9", printed)
        self.assertIn("paths:", printed)
        self.assertIn("1.13.9/", printed)

    def test_listing_failure_is_reported_as_a_warning_not_as_a_missing_deployment(
        self,
    ) -> None:
        """An unavailable listing is a blind gate; repo1 still decides."""
        gate_settings = settings()

        def listing_fails(request: urllib.request.Request, *, timeout: float):
            raise http_error(request, 500, b'{"message":"internal error"}')

        opener = FakeOpener(listing_fails)
        with contextlib.redirect_stdout(io.StringIO()) as output:
            central_gate.run(
                gate_settings,
                portal=central_gate.Portal(gate_settings, opener),
                sleep=no_sleep,
                registry_opener=FakeOpener(lambda request, *, timeout: FakeResponse()),
            )
        printed = output.getvalue()
        self.assertIn("listing is unavailable", printed)
        self.assertIn("HTTP 500", printed)
        self.assertIn("not the same as", printed)
        self.assertIn("attempt 1/2", printed)
        self.assertNotIn("No Central Portal deployment", printed)
        self.assertEqual(len(opener.calls), gate_settings.discovery_attempts)

    def test_a_path_match_is_reported_when_the_purl_differs(self) -> None:
        gate_settings = settings()
        listing = deployment_list(
            version="1.14.0",
            component_version="1.14.1",
            path_version="1.14.0",
            path_prefix="./",
        )

        def portal_handler(request: urllib.request.Request, *, timeout: float):
            if request.method == "GET":
                return json_response(listing)
            return json_response({"deploymentState": "PUBLISHED", "errors": {}})

        with contextlib.redirect_stdout(io.StringIO()) as output:
            central_gate.run(
                gate_settings,
                portal=central_gate.Portal(gate_settings, FakeOpener(portal_handler)),
                sleep=no_sleep,
                registry_opener=FakeOpener(lambda request, *, timeout: FakeResponse()),
            )
        self.assertIn("dep-1", output.getvalue())
        self.assertIn("matched path", output.getvalue())

    def test_a_component_inside_the_version_dir_matches_the_path(self) -> None:
        """Components can be files, not just the version directory."""
        gate_settings = settings()
        listing = {
            "deployments": [
                {
                    "deploymentId": "dep-file",
                    "deploymentState": "PUBLISHED",
                    "deploymentComponents": [
                        {
                            "purl": "pkg:maven/com.ariacompute/agent@1.13.9",
                            "path": "com/ariacompute/agent/1.14.0/agent-1.14.0.pom",
                        }
                    ],
                }
            ]
        }

        def portal_handler(request: urllib.request.Request, *, timeout: float):
            if request.method == "GET":
                return json_response(listing)
            return json_response({"deploymentState": "PUBLISHED", "errors": {}})

        with contextlib.redirect_stdout(io.StringIO()) as output:
            central_gate.run(
                gate_settings,
                portal=central_gate.Portal(gate_settings, FakeOpener(portal_handler)),
                sleep=no_sleep,
                registry_opener=FakeOpener(lambda request, *, timeout: FakeResponse()),
            )
        self.assertIn("dep-file", output.getvalue())
        self.assertIn("matched path", output.getvalue())

    def test_a_qualified_purl_matches_the_bare_component_purl(self) -> None:
        gate_settings = settings()
        listing = deployment_list(version="1.14.0", purl_suffix="?type=aar")

        def portal_handler(request: urllib.request.Request, *, timeout: float):
            if request.method == "GET":
                return json_response(listing)
            return json_response({"deploymentState": "PUBLISHED", "errors": {}})

        with contextlib.redirect_stdout(io.StringIO()) as output:
            central_gate.run(
                gate_settings,
                portal=central_gate.Portal(gate_settings, FakeOpener(portal_handler)),
                sleep=no_sleep,
                registry_opener=FakeOpener(lambda request, *, timeout: FakeResponse()),
            )
        self.assertIn("matched purl", output.getvalue())

    def test_a_failed_status_on_the_newest_deployments_surfaces_its_errors(self) -> None:
        gate_settings = settings()
        listing = deployment_list(state="FAILED", component_version="")

        def portal_handler(request: urllib.request.Request, *, timeout: float):
            if request.method == "GET":
                return json_response(listing)
            return json_response(
                {
                    "deploymentId": "dep-1",
                    "deploymentState": "FAILED",
                    "purls": ["pkg:maven/com.ariacompute/agent@1.14.0"],
                    "errors": {"agent-1.14.0.aar": ["missing signature"]},
                }
            )

        with contextlib.redirect_stdout(io.StringIO()):
            with self.assertRaises(central_gate.GateError) as caught:
                central_gate.run(
                    gate_settings,
                    portal=central_gate.Portal(gate_settings, FakeOpener(portal_handler)),
                    sleep=no_sleep,
                    registry_opener=FakeOpener(
                        lambda request, *, timeout: self.fail("registry must not be queried")
                    ),
                )
        message = str(caught.exception)
        self.assertIn("missing signature", message)
        self.assertIn("dep-1", message)

    def test_a_rejected_newest_deployment_without_purls_fails_fast(self) -> None:
        """v1.19.0: five newest deployments FAILED with purls=<none>.

        Validation rejects the bundle before parsing it, so neither components
        nor purls identify it. The newest deployment is still this job's upload;
        its Portal errors must be printed instead of a 30-minute repo1 timeout.
        """
        gate_settings = settings(version="1.19.0")
        listing = {
            "deployments": [
                {
                    "deploymentId": "dep-rejected",
                    "deploymentState": "FAILED",
                    "deploymentComponents": [],
                }
            ]
        }
        errors = {
            "com/ariacompute/agent/1.19.0/agent-1.19.0.pom": [
                "Missing required POM metadata: developers"
            ]
        }

        def portal_handler(request: urllib.request.Request, *, timeout: float):
            if request.method == "GET":
                return json_response(listing)
            return json_response(
                {
                    "deploymentId": "dep-rejected",
                    "deploymentState": "FAILED",
                    "purls": [],
                    "errors": errors,
                }
            )

        with contextlib.redirect_stdout(io.StringIO()):
            with self.assertRaises(central_gate.GateError) as caught:
                central_gate.run(
                    gate_settings,
                    portal=central_gate.Portal(gate_settings, FakeOpener(portal_handler)),
                    sleep=no_sleep,
                    registry_opener=FakeOpener(
                        lambda request, *, timeout: self.fail("registry must not be queried")
                    ),
                )
        message = str(caught.exception)
        self.assertIn("FAILED", message)
        self.assertIn("dep-rejected", message)
        self.assertIn("Missing required POM metadata", message)

    def test_a_quota_blocked_deployment_reports_quota_not_a_bad_bundle(self) -> None:
        """A monthly release limit is an account condition, not a bad bundle.

        Publishing a new immutable patch version is the advice for a rejected
        bundle; for a quota block it would only spend another release slot.
        """
        gate_settings = settings(version="1.20.0")
        listing = {
            "deployments": [
                {
                    "deploymentId": "dep-quota",
                    "deploymentState": "FAILED",
                    "deploymentComponents": [],
                }
            ]
        }
        errors = {
            "common": [
                "Publishing blocked: your organization has reached its monthly "
                "release count limit. Grace period ended 2026-11-12. Usage "
                "resets 2027-01-01. View usage: "
                "https://central.sonatype.com/publishing/usage?org=ariacompute"
            ]
        }

        def portal_handler(request: urllib.request.Request, *, timeout: float):
            if request.method == "GET":
                return json_response(listing)
            return json_response(
                {
                    "deploymentId": "dep-quota",
                    "deploymentState": "FAILED",
                    "purls": [],
                    "errors": errors,
                }
            )

        with contextlib.redirect_stdout(io.StringIO()):
            with self.assertRaises(central_gate.GateError) as caught:
                central_gate.run(
                    gate_settings,
                    portal=central_gate.Portal(
                        gate_settings, FakeOpener(portal_handler)
                    ),
                    sleep=no_sleep,
                    registry_opener=FakeOpener(
                        lambda request, *, timeout: self.fail(
                            "registry must not be queried"
                        )
                    ),
                )
        message = str(caught.exception)
        self.assertIn("dep-quota", message)
        self.assertIn("account quota", message)
        self.assertIn("2027-01-01", message)
        self.assertIn(
            "https://central.sonatype.com/publishing/usage?org=ariacompute", message
        )
        self.assertIn("Do not bump the version", message)
        self.assertNotIn("validation or publishing failed", message)

    def test_quota_block_detail_only_matches_quota_wording(self) -> None:
        detail = central_gate.quota_block_detail(
            {"common": ["monthly release count limit reached"]}
        )
        self.assertIsNotNone(detail)
        self.assertIn("Do not bump the version", detail)
        self.assertNotIn("usage resets", detail)  # absent facts are not invented
        self.assertIsNone(
            central_gate.quota_block_detail(
                {"agent-1.14.0.aar.asc": ["invalid signature"]}
            )
        )

    def test_a_stale_failed_deployment_does_not_fail_a_new_version(self) -> None:
        """An older rejection is visible in the survey but must not be blamed
        on the version being published now."""
        gate_settings = settings(version="1.19.0")
        listing = {
            "deployments": [
                {
                    "deploymentId": "dep-new",
                    "deploymentState": "PENDING",
                    "deploymentComponents": [],
                },
                {
                    "deploymentId": "dep-old",
                    "deploymentState": "FAILED",
                    "deploymentComponents": [],
                },
            ]
        }

        def portal_handler(request: urllib.request.Request, *, timeout: float):
            if request.method == "GET":
                return json_response(listing)
            if query(request).get("id") == ["dep-old"]:
                return json_response(
                    {
                        "deploymentId": "dep-old",
                        "deploymentState": "FAILED",
                        "purls": [],
                        "errors": {
                            "com/ariacompute/agent/1.18.0/agent-1.18.0.aar": [
                                "stale rejection"
                            ]
                        },
                    }
                )
            return json_response(
                {"deploymentId": "dep-new", "deploymentState": "PENDING", "purls": []}
            )

        with contextlib.redirect_stdout(io.StringIO()) as output:
            central_gate.run(
                gate_settings,
                portal=central_gate.Portal(gate_settings, FakeOpener(portal_handler)),
                sleep=no_sleep,
                registry_opener=FakeOpener(lambda request, *, timeout: FakeResponse()),
            )
        printed = output.getvalue()
        self.assertIn("stale rejection", printed)  # errors are not discarded
        self.assertIn("does not list", printed)
        self.assertIn("carries the pom", printed)

    def test_a_pinned_deployment_id_skips_discovery(self) -> None:
        gate_settings = settings(deployment_id="dep-pinned")

        def portal_handler(request: urllib.request.Request, *, timeout: float):
            if request.method == "GET":
                self.fail("a pinned deployment must not list deployments")
            return json_response({"deploymentState": "PUBLISHED", "errors": {}})

        with contextlib.redirect_stdout(io.StringIO()) as output:
            central_gate.run(
                gate_settings,
                portal=central_gate.Portal(gate_settings, FakeOpener(portal_handler)),
                sleep=no_sleep,
                registry_opener=FakeOpener(lambda request, *, timeout: FakeResponse()),
            )
        self.assertIn("dep-pinned", output.getvalue())

    def test_a_non_object_errors_field_is_still_surfaced(self) -> None:
        gate_settings = settings()
        listing = deployment_list(state="FAILED", component_version="")

        def portal_handler(request: urllib.request.Request, *, timeout: float):
            if request.method == "GET":
                return json_response(listing)
            payload: dict[str, object] = {
                "deploymentState": "FAILED",
                "purls": ["pkg:maven/com.ariacompute/agent@1.14.0"],
                "errors": ["bundle rejected"],
            }
            return json_response(payload)

        with contextlib.redirect_stdout(io.StringIO()):
            with self.assertRaises(central_gate.GateError) as caught:
                central_gate.run(
                    gate_settings,
                    portal=central_gate.Portal(gate_settings, FakeOpener(portal_handler)),
                    sleep=no_sleep,
                    registry_opener=FakeOpener(
                        lambda request, *, timeout: self.fail("registry must not be queried")
                    ),
                )
        self.assertIn("bundle rejected", str(caught.exception))

    def test_registry_timeout_reports_missing_files(self) -> None:
        gate_settings = settings()

        def portal_handler(request: urllib.request.Request, *, timeout: float):
            if request.method == "GET":
                return json_response(deployment_list())
            return json_response({"deploymentState": "PUBLISHED", "errors": {}})

        def registry_handler(request: urllib.request.Request, *, timeout: float):
            raise http_error(request, 404)

        with contextlib.redirect_stdout(io.StringIO()):
            with self.assertRaises(central_gate.GateError) as caught:
                central_gate.run(
                    gate_settings,
                    portal=central_gate.Portal(gate_settings, FakeOpener(portal_handler)),
                    sleep=no_sleep,
                    registry_opener=FakeOpener(registry_handler),
                )
        message = str(caught.exception)
        self.assertIn("still incomplete", message)
        self.assertIn("pom (HTTP 404)", message)
        self.assertIn("deployment report", message)
        self.assertIn("immutable", message)

    def test_portal_auth_error_fails_fast_without_leaking_token(self) -> None:
        gate_settings = settings()

        def portal_handler(request: urllib.request.Request, *, timeout: float):
            if request.method == "GET":
                return json_response(deployment_list())
            raise http_error(request, 401, b'{"message":"Authentication required"}')

        with contextlib.redirect_stdout(io.StringIO()):
            with self.assertRaises(central_gate.GateError) as caught:
                central_gate.run(
                    gate_settings,
                    portal=central_gate.Portal(gate_settings, FakeOpener(portal_handler)),
                    sleep=no_sleep,
                    registry_opener=FakeOpener(
                        lambda request, *, timeout: self.fail("registry must not be queried")
                    ),
                )
        message = str(caught.exception)
        self.assertIn("HTTP 401", message)
        self.assertNotIn("portal-pass", message)

    def test_parse_args_defaults_cover_validation_budget(self) -> None:
        args = central_gate.parse_args(["--version", "1.14.0"])
        self.assertEqual(args.deployment_id, "")
        self.assertEqual(args.candidate_count, central_gate.MAX_CANDIDATES)
        # A bundle is only parsed (and therefore listed) after validation, which
        # the 1.18.0 run showed takes longer than ten attempts.
        self.assertGreaterEqual(args.discovery_attempts, 30)

    def test_settings_from_args_plumbs_the_deployment_id(self) -> None:
        args = central_gate.parse_args(
            ["--version", "1.14.0", "--deployment-id", "dep-9"]
        )
        with patch.dict(
            os.environ,
            {"SONATYPE_USERNAME": "portal-user", "SONATYPE_PASSWORD": "portal-pass"},
        ):
            parsed = central_gate.settings_from_args(args)
        self.assertEqual(parsed.deployment_id, "dep-9")
        self.assertNotIn("portal-pass", repr(parsed))

    def test_main_requires_portal_credentials(self) -> None:
        with patch.dict(os.environ, {}, clear=True):
            with contextlib.redirect_stderr(io.StringIO()) as errors:
                result = central_gate.main(["--version", "1.14.0"])
        self.assertEqual(result, 1)
        self.assertIn("SONATYPE_USERNAME", errors.getvalue())


if __name__ == "__main__":
    unittest.main()
