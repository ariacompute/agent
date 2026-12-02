//! `agent-browser` — browser capability for the agent platform.
//!
//! Provides:
//! * [`BrowserKind`] / [`BrowserCatalog`] — the four Playwright‑driven browser
//!   engines and their container images (obscura, chromium, camoufox,
//!   lightpanda), with per‑engine env overrides.
//! * [`BrowserEngine`] — the stable operation contract (navigate / extract /
//!   click / fill / screenshot / evaluate / solve_captcha / switch_to).
//! * [`BrowserSandbox`] — a sandbox backend that runs a browser inside a
//!   container and forwards operations to `runner.mjs`.
//! * [`browser_tools`] / [`BrowserToolHandler`] — the tool family and the
//!   [`ToolHandler`](agent_core::ToolHandler) that routes `browser_*` calls.
//!
//! The agent runtime selects the browser sandbox via `sandbox_provider =
//! "browser"`; the cloud/FFI runtimes inject a `BrowserSandbox` as the
//! `ToolHandler` (see `docs/adr/0012-browser-sandbox.md`).

mod engine;
mod sandbox;
mod tools;

pub use engine::{
    BrowserCatalog, BrowserEngine, BrowserError, BrowserKind, BrowserOp, BrowserRequest,
    BrowserResponse, BrowserResult, BrowserSpec, RUNNER_PROTOCOL_MIN,
};
pub use sandbox::{ensure_public_resolution, BrowserSandbox, Lookup};
pub use tools::{browser_tools, BrowserToolHandler};

/// Convenience: build a [`BrowserSandbox`] with the default engine from the
/// `ARIACOMPUTE_BROWSER_ENGINE` env var (Chromium unless overridden).
pub fn default_browser() -> BrowserSandbox {
    BrowserSandbox::new()
}
