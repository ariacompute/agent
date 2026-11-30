//! `BrowserSandbox` — a sandbox backend that runs a browser inside a container
//! (reusing the existing Docker/Kata sandbox path for container lifecycle) and
//! forwards high‑level browser operations to a `runner.mjs` baked into the
//! image.
//!
//! The agent's *shell* fallback continues to use the regular Docker sandbox; the
//! `BrowserSandbox` is injected as a [`BrowserEngine`] behind a
//! [`ToolHandler`](agent_core::ToolHandler) (see `tools.rs`). It nonetheless
//! implements the `Sandbox` trait (delegating to its inner sandbox) so it can be
//! used as a drop‑in sandbox if ever needed.

use agent_sandbox::{DockerSandbox, ExecOutput, ExecSpec, Sandbox, SandboxError, SandboxHandle};
use async_trait::async_trait;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, RwLock};

use crate::engine::*;

/// Path of the runner inside every browser image.
pub const RUNNER_PATH: &str = "/runner/runner.mjs";

/// Keep the browser container alive between operations.
const KEEPALIVE_CMD: &[&str] = &["sleep", "infinity"];

/// A conservative **early failure** for `browser_evaluate`: a JS string that
/// writes a location or opens a window is a URL-carrying channel the navigate
/// gate cannot see (v10 F2).
///
/// This is an optimisation, **not** a security boundary: `location['href']`,
/// `window['open']`, `eval("loc"+"ation…")` and `innerHTML` injection all pass
/// this lexical check. The boundaries that hold are (1) the spelling +
/// resolution gate at navigate time, (2) [`check_runner_protocol`]'s runner,
/// which re-checks the page after every op, and (3) the same re-check on this
/// side in [`BrowserSandbox::op`]. Do not add more needles here expecting one
/// to become a boundary — see ADR-0012 §"the evaluate backstop".
fn contains_navigation_write(js: &str) -> bool {
    let compact: String = js
        .to_ascii_lowercase()
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    [
        "location=",
        "location.href=",
        "location.assign(",
        "location.replace(",
        "window.location",
        "document.location",
        "window.open(",
    ]
    .iter()
    .any(|needle| compact.contains(needle))
}

/// Enforce [`RUNNER_PROTOCOL_MIN`] on a response.
///
/// A missing version is the shape a pre-versioning image produces; an older one
/// is a downgraded runner. Both are refused with the rebuild instruction,
/// because a runner that cannot prove its protocol also cannot be trusted to
/// report the page it ended on (v11 F2).
fn check_runner_protocol(reported: Option<u32>, kind: BrowserKind) -> Result<(), BrowserError> {
    match reported {
        Some(version) if version >= RUNNER_PROTOCOL_MIN => Ok(()),
        other => {
            let found = other
                .map(|v| v.to_string())
                .unwrap_or_else(|| "none".into());
            Err(BrowserError::Protocol(format!(
                "the `{}` runner reports protocol {found}; this build executes protocol \
                 {RUNNER_PROTOCOL_MIN} or newer. Rebuild the image from \
                 crates/aria-agent-browser/docker/ (older images omit the page URL, so their \
                 results cannot be re-checked).",
                kind.as_str()
            )))
        }
    }
}

/// An address lookup, injected so tests can answer without touching DNS.
/// Production uses [`system_lookup`]; the address rule itself is shared with
/// `web_fetch` through [`agent_core::seams::dns_guard::PublicResolver`].
pub type Lookup = Arc<
    dyn Fn(String) -> Pin<Box<dyn Future<Output = std::io::Result<Vec<SocketAddr>>> + Send>>
        + Send
        + Sync,
>;

fn system_lookup() -> Lookup {
    Arc::new(|host: String| {
        Box::pin(async move {
            let addrs: Vec<SocketAddr> =
                tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            Ok(addrs)
        })
    })
}

