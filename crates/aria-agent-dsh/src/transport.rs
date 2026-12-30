//! Transport for the dsh JSON-RPC surface.
//!
//! dsh's `sdk` profile speaks **newline-delimited JSON-RPC 2.0 over stdio**
//! (`python/sdk/README.md`). The trait exists so tests can drive the client
//! without a child process (the coverage gate forbids live dependencies).
//!
//! Two hard limits protect the process boundary:
//!
//! * a single frame is capped ([`DEFAULT_MAX_FRAME_BYTES`]); a runtime that
//!   streams an oversized line is a protocol error, not a memory blow-up;
//! * stderr is always drained (a full pipe would block the child) and sampled
//!   into `tracing` at debug level, truncated — never the model output or
//!   credentials. The agenthub MCP bridge's diagnostic lines are the one
//!   exception: they are surfaced at `warn` so an empty tool list caused by a
//!   bad credential or unreachable agenthub is visible under `RUST_LOG=info`.

use async_trait::async_trait;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

use agent_core::seams::WorkspaceFile;
use agent_core::CoreError;

/// Upper bound on one JSON-RPC line (8 MiB).
pub const DEFAULT_MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;

/// Bytes of child stderr kept for diagnostics.
const STDERR_SAMPLE_BYTES: usize = 2 * 1024;

/// Marker emitted by `agenthub_mcp_bridge.py` on failure.
const BRIDGE_DIAGNOSTIC_MARKER: &str = "agenthub-mcp-bridge:";

/// Surface only the bridge's own failure lines above `debug` (v27 N27-3).
fn bridge_diagnostic_lines(sample: &str) -> Vec<&str> {
    sample
        .lines()
        .filter(|line| line.contains(BRIDGE_DIAGNOSTIC_MARKER))
        .map(str::trim)
        .take(5)
        .collect()
}

/// One bidirectional line channel to the runtime.
#[async_trait]
pub trait RpcTransport: Send + Sync {
    /// Write `line` plus a newline.
    async fn send_line(&self, line: &str) -> Result<(), CoreError>;
    /// Read one line. `Ok(None)` means the runtime closed the pipe.
    async fn recv_line(&self) -> Result<Option<String>, CoreError>;
    /// Terminate the runtime and release the pipes (idempotent).
    async fn close(&self) -> Result<(), CoreError>;
    /// Make `files` visible in the harness workspace before a prompt.
    ///
    /// The default fails closed: a transport that owns no workspace must not
    /// silently drop the caller's attachments.
    async fn stage_files(&self, _files: &[WorkspaceFile]) -> Result<(), CoreError> {
        Err(CoreError::Config(
            "this dsh transport cannot stage workspace files".into(),
        ))
    }
}

/// `dsh --profile sdk` over a real child process.
pub struct StdioTransport {
    child: tokio::sync::Mutex<Child>,
    stdin: tokio::sync::Mutex<ChildStdin>,
    stdout: tokio::sync::Mutex<BufReader<ChildStdout>>,
    max_frame: usize,
    cwd: PathBuf,
}

impl StdioTransport {
    /// Spawn `bin args...` and wire its stdio.
    ///
    /// `env` is an explicit allow-list (`DSH_HOME`, provider base URL/key,
    /// `PATH` the caller chose): the child never inherits the whole environment,
    /// so a deployment cannot leak unrelated secrets into the harness.
    pub fn spawn(
        bin: &str,
        args: &[String],
        env: &[(String, String)],
        cwd: &Path,
        max_frame: usize,
    ) -> Result<Self, CoreError> {
        let mut cmd = Command::new(bin);
        cmd.args(args)
            .current_dir(cwd)
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in env {
            cmd.env(k, v);
        }
        // Governance: the harness makes outbound calls too. Forward the proxy
        // variables explicitly (they are part of the allow-list, not an
        // inheritance leak) so an external harness cannot silently bypass the
        // egress gateway that governs the native loop (ADR-0025).
        for var in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"] {
            if let Ok(value) = std::env::var(var) {
                cmd.env(var, value);
            }
        }
        // Loopback is always exempt: the thinking-filter proxy (ADR-0019) is a
        // `127.0.0.1` listener, and routing it through an external egress proxy
        // would break every turn.
        let explicit_no_proxy = std::env::var("NO_PROXY")
            .ok()
            .or_else(|| std::env::var("no_proxy").ok());
        let no_proxy = no_proxy_with_loopback(explicit_no_proxy.as_deref());
        cmd.env("NO_PROXY", &no_proxy).env("no_proxy", &no_proxy);
        let mut child = cmd.spawn().map_err(|e| {
            CoreError::Config(format!(
                "cannot start DeepSeek Harness `{bin}`: {e} \
                 (install `@deepseek-ai/dsh` with Node >= 24.22.3 or set DSH_BIN, \
                 or set ARIA_AGENT_HARNESS=native)"
            ))
        })?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| CoreError::Config("dsh stdin unavailable".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| CoreError::Config("dsh stdout unavailable".into()))?;
        if let Some(mut stderr) = child.stderr.take() {
            tokio::spawn(async move {
                let mut sample = Vec::new();
                let mut buf = [0u8; 1024];
                loop {
                    match stderr.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if sample.len() < STDERR_SAMPLE_BYTES {
                                let room = STDERR_SAMPLE_BYTES - sample.len();
                                sample.extend_from_slice(&buf[..n.min(room)]);
                            }
                        }
                    }
                }
                if !sample.is_empty() {
                    let text = String::from_utf8_lossy(&sample);
                    for line in bridge_diagnostic_lines(&text) {
                        tracing::warn!(message = %line, "dsh agenthub MCP bridge diagnostic");
                    }
                    tracing::debug!(stderr = %text, "dsh runtime stderr");
                }
            });
        }
        Ok(Self {
            child: tokio::sync::Mutex::new(child),
            stdin: tokio::sync::Mutex::new(stdin),
            stdout: tokio::sync::Mutex::new(BufReader::new(stdout)),
            max_frame,
            cwd: cwd.to_path_buf(),
        })
    }
}

