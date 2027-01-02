//! Executing one A2A message: session mirror, run task, frame projection.
//!
//! A `message/send` or `message/stream` call always ends up here. The HTTP
//! handler gets a [`Started`] (task id, submitted task, frame receiver) and the
//! work itself runs in a spawned task, so:
//!
//! * `message/send` can wait for the first `final` frame without owning the run;
//! * `tasks/cancel` can abort the run and destroy its container;
//! * a client that disconnects changes nothing about the task.
//!
//! What is **not** written to the event log: token deltas. They are broadcast to
//! live subscribers only. The log keeps the coarse frames (task, status,
//! artifact, message), which is what `GET /a2a/stream` replays.

use std::collections::HashSet;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::Arc;

use agent_core::seams::{PermissionPreset, WorkspaceFile};
use agent_core::{AgentConfig, AgentEvent};
use aria_agent_a2a::types::{
    Artifact, Message, Part, PushNotificationConfig, StreamFrame, Task, TaskArtifactUpdateEvent,
    TaskStatus, TaskStatusUpdateEvent,
};
use aria_agent_a2a::TaskState;
use base64::Engine as _;
use futures::StreamExt;
use serde_json::{json, Value};
use tokio::sync::broadcast;

use crate::auth::Principal;
use crate::store::{ItemRow, SessionRow, TurnRow};
use crate::util::{new_id, now_ms};
use crate::{AppError, AppState};

use super::hitl::{HitlContext, PausingHitl, ResumeError, ResumeInput};
use super::push::PushNotifier;
use super::runtime::{A2aRuntime, ContextBusy};
use super::store::{A2aTaskRow, A2aTaskStore};

/// The id of the final artifact, and the one token chunks append to.
pub const FINAL_ARTIFACT: &str = "final";

/// A task that was accepted and spawned.
pub struct Started {
    pub task_id: String,
    pub task: Task,
    pub frames: broadcast::Receiver<StreamFrame>,
}

/// Why a message could not be accepted.
#[derive(Debug)]
pub enum StartError {
    /// No text part and no usable attachment.
    Empty,
    /// A file part could not be decoded (`-32602`).
    Invalid(String),
    /// Another live task already owns the context (`-32005`).
    ContextBusy,
    Store(AppError),
}

/// `message/send` / `message/stream` input after agent resolution.
pub struct StartRequest {
    pub principal: Principal,
    pub agent: crate::types::Agent,
    pub message: Message,
    pub push: Option<PushNotificationConfig>,
}

