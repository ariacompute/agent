# ADR-0012: Browser Sandbox

## Status

Accepted.

## Context

The agent needs to operate a real browser from within its execution sandbox so it
can navigate, scrape, interact with, and solve anti‑bot challenges on web pages.
Four engines are supported:

- **obscura** — anti‑bot / stealth layer (Chromium‑based fingerprint evasion).
- **Chromium / Playwright** (+ `playwright-captcha`) — most mature automation backend.
- **camoufox** — Firefox‑based anti‑detect browser (Playwright compatible).
- **lightpanda** — lightweight headless browser purpose‑built for AI agents.

We must support **all four** as independently deployable container images and let the
agent **dynamically select / switch** the active engine at runtime. The capability
must not break the frozen `AgentEvent` streaming contract (rule 9) or the FFI
boundary (rule 2), and it must reuse the existing Docker/Kata sandbox container path
and its resource limits.

**Update (v14 F5).** Servo and Gosub were evaluated and then removed: their images
shipped the runner and address table but never built the engine binary, so
`navigate` / `extract` could never succeed. Keeping the names only advertised two
constructively unusable engines, so the catalog, the release matrices and the
runner's native path were deleted.

## Decision

1. **A new crate `aria-agent-browser`** holds the browser capability so the heavy
   engine code is isolated from `agent-core` (which exposes only the abstract
   `ToolHandler`). This matches the existing "one capability per crate" layout.
2. **`BrowserCatalog`** maps each `BrowserKind` (obscura, chromium, camoufox,
   lightpanda) to a container image, with `ARIACOMPUTE_BROWSER_IMAGE_<KIND>`
   overrides and a `ARIACOMPUTE_BROWSER_ENGINE` default (Chromium). Unrecognized
   values fall back without panicking.
3. **A single `runner.mjs`** is baked into every image. It reads a JSON op on its
   command line (`{"engine","op":{...}}`) and writes a JSON result
   (`{"ok","data","error"}`). This keeps the Rust side engine‑agnostic: it only
   spawns a container and forwards ops.
4. **`BrowserSandbox`** implements both `agent_sandbox::Sandbox` (delegating
   container lifecycle to the inner Docker/Kata sandbox) and `BrowserEngine`
   (navigate / extract / click / fill / screenshot / evaluate / solve_captcha /
   switch_to). It keeps one long‑lived browser container (`sleep infinity`) and
   reuses it across tool calls; ops are executed via `node /runner/runner.mjs`.
5. **`switch_to(kind, image?)`** tears down the current container and brings up the
   requested image; on spawn failure it rolls back to the previous engine so the
   session never drops.
6. **`browser_use { engine?, image? }`** is a tool that calls `switch_to`, enabling
   runtime switching from inside the agentic loop.
7. **`ToolHandler`** (new in `agent-core`) is the pluggable dispatch seam:
   `handles(name)` + `run(call, ctx, session) -> ToolResult`. `Agent::with_handlers`
   accepts a `Vec<Arc<dyn ToolHandler>>`; `run_event_stream` / `exec_tool_call`
   consult handlers **before** falling back to the default shell sandbox
   (`sandbox_exec`). The `AgentEvent` contract is unchanged.
8. **Provider wiring**: `agent-sandbox` gains `SandboxProvider::Browser` (parse /
   as_str), but `from_provider` returns `NotConfigured` because
   the `BrowserSandbox` lives in `aria-agent-browser`. The cloud runtime builds
   the browser backend itself (always over Docker) and injects the
   `BrowserToolHandler` via `Agent::with_handlers` **for every provider**;
   `sandbox_provider` only selects the backend for the agent's *shell* sandbox,
   which stays on Docker when `browser` is selected. The tool table therefore
   never lists a `browser_*` name no handler owns (ADR-0016 §4).
9. **Tools**: `browser_tools()` (browser_navigate / browser_extract / browser_click
   / browser_fill / browser_screenshot / browser_evaluate / browser_solve_captcha /
   browser_use) is appended to `agent_tools()` (cloud). No new FFI exports are
   introduced, so `just ffi` regeneration is **not** required.
   `browser_navigate` accepts **public `http(s)` targets only**, on both halves:
   `BrowserSandbox::navigate` applies `agent_core::seams::is_public_url` and a
   control-plane address lookup judged by `dns_guard::PublicResolver` before the
   container is spawned (v10 F1). A loopback / private / link-local spelling — or
   a public name that resolves to one — is refused before any image is pulled.
   The runner re-checks the actual page URL after every op and includes it in the
   response for a control-plane re-check, so implicit navigation through
   `browser_evaluate` / `click` / `fill` cannot make `browser_extract` read an
   internal page back to the model (v10 F2). A DNS rebind between the pre-spawn
   lookup and the container's own resolution is not eliminated; the governed
   sandbox network (ADR-0024 / ADR-0025) remains a third layer.

