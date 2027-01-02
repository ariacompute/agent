//! Self-contained e2e against a real `dsh` binary and a local Anthropic Messages
//! mock. Unlike `e2e_live.rs`, this needs no gateway credentials and never fails
//! because an upstream trial quota is exhausted: it proves the protocol,
//! profile-patch and thinking-filter contract of the installed runtime.
//!
//! Gated, never part of the default run:
//!
//! ```text
//! ARIA_DSH_E2E_MOCK=1 DSH_BIN=/path/to/dsh \
//!   cargo test -p aria-agent-dsh --test e2e_mock -- --nocapture
//! ```
//!
//! A missing gate or binary is a loud skip, never a fabricated pass. Set
//! `ARIA_DSH_EXPECTED_VERSION` to assert a specific installed version; the
//! default is the pinned npm CLI version `0.4.1-alpha.2`.

#![cfg(unix)]

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aria_agent_dsh::event_map::{self, failure_detail, Mapped};
use aria_agent_dsh::sandbox::hub_mcp_patch;
use aria_agent_dsh::{no_bridge, DshConfig, DshRuntime, HarnessRuntime, ThinkingFilterProxy};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const DEFAULT_EXPECTED_VERSION: &str = "0.4.1-alpha.2";

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

fn skip_reason() -> Option<String> {
    if env("ARIA_DSH_E2E_MOCK").as_deref() != Some("1") {
        return Some("set ARIA_DSH_E2E_MOCK=1 to run the mock-gateway dsh e2e".into());
    }
    if env("DSH_BIN").is_none() {
        return Some("DSH_BIN is not set (point it at a real dsh executable)".into());
    }
    None
}

/// Loopback Anthropic Messages endpoint returning a short answer, with an
/// optional sealed thinking block so a two-turn replay exercises the redaction
/// filter as well as the normal turn framing.
struct MockGateway {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<Value>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for MockGateway {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl MockGateway {
    /// `redacted_thinking` is only valid when a `ThinkingFilterProxy` sits in
    /// front of the gateway; dsh itself rejects that block type.
    async fn start(redacted_thinking: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock gateway");
        let addr = listener.local_addr().expect("gateway addr");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&requests);
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let recorded = Arc::clone(&recorded);
                tokio::spawn(async move {
                    if let Err(e) = serve(stream, recorded, redacted_thinking).await {
                        eprintln!("mock gateway connection failed: {e}");
                    }
                });
            }
        });
        Self {
            addr,
            requests,
            task,
        }
    }

    fn root(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn requests(&self) -> Vec<Value> {
        self.requests.lock().expect("requests").clone()
    }
}

async fn serve(
    mut stream: TcpStream,
    requests: Arc<Mutex<Vec<Value>>>,
    redacted_thinking: bool,
) -> std::io::Result<()> {
    let (head, body) = read_request(&mut stream).await?;
    let target = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or("");
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    requests.lock().expect("requests").push(body.clone());
    if !target.ends_with("/messages") {
        let head = b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        stream.write_all(head).await?;
        return Ok(());
    }

    let mut frames = vec![
        r#"event: message_start
data: {"type":"message_start","message":{"id":"msg_mock","type":"message","role":"assistant","model":"deepseek-v4","content":[],"stop_reason":null,"usage":{"input_tokens":5,"output_tokens":0}}}"#
            .to_string(),
    ];
    let text_index = if redacted_thinking {
        frames.push(
            r#"event: content_block_start
data: {"type":"content_block_start","index":0,"content_block":{"type":"redacted_thinking","data":"sealed"}}"#
                .to_string(),
        );
        frames.push(
            r#"event: content_block_stop
data: {"type":"content_block_stop","index":0}"#
                .to_string(),
        );
        1
    } else {
        0
    };
    frames.extend([
        format!(
            "event: content_block_start\ndata: {{\"type\":\"content_block_start\",\"index\":{text_index},\"content_block\":{{\"type\":\"text\",\"text\":\"\"}}}}"
        ),
        format!(
            "event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":{text_index},\"delta\":{{\"type\":\"text_delta\",\"text\":\"PONG\"}}}}"
        ),
        format!(
            "event: content_block_stop\ndata: {{\"type\":\"content_block_stop\",\"index\":{text_index}}}"
        ),
        r#"event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":1}}"#
            .to_string(),
        r#"event: message_stop
data: {"type":"message_stop"}"#
            .to_string(),
    ]);
    let mut payload = Vec::new();
    for frame in frames {
        payload.extend_from_slice(format!("{frame}\n\n").as_bytes());
    }
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(&payload).await
}

async fn read_request(stream: &mut TcpStream) -> std::io::Result<(String, Vec<u8>)> {
    let mut buf = Vec::new();
    let head_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        let mut chunk = [0u8; 4096];
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Err(std::io::Error::other("connection closed before head"));
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let mut body = buf[head_end + 4..].to_vec();
    let length = head
        .lines()
        .skip(1)
        .filter_map(|line| line.split_once(':'))
        .find(|(key, _)| key.trim().eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.trim().parse::<usize>().ok())
        .unwrap_or(0);
    let mut rest = vec![0u8; length.saturating_sub(body.len())];
    stream.read_exact(&mut rest).await?;
    body.extend_from_slice(&rest);
    Ok((head, body))
}

fn test_config(bin: &str, root: &std::path::Path, session: &str, base_url: &str) -> DshConfig {
    let mut cfg = DshConfig::for_session(root, session, "deepseek-v4")
        .with_bin(bin)
        .with_permission_mode("read-only")
        .with_gateway_env(base_url, "sk-mock");
    cfg.init_timeout = Duration::from_secs(60);
    cfg.request_timeout = Duration::from_secs(120);
    cfg
}

