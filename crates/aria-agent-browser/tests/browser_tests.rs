//! Integration tests for the browser capability: engine/catalog, sandbox op
//! forwarding, graceful `Unsupported` degradation, no‑daemon safety, dynamic
//! `switch_to` (success + rollback), and `BrowserToolHandler` routing.

use agent_browser::{
    BrowserCatalog, BrowserEngine, BrowserError, BrowserKind, BrowserSandbox, BrowserToolHandler,
    Lookup,
};
use agent_core::context::MemoryContextStore;
use agent_core::{ToolCall, ToolHandler, ToolResult};
use agent_sandbox::{ExecOutput, ExecSpec, Sandbox, SandboxError, SandboxHandle};
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

/// A sandbox double that returns a canned `runner.mjs` JSON response for every
/// exec, and whose spawn can be made to fail (to simulate a missing daemon or a
/// failed `switch_to`).
struct FakeSandbox {
    response: String,
    fail_from: usize,
    calls: Arc<AtomicUsize>,
}

impl FakeSandbox {
    fn ok(response: &str) -> Self {
        Self {
            response: response.to_string(),
            fail_from: usize::MAX,
            calls: Arc::new(AtomicUsize::new(0)),
        }
    }
    /// Spawn fails once `spawn` has been called `fail_from` times or more.
    fn fail_after(response: &str, fail_from: usize) -> Self {
        Self {
            response: response.to_string(),
            fail_from,
            calls: Arc::new(AtomicUsize::new(0)),
        }
    }
    /// A handle on the spawn counter, kept after the sandbox is moved.
    fn spawns(&self) -> Arc<AtomicUsize> {
        self.calls.clone()
    }

    /// The JSON a compliant runner would print: the fixture plus the protocol
    /// version, and a page URL when the fixture is a success without one (a
    /// Playwright success that omits `url` is refused by the sandbox).
    fn payload(&self) -> String {
        let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&self.response) else {
            return self.response.clone();
        };
        if let Some(object) = value.as_object_mut() {
            object.insert("protocol".into(), agent_browser::RUNNER_PROTOCOL_MIN.into());
            let ok = object.get("ok").and_then(|v| v.as_bool()) == Some(true);
            if ok {
                if let Some(data) = object.get_mut("data").and_then(|d| d.as_object_mut()) {
                    data.entry("url")
                        .or_insert_with(|| json!("https://example.com/"));
                }
            }
        }
        value.to_string()
    }
}