/// Accept a message: mirror the session, persist the task and spawn the run.
pub async fn start(state: &AppState, req: StartRequest) -> Result<Started, StartError> {
    let text = req.message.text();
    let attachments = inbound_files(&req.message).map_err(StartError::Invalid)?;
    let mcp_resources = crate::hub_mcp::resources_from_message(&req.message);
    if text.trim().is_empty() && attachments.is_empty() {
        return Err(StartError::Empty);
    }
    let input = prompt_with_attachments(&text, &attachments);
    let principal = req.principal.clone();
    let (context_id, created) = match req.message.context() {
        Some(existing) => match state.sessions.get_session(&principal, existing).await {
            Ok(row) => (row.id, false),
            Err(AppError::NotFound) => (new_id("sess"), true),
            Err(e) => return Err(StartError::Store(e)),
        },
        None => (new_id("sess"), true),
    };
    let task_id = new_id("task");
    let turn_id = new_id("turn");
    let agent_id = req.agent.id.clone();
    let agent_name = req
        .agent
        .name
        .clone()
        .unwrap_or_else(|| req.agent.id.clone());
    let instructions = req.agent.instructions.clone().unwrap_or_default();

    // Reserve the context before writing anything: a second live task in the
    // same session is refused without leaving a submitted row behind.
    let channel = state
        .a2a
        .runtime
        .open(&task_id, &context_id)
        .await
        .map_err(|ContextBusy| StartError::ContextBusy)?;
    if let Err(e) = mirror_session(
        state,
        &principal,
        &context_id,
        &turn_id,
        &agent_id,
        created,
        &input,
    )
    .await
    {
        state.a2a.runtime.finish(&task_id).await;
        return Err(StartError::Store(e));
    }

    let status = TaskStatus::now(TaskState::Submitted);
    let row = A2aTaskRow::submitted(
        &task_id,
        &principal.id,
        &agent_id,
        &context_id,
        &turn_id,
        json!(status),
        now_ms(),
    );
    if let Err(e) = state.a2a.tasks.create(&principal, &row).await {
        state.a2a.runtime.finish(&task_id).await;
        return Err(StartError::Store(e));
    }
    let mut inbound = req.message.clone();
    inbound.message_id = if inbound.message_id.is_empty() {
        new_id("msg")
    } else {
        inbound.message_id.clone()
    };
    inbound.context_id = Some(context_id.clone());
    inbound.task_id = Some(task_id.clone());
    let task = Task {
        kind: "task".into(),
        id: task_id.clone(),
        context_id: context_id.clone(),
        session_id: None,
        status,
        artifacts: Vec::new(),
        history: Some(vec![inbound.clone()]),
        metadata: None,
    };
    let _ = state
        .a2a
        .tasks
        .append_event(&principal, &task_id, "task", &json!(task))
        .await;
    let _ = state
        .a2a
        .tasks
        .append_event(&principal, &task_id, "message", &json!(inbound))
        .await;
    if let Some(push) = &req.push {
        if let Err(e) = state.a2a.tasks.set_push(&principal, &task_id, push).await {
            state.a2a.runtime.finish(&task_id).await;
            return Err(StartError::Store(e));
        }
    }

    let mut cfg: AgentConfig = crate::app::agent_config(&agent_name, &instructions, &context_id);
    cfg.agent_name = agent_name;
    cfg.session = context_id.clone();
    if let Some(model) = &req.agent.model {
        cfg.model = model.clone();
    }
    let preset = PermissionPreset::parse(&cfg.permission_preset).unwrap_or_default();
    let hitl = Arc::new(PausingHitl::new(HitlContext {
        principal: principal.clone(),
        task_id: task_id.clone(),
        context_id: context_id.clone(),
        preset,
        store: state.a2a.tasks.clone(),
        push: state.a2a.push.clone(),
        frames: channel.frames.clone(),
    }));
    state
        .a2a
        .runtime
        .attach_hitl(&context_id, hitl.clone())
        .await;

    let run = RunTask {
        state: state.clone(),
        principal,
        cfg,
        input,
        attachments,
        mcp_resources,
        hitl,
        task_id: task_id.clone(),
        context_id,
        turn_id,
        frames: channel.frames,
        store: state.a2a.tasks.clone(),
        push: state.a2a.push.clone(),
        runtime: state.a2a.runtime.clone(),
        seq: AtomicI32::new(0),
    };
    let join = tokio::spawn(async move { run.run().await });
    state.a2a.runtime.set_join(&task_id, join).await;
    Ok(Started {
        task_id,
        task,
        frames: channel.receiver,
    })
}

/// Upper bound on one decoded attachment (1 MiB, matching the hub's body cap).
pub const MAX_ATTACHMENT_BYTES: usize = 1 << 20;