## Runner protocol

The runner and the control plane speak a **versioned** protocol, because the
whole re-check above is only as good as the runner that reports the URL:

- `docker/runner.mjs` prints `"protocol": 1` on every answer and
  `crates/aria-agent-browser/src/engine.rs` declares `RUNNER_PROTOCOL_MIN = 1`;
  `tests/runner_rules.rs` fails if the two numbers drift apart.
- Before the first op, `BrowserSandbox` sends `{"op":"version"}`. A runner that
  answers without a protocol (an image built before versioning) or with an older
  one is **refused and the container destroyed** — it never gets to navigate,
  and it is never reused.
- Every response is checked again, so a swapped or half-upgraded container cannot
  slip a result through. A success **must** carry `data.url`;
  a missing field is a protocol violation, not "an older image staying
  compatible".
- The error names `crates/aria-agent-browser/docker/` so the operator knows the
  fix is to rebuild the image.

`v11 F2` was the gap this closes: with no version negotiation, the control plane
could only `if let Some(url)` — a stale image silently skipped the re-check and
returned internal page content. Protocol 1 makes that state loud.

### One address rule

`docker/address-rules.json` is the **single** runtime source of the address rule
used inside the container; it mirrors `core/src/seams/web.rs::is_public_ip`
(v4 denies plus the v6 loopback / unspecified / unique-local / link-local set),
and `fold_ipv4_mapped` reproduces `Ipv6Addr::to_ipv4` so `::ffff:127.0.0.1` and
`::7f00:1` are judged as `127.0.0.1`. The runner implements no address logic of
its own; a missing or unparsable table is a hard error (never "no rules = allow
everything").

Two tests pin it from both sides against one shared corpus
(`docker/address-corpus.json`): `docker/runner.test.mjs` (node) for the
JavaScript matcher and `tests/runner_rules.rs` (cargo) for
`is_public_ip` **and** the table itself. Changing either implementation or the
table without the others is a red build. Aligning the runner with Rust means the
runner no longer denies `192.0.0.8`, `198.18.0.1`, multicast, `240/4`, NAT64
(`64:ff9b::/96`) or 6to4 (`2002::/16`) — the terrain ADR-0028 §9 records as
deliberately allowed. Tightening it is a one-table edit, not a third
implementation.

### The `evaluate` backstop is an early failure, not a boundary

`BrowserSandbox::evaluate` rejects JS that lexically writes a location or opens
a window (`location=`, `location.href=`, `location.assign(`, `location.replace(`,
`window.location`, `document.location`, `window.open(` after whitespace
stripping and lower-casing). It is an **optimisation**: it refuses the obvious
spelling before a container is touched, and it is trivially bypassed by
`location['href']`, `window['open']`, `eval("loc"+"ation…")` or
`document.body.innerHTML='<a href=…>'`.

The boundaries that actually hold are, in order:

1. the spelling + resolution gate in `navigate` (before any spawn);
2. the runner's post-op re-check of `page.url()`, which protocol 1 guarantees
   exists;
3. the control-plane re-check of the returned `url`.

Do not grow the lexical list expecting it to become a boundary (v11 F4). If the
list is bypassed, layers 2 and 3 still refuse the content — which is exactly why
they, not this list, are the security property.

## Consequences

- Four browser engines are selectable, each as its own sandbox container image,
  with runtime switching and safe rollback on a failed switch.
- `agent-core` depends only on the abstract `ToolHandler`; browser code is fully
  quarantined in `aria-agent-browser`.
- The frozen streaming/SSE contract and the FFI boundary are preserved.
- `Browser` follows the "constructed by the runtime, injected via
  `with_handlers`" pattern, which is also how the `sandbox` seam is registered in
  the plugin registry (ADR-0014).
- New tool families can be added in the future by implementing `ToolHandler` only.