#[async_trait::async_trait]
impl Sandbox for FakeSandbox {
    async fn spawn(&self, _spec: &ExecSpec) -> Result<SandboxHandle, SandboxError> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        if n >= self.fail_from {
            Err(SandboxError::NotConfigured("no daemon".into()))
        } else {
            Ok(SandboxHandle { id: "fake".into() })
        }
    }
    async fn exec(
        &self,
        _handle: &SandboxHandle,
        cmd: &[String],
    ) -> Result<ExecOutput, SandboxError> {
        let asks_for_version = cmd.iter().any(|arg| arg.contains(r#""op":"version""#));
        let stdout = if asks_for_version {
            json!({
                "ok": true,
                "data": {},
                "protocol": agent_browser::RUNNER_PROTOCOL_MIN,
            })
            .to_string()
        } else {
            self.payload()
        };
        Ok(ExecOutput {
            exit_code: 0,
            stdout,
            stderr: String::new(),
        })
    }
    async fn destroy(&self, _handle: SandboxHandle) -> Result<(), SandboxError> {
        Ok(())
    }
    async fn exec_attached(
        &self,
        _handle: &SandboxHandle,
        spec: &agent_sandbox::AttachedSpec,
    ) -> Result<agent_sandbox::AttachedExec, SandboxError> {
        Ok(agent_sandbox::AttachedExec {
            exec_id: spec.command.join(" "),
            stdin: Box::pin(tokio::io::sink()),
            output: Box::pin(futures::stream::empty()),
        })
    }
    async fn copy_in(
        &self,
        _handle: &SandboxHandle,
        _target: &str,
        _tar: Vec<u8>,
    ) -> Result<(), SandboxError> {
        Ok(())
    }
    async fn has_image(&self, _image: &str) -> Result<bool, SandboxError> {
        Ok(true)
    }
}

/// Tests never touch DNS: navigation targets resolve to a public address here.
fn public_lookup() -> Lookup {
    Arc::new(|_host: String| {
        Box::pin(async move { Ok(vec!["93.184.216.34:443".parse().unwrap()]) })
    })
}

fn sandbox_with(response: &str, kind: BrowserKind) -> Arc<BrowserSandbox> {
    Arc::new(BrowserSandbox::with_catalog_and_lookup(
        Box::new(FakeSandbox::ok(response)),
        BrowserCatalog::builtin(),
        kind,
        public_lookup(),
    ))
}

#[test]
fn construct_without_daemon_never_panics() {
    // Construction is lazy; no Docker connection is attempted.
    let _ = BrowserSandbox::new();
}

#[tokio::test]
async fn sandbox_methods_delegate_to_the_wrapped_backend() {
    // `BrowserSandbox` is a drop-in `Sandbox`; the three optional capabilities
    // must reach the inner backend instead of degrading to `Unsupported`.
    let bs = sandbox_with(r#"{"ok":true}"#, BrowserKind::Chromium);
    let handle = SandboxHandle { id: "fake".into() };
    assert!(bs.has_image("browser:latest").await.unwrap());
    bs.copy_in(&handle, "/aria/session", Vec::new())
        .await
        .unwrap();
    let attached = bs
        .exec_attached(
            &handle,
            &agent_sandbox::AttachedSpec::command(vec!["node".into()]),
        )
        .await
        .unwrap();
    assert_eq!(attached.exec_id, "node");
}

#[tokio::test]
async fn navigate_forwards_op_and_parses_result() {
    let bs = sandbox_with(
        r#"{"ok":true,"data":{"title":"Example Domain"}}"#,
        BrowserKind::Chromium,
    );
    let r = bs
        .navigate("https://example.com")
        .await
        .expect("navigate ok");
    assert!(r.summary().contains("Example Domain"));
}

#[tokio::test]
async fn resolution_gate_refuses_a_private_name_before_spawning() {
    let inner = FakeSandbox::ok(r#"{"ok":true,"data":{}}"#);
    let spawns = inner.spawns();
    let private: Lookup = Arc::new(|_host: String| {
        Box::pin(async move { Ok(vec!["127.0.0.1:443".parse().unwrap()]) })
    });
    let bs = BrowserSandbox::with_catalog_and_lookup(
        Box::new(inner),
        BrowserCatalog::builtin(),
        BrowserKind::Chromium,
        private,
    );
    let err = bs
        .navigate("https://public-spelling.test")
        .await
        .expect_err("a name pointing at loopback must be refused");
    assert!(matches!(err, BrowserError::InvalidParam(_)));
    assert_eq!(spawns.load(Ordering::SeqCst), 0, "no container was spawned");
}

#[tokio::test]
async fn a_public_name_reaches_the_runner() {
    let inner = FakeSandbox::ok(r#"{"ok":true,"data":{"url":"https://example.com"}}"#);
    let spawns = inner.spawns();
    let bs = BrowserSandbox::with_catalog_and_lookup(
        Box::new(inner),
        BrowserCatalog::builtin(),
        BrowserKind::Chromium,
        public_lookup(),
    );
    bs.navigate("https://example.com")
        .await
        .expect("navigate ok");
    assert_eq!(spawns.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_runner_result_from_a_non_public_page_is_discarded() {
    // The URL did not come from `navigate`: evaluate / click / fill can move
    // the page after the navigation gate ran (v10 F2).
    let bs = sandbox_with(
        r#"{"ok":true,"data":{"text":"secret","url":"http://10.0.0.5/admin"}}"#,
        BrowserKind::Chromium,
    );
    let err = bs
        .extract()
        .await
        .expect_err("internal page content must not reach the model");
    assert!(matches!(err, BrowserError::Engine(_)));
    assert!(err.to_string().contains("10.0.0.5"));
}

#[tokio::test]
async fn empty_url_is_invalid_param() {
    let bs = sandbox_with(r#"{"ok":true,"data":{}}"#, BrowserKind::Chromium);
    assert!(matches!(
        bs.navigate("").await,
        Err(BrowserError::InvalidParam(_))
    ));
}

#[tokio::test]
async fn unsupported_op_degrades_gracefully() {
    // The runner answers `unsupported` for ops an engine cannot perform; the
    // sandbox maps that to `BrowserError::Unsupported` instead of a hard error.
    let bs = sandbox_with(
        r#"{"ok":false,"error":"unsupported op click for chromium"}"#,
        BrowserKind::Chromium,
    );
    let err = bs
        .click("button")
        .await
        .expect_err("the runner refused the click");
    assert!(matches!(err, BrowserError::Unsupported(_, _)));
}

#[tokio::test]
async fn no_daemon_surfaces_spawn_error() {
    let bs = BrowserSandbox::with_catalog_and_lookup(
        Box::new(FakeSandbox::fail_after("", 0)),
        BrowserCatalog::builtin(),
        BrowserKind::Chromium,
        public_lookup(),
    );
    let err = bs.navigate("https://x.com").await.expect_err("no daemon");
    assert!(matches!(err, BrowserError::Spawn(_)));
}

#[tokio::test]
async fn switch_to_changes_active_engine() {
    let bs = sandbox_with(r#"{"ok":true,"data":{}}"#, BrowserKind::Chromium);
    bs.switch_to(BrowserKind::Camoufox, None)
        .await
        .expect("switch ok");
    assert_eq!(bs.kind(), BrowserKind::Camoufox);
}

#[tokio::test]
async fn switch_to_rolls_back_on_spawn_failure() {
    // First spawn (initial ensure) succeeds; the spawn triggered by switch_to
    // fails, so the engine must remain Chromium.
    let bs = BrowserSandbox::with_catalog_and_lookup(
        Box::new(FakeSandbox::fail_after("", 1)),
        BrowserCatalog::builtin(),
        BrowserKind::Chromium,
        public_lookup(),
    );
    // Prime the initial container.
    let _ = bs.navigate("https://x.com").await;
    let err = bs
        .switch_to(BrowserKind::Lightpanda, None)
        .await
        .expect_err("switch must fail");
    assert!(matches!(err, BrowserError::Spawn(_)));
    // Rollback: engine unchanged.
    assert_eq!(bs.kind(), BrowserKind::Chromium);
}

#[test]
fn handler_routes_browser_tools_only() {
    let h = BrowserToolHandler::new(Arc::new(BrowserSandbox::new()));
    assert!(h.handles("browser_navigate"));
    assert!(h.handles("browser_use"));
    assert!(h.handles("browser_solve_captcha"));
    assert!(!h.handles("shell"));
    assert!(!h.handles("fs_write"));
}

#[tokio::test]
async fn handler_runs_navigate_and_persists() {
    let bs = sandbox_with(
        r#"{"ok":true,"data":{"title":"ACME"}}"#,
        BrowserKind::Chromium,
    );
    let ctx: Arc<dyn agent_core::context::ContextStore> = MemoryContextStore::new();
    let handler = BrowserToolHandler::new(bs.clone());
    let call = ToolCall {
        id: "c1".into(),
        name: "browser_navigate".into(),
        arguments: json!({ "url": "https://acme.test" }),
    };
    let res: ToolResult = handler.run(&call, &ctx, "sess").await;
    assert!(!res.is_error, "got error: {}", res.content);
    assert!(res.content.contains("ACME"));
}

#[tokio::test]
async fn handler_switch_via_browser_use() {
    let bs = sandbox_with(r#"{"ok":true,"data":{}}"#, BrowserKind::Chromium);
    let kind_before = bs.kind();
    let ctx: Arc<dyn agent_core::context::ContextStore> = MemoryContextStore::new();
    let handler = BrowserToolHandler::new(bs.clone());
    let call = ToolCall {
        id: "c2".into(),
        name: "browser_use".into(),
        arguments: json!({ "engine": "lightpanda" }),
    };
    let res = handler.run(&call, &ctx, "sess").await;
    assert!(!res.is_error, "switch failed: {}", res.content);
    assert_eq!(bs.kind(), BrowserKind::Lightpanda);
    assert_eq!(kind_before, BrowserKind::Chromium);
}

#[tokio::test]
async fn handler_bubbles_engine_error() {
    let bs = sandbox_with(r#"{"ok":false,"error":"boom"}"#, BrowserKind::Chromium);
    let ctx: Arc<dyn agent_core::context::ContextStore> = MemoryContextStore::new();
    let handler = BrowserToolHandler::new(bs.clone());
    let call = ToolCall {
        id: "c3".into(),
        name: "browser_extract".into(),
        arguments: json!({}),
    };
    let res = handler.run(&call, &ctx, "sess").await;
    assert!(res.is_error);
    assert!(res.content.starts_with("ERROR:"));
}