/// Decode the inline `file` parts of an inbound message into workspace files.
///
/// Only inline base64 `bytes` are accepted: the control plane does not fetch a
/// caller-supplied URI. Names are sanitized to one workspace path segment and
/// de-duplicated so two attachments never overwrite each other. Public so
/// external callers can drive the A2A attachment chain end-to-end (v37 N37-4).
pub fn inbound_files(message: &Message) -> Result<Vec<WorkspaceFile>, String> {
    let mut files = Vec::new();
    let mut seen = HashSet::new();
    for part in &message.parts {
        let Part::File(file) = part else {
            continue;
        };
        let raw_name = file.name.as_deref().unwrap_or("");
        let encoded = file
            .bytes
            .as_deref()
            .map(str::trim)
            .filter(|raw| !raw.is_empty())
            .ok_or_else(|| {
                format!(
                    "file part `{raw_name}` needs inline base64 `bytes` \
                     (URI-only parts are not fetched)"
                )
            })?;
        // MIME-style base64 wraps lines every 76 columns (Python's
        // base64.encodebytes, Java's Base64.getMimeEncoder, ...). STANDARD
        // rejects whitespace, so strip it before decoding (v36 N36-2).
        let compact: String = encoded.chars().filter(|c| !c.is_whitespace()).collect();
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(&compact)
            .map_err(|_| format!("file part `{raw_name}` has invalid base64 `bytes`"))?;
        if bytes.len() > MAX_ATTACHMENT_BYTES {
            return Err(format!(
                "file part `{raw_name}` is too large ({} bytes; limit {MAX_ATTACHMENT_BYTES})",
                bytes.len()
            ));
        }
        let name = unique_file_name(
            agent_core::seams::safe_workspace_file_name(raw_name),
            &mut seen,
        );
        files.push(WorkspaceFile { name, bytes });
    }
    Ok(files)
}

/// `name`, or `stem-2.ext`, `stem-3.ext` … when the workspace name is taken.
fn unique_file_name(name: String, seen: &mut HashSet<String>) -> String {
    if seen.insert(name.clone()) {
        return name;
    }
    let (stem, ext) = match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => (stem.to_string(), format!(".{ext}")),
        _ => (name, String::new()),
    };
    let mut index = 2usize;
    loop {
        let candidate = format!("{stem}-{index}{ext}");
        if seen.insert(candidate.clone()) {
            return candidate;
        }
        index += 1;
    }
}

/// Append a short note naming the files staged into the workspace.
fn prompt_with_attachments(input: &str, attachments: &[WorkspaceFile]) -> String {
    if attachments.is_empty() {
        return input.to_string();
    }
    let names: Vec<&str> = attachments.iter().map(|file| file.name.as_str()).collect();
    let mut out = input.trim_end().to_string();
    if !out.is_empty() {
        out.push_str("\n\n");
    }
    out.push_str(&format!(
        "[Attached files saved in the workspace: {}]",
        names.join(", ")
    ));
    out
}

/// Create the session (only when new) and open the turn, so the existing console
/// shows the A2A conversation like any other.
async fn mirror_session(
    state: &AppState,
    principal: &Principal,
    context_id: &str,
    turn_id: &str,
    agent_id: &str,
    created: bool,
    input: &str,
) -> Result<(), AppError> {
    if created {
        state
            .sessions
            .insert_session(
                principal,
                &SessionRow {
                    id: context_id.to_string(),
                    principal_id: principal.id.clone(),
                    agent_id: agent_id.to_string(),
                    instructions: None,
                    status: "active".into(),
                    created_at: now_ms(),
                },
            )
            .await?;
    }
    state
        .sessions
        .insert_turn(&TurnRow {
            id: turn_id.to_string(),
            principal_id: principal.id.clone(),
            session_id: context_id.to_string(),
            agent_id: agent_id.to_string(),
            status: "in_progress".into(),
            output: None,
            created_at: now_ms(),
            completed_at: None,
        })
        .await?;
    state
        .sessions
        .insert_item(&ItemRow {
            id: new_id("item"),
            principal_id: principal.id.clone(),
            session_id: context_id.to_string(),
            turn_id: turn_id.to_string(),
            kind: "message".into(),
            role: Some("user".into()),
            status: "completed".into(),
            content: Value::String(input.to_string()),
            seq: 0,
            created_at: now_ms(),
        })
        .await?;
    Ok(())
}

