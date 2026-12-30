//! Agent-loop seam (`ctx.agentLoop`).
//!
//! dsh calls `ctx.agentLoop` its only *bundle*: Cordis composes one loop out of
//! the other services. We assemble statically, so an interchangeable runtime
//! (native Rust loop vs. an external harness such as DeepSeek Harness) only
//! works if the loop is a **contract** — hence a seam here (ADR-0019 §deviations).
//!
//! The contract is deliberately narrow:
//!
//! * [`LoopContext`] is a snapshot of everything a loop may touch, resolved once
//!   at assembly so the hot path never touches a registry (ADR-0014).
//! * The only output vocabulary is [`AgentEvent`]; implementations must not add
//!   variants. The cloud's `event_envelope` is the single, frozen translation
//!   point to the OpenAI beta Agents frames (ADR-0009).
//! * Persistence is *not* optional: an implementation must mirror the same
//!   [`SessionEvent`](crate::session::SessionEvent) sequence the native loop
//!   writes, so `sessionQuery` / titles / turns stay backend-agnostic.
//!
//! Cancellation: dropping the returned stream stops further work. Implementations
//! that own external resources must release them on drop of the stream (or of the
//! context they took ownership of).

use async_trait::async_trait;
use futures::stream::BoxStream;
use std::path::Path;
use std::sync::Arc;

use crate::context::ContextStore;
use crate::prompt::SystemPrompt;
use crate::seams::ToolExecutionPipeline;
use crate::session::{SessionPersistence, SessionTitleProvider};
use crate::{AgentConfig, AgentEvent, CoreError, ModelClient, Tool};
use agent_sandbox::Sandbox;

/// One file delivered alongside a turn (an A2A `file` part or attachment).
///
/// `bytes` are the raw contents, already decoded by the caller. `name` is only
/// a suggestion: runtimes materialise it through [`safe_workspace_file_name`],
/// which keeps a single safe path segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceFile {
    pub name: String,
    pub bytes: Vec<u8>,
}

/// Reduce a caller-supplied attachment name to one safe workspace file name.
///
/// Directory components are dropped (both `/` and `\`), control characters are
/// removed, and leading dots are stripped so `.`, `..` and dotfiles cannot
/// escape the workspace or shadow configuration. An empty result falls back to
/// `attachment.bin`.
pub fn safe_workspace_file_name(raw: &str) -> String {
    let leaf = raw.rsplit(['/', '\\']).next().unwrap_or("");
    let cleaned: String = leaf.chars().filter(|c| !c.is_control()).collect();
    let trimmed = cleaned.trim().trim_start_matches('.');
    if trimmed.is_empty() {
        "attachment.bin".to_string()
    } else {
        trimmed.chars().take(200).collect()
    }
}

/// Write files into a host-side workspace directory (native loop and host dsh).
pub fn write_workspace_files(root: &Path, files: &[WorkspaceFile]) -> Result<(), CoreError> {
    std::fs::create_dir_all(root).map_err(|e| {
        CoreError::Config(format!("cannot create workspace {}: {e}", root.display()))
    })?;
    for file in files {
        let name = safe_workspace_file_name(&file.name);
        let target = root.join(&name);
        std::fs::write(&target, &file.bytes)
            .map_err(|e| CoreError::Config(format!("cannot write attachment `{name}`: {e}")))?;
    }
    Ok(())
}

/// Everything one turn may touch, resolved once at assembly time.
#[derive(Clone)]
pub struct LoopContext {
    pub config: AgentConfig,
    pub model: Arc<dyn ModelClient>,
    pub context: Arc<dyn ContextStore>,
    pub sandbox: Arc<dyn Sandbox>,
    pub pipeline: Arc<ToolExecutionPipeline>,
    pub prompt: SystemPrompt,
    pub session_log: Option<Arc<dyn SessionPersistence>>,
    pub tools: Vec<Tool>,
    pub title_pending: Arc<std::sync::atomic::AtomicBool>,
    pub title_provider: Arc<dyn SessionTitleProvider>,
    /// Files that must be visible in the turn's workspace before the prompt.
    pub attachments: Vec<WorkspaceFile>,
}

impl LoopContext {
    /// The assembled system prompt for this turn.
    pub fn system_text(&self) -> String {
        self.prompt.build()
    }

    /// The session this turn belongs to.
    pub fn session(&self) -> &str {
        &self.config.session
    }
}

/// Drives one conversational turn.
#[async_trait]
pub trait AgentLoop: Send + Sync {
    /// Run one agentic turn and stream its events.
    ///
    /// The returned stream is `'static` and owns everything it needs, so the
    /// [`Agent`](crate::Agent) may be dropped while it is still consumed.
    async fn run(
        &self,
        ctx: LoopContext,
        input: &str,
    ) -> Result<BoxStream<'static, Result<AgentEvent, CoreError>>, CoreError>;

