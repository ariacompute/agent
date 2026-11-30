# ADR-0016 — Tool execution pipeline, permission presets and fail-closed approvals

Status: Accepted.

## Context

Tool calls used to be dispatched directly: resolve the name, run it. Nothing
bounded the file system to a directory, `shell` accepted string interpolation, and
a deployment without an approval channel effectively auto-approved everything.
That is a silent privilege escalation, not a policy.

## Decision

Every tool call goes through five fixed stages, in this order:

1. **Resolve** — find the handler by name; an unknown tool is an error result.
2. **Preset check** — `PermissionPreset::{ReadOnly, WorkspaceWrite,
   DangerFullAccess}` decides whether the tool may run at all. `ReadOnly` allows
   only the read-only families (`fs_read`, `fs_list`, `job_output`, `team_status`,
   `subagent_list`, `schedule_list`, `ask_user`, …) and refuses mutations before
   any approval is consulted.
3. **Approval** — `ApprovalBroker::decide` returns `Allow`, `Deny { reason }` or
   `Unavailable { reason }`. **No broker, or `Unavailable`, means the call is
   refused** and the reason is fed back to the model as the tool result. There is
   no "assume yes" path, and no silent drop.
4. **Dispatch** — `ShellSeam` / `FsSeam` / `JobSeam` either run (argv arrays only,
   never shell strings) or report `Unsupported`/`Unavailable`. A family whose
   provider is missing is not offered at all. The **`browser_*` family** follows
   the same rule from the other side: its container always comes from the Docker
   backend (ADR-0012), so `sandbox_provider` does not decide whether the family
   exists. `BrowserToolHandler` is injected for every provider and
   `browser_tools()` is appended unconditionally, keeping the table and the
   handlers in step; `browser_navigate` additionally carries its own
   public-target gate (below).
5. **Post-process** — results above `TOOL_RESULT_MAX_BYTES` (default 64 KiB) are
   truncated and spilled to a file; the model receives a locator plus a retrieval
   hint, never the whole payload.

`SandboxPolicy` holds one root directory; `fs` canonicalises every path and
rejects `..`/symlink escapes outside it, and `shell`/`jobs` run with that same root
as their working directory. `web_fetch` refuses loopback/private/link-local hosts,
re-runs the same public-target check on every redirect hop (at most 5, because a
redirect moves the target after the initial check), caps response size, and only
accepts text content types.

The `web` family ships with the cloud binary: `aria-agent-cloud`'s `web` feature
is on by default and the image/release builds pass `--features web` explicitly.
`aria-agent-tools`' own default build stays network-free for the SDK carriers.
It is registered only when the tenant egress policy can actually serve a fetch
— an `allowlist` with a public-spelling host, or a `denylist` — so neither a
`deny_all` nor a list of only internal names offers two tools whose every call
would end in a denial (`app.rs::web_family_is_servable`, v9 F1 / v10 F3). Agent
assembly seeds the resolved policy from the tenant governance store, so a
runtime policy change also decides servability for the next agent (v10 F5).
Registering the family opens no egress by itself — every fetch still goes
through that policy (ADR-0025) — and
`web_search` stays `Unavailable` until `ARIA_WEB_SEARCH_URL` is set.

The gate is both lexical and resolved: `is_public_url` judges the spelling, and
the client is built with `agent_core::seams::dns_guard::PublicResolver`, which
only returns addresses the same rule accepts. The resolver's answer is the
address hyper dials, so a public name pointing at an internal address is refused
before the socket (with `no_proxy()`, since an `HTTP(S)_PROXY` would resolve the
name instead). A refused hop reports the reason *and* the refused URL to the
model, because the mapping walks the `reqwest` error's `source()` chain —
`Display` alone stops at "error following redirect for url (…)". The literal
terrain outside the gate (NAT64, 6to4, multicast, `240/4`, …) is listed in
`docs/adr/0028-a2a-server.md` §9.

The **other** way onto the network is the browser. `BrowserSandbox::navigate`
runs both halves before the container is spawned: the spelling gate and a
control-plane resolution check using the same `PublicResolver` rule as `web_*`
(v10 F1). Because a URL can also be reached by clicking, filling or evaluating
JS, the runner re-checks the page's actual URL after every op and the Rust side
re-checks the reported `url` again; a result from a non-public page is discarded
instead of being returned to the model (v10 F2). The governed sandbox network
(ADR-0024 / ADR-0025) is a third layer and still the only defence against a
rebind between the pre-spawn lookup and the container's own resolution. A
provider registered on the `web` seam elsewhere (for example in the dsh runtime)
must install both halves — the spelling check alone is the v8 N1 hole.

Approval is **synchronous**. A real human-in-the-loop would need a bidirectional
SSE channel and UI; until that exists, the honest answer is a refusal with a
reason.

## Consequences

* Three fail-closed cases are unit-tested: no approval provider, no `web`
  provider, no `fs` root.
* Deployments that want unattended mutation must say so explicitly
  (`approval_mode = auto` + a write preset) — a documented trust decision, not a
  default.
* The model always learns *why* a call was refused, so it can adapt instead of
  retrying blindly.
* Tool result truncation keeps context windows predictable.
