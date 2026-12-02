"""Unit tests for the Maven Central publish gate.

These tests inject the Portal and repo1 HTTP clients and a no-op clock, so both
success and failure paths run offline: Portal PUBLISHED -> CDN files present,
Portal FAILED -> validation errors surfaced, deployment missing, CDN timeout,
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
        "registry_attempts": 2,
        "registry_interval": 0,
        "http_timeout": 1,
    }
    values.update(overrides)
    return central_gate.Settings(**values)  # type: ignore[arg-type]


def deployment_list(*, version: str = "1.14.0") -> dict:
    return {
        "deployments": [
            {
                "deploymentId": "dep-1",
                "deploymentComponents": [
                    {
                        "purl": f"pkg:maven/com.ariacompute/agent@{version}",
                        "path": f"com/ariacompute/agent/{version}/",
                    }
                ],
            }
        ]
    }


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
        self.assertNotIn("upload succeeded", message)

    def test_missing_deployment_fails_after_discovery_attempts(self) -> None:
        gate_settings = settings()
        opener = FakeOpener(
            lambda request, *, timeout: json_response(deployment_list(version="1.13.9"))
        )
        with contextlib.redirect_stdout(io.StringIO()):
            with self.assertRaisesRegex(central_gate.GateError, "No Central Portal deployment"):
                central_gate.run(
                    gate_settings,
                    portal=central_gate.Portal(gate_settings, opener),
                    sleep=no_sleep,
                    registry_opener=FakeOpener(
                        lambda request, *, timeout: self.fail("registry must not be queried")
                    ),
                )
        self.assertEqual(len(opener.calls), gate_settings.discovery_attempts)

    def test_a_missing_deployment_quotes_what_the_listing_returned(self) -> None:
        """The list endpoint is undocumented; a miss must show what came back."""
        gate_settings = settings()
        opener = FakeOpener(
            lambda request, *, timeout: json_response(deployment_list(version="1.13.9"))
        )
        with contextlib.redirect_stdout(io.StringIO()):
            with self.assertRaises(central_gate.GateError) as caught:
                central_gate.run(
                    gate_settings,
                    portal=central_gate.Portal(gate_settings, opener),
                    sleep=no_sleep,
                    registry_opener=FakeOpener(
                        lambda request, *, timeout: self.fail("registry must not be queried")
                    ),
                )
        message = str(caught.exception)
        self.assertIn("No Central Portal deployment", message)
        self.assertIn("saw purls:", message)
        self.assertIn("agent@1.13.9", message)
        self.assertIn("paths:", message)
        self.assertIn("1.13.9/", message)

    def test_listing_failure_is_not_reported_as_a_missing_deployment(self) -> None:
        """An unavailable listing is a broken gate, not "this version is absent"."""
        gate_settings = settings()

        def listing_fails(request: urllib.request.Request, *, timeout: float):
            raise http_error(request, 500, b'{"message":"internal error"}')

        opener = FakeOpener(listing_fails)
        with contextlib.redirect_stdout(io.StringIO()) as output:
            with self.assertRaises(central_gate.GateError) as caught:
                central_gate.run(
                    gate_settings,
                    portal=central_gate.Portal(gate_settings, opener),
                    sleep=no_sleep,
                    registry_opener=FakeOpener(
                        lambda request, *, timeout: self.fail("registry must not be queried")
                    ),
                )
        message = str(caught.exception)
        self.assertIn("listing is unavailable", message)
        self.assertIn("HTTP 500", message)
        self.assertIn("not the same as", message)
        self.assertNotIn("No Central Portal deployment", message)
        self.assertEqual(len(opener.calls), gate_settings.discovery_attempts)
        self.assertIn("attempt 1/2", output.getvalue())

    def test_a_path_match_is_reported_when_the_purl_differs(self) -> None:
        gate_settings = settings()
        listing = {
            "deployments": [
                {
                    "deploymentId": "dep-path",
                    "deploymentComponents": [
                        {
                            "purl": "pkg:maven/com.ariacompute/agent@1.14.1",
                            "path": "com/ariacompute/agent/1.14.0/",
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
        self.assertIn("dep-path", output.getvalue())
        self.assertIn("matched path", output.getvalue())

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
        self.assertIn("CDN sync", message)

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

    def test_main_requires_portal_credentials(self) -> None:
        with patch.dict(os.environ, {}, clear=True):
            with contextlib.redirect_stderr(io.StringIO()) as errors:
                result = central_gate.main(["--version", "1.14.0"])
        self.assertEqual(result, 1)
        self.assertIn("SONATYPE_USERNAME", errors.getvalue())


if __name__ == "__main__":
    unittest.main()
