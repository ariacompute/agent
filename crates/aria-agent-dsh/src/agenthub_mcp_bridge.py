#!/usr/bin/env python3
"""Minimal MCP stdio bridge for MCP resources bound to an agenthub agent.

The Rust hub MCP bridge already discovers, filters and calls these tools for the
native loop.  A dsh child drives its own native tool table, so it needs the same
surface over MCP.  This script deliberately reuses agenthub's A2A tool-call
contract: the child never holds the agentmem credential, and only read-only
tools are advertised.

Environment (all injected by the dsh profile patch):
  AGENTHUB_MCP_BASE_URL    agenthub base URL, e.g. http://host.docker.internal:3500
  AGENTHUB_MCP_API_KEY     agenthub API key used for the resource calls
  AGENTHUB_MCP_RESOURCES   comma-separated MCP resource ids; empty discovers all
"""

import json
import os
import re
import sys
import time
import urllib.error
import urllib.request

BASE = os.environ.get("AGENTHUB_MCP_BASE_URL", "").rstrip("/")
KEY = os.environ.get("AGENTHUB_MCP_API_KEY", "")
RESOURCES = [
    part.strip()
    for part in os.environ.get("AGENTHUB_MCP_RESOURCES", "").split(",")
    if part.strip()
]

# Keep this list in sync with hub_mcp.rs::MUTATING_TOOLS.  Mutating tools are
# never offered by this bridge: the dsh path has no approval broker wired into
# the MCP transport.
MUTATING_TOOLS = {
    "put_knowledge",
    "put_graph_node",
    "append_graph_edge",
    "run_computation",
    "rebuild_graph_index",
}

TOOLS = {}
_ROUTES = {}
_FAILURES = []
_EXPIRES_AT = 0.0
TOOL_TTL = 60.0
BOUND_RESOURCES = list(RESOURCES)
# agenthub is a local service; never route these calls through HTTP_PROXY.
_OPENER = urllib.request.build_opener(urllib.request.ProxyHandler({}))


def _warn(message, record=True):
    """Record a bridge failure on stderr and in the tools/list diagnostics."""
    line = "agenthub-mcp-bridge: WARNING: {}".format(message)
    print(line, file=sys.stderr)
    if record and len(_FAILURES) < 5:
        _FAILURES.append(line)


def _clean(value):
    return re.sub(r"[^A-Za-z0-9]", "_", value)


def _prefix(resource):
    return resource.replace("_", "_u").replace("-", "_d").replace(".", "_p")


def _tool_name(resource, tool):
    clean = _clean(tool)
    # dsh hashes long MCP names. With one bound resource the raw tool name is
    # unambiguous and stays readable (mcp__agenthub__graph_retrieve).
    if len(BOUND_RESOURCES) <= 1:
        return clean
    return "hub__{}__{}".format(_prefix(resource), clean)


def _headers():
    headers = {"content-type": "application/json", "accept": "application/json"}
    if KEY:
        headers["authorization"] = "Bearer " + KEY
    return headers


def _request(method, path, payload=None):
    url = BASE + path
    data = None if payload is None else json.dumps(payload).encode("utf-8")
    req = urllib.request.Request(url, data=data, headers=_headers(), method=method)
    with _OPENER.open(req, timeout=90) as response:
        return json.loads(response.read().decode("utf-8"))


def _discover_resources():
    try:
        payload = _request("GET", "/api/resources?kind=mcp")
    except Exception as exc:
        _warn("resource discovery failed: {}".format(exc))
        return []
    found = []
    for row in payload.get("resources") or []:
        if row.get("kind") != "mcp":
            continue
        rid = row.get("id")
        if not isinstance(rid, str) or rid in (".", ".."):
            continue
        if not re.fullmatch(r"[A-Za-z0-9._-]{1,64}", rid):
            continue
        if rid not in found:
            found.append(rid)
    return found


def _refresh_tools():
    global TOOLS, _ROUTES, _FAILURES, _EXPIRES_AT, BOUND_RESOURCES
    if TOOLS and time.time() < _EXPIRES_AT:
        return
    _FAILURES = []
    tools = []
    routes = {}
    resources = RESOURCES or _discover_resources()
    BOUND_RESOURCES = resources
    for resource in resources:
        try:
            payload = _request("GET", "/api/resources/{}/mcp/tools".format(resource))
        except Exception as exc:  # an unreachable binding must not kill the bridge
            _warn("tools/list failed for {}: {}".format(resource, exc))
            continue
        for raw in payload.get("tools") or []:
            name = raw.get("name")
            if not name or name in MUTATING_TOOLS:
                continue
            exposed = _tool_name(resource, name)
            if exposed in routes:
                continue
            tools.append(
                {
                    "name": exposed,
                    "description": "[via agenthub:{}] {}".format(
                        resource, raw.get("description") or ""
                    ),
                    "inputSchema": raw.get("inputSchema") or {"type": "object"},
                }
            )
            routes[exposed] = (resource, name)
    TOOLS = {tool["name"]: tool for tool in tools}
    _ROUTES = routes
    _EXPIRES_AT = time.time() + TOOL_TTL