    /// One-shot turn without tools (the `POST …/turns` and FFI `run` path).
    ///
    /// The default folds [`Self::run`] and keeps the last `Done` text, which is
    /// what an external harness wants: the harness decides whether the turn is
    /// agentic. Providers that have a cheaper single-call path override it.
    async fn run_once(&self, ctx: LoopContext, input: &str) -> Result<String, CoreError> {
        let stream = self.run(ctx, input).await?;
        let mut stream = stream;
        let mut out = String::new();
        while let Some(ev) = futures::StreamExt::next(&mut stream).await {
            if let AgentEvent::Done { text } = ev? {
                out = text;
                break;
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_names_drop_paths_dots_and_control_characters() {
        assert_eq!(safe_workspace_file_name("test.md"), "test.md");
        assert_eq!(
            safe_workspace_file_name("C:\\Users\\demo\\Desktop\\test.md"),
            "test.md"
        );
        assert_eq!(safe_workspace_file_name("../../etc/passwd"), "passwd");
        assert_eq!(safe_workspace_file_name(".env"), "env");
        assert_eq!(safe_workspace_file_name("a\u{0}b\n.txt"), "ab.txt");
        assert_eq!(safe_workspace_file_name("  "), "attachment.bin");
        assert_eq!(safe_workspace_file_name(".."), "attachment.bin");
        assert_eq!(safe_workspace_file_name(""), "attachment.bin");
        assert_eq!(safe_workspace_file_name(&"a".repeat(250)).len(), 200);
    }

    #[test]
    fn write_workspace_files_creates_root_and_reports_failures() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("nested/workspace");
        let files = vec![WorkspaceFile {
            name: "dir/test.md".into(),
            bytes: b"hello".to_vec(),
        }];
        write_workspace_files(&root, &files).unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("test.md")).unwrap(),
            "hello"
        );

        let blocked_root = dir.path().join("blocked");
        std::fs::write(&blocked_root, "file").unwrap();
        let err = write_workspace_files(&blocked_root, &files)
            .unwrap_err()
            .to_string();
        assert!(err.contains("cannot create workspace"), "{err}");

        let blocked_target = dir.path().join("target");
        std::fs::create_dir_all(blocked_target.join("test.md")).unwrap();
        let err = write_workspace_files(&blocked_target, &files)
            .unwrap_err()
            .to_string();
        assert!(err.contains("cannot write attachment"), "{err}");
    }

    #[tokio::test]
    async fn native_loop_stages_attachments_into_the_session_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::AgentConfig {
            session: "sess-1".into(),
            workspace_root: dir.path().to_string_lossy().to_string(),
            ..crate::AgentConfig::default()
        };
        let agent = crate::Agent::with_model(
            config,
            Box::new(crate::StubModel::new("agent")),
            crate::in_memory_context(),
        )
        .unwrap();
        let stream = agent
            .run_event_stream_with_attachments(
                "read test.md",
                &[],
                vec![WorkspaceFile {
                    name: "../test.md".into(),
                    bytes: b"# note".to_vec(),
                }],
            )
            .await
            .unwrap();
        drop(stream);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("sess-1/test.md")).unwrap(),
            "# note"
        );
    }

    #[tokio::test]
    async fn native_loop_stages_empty_session_attachments_under_default_dir() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::AgentConfig {
            session: String::new(),
            workspace_root: dir.path().to_string_lossy().to_string(),
            ..crate::AgentConfig::default()
        };
        let agent = crate::Agent::with_model(
            config,
            Box::new(crate::StubModel::new("agent")),
            crate::in_memory_context(),
        )
        .unwrap();
        let stream = agent
            .run_event_stream_with_attachments(
                "read",
                &[],
                vec![WorkspaceFile {
                    name: "a.txt".into(),
                    bytes: b"x".to_vec(),
                }],
            )
            .await
            .unwrap();
        drop(stream);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("default/a.txt")).unwrap(),
            "x"
        );
    }

    #[tokio::test]
    async fn native_loop_isolates_attachments_between_sessions() {
        let dir = tempfile::tempdir().unwrap();
        for (session, content) in [("sess-a", "from a"), ("sess-b", "from b")] {
            let config = crate::AgentConfig {
                session: session.into(),
                workspace_root: dir.path().to_string_lossy().to_string(),
                ..crate::AgentConfig::default()
            };
            let agent = crate::Agent::with_model(
                config,
                Box::new(crate::StubModel::new("agent")),
                crate::in_memory_context(),
            )
            .unwrap();
            let stream = agent
                .run_event_stream_with_attachments(
                    "read",
                    &[],
                    vec![WorkspaceFile {
                        name: "note.txt".into(),
                        bytes: content.as_bytes().to_vec(),
                    }],
                )
                .await
                .unwrap();
            drop(stream);
        }
        assert_eq!(
            std::fs::read_to_string(dir.path().join("sess-a/note.txt")).unwrap(),
            "from a"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("sess-b/note.txt")).unwrap(),
            "from b"
        );
    }

    #[tokio::test]
    async fn native_loop_fails_closed_when_the_workspace_cannot_be_created() {
        let dir = tempfile::tempdir().unwrap();
        let blocked = dir.path().join("not-a-dir");
        std::fs::write(&blocked, "file").unwrap();
        let config = crate::AgentConfig {
            workspace_root: blocked.to_string_lossy().to_string(),
            ..crate::AgentConfig::default()
        };
        let agent = crate::Agent::with_model(
            config,
            Box::new(crate::StubModel::new("agent")),
            crate::in_memory_context(),
        )
        .unwrap();
        let err = agent
            .run_event_stream_with_attachments(
                "read",
                &[],
                vec![WorkspaceFile {
                    name: "test.md".into(),
                    bytes: b"x".to_vec(),
                }],
            )
            .await
            .err()
            .expect("staging must fail");
        assert!(err.to_string().contains("cannot create workspace"), "{err}");
    }
}
