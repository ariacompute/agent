"""Contract and protocol tests for the dsh agenthub MCP stdio bridge.

`crates/aria-agent-dsh/src/agenthub_mcp_bridge.py` is the only implementation of
agenthub MCP calls on the dsh path, but Rust's llvm-cov gate cannot see Python.
These tests run the real script as a subprocess over stdio JSON-RPC against a
stdlib `http.server` agenthub stub that decodes A2A params with agenthub's strict
rules (`DisallowUnknownFields`, part discriminator `type`, no `kind`). Both the
MCP session and the A2A wire shape are therefore pinned by a repository test
(v25 N25-1, N25-2).
"""

from __future__ import annotations

import json
import os
import subprocess
import sys
import threading
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, urlparse

ROOT = Path(__file__).resolve().parents[1]
BRIDGE = ROOT / "crates" / "aria-agent-dsh" / "src" / "agenthub_mcp_bridge.py"

# The exact key sets agenthub's Go structs accept for A2A `message/send` params
# with DisallowUnknownFields. A part uses `type`, never `kind` (v25 N25-1).
REQUEST_KEYS = {"jsonrpc", "id", "method", "params"}
PARAMS_KEYS = {"message", "metadata"}
MESSAGE_KEYS = {"kind", "role", "messageId", "parts"}
TEXT_PART_KEYS = {"type", "text"}
METADATA_KEYS = {"resourceId", "mcpTool", "mcpArgs"}

RESOURCES = [
    {"id": "agentmem", "kind": "mcp"},
    {"id": "other", "kind": "mcp"},
    {"id": "agent", "kind": "agent"},
    {"id": "bad/id", "kind": "mcp"},
]

TOOLS = {
    "agentmem": [
        {"name": "search_terms", "description": "s", "inputSchema": {"type": "object"}},
        {"name": "put_knowledge", "description": "w", "inputSchema": {"type": "object"}},
    ],
    "other": [
        {"name": "query", "description": "q", "inputSchema": {"type": "object"}},
        {"name": "put_graph_node", "description": "w", "inputSchema": {"type": "object"}},
    ],
}


def strict_a2a_error(payload):
    """Return the rejection reason under agenthub's decoder, or None if valid."""
    if not isinstance(payload, dict):
        return "body must be an object"
    if set(payload) != REQUEST_KEYS:
        return "unknown field in A2A request"
    if payload.get("method") != "message/send":
        return "unexpected A2A method"
    params = payload.get("params")
    if not isinstance(params, dict) or set(params) != PARAMS_KEYS:
        return "unknown field in A2A params"
    message = params.get("message")
    if not isinstance(message, dict) or set(message) != MESSAGE_KEYS:
        return "unknown field in A2A message"
    parts = message.get("parts")
    if not isinstance(parts, list) or len(parts) != 1:
        return "expected exactly one part"
    part = parts[0]
    if not isinstance(part, dict) or set(part) != TEXT_PART_KEYS:
        return "unknown field in A2A part (kind instead of type?)"
    if part.get("type") != "text":
        return "part discriminator must be type=text"
    if not isinstance(part.get("text"), str):
        return "text part needs text"
    metadata = params.get("metadata")
    if not isinstance(metadata, dict) or set(metadata) != METADATA_KEYS:
        return "unknown field in A2A metadata"
    return None