/// The host of a URL that already passed `is_public_url`. `None` only for a
/// malformed URL, which the caller treats as a refusal.
fn url_host(url: &str) -> Option<String> {
    let rest = url.split_once("://")?.1;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = match authority.strip_prefix('[') {
        Some(stripped) => stripped.split_once(']')?.0,
        None => authority.split(':').next()?,
    };
    if host.is_empty() {
        None
    } else {
        Some(host.trim_end_matches('.').to_ascii_lowercase())
    }
}

/// The resolution half of the browser public-target gate. A literal address is
/// already judged by `is_public_url`; a name must resolve to at least one
/// address the shared `PublicResolver` accepts, otherwise the container is
/// never spawned. A DNS failure is a refusal, never a "try anyway".
pub async fn ensure_public_resolution(url: &str, lookup: &Lookup) -> Result<(), BrowserError> {
    let Some(host) = url_host(url) else {
        return Err(BrowserError::InvalidParam(format!(
            "refusing to navigate to a malformed URL: {url}"
        )));
    };
    if host.parse::<std::net::IpAddr>().is_ok() {
        return Ok(());
    }
    let addrs = lookup(host.clone())
        .await
        .map_err(|e| BrowserError::Engine(format!("DNS lookup for `{host}` failed: {e}")))?;
    agent_core::seams::dns_guard::PublicResolver::public_only()
        .filter(&host, addrs)
        .map_err(|reason| {
            BrowserError::InvalidParam(format!("refusing to navigate to {url}: {reason}"))
        })?;
    Ok(())
}

/// Manages a single browser container and translates browser operations into
/// `runner.mjs` invocations.
pub struct BrowserSandbox {
    inner: Box<dyn Sandbox>,
    catalog: BrowserCatalog,
    kind: RwLock<BrowserKind>,
    override_image: RwLock<Option<String>>,
    /// The live browser container handle (lazy; `None` until first op).
    handle: tokio::sync::Mutex<Option<SandboxHandle>>,
    /// Resolution gate for navigation targets (injectable in tests).
    lookup: Lookup,
}

impl BrowserSandbox {
    /// Build a browser sandbox using the default engine from
    /// `ARIACOMPUTE_BROWSER_ENGINE` (Chromium unless overridden).
    pub fn new() -> Self {
        Self::with_catalog(
            Box::new(DockerSandbox::new()),
            BrowserCatalog::builtin(),
            BrowserCatalog::default_kind(),
        )
    }

    /// Build with an explicit catalog and engine (used by the cloud/FFI runtimes).
    pub fn with_catalog(
        inner: Box<dyn Sandbox>,
        catalog: BrowserCatalog,
        kind: BrowserKind,
    ) -> Self {
        Self::with_catalog_and_lookup(inner, catalog, kind, system_lookup())
    }

    /// [`Self::with_catalog`] with an injected address lookup for tests.
    pub fn with_catalog_and_lookup(
        inner: Box<dyn Sandbox>,
        catalog: BrowserCatalog,
        kind: BrowserKind,
        lookup: Lookup,
    ) -> Self {
        Self {
            inner,
            catalog,
            kind: RwLock::new(kind),
            override_image: RwLock::new(None),
            handle: tokio::sync::Mutex::new(None),
            lookup,
        }
    }

    /// The container image for the active engine (override aware).
    fn image(&self) -> String {
        if let Some(img) = self.override_image.read().unwrap().clone() {
            return img;
        }
        self.catalog.image_for(self.kind())
    }

    /// Spawn the browser container if not already running; returns a clone of the
    /// handle. Never panics — a missing daemon surfaces as [`BrowserError::Spawn`].
    async fn ensure(&self) -> Result<SandboxHandle, BrowserError> {
        let mut guard = self.handle.lock().await;
        if let Some(h) = guard.clone() {
            return Ok(h);
        }
        let handle = self.spawn_browser().await?;
        *guard = Some(handle.clone());
        Ok(handle)
    }

