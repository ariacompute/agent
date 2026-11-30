//! Operation-level coverage for the browser tool family: every `browser_*`
//! command, its argument validation, the image override path, and the
//! `Unsupported` / `Engine` degradation branches.

use agent_browser::{
    browser_tools, default_browser, BrowserCatalog, BrowserEngine, BrowserError, BrowserKind,
    BrowserSandbox, BrowserToolHandler, Lookup,
};
use agent_core::context::{ContextStore, MemoryContextStore};
use agent_core::{ToolCall, ToolHandler};
use agent_sandbox::{ExecOutput, ExecSpec, Sandbox, SandboxError, SandboxHandle};
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// A sandbox double that answers every exec with a canned `runner.mjs` payload
/// and records the images it was asked to spawn.
///
/// It models a **compliant** runner by default: the `version` probe answers with
/// `RUNNER_PROTOCOL_MIN` and successful payloads carry `data.url`, exactly like
/// a freshly built image. `legacy` / `stale` / `no_url` model the images the
/// protocol gate exists to refuse.
struct FakeSandbox {
    response: String,
    /// The protocol the fake advertises. `None` = an image built before the
    /// version field existed.
    protocol: Option<u32>,
    /// Whether a successful payload carries `data.url`.
    reports_url: bool,
    exit_code: i32,
    stderr: String,
    /// `Some(reason)` makes the version probe fail with that reason.
    probe_error: Option<String>,
    spawned_images: Mutex<Vec<Option<String>>>,
    calls: AtomicUsize,
    execs: AtomicUsize,
    exec_error: bool,
}

impl FakeSandbox {
    fn new(response: &str) -> Arc<Self> {
        Self::with(
            response,
            Some(agent_browser::RUNNER_PROTOCOL_MIN),
            true,
            0,
            "",
        )
    }

    /// An image built before the runner was versioned: no `protocol`, no `url`.
    fn legacy(response: &str) -> Arc<Self> {
        Self::with(response, None, false, 0, "")
    }

    /// A runner that reports a protocol older than this build accepts.
    fn stale(response: &str) -> Arc<Self> {
        Self::with(
            response,
            Some(agent_browser::RUNNER_PROTOCOL_MIN - 1),
            true,
            0,
            "",
        )
    }

    /// A current runner that forgot to report the page URL.
    fn no_url(response: &str) -> Arc<Self> {
        Self::with(
            response,
            Some(agent_browser::RUNNER_PROTOCOL_MIN),
            false,
            0,
            "",
        )
    }

    fn with(
        response: &str,
        protocol: Option<u32>,
        reports_url: bool,
        exit_code: i32,
        stderr: &str,
    ) -> Arc<Self> {
        Arc::new(Self {
            response: response.to_string(),
            protocol,
            reports_url,
            exit_code,
            stderr: stderr.to_string(),
            probe_error: None,
            spawned_images: Mutex::new(Vec::new()),
            calls: AtomicUsize::new(0),
            execs: AtomicUsize::new(0),
            exec_error: false,
        })
    }

    /// A runner that exits non-zero and reports on stderr.
    fn failing(stderr: &str) -> Arc<Self> {
        Self::with(
            "",
            Some(agent_browser::RUNNER_PROTOCOL_MIN),
            true,
            2,
            stderr,
        )
    }

    /// A current runner that answers the version probe with an error (e.g. an
    /// image whose runner predates the op and says `unsupported`).
    fn probe_refused(reason: &str) -> Arc<Self> {
        Arc::new(Self {
            response: String::new(),
            protocol: Some(agent_browser::RUNNER_PROTOCOL_MIN),
            reports_url: true,
            exit_code: 0,
            stderr: String::new(),
            probe_error: Some(reason.to_string()),
            spawned_images: Mutex::new(Vec::new()),
            calls: AtomicUsize::new(0),
            execs: AtomicUsize::new(0),
            exec_error: false,
        })
    }

    /// A sandbox whose `exec` transport fails outright.
    fn exec_broken() -> Arc<Self> {
        Arc::new(Self {
            response: String::new(),
            protocol: Some(agent_browser::RUNNER_PROTOCOL_MIN),
            reports_url: true,
            exit_code: 0,
            stderr: String::new(),
            probe_error: None,
            spawned_images: Mutex::new(Vec::new()),
            calls: AtomicUsize::new(0),
            execs: AtomicUsize::new(0),
            exec_error: true,
        })
    }