async fn run_turn(runtime: &dyn HarnessRuntime, session: &str, prompt: &str) -> String {
    let mut rx = runtime
        .prompt(session, prompt)
        .await
        .expect("prompt is queued");
    let mut chunks: Vec<String> = Vec::new();
    let mut failures: Vec<String> = Vec::new();
    while let Some(frame) = rx.recv().await {
        if let Some(detail) = failure_detail(&frame) {
            failures.push(detail);
        }
        for mapped in event_map::map_notification(&frame) {
            match mapped {
                Mapped::Token { text } => {
                    if !text.is_empty() && chunks.last() != Some(&text) {
                        chunks.push(text);
                    }
                }
                Mapped::TurnEnd { reason } => {
                    assert_eq!(reason, "completed", "turn failed: {}", failures.join("\n"));
                    return chunks.join("\n");
                }
                Mapped::TurnFailed { message } | Mapped::Protocol { message } => {
                    panic!("dsh turn failed: {message}\n{}", failures.join("\n"));
                }
                _ => {}
            }
        }
    }
    panic!("stream ended without turn/end: {}", failures.join("\n"));
}

/// `dsh --version` and the generated MCP bridge patch must both be accepted by
/// the installed runtime (Cordis patch syntax changed in 0.4.0-rc.1).
#[test]
fn npm_cli_version_and_profile_patch_match_the_pinned_release() {
    if let Some(reason) = skip_reason() {
        eprintln!("skip: {reason}");
        return;
    }
    let bin = env("DSH_BIN").unwrap();
    let expected =
        env("ARIA_DSH_EXPECTED_VERSION").unwrap_or_else(|| DEFAULT_EXPECTED_VERSION.into());
    let tmp = tempfile::tempdir().expect("tempdir");

    let version = std::process::Command::new(&bin)
        .arg("--version")
        .env("DSH_HOME", tmp.path().join("version-home"))
        .output()
        .expect("run dsh --version");
    assert!(
        version.status.success(),
        "dsh --version failed: {}",
        String::from_utf8_lossy(&version.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&version.stdout).trim(), expected);

    let patch = tmp.path().join("mcp.patch.yml");
    std::fs::write(&patch, hub_mcp_patch("/opt/aria/agenthub_mcp_bridge.py"))
        .expect("write MCP bridge patch");
    let dump = std::process::Command::new(&bin)
        .args(["--profile", "sdk", "--patch"])
        .arg(&patch)
        .args(["--dump-config"])
        .env("DSH_HOME", tmp.path().join("patch-home"))
        .output()
        .expect("run dsh --dump-config");
    let composed = String::from_utf8_lossy(&dump.stdout);
    assert!(
        dump.status.success(),
        "sdk profile rejected the generated MCP bridge patch: {}",
        String::from_utf8_lossy(&dump.stderr)
    );
    assert!(
        composed.contains("mcp-server-agenthub")
            && composed.contains("/opt/aria/agenthub_mcp_bridge.py")
            && composed.contains("process.env.AGENTHUB_MCP_API_KEY"),
        "the composed profile must carry the MCP bridge patch: {composed}"
    );
}

#[tokio::test]
async fn mock_gateway_drives_a_real_dsh_turn() {
    if let Some(reason) = skip_reason() {
        eprintln!("skip: {reason}");
        return;
    }
    let bin = env("DSH_BIN").unwrap();
    let gateway = MockGateway::start(false).await;
    let root = tempfile::tempdir().expect("tempdir");
    let cfg = test_config(&bin, root.path(), "mock-e2e", &gateway.root());
    let runtime = DshRuntime::connect(cfg, no_bridge())
        .await
        .expect("dsh must complete the initialize handshake");

    let reply = run_turn(&runtime, "mock-e2e", "Reply with the single word: pong").await;
    assert_eq!(reply.trim(), "PONG");
    assert!(
        !gateway.requests().is_empty(),
        "the mock gateway saw no request"
    );
    runtime.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn mock_gateway_two_turns_through_the_thinking_filter_proxy() {
    if let Some(reason) = skip_reason() {
        eprintln!("skip: {reason}");
        return;
    }
    let bin = env("DSH_BIN").unwrap();
    let gateway = MockGateway::start(true).await;
    let proxy = ThinkingFilterProxy::start(&gateway.root())
        .await
        .expect("thinking filter proxy starts");
    let root = tempfile::tempdir().expect("tempdir");
    let cfg = test_config(&bin, root.path(), "mock-replay", &proxy.local_base_url());
    let runtime = DshRuntime::connect(cfg, no_bridge())
        .await
        .expect("dsh must complete the initialize handshake");

    let first = run_turn(
        &runtime,
        "mock-replay",
        "State the colour of the sky in one word.",
    )
    .await;
    assert_eq!(first.trim(), "PONG");
    // Turn two replays turn one's assistant message (including the redacted
    // block) as history; the proxy must keep it invisible to dsh.
    let second = run_turn(
        &runtime,
        "mock-replay",
        "State the colour of the sky again.",
    )
    .await;
    assert_eq!(second.trim(), "PONG");
    let requests = gateway.requests();
    assert!(
        requests.len() >= 2,
        "expected two model requests, got {requests:?}"
    );
    assert!(
        !requests[1].to_string().contains("redacted_thinking"),
        "the proxy must scrub redacted_thinking from replayed history"
    );
    runtime.shutdown().await.expect("shutdown");
}