    /// Spawn a fresh browser container from the active image, then prove the
    /// runner inside it speaks a protocol this build may execute.
    ///
    /// The probe runs **before any op**, so an image built before the version
    /// existed is refused while nothing has been navigated to yet — a stale
    /// runner's `url`-less results would otherwise be impossible to re-check
    /// (v11 F2). A failed probe tears the container down; it must never be
    /// reused.
    async fn spawn_browser(&self) -> Result<SandboxHandle, BrowserError> {
        let spec = ExecSpec {
            image: Some(self.image()),
            command: KEEPALIVE_CMD.iter().map(|s| s.to_string()).collect(),
            workdir: None,
            env: Vec::new(),
            timeout_ms: 60_000,
            // Left empty on purpose: a governed wrapper (`NetworkingSandbox`)
            // fills in the internal network, tenant labels and proxy env when
            // network enforcement is on. Writing values here would override the
            // deployment's choice, so the wrapper stays the single source.
            network: None,
            labels: Vec::new(),
            mounts: Vec::new(),
            hardening: agent_sandbox::SandboxHardening::default(),
            resources: None,
        };
        let handle = self
            .inner
            .spawn(&spec)
            .await
            .map_err(|e| BrowserError::Spawn(e.to_string()))?;
        match self.handshake(&handle).await {
            Ok(()) => Ok(handle),
            Err(error) => {
                let _ = self.inner.destroy(handle).await;
                Err(error)
            }
        }
    }

    /// Ask the runner which protocol it speaks. [`Self::execute`] enforces the
    /// same rule on the answer, so a runner that lies about the handshake is
    /// still caught per result.
    async fn handshake(&self, handle: &SandboxHandle) -> Result<(), BrowserError> {
        let req = BrowserRequest {
            engine: self.kind(),
            op: BrowserOp::Version {},
        };
        let res = self.execute(handle, &req).await?;
        if !res.ok {
            return Err(BrowserError::Protocol(format!(
                "the `{}` runner refused the version probe: {} — rebuild the image from \
                 crates/aria-agent-browser/docker/",
                self.kind().as_str(),
                res.error.unwrap_or_else(|| "no reason given".into())
            )));
        }
        Ok(())
    }

    /// Send one request and parse the answer, enforcing the protocol version on
    /// every response (not just the handshake).
    async fn execute(
        &self,
        handle: &SandboxHandle,
        req: &BrowserRequest,
    ) -> Result<BrowserResponse, BrowserError> {
        let json = serde_json::to_string(req)?;
        let cmd = vec!["node".to_string(), RUNNER_PATH.to_string(), json];
        let out: ExecOutput = self
            .inner
            .exec(handle, &cmd)
            .await
            .map_err(|e| BrowserError::Exec(e.to_string()))?;
        if out.exit_code != 0 {
            return Err(BrowserError::Exec(format!(
                "runner exited {}: {}",
                out.exit_code,
                out.stderr.trim()
            )));
        }
        let res: BrowserResponse = serde_json::from_str(&out.stdout).map_err(BrowserError::Json)?;
        check_runner_protocol(res.protocol, self.kind())?;
        Ok(res)
    }

    /// Tear down the active browser container (if any).
    async fn teardown(&self) {
        let mut guard = self.handle.lock().await;
        if let Some(h) = guard.take() {
            let _ = self.inner.destroy(h).await;
        }
    }

    /// Run one browser operation against the live container.
    async fn op(&self, op: BrowserOp) -> Result<BrowserResult, BrowserError> {
        let handle = self.ensure().await?;
        let req = BrowserRequest {
            engine: self.kind(),
            op,
        };
        let res = self.execute(&handle, &req).await?;
        if !res.ok {
            let reason = res.error.unwrap_or_else(|| "unknown browser error".into());
            if reason.to_ascii_lowercase().contains("unsupported") {
                return Err(BrowserError::Unsupported(
                    self.kind().as_str().into(),
                    reason,
                ));
            }
            return Err(BrowserError::Engine(reason));
        }
        // The runner reports the page it actually ended on after every op. If
        // that URL is non-public, the op reached an internal page through a
        // click / evaluate / fill and its content must never reach the model.
        //
        // A Playwright-backed result **without** `url` is a protocol violation,
        // not an old-but-compatible runner: the version handshake already proved
        // the image is current, so the missing field means the re-check would be
        // skipped — exactly the v10 F2 hole. Native engines (servo / gosub) keep
        // no page across calls and are exempt.
        match res.data.get("url").and_then(|v| v.as_str()) {
            Some(url) => {
                if !agent_core::seams::is_public_url(url) {
                    return Err(BrowserError::Engine(format!(
                        "refusing a browser result from a non-public URL: {url}"
                    )));
                }
            }
            None if self.kind().is_playwright() => {
                return Err(BrowserError::Protocol(format!(
                    "the `{}` runner returned a result without `url`; the page cannot be \
                     re-checked, so the result is refused",
                    self.kind().as_str()
                )))
            }
            None => {}
        }
        Ok(BrowserResult {
            ok: true,
            data: res.data,
        })
    }
}