/// Everything one run needs; grouped because the spawned future owns all of it.
struct RunTask {
    state: AppState,
    principal: Principal,
    cfg: AgentConfig,
    input: String,
    attachments: Vec<WorkspaceFile>,
    mcp_resources: Vec<String>,
    hitl: Arc<PausingHitl>,
    task_id: String,
    context_id: String,
    turn_id: String,
    frames: broadcast::Sender<StreamFrame>,
    store: Arc<dyn A2aTaskStore>,
    push: Arc<dyn PushNotifier>,
    runtime: Arc<A2aRuntime>,
    /// Monotonic `session_items.seq` inside this run.
    seq: AtomicI32,
}

impl RunTask {
    async fn run(self) {
        let agent = match crate::app::build_agent_for_a2a(
            &self.state,
            self.cfg.clone(),
            &self.principal,
            self.hitl.clone(),
            self.hitl.clone(),
            self.mcp_resources.clone(),
        )
        .await
        {
            Ok(agent) => agent,
            Err(e) => {
                self.fail(&format!("cannot build the agent: {e:?}")).await;
                return;
            }
        };
        let status = TaskStatus::now(TaskState::Working);
        if self
            .transition(TaskState::Working, Some(json!(status)))
            .await
            .is_none()
        {
            self.cleanup().await;
            return;
        }
        self.emit(StreamFrame::StatusUpdate(TaskStatusUpdateEvent::progress(
            self.task_id.clone(),
            self.context_id.clone(),
            status,
        )));

        let tools = agent.tools().to_vec();
        let mut stream = match agent
            .run_event_stream_with_attachments(&self.input, &tools, self.attachments.clone())
            .await
        {
            Ok(stream) => stream,
            Err(e) => {
                self.fail(&e.to_string()).await;
                return;
            }
        };
        let mut collected = String::new();
        let mut streamed = false;
        while let Some(item) = stream.next().await {
            match item {
                Ok(AgentEvent::Token { text }) => {
                    collected.push_str(&text);
                    self.emit(StreamFrame::ArtifactUpdate(TaskArtifactUpdateEvent::chunk(
                        self.task_id.clone(),
                        self.context_id.clone(),
                        token_artifact(&text),
                        true,
                        false,
                    )));
                    streamed = true;
                }
                Ok(AgentEvent::Done { text }) => {
                    if !text.is_empty() {
                        collected = text;
                    }
                }
                Ok(AgentEvent::Step { phase, label }) => {
                    let mut update = TaskStatusUpdateEvent::progress(
                        self.task_id.clone(),
                        self.context_id.clone(),
                        TaskStatus::now(TaskState::Working),
                    );
                    update.metadata = Some(json!({
                        "phase": phase,
                        "label": label,
                        "event": "task_span_update",
                    }));
                    let frame = StreamFrame::StatusUpdate(update);
                    self.record("step", &frame).await;
                    self.emit(frame);
                }
                Ok(AgentEvent::ToolCall {
                    id,
                    name,
                    arguments,
                    result,
                }) => {
                    let _ = self
                        .state
                        .sessions
                        .insert_item(&ItemRow {
                            id: new_id("item"),
                            principal_id: self.principal.id.clone(),
                            session_id: self.context_id.clone(),
                            turn_id: self.turn_id.clone(),
                            kind: "function_call".into(),
                            role: None,
                            status: "completed".into(),
                            content: json!({
                                "call_id": id,
                                "name": name,
                                "arguments": arguments,
                                "output": result.content,
                                "is_error": result.is_error,
                            }),
                            seq: self.next_seq(),
                            created_at: now_ms(),
                        })
                        .await;
                    let mut update = TaskStatusUpdateEvent::progress(
                        self.task_id.clone(),
                        self.context_id.clone(),
                        TaskStatus::now(TaskState::Working),
                    );
                    update.metadata = Some(json!({
                        "tool": name,
                        "callId": id,
                        "event": "task_span_update",
                    }));
                    let frame = StreamFrame::StatusUpdate(update);
                    self.record("step", &frame).await;
                    self.emit(frame);
                }
                // Approvals are reported through `input-required`, and usage is
                // an accounting detail: neither is an A2A frame.
                Ok(AgentEvent::Approval { .. }) | Ok(AgentEvent::Usage { .. }) => {}
                Err(e) => {
                    self.fail(&e.to_string()).await;
                    return;
                }
            }
        }
        self.complete(collected, streamed).await;
    }