class HubStub(BaseHTTPRequestHandler):
    """The three agenthub endpoints the bridge uses, with strict A2A decoding."""

    def log_message(self, *_args):
        pass

    def _send(self, status, body):
        raw = json.dumps(body).encode("utf-8")
        self.send_response(status)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def do_GET(self):
        parsed = urlparse(self.path)
        if parsed.path == "/api/resources":
            if parse_qs(parsed.query).get("kind") != ["mcp"]:
                self._send(400, {"error": "expected kind=mcp"})
                return
            self._send(200, {"resources": RESOURCES})
            return
        prefix = "/api/resources/"
        if parsed.path.startswith(prefix) and parsed.path.endswith("/mcp/tools"):
            resource = parsed.path[len(prefix) : -len("/mcp/tools")]
            if resource in TOOLS:
                self._send(200, {"tools": TOOLS[resource]})
            else:
                self._send(404, {"error": "not found"})
            return
        self._send(404, {"error": "not found"})

    def do_POST(self):
        length = int(self.headers.get("content-length", "0"))
        body = json.loads(self.rfile.read(length).decode("utf-8"))
        self.server.a2a_bodies.append(body)
        reason = strict_a2a_error(body)
        if reason is not None:
            self.server.a2a_rejections.append(reason)
            self._send(400, {"error": {"code": -32600, "message": reason}})
            return
        tool = body["params"]["metadata"]["mcpTool"]
        self._send(
            200,
            {
                "result": {
                    "kind": "task",
                    "id": "t1",
                    "status": {"state": "completed"},
                    "artifacts": [
                        {
                            "name": "mcp.call",
                            "parts": [
                                {"type": "data", "data": {"result": {"answer": 42, "tool": tool}}}
                            ],
                        }
                    ],
                }
            },
        )