#[async_trait]
impl RpcTransport for StdioTransport {
    async fn send_line(&self, line: &str) -> Result<(), CoreError> {
        let mut stdin = self.stdin.lock().await;
        let failure = |what: &str, e: std::io::Error| {
            CoreError::Model(format!("dsh transport {what} failed: {e}"))
        };
        stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|e| failure("write", e))?;
        stdin
            .write_all(b"\n")
            .await
            .map_err(|e| failure("write", e))?;
        stdin.flush().await.map_err(|e| failure("flush", e))
    }

    async fn close(&self) -> Result<(), CoreError> {
        let mut child = self.child.lock().await;
        match child.try_wait() {
            Ok(Some(_)) => Ok(()),
            Ok(None) => child
                .start_kill()
                .map_err(|e| CoreError::Model(format!("dsh kill failed: {e}"))),
            Err(e) => Err(CoreError::Model(format!("dsh wait failed: {e}"))),
        }
    }

    async fn recv_line(&self) -> Result<Option<String>, CoreError> {
        let mut stdout = self.stdout.lock().await;
        let mut line = String::new();
        let read = stdout
            .read_line(&mut line)
            .await
            .map_err(|e| CoreError::Model(format!("dsh transport read failed: {e}")))?;
        if read == 0 {
            return Ok(None);
        }
        if line.len() > self.max_frame {
            return Err(CoreError::Model(format!(
                "dsh frame exceeds {} bytes (protocol error)",
                self.max_frame
            )));
        }
        Ok(Some(line.trim_end_matches(['\n', '\r']).to_string()))
    }

    async fn stage_files(&self, files: &[WorkspaceFile]) -> Result<(), CoreError> {
        agent_core::seams::write_workspace_files(&self.cwd, files)
    }
}

/// Shared handle so the reader task and the client agree on the transport.
pub type Transport = Arc<dyn RpcTransport>;

/// Hosts the harness must reach without an egress proxy.
const LOOPBACK_HOSTS: [&str; 3] = ["127.0.0.1", "localhost", "::1"];

/// Keep the operator's `NO_PROXY` and always add loopback, so the local
/// thinking-filter proxy stays reachable. Duplicates are folded case-insensitively.
fn no_proxy_with_loopback(explicit: Option<&str>) -> String {
    let mut parts: Vec<String> = explicit
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(str::to_string)
        .collect();
    for host in LOOPBACK_HOSTS {
        if !parts.iter().any(|part| part.eq_ignore_ascii_case(host)) {
            parts.push(host.to_string());
        }
    }
    parts.join(",")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bridge_diagnostics_are_isolated_from_other_stderr() {
        let sample = concat!(
            "ordinary dsh stderr line\n",
            "agenthub-mcp-bridge: WARNING: resource discovery failed: refused\n",
            "agenthub-mcp-bridge: WARNING: no MCP tools available\n",
            "another ordinary line\n"
        );
        assert_eq!(
            bridge_diagnostic_lines(sample),
            vec![
                "agenthub-mcp-bridge: WARNING: resource discovery failed: refused",
                "agenthub-mcp-bridge: WARNING: no MCP tools available",
            ]
        );
        assert!(bridge_diagnostic_lines("only ordinary stderr\n").is_empty());
    }

    #[test]
    fn no_proxy_always_exempts_loopback() {
        let value = no_proxy_with_loopback(None);
        for host in LOOPBACK_HOSTS {
            assert!(value.split(',').any(|part| part == host), "{value}");
        }
    }

    #[test]
    fn no_proxy_preserves_operator_entries_and_folds_duplicates() {
        let value = no_proxy_with_loopback(Some(".internal, 127.0.0.1 ,, LocalHost"));
        assert_eq!(value, ".internal,127.0.0.1,LocalHost,::1");
        let blank = no_proxy_with_loopback(Some("   "));
        assert_eq!(blank, "127.0.0.1,localhost,::1");
    }
}