    fn next_seq(&self) -> i32 {
        self.seq.fetch_add(1, Ordering::SeqCst) + 1
    }

    fn emit(&self, frame: StreamFrame) {
        let _ = self.frames.send(frame);
    }

    /// Persist a coarse frame for replay. A failure to write the log must not
    /// stop the run: the live stream is still correct.
    async fn record(&self, kind: &str, frame: &StreamFrame) {
        let payload = json!(frame);
        let _ = self
            .store
            .append_event(&self.principal, &self.task_id, kind, &payload)
            .await;
    }

    async fn transition(&self, next: TaskState, status: Option<Value>) -> Option<A2aTaskRow> {
        match self
            .store
            .transition(&self.principal, &self.task_id, next, status, now_ms())
            .await
        {
            Ok(row) => row,
            Err(e) => {
                tracing::warn!(task_id = %self.task_id, state = %next, error = ?e, "a2a transition failed");
                None
            }
        }
    }

    async fn complete(&self, text: String, streamed: bool) {
        let artifact = final_artifact(&text);
        let _ = self
            .store
            .add_artifact(&self.principal, &self.task_id, &artifact, now_ms())
            .await;
        let status = TaskStatus::with_message(TaskState::Completed, text.clone());
        // A cancel that landed while the answer was being written owns the
        // outcome: this CAS fails and no terminal frame is published, but the
        // session and the runtime are still released below.
        let settled = self
            .transition(TaskState::Completed, Some(json!(status.clone())))
            .await;
        if let Some(row) = &settled {
            // Only a run that streamed nothing needs the whole answer as one
            // chunk; repeating it would duplicate what the client already
            // accumulated.
            if !streamed && !text.is_empty() {
                self.emit(StreamFrame::ArtifactUpdate(TaskArtifactUpdateEvent::chunk(
                    self.task_id.clone(),
                    self.context_id.clone(),
                    artifact,
                    true,
                    true,
                )));
            }
            let frame = StreamFrame::StatusUpdate(TaskStatusUpdateEvent::terminal(
                self.task_id.clone(),
                self.context_id.clone(),
                status,
            ));
            self.record("status", &frame).await;
            self.emit(frame);
            self.notify(row, "completed").await;
        }
        let outcome = if settled.is_some() {
            "completed"
        } else {
            "canceled"
        };
        self.finish_session(&text, outcome).await;
        self.cleanup().await;
    }

    async fn fail(&self, reason: &str) {
        let status = TaskStatus::with_message(TaskState::Failed, reason);
        if let Some(row) = self
            .transition(TaskState::Failed, Some(json!(status)))
            .await
        {
            let frame = StreamFrame::StatusUpdate(TaskStatusUpdateEvent::terminal(
                self.task_id.clone(),
                self.context_id.clone(),
                status,
            ));
            self.record("status", &frame).await;
            self.emit(frame);
            self.finish_session(reason, "failed").await;
            self.notify(&row, "failed").await;
        }
        self.cleanup().await;
    }