impl Default for BrowserSandbox {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Sandbox for BrowserSandbox {
    async fn spawn(&self, spec: &ExecSpec) -> Result<SandboxHandle, SandboxError> {
        self.inner.spawn(spec).await
    }
    async fn exec(
        &self,
        handle: &SandboxHandle,
        cmd: &[String],
    ) -> Result<ExecOutput, SandboxError> {
        self.inner.exec(handle, cmd).await
    }
    async fn destroy(&self, handle: SandboxHandle) -> Result<(), SandboxError> {
        self.inner.destroy(handle).await
    }
    async fn exec_attached(
        &self,
        handle: &SandboxHandle,
        spec: &agent_sandbox::AttachedSpec,
    ) -> Result<agent_sandbox::AttachedExec, SandboxError> {
        self.inner.exec_attached(handle, spec).await
    }
    async fn copy_in(
        &self,
        handle: &SandboxHandle,
        target: &str,
        tar: Vec<u8>,
    ) -> Result<(), SandboxError> {
        self.inner.copy_in(handle, target, tar).await
    }

    async fn has_image(&self, image: &str) -> Result<bool, SandboxError> {
        self.inner.has_image(image).await
    }
}

#[async_trait]
impl BrowserEngine for BrowserSandbox {
    async fn navigate(&self, url: &str) -> Result<BrowserResult, BrowserError> {
        if url.trim().is_empty() {
            return Err(BrowserError::InvalidParam("url must not be empty".into()));
        }
        // Both halves of the public-target gate run before the container is
        // spawned: the spelling (`web_fetch` shares this one) and the address
        // it resolves to (the same `dns_guard` rule the HTTP client uses).
        // Neither half alone is enough: `localtest.me` is a public spelling
        // that points at loopback (v10 F1).
        if !agent_core::seams::is_public_url(url) {
            return Err(BrowserError::InvalidParam(format!(
                "refusing to navigate to a non-public URL: {url}"
            )));
        }
        ensure_public_resolution(url, &self.lookup).await?;
        self.op(BrowserOp::Navigate {
            url: url.to_string(),
        })
        .await
    }

    async fn extract(&self) -> Result<BrowserResult, BrowserError> {
        self.op(BrowserOp::Extract {}).await
    }

    async fn click(&self, selector: &str) -> Result<BrowserResult, BrowserError> {
        if selector.trim().is_empty() {
            return Err(BrowserError::InvalidParam(
                "selector must not be empty".into(),
            ));
        }
        self.op(BrowserOp::Click {
            selector: selector.to_string(),
        })
        .await
    }

    async fn fill(&self, selector: &str, text: &str) -> Result<BrowserResult, BrowserError> {
        if selector.trim().is_empty() {
            return Err(BrowserError::InvalidParam(
                "selector must not be empty".into(),
            ));
        }
        self.op(BrowserOp::Fill {
            selector: selector.to_string(),
            text: text.to_string(),
        })
        .await
    }

    async fn screenshot(&self) -> Result<BrowserResult, BrowserError> {
        self.op(BrowserOp::Screenshot {}).await
    }