class BridgeTest(unittest.TestCase):
    def setUp(self):
        self.server = ThreadingHTTPServer(("127.0.0.1", 0), HubStub)
        self.server.a2a_bodies = []
        self.server.a2a_rejections = []
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()
        self.base = "http://127.0.0.1:{}".format(self.server.server_address[1])

    def tearDown(self):
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(timeout=5)

    def run_bridge(self, messages, resources=""):
        env = dict(os.environ)
        env.update(
            {
                "AGENTHUB_MCP_BASE_URL": self.base,
                "AGENTHUB_MCP_API_KEY": "test-key",
                "AGENTHUB_MCP_RESOURCES": resources,
                # agenthub is local: the bridge must bypass HTTP proxies.
                "HTTP_PROXY": "http://127.0.0.1:1",
                "HTTPS_PROXY": "http://127.0.0.1:1",
            }
        )
        lines = "".join(json.dumps(message) + "\n" for message in messages)
        proc = subprocess.run(
            [sys.executable, str(BRIDGE)],
            input=lines,
            text=True,
            capture_output=True,
            env=env,
            timeout=20,
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)
        responses = [json.loads(line) for line in proc.stdout.splitlines() if line.strip()]
        return {response["id"]: response for response in responses if "id" in response}

    def test_strict_decoder_rejects_the_v1210_kind_payload(self):
        """The contract is not a no-op: the pre-fix `kind` part fails to decode."""
        valid = {
            "jsonrpc": "2.0",
            "id": "hub-mcp-bridge-1",
            "method": "message/send",
            "params": {
                "message": {
                    "kind": "message",
                    "role": "user",
                    "messageId": "hub-mcp-bridge-1",
                    "parts": [{"type": "text", "text": "search_terms"}],
                },
                "metadata": {
                    "resourceId": "agentmem",
                    "mcpTool": "search_terms",
                    "mcpArgs": {},
                },
            },
        }
        self.assertIsNone(strict_a2a_error(valid))
        for bad_part in (
            {"kind": "text", "text": "search_terms"},
            {"type": "text", "kind": "text", "text": "search_terms"},
            {"type": "text"},
        ):
            broken = json.loads(json.dumps(valid))
            broken["params"]["message"]["parts"] = [bad_part]
            self.assertIsNotNone(
                strict_a2a_error(broken), "agenthub must reject part {}".format(bad_part)
            )

    def test_discovery_naming_filtering_and_a2a_contract(self):
        responses = self.run_bridge(
            [
                {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2024-11-05"}},
                {"jsonrpc": "2.0", "method": "notifications/initialized"},
                {"jsonrpc": "2.0", "id": 2, "method": "tools/list"},
                {
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "tools/call",
                    "params": {"name": "hub__agentmem__search_terms", "arguments": {"q": "x"}},
                },
            ]
        )
        self.assertEqual(
            responses[1]["result"]["serverInfo"]["name"], "agenthub-mcp-bridge"
        )
        tools = {tool["name"] for tool in responses[2]["result"]["tools"]}
        self.assertEqual(tools, {"hub__agentmem__search_terms", "hub__other__query"})
        self.assertEqual(self.server.a2a_rejections, [])
        self.assertEqual(len(self.server.a2a_bodies), 1)
        body = self.server.a2a_bodies[0]
        self.assertIsNone(strict_a2a_error(body))
        part = body["params"]["message"]["parts"][0]
        self.assertEqual(part["type"], "text")
        self.assertNotIn("kind", part)
        self.assertEqual(part, {"type": "text", "text": "search_terms"})
        self.assertEqual(body["params"]["metadata"]["resourceId"], "agentmem")
        self.assertEqual(body["params"]["metadata"]["mcpTool"], "search_terms")
        self.assertEqual(body["params"]["metadata"]["mcpArgs"], {"q": "x"})
        call = responses[3]["result"]
        self.assertFalse(call["isError"])
        self.assertEqual(json.loads(call["content"][0]["text"]), {"answer": 42, "tool": "search_terms"})

    def test_explicit_single_resource_uses_bare_names_and_filters_writes(self):
        responses = self.run_bridge(
            [
                {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}},
                {"jsonrpc": "2.0", "id": 2, "method": "tools/list"},
                {
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "tools/call",
                    "params": {"name": "put_knowledge", "arguments": {"concept_id": "x"}},
                },
            ],
            resources="agentmem",
        )
        tools = [tool["name"] for tool in responses[2]["result"]["tools"]]
        self.assertEqual(tools, ["search_terms"])
        denied = responses[3]["result"]
        self.assertTrue(denied["isError"], "a mutating tool is never offered or called")
        self.assertIn("unknown hub MCP tool", denied["content"][0]["text"])
        self.assertEqual(self.server.a2a_bodies, [], "no A2A call for a refused tool")

        responses = self.run_bridge(
            [
                {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}},
                {
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "tools/call",
                    "params": {"name": "search_terms", "arguments": {"q": "x"}},
                },
            ],
            resources="agentmem",
        )
        self.assertEqual(responses[2]["result"]["isError"], False)
        self.assertEqual(self.server.a2a_rejections, [])
        part = self.server.a2a_bodies[0]["params"]["message"]["parts"][0]
        self.assertEqual(part, {"type": "text", "text": "search_terms"})

    def test_failure_diagnostics_are_visible_when_the_bridge_is_unreachable(self):
        """An empty tools/list carries a reason on stderr and in _meta (v27 N27-3)."""
        closed = ThreadingHTTPServer(("127.0.0.1", 0), HubStub)
        dead_base = "http://127.0.0.1:{}".format(closed.server_address[1])
        closed.server_close()
        env = dict(os.environ)
        env.update(
            {
                "AGENTHUB_MCP_BASE_URL": dead_base,
                "AGENTHUB_MCP_API_KEY": "test-key",
                "AGENTHUB_MCP_RESOURCES": "agentmem",
            }
        )
        line = json.dumps({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}) + "\n"
        proc = subprocess.run(
            [sys.executable, str(BRIDGE)],
            input=line,
            text=True,
            capture_output=True,
            env=env,
            timeout=20,
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn("agenthub-mcp-bridge: WARNING: tools/list failed for agentmem", proc.stderr)
        self.assertIn("agenthub-mcp-bridge: WARNING: no MCP tools available", proc.stderr)
        response = json.loads(proc.stdout.strip())
        self.assertEqual(response["result"]["tools"], [])
        errors = response["result"]["_meta"]["agenthubBridgeErrors"]
        self.assertTrue(any("tools/list failed for agentmem" in err for err in errors))

    def test_protocol_edges_are_handled(self):
        responses = self.run_bridge(
            [
                "not json",
                {"jsonrpc": "2.0", "id": 1, "method": "ping"},
                {"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "missing"}},
                {"jsonrpc": "2.0", "id": 3, "method": "no/such/method"},
                {"jsonrpc": "2.0", "method": "notifications/cancelled"},
            ],
            resources="agentmem",
        )
        self.assertEqual(responses[1]["result"], {})
        self.assertTrue(responses[2]["result"]["isError"])
        self.assertEqual(responses[3]["error"]["code"], -32601)
        self.assertEqual(self.server.a2a_bodies, [])


if __name__ == "__main__":
    unittest.main()