def _call_tool(name, arguments):
    _refresh_tools()
    route = _ROUTES.get(name)
    if route is None:
        return "ERROR [hub_mcp] unknown hub MCP tool", True
    resource, tool = route
    payload = {
        "jsonrpc": "2.0",
        "id": "hub-mcp-bridge-{}".format(int(time.time() * 1_000_000)),
        "method": "message/send",
        "params": {
            "message": {
                "kind": "message",
                "role": "user",
                "messageId": "hub-mcp-bridge-{}".format(int(time.time() * 1_000_000)),
                "parts": [{"type": "text", "text": tool}],
            },
            "metadata": {
                "resourceId": resource,
                "mcpTool": tool,
                "mcpArgs": arguments or {},
            },
        },
    }
    try:
        envelope = _request("POST", "/a2a", payload)
    except Exception as exc:
        return "ERROR [hub_mcp] agenthub A2A unreachable: {}".format(exc), True
    if envelope.get("error"):
        return "ERROR [hub_mcp] agenthub A2A error: {}".format(envelope["error"]), True
    task = envelope.get("result") or {}
    status = (task.get("status") or {}).get("state")
    if status != "completed":
        return "ERROR [hub_mcp] agenthub A2A {}: {}".format(status, task), True
    for artifact in task.get("artifacts") or []:
        if artifact.get("name") != "mcp.call":
            continue
        for part in artifact.get("parts") or []:
            data = part.get("data") if isinstance(part, dict) else None
            if isinstance(data, dict) and "result" in data:
                return json.dumps(data["result"], ensure_ascii=False), False
    return json.dumps({"status": "completed", "artifacts": task.get("artifacts") or []}, ensure_ascii=False), False


def _send(message):
    sys.stdout.write(json.dumps(message, ensure_ascii=False) + "\n")
    sys.stdout.flush()


def main():
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            request = json.loads(line)
        except json.JSONDecodeError:
            continue
        if not isinstance(request, dict):
            continue
        method = request.get("method")
        request_id = request.get("id")
        if method == "notifications/initialized" or method == "notifications/cancelled":
            continue
        if method == "initialize":
            params = request.get("params") if isinstance(request.get("params"), dict) else {}
            _send(
                {
                    "jsonrpc": "2.0",
                    "id": request_id,
                    "result": {
                        "protocolVersion": params.get("protocolVersion") or "2024-11-05",
                        "capabilities": {"tools": {}},
                        "serverInfo": {"name": "agenthub-mcp-bridge", "version": "1.0.0"},
                    },
                }
            )
            continue
        if method == "ping":
            _send({"jsonrpc": "2.0", "id": request_id, "result": {}})
            continue
        if method == "tools/list":
            _refresh_tools()
            result = {"tools": list(TOOLS.values())}
            if _FAILURES:
                # An empty tool list is otherwise indistinguishable from an
                # agenthub with no MCP resources; surface the reason to callers
                # and to the operator log (v27 N27-3).
                if not TOOLS:
                    _warn("no MCP tools available: {}".format("; ".join(_FAILURES[:3])), record=False)
                result["_meta"] = {"agenthubBridgeErrors": list(_FAILURES)}
            _send({"jsonrpc": "2.0", "id": request_id, "result": result})
            continue
        if method == "tools/call":
            params = request.get("params") if isinstance(request.get("params"), dict) else {}
            text, is_error = _call_tool(params.get("name"), params.get("arguments"))
            _send(
                {
                    "jsonrpc": "2.0",
                    "id": request_id,
                    "result": {
                        "content": [{"type": "text", "text": text}],
                        "isError": is_error,
                    },
                }
            )
            continue
        if request_id is not None:
            _send(
                {
                    "jsonrpc": "2.0",
                    "id": request_id,
                    "error": {"code": -32601, "message": "method not found: {}".format(method)},
                }
            )


if __name__ == "__main__":
    main()