    /// Mirror the terminal assistant message and close the turn.
    async fn finish_session(&self, text: &str, status: &str) {
        let _ = self
            .state
            .sessions
            .insert_item(&ItemRow {
                id: new_id("item"),
                principal_id: self.principal.id.clone(),
                session_id: self.context_id.clone(),
                turn_id: self.turn_id.clone(),
                kind: "message".into(),
                role: Some("assistant".into()),
                status: if status == "completed" {
                    "completed".to_string()
                } else {
                    "incomplete".to_string()
                },
                content: Value::String(text.to_string()),
                seq: self.next_seq(),
                created_at: now_ms(),
            })
            .await;
        let _ = self
            .state
            .sessions
            .finish_turn(&self.turn_id, status, Some(text))
            .await;
    }

    async fn notify(&self, row: &A2aTaskRow, state: &str) {
        let Some(config) = &row.push else {
            return;
        };
        let body = json!({
            "taskId": row.task_id,
            "contextId": row.context_id,
            "state": state,
            "status": row.status,
            "config": config,
        });
        if let Err(e) = self.push.notify(config, &body).await {
            tracing::warn!(task_id = %row.task_id, error = %e, "a2a push notification failed");
        }
    }

    async fn cleanup(&self) {
        self.runtime.detach_hitl(&self.context_id).await;
        self.runtime.finish(&self.task_id).await;
    }
}

fn token_artifact(text: &str) -> Artifact {
    let mut artifact = Artifact::text(FINAL_ARTIFACT, 0, text);
    artifact.artifact_id = FINAL_ARTIFACT.to_string();
    artifact
}

fn final_artifact(text: &str) -> Artifact {
    let mut artifact = token_artifact(text);
    artifact.name = Some("answer".to_string());
    artifact.description = Some("final answer".to_string());
    artifact
}

/// Project a stored row onto the wire.
pub fn task_from(row: &A2aTaskRow, history: Option<Vec<Message>>) -> Task {
    let status = row
        .status
        .as_ref()
        .and_then(|value| serde_json::from_value::<TaskStatus>(value.clone()).ok())
        .unwrap_or_else(|| TaskStatus::now(row.state));
    Task {
        kind: "task".into(),
        id: row.task_id.clone(),
        context_id: row.context_id.clone(),
        session_id: None,
        status,
        artifacts: row.artifacts.clone(),
        history,
        metadata: None,
    }
}

/// Message history from the event log, newest last, trimmed to `length`.
pub async fn load_history(
    store: &Arc<dyn A2aTaskStore>,
    principal: &Principal,
    task_id: &str,
    length: Option<u32>,
) -> Vec<Message> {
    let events = store
        .events_since(principal, task_id, 0, 500)
        .await
        .unwrap_or_default();
    let mut messages: Vec<Message> = events
        .iter()
        .filter(|event| event.kind == "message")
        .filter_map(|event| serde_json::from_value::<Message>(event.payload.clone()).ok())
        .collect();
    if let Some(length) = length {
        let keep = length as usize;
        if messages.len() > keep {
            messages = messages.split_off(messages.len() - keep);
        }
    }
    messages
}

/// Why `cancel`/`resume` could not be applied.
#[derive(Debug)]
pub enum TaskFailure {
    NotFound,
    NotCancelable,
    NotResumable,
    /// The answer does not fit the pending request (text for an approval).
    Mismatch,
    Store(AppError),
}