    fn images(&self) -> Vec<Option<String>> {
        self.spawned_images.lock().unwrap().clone()
    }

    /// The JSON a real runner would print for this fixture, normalised to the
    /// protocol this fake advertises.
    fn payload(&self) -> String {
        let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&self.response) else {
            return self.response.clone();
        };
        let Some(object) = value.as_object_mut() else {
            return self.response.clone();
        };
        if let Some(protocol) = self.protocol {
            object.insert("protocol".into(), protocol.into());
        }
        let ok = object.get("ok").and_then(|v| v.as_bool()) == Some(true);
        if ok && self.reports_url {
            if let Some(data) = object.get_mut("data").and_then(|d| d.as_object_mut()) {
                data.entry("url")
                    .or_insert_with(|| serde_json::json!("https://example.com/"));
            }
        }
        value.to_string()
    }
}

#[async_trait::async_trait]
impl Sandbox for FakeSandbox {
    async fn spawn(&self, spec: &ExecSpec) -> Result<SandboxHandle, SandboxError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.spawned_images.lock().unwrap().push(spec.image.clone());
        Ok(SandboxHandle { id: "fake".into() })
    }
    async fn exec(
        &self,
        _handle: &SandboxHandle,
        cmd: &[String],
    ) -> Result<ExecOutput, SandboxError> {
        self.execs.fetch_add(1, Ordering::SeqCst);
        if self.exec_error {
            return Err(SandboxError::Io(std::io::Error::other(
                "exec transport broke",
            )));
        }
        let asks_for_version = cmd.iter().any(|arg| arg.contains(r#""op":"version""#));
        let stdout = if asks_for_version {
            match &self.probe_error {
                Some(error) => serde_json::json!({
                    "ok": false,
                    "error": error,
                    "protocol": self.protocol,
                })
                .to_string(),
                None => serde_json::json!({ "ok": true, "data": {}, "protocol": self.protocol })
                    .to_string(),
            }
        } else {
            self.payload()
        };
        Ok(ExecOutput {
            exit_code: self.exit_code,
            stdout,
            stderr: self.stderr.clone(),
        })
    }
    async fn destroy(&self, _handle: SandboxHandle) -> Result<(), SandboxError> {
        Ok(())
    }
}

/// `Box<dyn Sandbox>` adapter so a test keeps a handle on the double.
struct Shared(Arc<FakeSandbox>);

#[async_trait::async_trait]
impl Sandbox for Shared {
    async fn spawn(&self, spec: &ExecSpec) -> Result<SandboxHandle, SandboxError> {
        self.0.spawn(spec).await
    }
    async fn exec(
        &self,
        handle: &SandboxHandle,
        cmd: &[String],
    ) -> Result<ExecOutput, SandboxError> {
        self.0.exec(handle, cmd).await
    }
    async fn destroy(&self, handle: SandboxHandle) -> Result<(), SandboxError> {
        self.0.destroy(handle).await
    }
}

/// Tests never touch DNS: navigation targets resolve to a public address here.
fn public_lookup() -> Lookup {
    Arc::new(|_host: String| {
        Box::pin(async move { Ok(vec!["93.184.216.34:443".parse().unwrap()]) })
    })
}

fn sandbox(response: &str, kind: BrowserKind) -> Arc<BrowserSandbox> {
    sandbox_with(FakeSandbox::new(response), kind)
}

fn sandbox_with(inner: Arc<FakeSandbox>, kind: BrowserKind) -> Arc<BrowserSandbox> {
    Arc::new(BrowserSandbox::with_catalog_and_lookup(
        Box::new(Shared(inner)),
        BrowserCatalog::builtin(),
        kind,
        public_lookup(),
    ))
}

fn ctx() -> Arc<dyn ContextStore> {
    MemoryContextStore::new()
}

#[tokio::test]
async fn exec_transport_failures_map_to_browser_exec_errors() {
    let bs = Arc::new(BrowserSandbox::with_catalog_and_lookup(
        Box::new(Shared(FakeSandbox::exec_broken())),
        BrowserCatalog::builtin(),
        BrowserKind::Chromium,
        public_lookup(),
    ));
    let err = bs.navigate("https://acme.test").await.unwrap_err();
    assert!(matches!(err, BrowserError::Exec(_)), "{err:?}");
}

fn call(name: &str, arguments: serde_json::Value) -> ToolCall {
    ToolCall {
        id: "c".into(),
        name: name.into(),
        arguments,
    }
}

#[test]
fn default_browser_is_constructible() {
    let browser = default_browser();
    // The kind comes from the env (Chromium by default).
    assert_eq!(browser.kind(), BrowserCatalog::default_kind());
}

#[tokio::test]
async fn every_engine_operation_forwards_its_op() {
    let bs = sandbox(
        r#"{"ok":true,"data":{"title":"T","text":"body","screenshot":"AA"}}"#,
        BrowserKind::Chromium,
    );
    assert_eq!(bs.extract().await.unwrap().summary(), "title=T");
    assert_eq!(bs.click("#go").await.unwrap().data()["text"], "body");
    assert_eq!(bs.fill("#q", "rust").await.unwrap().data()["text"], "body");
    assert_eq!(bs.screenshot().await.unwrap().data()["screenshot"], "AA");
    assert_eq!(bs.evaluate("1+1").await.unwrap().data()["text"], "body");
    assert_eq!(bs.solve_captcha().await.unwrap().data()["text"], "body");
    // A second call reuses the cached container handle.
    assert_eq!(bs.extract().await.unwrap().data()["title"], "T");
}

#[tokio::test]
async fn empty_parameters_are_rejected_before_touching_the_engine() {
    let inner = FakeSandbox::new(r#"{"ok":true,"data":{}}"#);
    let bs = BrowserSandbox::with_catalog_and_lookup(
        Box::new(Shared(inner.clone())),
        BrowserCatalog::builtin(),
        BrowserKind::Chromium,
        public_lookup(),
    );
    assert!(matches!(
        bs.click("  ").await,
        Err(BrowserError::InvalidParam(_))
    ));
    assert!(matches!(
        bs.fill("", "x").await,
        Err(BrowserError::InvalidParam(_))
    ));
    assert!(matches!(
        bs.evaluate("").await,
        Err(BrowserError::InvalidParam(_))
    ));
    // Nothing was spawned for rejected calls.
    assert!(inner.images().is_empty());
}

#[tokio::test]
async fn evaluate_refuses_obvious_navigation_writes() {
    let inner = FakeSandbox::new(r#"{"ok":true,"data":{}}"#);
    let bs = BrowserSandbox::with_catalog_and_lookup(
        Box::new(Shared(inner.clone())),
        BrowserCatalog::builtin(),
        BrowserKind::Chromium,
        public_lookup(),
    );
    for js in [
        "location.href = 'http://10.0.0.5/admin'",
        "window.open('http://10.0.0.5/admin')",
    ] {
        let err = bs.evaluate(js).await.expect_err("navigation write refused");
        assert!(matches!(err, BrowserError::InvalidParam(_)));
    }
    assert!(inner.images().is_empty(), "no container was spawned");
    bs.evaluate("document.title")
        .await
        .expect("a read-only expression still works");
}

#[tokio::test]
async fn switch_to_records_an_image_override() {
    let inner = FakeSandbox::new(r#"{"ok":true,"data":{}}"#);
    let bs = BrowserSandbox::with_catalog_and_lookup(
        Box::new(Shared(inner.clone())),
        BrowserCatalog::builtin(),
        BrowserKind::Chromium,
        public_lookup(),
    );
    bs.switch_to(BrowserKind::Camoufox, Some("custom/camoufox:test".into()))
        .await
        .unwrap();
    assert_eq!(
        inner.images().last().cloned().unwrap(),
        Some("custom/camoufox:test".to_string())
    );
    assert_eq!(bs.kind(), BrowserKind::Camoufox);
}

#[tokio::test]
async fn engine_errors_round_trip_from_the_runner() {
    let bs = sandbox(r#"{"ok":false,"error":"boom"}"#, BrowserKind::Chromium);
    assert!(matches!(
        bs.extract().await,
        Err(BrowserError::Engine(msg)) if msg == "boom"
    ));
    // An error without a message still degrades to a readable reason.
    let bs = sandbox(r#"{"ok":false}"#, BrowserKind::Chromium);
    assert!(matches!(bs.extract().await, Err(BrowserError::Engine(_))));
    // Unsupported ops name the engine.
    let bs = sandbox(
        r#"{"ok":false,"error":"unsupported op for gosub"}"#,
        BrowserKind::Gosub,
    );
    assert!(matches!(
        bs.screenshot().await,
        Err(BrowserError::Unsupported(kind, _)) if kind == "gosub"
    ));
}

#[tokio::test]
async fn handler_covers_the_whole_tool_family() {
    let bs = sandbox(
        r#"{"ok":true,"data":{"title":"ACME","screenshot":"QUJD"}}"#,
        BrowserKind::Chromium,
    );
    let handler = BrowserToolHandler::new(bs.clone());
    let ctx = ctx();

    let navigated = handler
        .run(
            &call("browser_navigate", json!({"url": "https://acme.test"})),
            &ctx,
            "s",
        )
        .await;
    assert!(!navigated.is_error, "{}", navigated.content);
    assert!(navigated.content.contains("navigated to https://acme.test"));

    let extracted = handler
        .run(&call("browser_extract", json!({})), &ctx, "s")
        .await;
    assert!(!extracted.is_error, "{}", extracted.content);
    assert!(extracted.content.starts_with("extracted: title=ACME"));

    let clicked = handler
        .run(
            &call("browser_click", json!({"selector": "#go"})),
            &ctx,
            "s",
        )
        .await;
    assert!(!clicked.is_error, "{}", clicked.content);

    let filled = handler
        .run(
            &call("browser_fill", json!({"selector": "#q", "text": "rust"})),
            &ctx,
            "s",
        )
        .await;
    assert!(!filled.is_error, "{}", filled.content);
    assert!(filled.content.starts_with("filled #q"));

    let shot = handler
        .run(&call("browser_screenshot", json!({})), &ctx, "s")
        .await;
    assert!(!shot.is_error, "{}", shot.content);
    assert!(shot
        .content
        .contains("screenshot captured (4 base64 chars)"));
    // Short payloads are not truncated into the tool output.
    assert!(!shot.content.contains(": QUJD"));

    let evaluated = handler
        .run(&call("browser_evaluate", json!({"js": "1+1"})), &ctx, "s")
        .await;
    assert!(!evaluated.is_error, "{}", evaluated.content);

    let captcha = handler
        .run(&call("browser_solve_captcha", json!({})), &ctx, "s")
        .await;
    assert!(!captcha.is_error, "{}", captcha.content);
    assert!(captcha.content.starts_with("captcha: "));

    let switched = handler
        .run(
            &call(
                "browser_use",
                json!({"engine": "servo", "image": "custom/servo:1"}),
            ),
            &ctx,
            "s",
        )
        .await;
    assert!(!switched.is_error, "{}", switched.content);
    assert_eq!(bs.kind(), BrowserKind::Servo);

    // `browser_use` without an engine keeps the active one.
    let kept = handler
        .run(&call("browser_use", json!({})), &ctx, "s")
        .await;
    assert!(!kept.is_error, "{}", kept.content);
    assert_eq!(bs.kind(), BrowserKind::Servo);
}

#[tokio::test]
async fn handler_reports_bad_arguments_and_unknown_tools() {
    let bs = sandbox(r#"{"ok":true,"data":{}}"#, BrowserKind::Chromium);
    let handler = BrowserToolHandler::new(bs);
    let ctx = ctx();

    for (name, args, needle) in [
        ("browser_navigate", json!({}), "url required"),
        ("browser_click", json!({}), "selector required"),
        ("browser_fill", json!({}), "selector required"),
        ("browser_fill", json!({"selector": "#q"}), "text required"),
        ("browser_evaluate", json!({}), "js required"),
        (
            "browser_use",
            json!({"engine": "netscape"}),
            "unknown engine",
        ),
        ("browser_nope", json!({}), "unknown browser tool"),
    ] {
        let res = handler.run(&call(name, args), &ctx, "s").await;
        assert!(res.is_error, "{name} must fail");
        assert!(res.content.contains(needle), "{name}: {}", res.content);
        assert!(res.content.starts_with("ERROR: "), "{}", res.content);
    }
}

#[tokio::test]
async fn handler_renders_a_long_screenshot_snippet() {
    let payload = "A".repeat(80);
    let bs = sandbox(
        &format!(r#"{{"ok":true,"data":{{"screenshot":"{payload}"}}}}"#),
        BrowserKind::Chromium,
    );
    let handler = BrowserToolHandler::new(bs);
    let res = handler
        .run(&call("browser_screenshot", json!({})), &ctx(), "s")
        .await;
    assert!(!res.is_error, "{}", res.content);
    assert!(res.content.contains("(80 base64 chars)"), "{}", res.content);
    assert!(res.content.contains(&payload[..64]), "{}", res.content);
}

#[tokio::test]
async fn a_crashing_runner_surfaces_its_exit_status() {
    let bs = BrowserSandbox::with_catalog_and_lookup(
        Box::new(Shared(FakeSandbox::failing("node: not found\n"))),
        BrowserCatalog::builtin(),
        BrowserKind::Chromium,
        public_lookup(),
    );
    let err = bs
        .navigate("https://x.test")
        .await
        .expect_err("runner failed");
    assert!(
        matches!(err, BrowserError::Exec(msg) if msg.contains("exited 2") && msg.contains("node: not found"))
    );
}

#[tokio::test]
async fn browser_sandbox_delegates_the_sandbox_trait() {
    let inner = FakeSandbox::new(r#"{"ok":true,"data":{}}"#);
    let bs = BrowserSandbox::with_catalog_and_lookup(
        Box::new(Shared(inner.clone())),
        BrowserCatalog::builtin(),
        BrowserKind::Chromium,
        public_lookup(),
    );
    let spec = ExecSpec::command(vec!["node".into()]);
    let handle = bs.spawn(&spec).await.unwrap();
    assert_eq!(handle.id, "fake");
    let out = bs.exec(&handle, &["node".into()]).await.unwrap();
    assert_eq!(out.exit_code, 0);
    bs.destroy(handle).await.unwrap();
    assert_eq!(inner.images().len(), 1);
    // `Default` builds the same lazily-connected sandbox as `new`.
    let _ = BrowserSandbox::default();
}

/// v11 F2: an image built before the runner carried a protocol version omits
/// both `protocol` and `url`. Its results cannot be re-checked, so the control
/// plane must refuse it **before** the first op — not skip the re-check.
#[tokio::test]
async fn a_legacy_runner_is_refused_before_any_op_runs() {
    let inner = FakeSandbox::legacy(r#"{"ok":true,"data":{"title":"internal","text":"secret"}}"#);
    let bs = sandbox_with(inner.clone(), BrowserKind::Chromium);

    let err = bs
        .navigate("https://example.com")
        .await
        .expect_err("a versionless runner must be refused");
    assert!(
        matches!(&err, BrowserError::Protocol(m)
            if m.contains("protocol") && m.contains("crates/aria-agent-browser/docker/")),
        "{err}"
    );
    assert_eq!(
        inner.execs.load(Ordering::SeqCst),
        1,
        "only the version probe ran; the op never reached the page"
    );
    // The container was destroyed, so a retry cannot reuse it.
    let err = bs.extract().await.expect_err("still refused");
    assert!(matches!(err, BrowserError::Protocol(_)), "{err:?}");
}

#[tokio::test]
async fn a_runner_that_refuses_the_version_probe_is_refused() {
    let inner = FakeSandbox::probe_refused("unsupported op: version");
    let bs = sandbox_with(inner.clone(), BrowserKind::Chromium);
    let err = bs
        .navigate("https://example.com")
        .await
        .expect_err("a runner that cannot answer the handshake must not run an op");
    assert!(
        matches!(&err, BrowserError::Protocol(m)
            if m.contains("version probe") && m.contains("unsupported op: version")),
        "{err}"
    );
    assert_eq!(
        inner.execs.load(Ordering::SeqCst),
        1,
        "the probe was the only exec"
    );
}

#[tokio::test]
async fn a_downgraded_protocol_is_refused() {
    let inner = FakeSandbox::stale(r#"{"ok":true,"data":{"title":"internal"}}"#);
    let bs = sandbox_with(inner, BrowserKind::Chromium);
    let err = bs
        .extract()
        .await
        .expect_err("an old protocol must be refused");
    assert!(
        matches!(&err, BrowserError::Protocol(m) if m.contains("protocol 0")),
        "{err}"
    );
}

/// A current runner that reports success without the page URL would make the
/// control-plane re-check silently skip — the exact v10 F2 hole. It is a
/// protocol violation now, not "an older image staying compatible".
#[tokio::test]
async fn a_playwright_result_without_a_page_url_is_refused() {
    let inner = FakeSandbox::no_url(r#"{"ok":true,"data":{"title":"internal","text":"secret"}}"#);
    let bs = sandbox_with(inner, BrowserKind::Chromium);
    let err = bs
        .extract()
        .await
        .expect_err("an unre-checkable result must be refused");
    assert!(
        matches!(&err, BrowserError::Protocol(m) if m.contains("without `url`")),
        "{err}"
    );
}

/// Native engines keep no page across calls, so they legitimately report no
/// URL; the protocol handshake still applies to them.
#[tokio::test]
async fn a_native_engine_result_needs_no_page_url() {
    let inner = FakeSandbox::no_url(r#"{"ok":true,"data":{"title":"servo","text":"body"}}"#);
    let bs = sandbox_with(inner, BrowserKind::Servo);
    assert_eq!(bs.extract().await.unwrap().data()["text"], "body");
}

/// A non-public URL in the runner's report is still refused (v10 F2), and a
/// stale runner cannot be switched to: the previous engine stays active.
#[tokio::test]
async fn a_non_public_page_url_is_refused_and_a_stale_switch_rolls_back() {
    let bs = sandbox(
        r#"{"ok":true,"data":{"title":"admin","url":"http://127.0.0.1:8080/admin"}}"#,
        BrowserKind::Chromium,
    );
    let err = bs
        .extract()
        .await
        .expect_err("loopback content must never reach the model");
    assert!(
        matches!(&err, BrowserError::Engine(m) if m.contains("non-public") && m.contains("127.0.0.1")),
        "{err}"
    );

    let inner = FakeSandbox::legacy(r#"{"ok":true,"data":{}}"#);
    let bs = sandbox_with(inner, BrowserKind::Chromium);
    let err = bs
        .switch_to(BrowserKind::Camoufox, Some("custom/old:1".into()))
        .await
        .expect_err("a stale image must not become the active engine");
    assert!(matches!(err, BrowserError::Protocol(_)), "{err:?}");
    assert_eq!(
        bs.kind(),
        BrowserKind::Chromium,
        "the failed switch restores the previous engine"
    );
}

#[test]
fn tool_schemas_are_exposed() {
    let tools = browser_tools();
    let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
    assert!(names.contains(&"browser_navigate"));
    assert!(names.contains(&"browser_screenshot"));
    for tool in &tools {
        assert!(tool.parameters.is_object(), "{}", tool.name);
    }
}

/// v9 F8: the browser is an "internet" surface too, so `browser_navigate` runs
/// the same public-target gate as `web_fetch` — a loopback spelling must be
/// refused before the container is even spawned, or `browser_extract` would
/// read an internal page back to the model.
#[tokio::test]
async fn navigate_refuses_a_non_public_target_before_reaching_the_container() {
    let inner = FakeSandbox::new(r#"{"ok":true,"data":{}}"#);
    let bs = Arc::new(BrowserSandbox::with_catalog_and_lookup(
        Box::new(Shared(inner.clone())),
        BrowserCatalog::builtin(),
        BrowserKind::Chromium,
        public_lookup(),
    ));

    let err = bs
        .navigate("http://127.0.0.1:8080/admin")
        .await
        .expect_err("loopback must be refused");
    assert!(
        matches!(&err, BrowserError::InvalidParam(m) if m.contains("non-public") && m.contains("127.0.0.1")),
        "{err}"
    );
    assert_eq!(
        inner.calls.load(Ordering::SeqCst),
        0,
        "the container must not be spawned for a refused target"
    );
    assert!(inner.images().is_empty());

    let handler = BrowserToolHandler::new(bs);
    let res = handler
        .run(
            &call(
                "browser_navigate",
                json!({ "url": "http://169.254.169.254/latest/meta-data/" }),
            ),
            &ctx(),
            "s",
        )
        .await;
    assert!(res.is_error, "{}", res.content);
    assert!(res.content.contains("non-public"), "{}", res.content);
}
