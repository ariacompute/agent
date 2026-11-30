# ADR-0012: Browser Sandbox

## Status

Accepted.

## Context

The agent needs to operate a real browser from within its execution sandbox so it
can navigate, scrape, interact with, and solve anti‑bot challenges on web pages.
Six engines were evaluated as references:

- **servo** — Rust browser engine (WIP).
- **obscura** — anti‑bot / stealth layer (Chromium‑based fingerprint evasion).
- **Chromium / Playwright** (+ `playwright-captcha`) — most mature automation backend.
- **gosub-engine** — Rust browser engine (WIP).
- **camoufox** — Firefox‑based anti‑detect browser (Playwright compatible).
- **lightpanda** — lightweight headless browser purpose‑built for AI agents.

We must support **all six** as independently deployable container images and let the
agent **dynamically select / switch** the active engine at runtime. The capability
must not break the frozen `AgentEvent` streaming contract (rule 9) or the FFI
boundary (rule 2), and it must reuse the existing Docker/Kata sandbox container path
and its resource limits.

## Decision

1. **A new crate `aria-agent-browser`** holds the browser capability so the heavy
   engine code is isolated from `agent-core` (which exposes only the abstract
   `ToolHandler`). This matches the existing "one capability per crate" layout.
2. **`BrowserCatalog`** maps each `BrowserKind` (servo, obscura, chromium, gosub,
   camoufox, lightpanda) to a container image, with `ARIACOMPUTE_BROWSER_IMAGE_<KIND>`
   overrides and a `ARIACOMPUTE_BROWSER_ENGINE` default (Chromium). Unrecognized
   values fall back without panicking.
3. **A single `runner.mjs`** is baked into every image. It reads a JSON op on its
   command line (`{"engine","op":{...}}`) and writes a JSON result
   (`{"ok","data","error"}`). This keeps the Rust side engine‑agnostic: it only
   spawns a container and forwards ops. Native engines (Servo/Gosub) return
   `unsupported` for interactive ops instead of panicking.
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
   sandbox network (ADR-0024 / ADR-0025) remains a third layer. Images must be
   rebuilt from `docker/runner.mjs` for the runner-side check to be active.

## Consequences

- Six browser engines are selectable, each as its own sandbox container image, with
  runtime switching and graceful degradation for native engines.
- `agent-core` depends only on the abstract `ToolHandler`; browser code is fully
  quarantined in `aria-agent-browser`.
- The frozen streaming/SSE contract and the FFI boundary are preserved.
- `Browser` follows the "constructed by the runtime, injected via
  `with_handlers`" pattern, which is also how the `sandbox` seam is registered in
  the plugin registry (ADR-0014).
- New tool families can be added in the future by implementing `ToolHandler` only.