/// `tasks/cancel`: CAS the terminal state, abort the run, evict the session's
/// harness runtime (the container with it) and tell the subscribers.
pub async fn cancel(
    state: &AppState,
    principal: &Principal,
    task_id: &str,
) -> Result<Task, TaskFailure> {
    let current = state
        .a2a
        .tasks
        .get(principal, task_id)
        .await
        .map_err(map_store)?;
    if current.state.is_terminal() {
        return Err(TaskFailure::NotCancelable);
    }
    let status = TaskStatus::with_message(TaskState::Canceled, "canceled by the caller");
    let row = match state
        .a2a
        .tasks
        .transition(
            principal,
            task_id,
            TaskState::Canceled,
            Some(json!(status)),
            now_ms(),
        )
        .await
    {
        Ok(Some(row)) => row,
        Ok(None) => return Err(TaskFailure::NotCancelable),
        Err(e) => return Err(TaskFailure::Store(e)),
    };
    // Release a parked decision first: aborting the future mid-`.await` is
    // harsher than letting the seam call return "nobody answered", and the CAS
    // above already guarantees the outcome cannot be overwritten.
    if let Some(hitl) = state.a2a.runtime.hitl_for(&row.context_id).await {
        hitl.abandon().await;
    }
    state.a2a.runtime.abort(task_id).await;
    // The harness runtime outlives the Rust future: for dsh it *is* the
    // container. Evict it (a no-op on the native path).
    if let Some(cancel) = &state.cancel_harness {
        cancel(principal.clone(), row.context_id.clone()).await;
    }
    let frame = StreamFrame::StatusUpdate(TaskStatusUpdateEvent::terminal(
        task_id.to_string(),
        row.context_id.clone(),
        status,
    ));
    state.a2a.runtime.broadcast(task_id, frame.clone()).await;
    let _ = state
        .a2a
        .tasks
        .append_event(principal, task_id, "status", &json!(frame))
        .await;
    state.a2a.runtime.detach_hitl(&row.context_id).await;
    state.a2a.runtime.finish(task_id).await;
    if let Some(config) = &row.push {
        let body = json!({
            "taskId": row.task_id,
            "contextId": row.context_id,
            "state": "canceled",
            "status": row.status,
            "config": config,
        });
        let _ = state.a2a.push.notify(config, &body).await;
    }
    let messages = load_history(&state.a2a.tasks, principal, task_id, Some(20)).await;
    Ok(task_from(&row, Some(messages)))
}

/// `tasks/resume`: answer the parked approval/question and move back to working.
pub async fn resume(
    state: &AppState,
    principal: &Principal,
    task_id: &str,
    input: ResumeInput,
) -> Result<Task, TaskFailure> {
    let row = state
        .a2a
        .tasks
        .get(principal, task_id)
        .await
        .map_err(map_store)?;
    if row.state != TaskState::InputRequired {
        return Err(TaskFailure::NotResumable);
    }
    let Some(hitl) = state.a2a.runtime.hitl_for(&row.context_id).await else {
        return Err(TaskFailure::NotResumable);
    };
    match hitl.resume(input).await {
        Ok(_) => {}
        Err(ResumeError::NotParked) => return Err(TaskFailure::NotResumable),
        Err(ResumeError::Mismatch) => return Err(TaskFailure::Mismatch),
    }
    let row = state
        .a2a
        .tasks
        .get(principal, task_id)
        .await
        .map_err(TaskFailure::Store)?;
    let messages = load_history(&state.a2a.tasks, principal, task_id, Some(20)).await;
    Ok(task_from(&row, Some(messages)))
}