    async fn evaluate(&self, js: &str) -> Result<BrowserResult, BrowserError> {
        if js.trim().is_empty() {
            return Err(BrowserError::InvalidParam("js must not be empty".into()));
        }
        if contains_navigation_write(js) {
            return Err(BrowserError::InvalidParam(
                "browser_evaluate must not navigate; use browser_navigate".into(),
            ));
        }
        self.op(BrowserOp::Evaluate { js: js.to_string() }).await
    }

    async fn solve_captcha(&self) -> Result<BrowserResult, BrowserError> {
        self.op(BrowserOp::SolveCaptcha {}).await
    }

    async fn switch_to(
        &self,
        kind: BrowserKind,
        image: Option<String>,
    ) -> Result<(), BrowserError> {
        // Tear down the current browser container.
        self.teardown().await;
        let prev = self.kind();
        *self.kind.write().unwrap() = kind;
        *self.override_image.write().unwrap() = image;
        // Bring up the new container eagerly; roll back on failure.
        match self.spawn_browser().await {
            Ok(h) => {
                *self.handle.lock().await = Some(h);
                Ok(())
            }
            Err(e) => {
                *self.kind.write().unwrap() = prev;
                *self.override_image.write().unwrap() = None;
                Err(e)
            }
        }
    }

    fn kind(&self) -> BrowserKind {
        *self.kind.read().unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixed(addrs: Vec<SocketAddr>) -> Lookup {
        Arc::new(move |_host: String| {
            let addrs = addrs.clone();
            Box::pin(async move { Ok(addrs) })
        })
    }

    #[test]
    fn host_extraction_covers_bracketed_and_malformed_urls() {
        assert_eq!(
            url_host("https://Example.COM.:8443/path?q=1"),
            Some("example.com".into())
        );
        assert_eq!(
            url_host("http://[2001:4860:4860::8888]/"),
            Some("2001:4860:4860::8888".into())
        );
        assert_eq!(url_host("not a url"), None);
        assert_eq!(url_host("https:///missing"), None);
        assert_eq!(url_host("http://[broken/"), None);
    }

    #[test]
    fn navigation_write_detector_ignores_whitespace_and_case() {
        assert!(contains_navigation_write(
            "window . location . href = 'http://10.0.0.5/'"
        ));
        assert!(contains_navigation_write("window.open('http://10.0.0.5/')"));
        assert!(!contains_navigation_write("document.title"));
    }

    #[tokio::test]
    async fn literal_addresses_skip_the_lookup() {
        // An empty answer would be refused if called; the literal never reaches it.
        let lookup = fixed(Vec::new());
        ensure_public_resolution("http://127.0.0.1:8080", &lookup)
            .await
            .expect("a literal is judged by the spelling gate instead");
    }

    #[tokio::test]
    async fn resolution_refuses_private_and_accepts_mixed_answers() {
        let private = fixed(vec!["127.0.0.1:443".parse().unwrap()]);
        assert!(matches!(
            ensure_public_resolution("https://example.com", &private).await,
            Err(BrowserError::InvalidParam(_))
        ));
        let mixed = fixed(vec![
            "10.0.0.5:443".parse().unwrap(),
            "93.184.216.34:443".parse().unwrap(),
        ]);
        ensure_public_resolution("https://example.com", &mixed)
            .await
            .expect("one public address is enough");
    }

    #[tokio::test]
    async fn lookup_failures_and_malformed_urls_are_refusals() {
        let broken: Lookup =
            Arc::new(|_host: String| Box::pin(async move { Err(std::io::Error::other("no dns")) }));
        assert!(matches!(
            ensure_public_resolution("https://example.com", &broken).await,
            Err(BrowserError::Engine(_))
        ));
        assert!(matches!(
            ensure_public_resolution("not a url", &broken).await,
            Err(BrowserError::InvalidParam(_))
        ));
    }

    #[tokio::test]
    async fn the_default_lookup_uses_the_shared_public_address_rule() {
        // `localhost` is answered by the host's resolver; no external DNS.
        let err = ensure_public_resolution("https://localhost", &system_lookup())
            .await
            .expect_err("loopback is not a public target");
        assert!(err.to_string().contains("non-public addresses"));
    }
}