fn map_store(e: AppError) -> TaskFailure {
    match e {
        AppError::NotFound => TaskFailure::NotFound,
        other => TaskFailure::Store(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aria_agent_a2a::types::{FileContent, Role};

    fn file_part(name: Option<&str>, bytes: Option<&str>, uri: Option<&str>) -> Part {
        Part::File(FileContent {
            name: name.map(str::to_string),
            mime_type: None,
            bytes: bytes.map(str::to_string),
            uri: uri.map(str::to_string),
            metadata: None,
        })
    }

    fn message(parts: Vec<Part>) -> Message {
        Message::new(Role::User, parts)
    }

    fn encode(bytes: &[u8]) -> String {
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    #[test]
    fn inbound_files_decodes_inline_bytes_and_sanitizes_names() {
        let encoded = encode(b"# note");
        let files = inbound_files(&message(vec![
            Part::text("look"),
            file_part(
                Some("C:\\Users\\demo\\Desktop\\test.md"),
                Some(&encoded),
                None,
            ),
            file_part(Some("test.md"), Some(&encoded), None),
            file_part(None, Some(&encoded), None),
        ]))
        .unwrap();
        assert_eq!(files.len(), 3);
        assert_eq!(files[0].name, "test.md");
        assert_eq!(files[0].bytes, b"# note");
        assert_eq!(files[1].name, "test-2.md");
        assert_eq!(files[2].name, "attachment.bin");
    }

    #[test]
    fn inbound_files_accepts_mime_wrapped_base64() {
        // 76-column MIME wrapping with both LF and CRLF (as produced by
        // Python's base64.encodebytes / Java's Base64.getMimeEncoder).
        let payload: Vec<u8> = (0..300).map(|value| (value % 256) as u8).collect();
        let compact = encode(&payload);
        let wrapped: String = compact
            .as_bytes()
            .chunks(76)
            .enumerate()
            .map(|(i, chunk)| {
                let line = std::str::from_utf8(chunk).unwrap();
                if i % 2 == 0 {
                    format!("{line}\n")
                } else {
                    format!("{line}\r\n")
                }
            })
            .collect();
        let files = inbound_files(&message(vec![file_part(
            Some("blob.bin"),
            Some(&wrapped),
            None,
        )]))
        .unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].name, "blob.bin");
        assert_eq!(files[0].bytes, payload);

        // Interior whitespace is tolerated, but invalid base64 characters are
        // still rejected.
        let invalid = inbound_files(&message(vec![file_part(
            Some("a.txt"),
            Some("ab cd!!"),
            None,
        )]))
        .unwrap_err();
        assert!(invalid.contains("invalid base64"), "{invalid}");
    }

    #[test]
    fn inbound_files_dedupes_names_without_an_extension() {
        let encoded = encode(b"x");
        let files = inbound_files(&message(vec![
            file_part(Some("README"), Some(&encoded), None),
            file_part(Some("README"), Some(&encoded), None),
            file_part(Some("README"), Some(&encoded), None),
        ]))
        .unwrap();
        let names: Vec<&str> = files.iter().map(|file| file.name.as_str()).collect();
        assert_eq!(names, ["README", "README-2", "README-3"]);
    }

    #[test]
    fn inbound_files_rejects_missing_invalid_and_oversized_bytes() {
        let uri_only = inbound_files(&message(vec![file_part(
            Some("a.txt"),
            None,
            Some("file:///etc/passwd"),
        )]))
        .unwrap_err();
        assert!(uri_only.contains("inline base64"), "{uri_only}");

        let blank =
            inbound_files(&message(vec![file_part(Some("a.txt"), Some("   "), None)])).unwrap_err();
        assert!(blank.contains("inline base64"), "{blank}");

        let invalid = inbound_files(&message(vec![file_part(
            Some("a.txt"),
            Some("not base64!!"),
            None,
        )]))
        .unwrap_err();
        assert!(invalid.contains("invalid base64"), "{invalid}");

        let big = encode(&vec![0u8; MAX_ATTACHMENT_BYTES + 1]);
        let oversized = inbound_files(&message(vec![file_part(Some("big.bin"), Some(&big), None)]))
            .unwrap_err();
        assert!(oversized.contains("too large"), "{oversized}");
    }

    #[test]
    fn prompt_with_attachments_names_staged_files() {
        let files = vec![
            WorkspaceFile {
                name: "a.txt".into(),
                bytes: vec![],
            },
            WorkspaceFile {
                name: "b.txt".into(),
                bytes: vec![],
            },
        ];
        assert_eq!(prompt_with_attachments("hi", &[]), "hi");
        assert_eq!(
            prompt_with_attachments("hi", &files),
            "hi\n\n[Attached files saved in the workspace: a.txt, b.txt]"
        );
        assert_eq!(
            prompt_with_attachments("  ", &files),
            "[Attached files saved in the workspace: a.txt, b.txt]"
        );
    }
}
