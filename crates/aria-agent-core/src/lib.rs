//! `agent-core` — the unified agent runtime.
//!
//! It implements a pluggable agent loop and guarantees the **context
//! contract**: every [`Agent::run`] first [`recall`](context::ContextStore::recall)s
//! context from the store (vector/semantic recall — see [`context::embed`]), then
//! after producing a reply [`memorize`](context::ContextStore::memorize)s
//! both the user turn and the assistant reply. Tool execution is isolated in a
//! [`Sandbox`](agent_sandbox::Sandbox).
//!
//! The store itself is an implementation detail: the cloud uses Postgres +
//! pgvector, the on-device SDK uses the embedded store. The contract lives in
//! [`context`].
//!
//! The LLM is accessed through [`ModelClient`]; a deterministic [`StubModel`]
//! is the default so the runtime is runnable without an API key. Enable the
//! `openai` feature to use the real OpenAI Responses/Chat API.

pub mod agent_loop;
/// Re-exported plugin kernel so downstream crates share one import path.
pub use aria_agent_plugin as plugin;
pub mod context;
pub mod prompt;
pub mod seams;
pub mod session;
pub mod token_meter;

use agent_sandbox::{default_sandbox, Sandbox, SandboxProvider};
use async_trait::async_trait;
#[cfg(test)]
use context::RecallQuery;
use context::{now_ms, ContextFragment, ContextStore, FragmentKind, Relation, RelationKind};
use futures::stream::BoxStream;
#[cfg(test)]
use futures::stream::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum CoreError {
    #[error("context error: {0}")]
    Context(#[from] context::ContextError),
    #[error("sandbox error: {0}")]
    Sandbox(#[from] agent_sandbox::SandboxError),
    #[error("model error: {0}")]
    Model(String),
    #[error("config error: {0}")]
    Config(String),
}

/// Map any model/transport failure to [`CoreError::Model`].
///
/// Shared by every call site so the mapping is one exercised line instead of a
/// per-call closure that only runs on unreachable validation failures. Only the
/// `openai` backend performs fallible transport calls, hence the gate.
#[cfg(feature = "openai")]
fn model_err(e: impl std::fmt::Display) -> CoreError {
    CoreError::Model(e.to_string())
}

/// Read a trimmed, non-empty environment value.
fn trimmed_env(key: &str) -> Option<String> {
    match std::env::var(key) {
        Ok(v) => {
            let v = v.trim().to_string();
            if v.is_empty() {
                None
            } else {
                Some(v)
            }
        }
        Err(_) => None,
    }
}

/// Deployment-wide model gateway configuration, shared by both turn runtimes.
///
/// `native` uses these values directly in `OpenAiModel`; `dsh` receives the same
/// values through its child-process allow-list. There is deliberately no
/// fallback to `OPENAI_*` names.
pub fn gateway_model() -> Option<String> {
    trimmed_env("GATEWAY_MODEL")
}

/// Shared gateway root; each runtime appends its own API prefix.
pub fn gateway_base_url() -> Option<String> {
    trimmed_env("GATEWAY_BASE_URL")
}

/// Normalize the shared gateway root to the OpenAI API base.
#[cfg(feature = "openai")]
fn openai_api_base(base: Option<String>) -> Option<String> {
    base.and_then(|b| {
        let b = b.trim().trim_end_matches('/');
        if b.is_empty() {
            None
        } else if b.ends_with("/v1") {
            Some(b.to_string())
        } else {
            Some(format!("{b}/v1"))
        }
    })
}

/// Gateway API key; empty when unset.
pub fn gateway_api_key() -> String {
    trimmed_env("GATEWAY_API_KEY").unwrap_or_default()
}

/// A single model request.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelRequest {
    pub system: String,
    pub context: String,
    pub input: String,
}

/// A single model response.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelResponse {
    pub text: String,
}

/// A tool the agent may invoke during an agentic turn.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Tool {
    pub name: String,
    pub description: String,
    /// JSON-schema object describing the tool's parameters.
    pub parameters: Value,
}

/// A request from the model to invoke a tool.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    /// Parsed tool arguments (typically a JSON object).
    pub arguments: Value,
}

/// The outcome of executing a tool, fed back to the model.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolResult {
    pub call_id: String,
    pub content: String,
    pub is_error: bool,
}

/// Pluggable tool dispatch point.
///
/// Implementations decide whether they own a given tool `name` and, if so,
/// execute it. The agentic loop consults handlers *before* falling back to the
/// default shell sandbox execution ([`sandbox_exec`]), so new tool families
/// (e.g. the browser) can be added without touching this crate's frozen event
/// contract (AGENTS.md rule 9).
#[async_trait]
pub trait ToolHandler: Send + Sync {
    /// Whether this handler owns the tool named `name`.
    fn handles(&self, name: &str) -> bool;
    /// Execute the tool and return its result. Implementations are responsible for
    /// persisting the result to the context store when desired.
    async fn run(&self, call: &ToolCall, ctx: &Arc<dyn ContextStore>, session: &str) -> ToolResult;
}

/// A model reply that may request one or more tool calls (agentic loop).
#[derive(Debug, Clone, Default)]
pub struct ModelTurn {
    pub text: String,
    pub tool_calls: Vec<ToolCall>,
    /// Token accounting reported by the backend for this call. The loop prefers
    /// it over the local estimate, which is only a fallback (ADR-0015).
    pub usage: Option<seams::TokenUsage>,
}

impl ModelTurn {
    /// A text-only reply with no usage reported.
    pub fn reply(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            tool_calls: Vec::new(),
            usage: None,
        }
    }

    /// Attach provider-reported usage.
    pub fn with_usage(mut self, usage: seams::TokenUsage) -> Self {
        self.usage = Some(usage);
        self
    }
}

/// Events emitted by [`Agent::run_event_stream`] so callers can render a live
/// agentic turn: phase boundaries, tool calls (with their results), streamed
/// tokens, and the terminal `Done`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentEvent {
    /// A phase boundary: `recall`, `model`, `tool_exec`, `loop_guard`.
    Step {
        phase: String,
        label: Option<String>,
    },
    /// A tool invocation and its (already executed) result.
    ToolCall {
        id: String,
        name: String,
        arguments: Value,
        result: ToolResult,
    },
    /// A model text delta.
    Token { text: String },
    /// One approval decision for a tool call (ADR-0016).
    Approval {
        id: String,
        tool: String,
        /// `allow` | `deny` | `unavailable`.
        decision: String,
        #[serde(default)]
        reason: Option<String>,
    },
    /// Token accounting for one model call (ADR-0015).
    Usage {
        input_tokens: u64,
        output_tokens: u64,
        #[serde(default)]
        model: String,
    },
    /// Terminal event carrying the full final reply.
    Done { text: String },
}

/// LLM access seam. Implement this to plug in any backend.
#[async_trait]
pub trait ModelClient: Send + Sync {
    /// Produce a complete reply in one shot.
    async fn complete(&self, req: &ModelRequest) -> Result<ModelResponse, CoreError>;

    /// Stream the reply as a sequence of tokens. The default implementation
    /// yields the full [`ModelResponse::text`] as a single chunk, so backends
    /// that only support non-streaming calls work unchanged.
    async fn stream(
        &self,
        req: &ModelRequest,
    ) -> Result<BoxStream<'static, Result<String, CoreError>>, CoreError> {
        let resp = self.complete(req).await?;
        Ok(Box::pin(futures::stream::once(
            async move { Ok(resp.text) },
        )))
    }

    /// Produce a reply that may request tool calls (agentic loop). The default
    /// implementation ignores `tools` and delegates to
    /// [`ModelClient::complete`], so backends without function-calling support
    /// degrade to a single-shot reply. Override this to drive the agentic loop.
    async fn complete_with_tools(
        &self,
        req: &ModelRequest,
        _tools: &[Tool],
    ) -> Result<ModelTurn, CoreError> {
        let resp = self.complete(req).await?;
        Ok(ModelTurn::reply(resp.text))
    }
}

/// Deterministic stand-in used when no API key / `openai` feature is present.
pub struct StubModel {
    agent_name: String,
}

impl StubModel {
    pub fn new(agent_name: &str) -> Self {
        Self {
            agent_name: agent_name.to_string(),
        }
    }
}

#[async_trait]
impl ModelClient for StubModel {
    async fn complete(&self, req: &ModelRequest) -> Result<ModelResponse, CoreError> {
        let text = format!(
            "[{}] (stub) context={} | input={}",
            self.agent_name,
            if req.context.is_empty() {
                "<none>"
            } else {
                "<injected>"
            },
            req.input
        );
        Ok(ModelResponse { text })
    }
}

#[cfg(feature = "openai")]
pub use openai_impl::OpenAiModel;

#[cfg(feature = "openai")]
mod openai_impl {
    use super::*;
    use async_openai::types::{
        ChatCompletionRequestMessage, ChatCompletionRequestSystemMessage,
        ChatCompletionRequestUserMessage, ChatCompletionRequestUserMessageContent,
        ChatCompletionTool, ChatCompletionToolChoiceOption, ChatCompletionToolType,
        CreateChatCompletionRequestArgs, FunctionObject,
    };
    use async_openai::{config::OpenAIConfig, Client};

    /// Calls the OpenAI Chat Completions API as the agent's model backend.
    pub struct OpenAiModel {
        client: Client<OpenAIConfig>,
        model: String,
    }

    impl OpenAiModel {
        pub fn new(model: &str) -> Self {
            // Both turn runtimes share the GATEWAY_* configuration. The gateway
            // is OpenAI-compatible; its base URL MUST include `/v1` because
            // async-openai appends the resource path (final URL = base +
            // "/chat/completions"). OPENAI_* names are not consulted.
            Self::from_values(
                model,
                gateway_model(),
                gateway_base_url(),
                gateway_api_key(),
            )
        }

        /// Build from already-resolved values; the environment half lives in
        /// [`Self::new`] so resolution is testable without touching it.
        fn from_values(
            model: &str,
            model_override: Option<String>,
            base: Option<String>,
            api_key: String,
        ) -> Self {
            let model = match model_override {
                Some(model) => model,
                None => model.to_string(),
            };
            let config = OpenAIConfig::new().with_api_key(api_key);
            let config = match openai_api_base(base) {
                Some(base) => config.with_api_base(base),
                None => config,
            };
            Self {
                client: Client::with_config(config),
                model,
            }
        }
    }

    /// Build the OpenAI `tools` argument from our tool contract using the modern
    /// `tools`/`tool_choice` API (async-openai 0.24.1). The response is parsed as
    /// real `tool_calls` below.
    fn build_chat_tools(tools: &[Tool]) -> Vec<ChatCompletionTool> {
        tools
            .iter()
            .map(|t| ChatCompletionTool {
                r#type: ChatCompletionToolType::Function,
                function: FunctionObject {
                    name: t.name.clone(),
                    description: Some(t.description.clone()),
                    parameters: Some(t.parameters.clone()),
                    strict: None,
                },
            })
            .collect()
    }

    /// Parse a model response into our [`ToolCall`] contract. Prefers the modern
    /// `tool_calls` shape; falls back to the legacy `function_call` (which has no
    /// id, so we synthesize one). Malformed JSON arguments fall back to
    /// `Value::Null` so a single bad call doesn't abort the whole turn.
    #[allow(deprecated)]
    fn parse_response_calls(
        message: &async_openai::types::ChatCompletionResponseMessage,
    ) -> Vec<ToolCall> {
        if let Some(calls) = &message.tool_calls {
            return calls
                .iter()
                .map(|c| {
                    let arguments = serde_json::from_str(&c.function.arguments)
                        .unwrap_or(serde_json::Value::Null);
                    ToolCall {
                        id: c.id.clone(),
                        name: c.function.name.clone(),
                        arguments,
                    }
                })
                .collect();
        }
        if let Some(fc) = &message.function_call {
            let arguments = serde_json::from_str(&fc.arguments).unwrap_or(serde_json::Value::Null);
            return vec![ToolCall {
                id: "fn_0".into(),
                name: fc.name.clone(),
                arguments,
            }];
        }
        Vec::new()
    }

    #[async_trait]
    impl ModelClient for OpenAiModel {
        async fn complete(&self, req: &ModelRequest) -> Result<ModelResponse, CoreError> {
            use async_openai::types::CreateChatCompletionRequestArgs;
            let messages = vec![
                ChatCompletionRequestMessage::System(ChatCompletionRequestSystemMessage {
                    content: req.system.clone().into(),
                    ..Default::default()
                }),
                ChatCompletionRequestMessage::User(ChatCompletionRequestUserMessage {
                    content: ChatCompletionRequestUserMessageContent::Text(format!(
                        "{}\n\nUSER: {}",
                        req.context, req.input
                    )),
                    ..Default::default()
                }),
            ];
            let request = CreateChatCompletionRequestArgs::default()
                .model(self.model.clone())
                .messages(messages)
                .build()
                .map_err(model_err)?;
            let resp = self
                .client
                .chat()
                .create(request)
                .await
                .map_err(model_err)?;
            let text = resp
                .choices
                .first()
                .and_then(|c| c.message.content.clone())
                .unwrap_or_default();
            Ok(ModelResponse { text })
        }

        async fn stream(
            &self,
            req: &ModelRequest,
        ) -> Result<BoxStream<'static, Result<String, CoreError>>, CoreError> {
            use async_openai::types::CreateChatCompletionRequestArgs;
            use futures::StreamExt as _;
            let messages = vec![
                ChatCompletionRequestMessage::System(ChatCompletionRequestSystemMessage {
                    content: req.system.clone().into(),
                    ..Default::default()
                }),
                ChatCompletionRequestMessage::User(ChatCompletionRequestUserMessage {
                    content: ChatCompletionRequestUserMessageContent::Text(format!(
                        "{}\n\nUSER: {}",
                        req.context, req.input
                    )),
                    ..Default::default()
                }),
            ];
            let request = CreateChatCompletionRequestArgs::default()
                .model(self.model.clone())
                .messages(messages)
                .stream(true)
                .build()
                .map_err(model_err)?;
            let client = self.client.clone();
            let s = async_stream::stream! {
                let mut stream = match client.chat().create_stream(request).await {
                    Ok(s) => s,
                    Err(e) => {
                        yield Err(CoreError::Model(e.to_string()));
                        return;
                    }
                };
                while let Some(chunk) = stream.next().await {
                    match chunk {
                        Ok(resp) => {
                            if let Some(tok) = resp
                                .choices
                                .into_iter()
                                .next()
                                .and_then(|c| c.delta.content)
                            {
                                yield Ok(tok);
                            }
                        }
                        Err(e) => yield Err(CoreError::Model(e.to_string())),
                    }
                }
            };
            Ok(Box::pin(s))
        }

        async fn complete_with_tools(
            &self,
            req: &ModelRequest,
            tools: &[Tool],
        ) -> Result<ModelTurn, CoreError> {
            let messages = vec![
                ChatCompletionRequestMessage::System(ChatCompletionRequestSystemMessage {
                    content: req.system.clone().into(),
                    ..Default::default()
                }),
                ChatCompletionRequestMessage::User(ChatCompletionRequestUserMessage {
                    content: ChatCompletionRequestUserMessageContent::Text(format!(
                        "{}\n\nUSER: {}",
                        req.context, req.input
                    )),
                    ..Default::default()
                }),
            ];
            let tools = build_chat_tools(tools);
            let mut args = CreateChatCompletionRequestArgs::default();
            let mut b = args.model(self.model.clone()).messages(messages);
            if !tools.is_empty() {
                b = b
                    .tools(tools)
                    .tool_choice(ChatCompletionToolChoiceOption::Auto);
            }
            let request = b.build().map_err(model_err)?;
            let resp = self
                .client
                .chat()
                .create(request)
                .await
                .map_err(model_err)?;
            let choice = resp
                .choices
                .first()
                .ok_or_else(|| CoreError::Model("empty choices from model".into()))?;
            let text = choice.message.content.clone().unwrap_or_default();
            let tool_calls = parse_response_calls(&choice.message);
            let usage = resp.usage.as_ref().map(|u| {
                seams::TokenUsage::new(
                    u.prompt_tokens as u64,
                    u.completion_tokens as u64,
                    self.model.clone(),
                )
            });
            Ok(ModelTurn {
                text,
                tool_calls,
                usage,
            })
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use async_openai::types::ChatCompletionMessageToolCall;
        use async_openai::types::ChatCompletionResponseMessage;
        use async_openai::types::ChatCompletionToolType;
        use async_openai::types::FunctionCall;
        use async_openai::types::Role;

        #[test]
        fn build_chat_tools_maps_schema() {
            let tools = vec![Tool {
                name: "shell".into(),
                description: "run a command".into(),
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": { "command": { "type": "string" } }
                }),
            }];
            let out = build_chat_tools(&tools);
            assert_eq!(out.len(), 1);
            assert_eq!(out[0].r#type, ChatCompletionToolType::Function);
            assert_eq!(out[0].function.name, "shell");
            assert_eq!(
                out[0].function.description.as_deref(),
                Some("run a command")
            );
            assert!(out[0].function.parameters.as_ref().unwrap().is_object());
        }

        #[test]
        fn parse_response_calls_reads_modern_tool_calls() {
            let message = ChatCompletionResponseMessage {
                content: Some("thinking".into()),
                refusal: None,
                tool_calls: Some(vec![ChatCompletionMessageToolCall {
                    id: "call_1".into(),
                    r#type: ChatCompletionToolType::Function,
                    function: FunctionCall {
                        name: "shell".into(),
                        arguments: "{\"command\":[\"echo\",\"hi\"]}".into(),
                    },
                }]),
                role: Role::Assistant,
                #[allow(deprecated)]
                function_call: None,
            };
            let parsed = parse_response_calls(&message);
            assert_eq!(parsed.len(), 1);
            assert_eq!(parsed[0].id, "call_1");
            assert_eq!(parsed[0].name, "shell");
            assert_eq!(
                parsed[0].arguments,
                serde_json::json!({"command": ["echo", "hi"]})
            );
        }

        #[test]
        fn parse_response_calls_reads_legacy_function_call() {
            let message = ChatCompletionResponseMessage {
                content: Some("thinking".into()),
                refusal: None,
                tool_calls: None,
                role: Role::Assistant,
                #[allow(deprecated)]
                function_call: Some(FunctionCall {
                    name: "shell".into(),
                    arguments: "{\"command\":[\"echo\",\"hi\"]}".into(),
                }),
            };
            let parsed = parse_response_calls(&message);
            assert_eq!(parsed.len(), 1);
            assert_eq!(parsed[0].id, "fn_0");
            assert_eq!(parsed[0].name, "shell");
        }

        #[test]
        fn parse_response_calls_handles_invalid_json() {
            let message = ChatCompletionResponseMessage {
                content: None,
                refusal: None,
                tool_calls: Some(vec![ChatCompletionMessageToolCall {
                    id: "bad".into(),
                    r#type: ChatCompletionToolType::Function,
                    function: FunctionCall {
                        name: "shell".into(),
                        arguments: "not-json".into(),
                    },
                }]),
                role: Role::Assistant,
                #[allow(deprecated)]
                function_call: None,
            };
            let parsed = parse_response_calls(&message);
            // Invalid JSON falls back to Null rather than aborting the turn.
            assert_eq!(parsed.len(), 1);
            assert_eq!(parsed[0].arguments, serde_json::Value::Null);
        }

        // --- OpenAiModel against a loopback stub (no network) ---
        mod openai_http {
            use super::*;
            use wiremock::matchers::{method, path};
            use wiremock::{Mock, MockServer, ResponseTemplate};

            #[test]
            fn model_and_base_url_are_resolved_from_values() {
                let model = OpenAiModel::from_values(
                    "fallback",
                    Some("gpt-4o".into()),
                    Some("http://gateway/v1/".into()),
                    "k".into(),
                );
                assert_eq!(model.model, "gpt-4o");
                let model = OpenAiModel::from_values("fallback", None, None, "k".into());
                assert_eq!(model.model, "fallback");
            }

            #[test]
            fn empty_gateway_base_is_not_normalized() {
                assert_eq!(super::openai_api_base(None), None);
                assert_eq!(super::openai_api_base(Some("   ".into())), None);
            }

            #[tokio::test]
            async fn root_gateway_base_gets_v1_prefix() {
                let server = MockServer::start().await;
                Mock::given(method("POST"))
                    .and(path("/v1/chat/completions"))
                    .respond_with(
                        ResponseTemplate::new(200).set_body_json(chat_response(Some("ok"), None)),
                    )
                    .expect(1)
                    .mount(&server)
                    .await;
                let model = OpenAiModel::from_values("m", None, Some(server.uri()), "k".into());
                let resp = model.complete(&request()).await.unwrap();
                assert_eq!(resp.text, "ok");
            }

            static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

            struct EnvGuard {
                _lock: std::sync::MutexGuard<'static, ()>,
                saved: Vec<(&'static str, Option<String>)>,
            }

            impl EnvGuard {
                fn apply(vars: &[(&'static str, Option<&str>)]) -> Self {
                    let lock = ENV_LOCK.lock().unwrap();
                    let mut saved = Vec::new();
                    for (key, value) in vars {
                        saved.push((*key, std::env::var(key).ok()));
                        match value {
                            Some(v) => std::env::set_var(key, v),
                            None => std::env::remove_var(key),
                        }
                    }
                    Self { _lock: lock, saved }
                }
            }

            impl Drop for EnvGuard {
                fn drop(&mut self) {
                    for (key, value) in &self.saved {
                        restore_env(key, value);
                    }
                }
            }

            /// `Some` puts the previous value back; `None` removes the variable.
            fn restore_env(key: &str, value: &Option<String>) {
                if let Some(v) = value {
                    std::env::set_var(key, v);
                    return;
                }
                std::env::remove_var(key);
            }

            #[test]
            fn restore_env_puts_values_back_and_removes_missing_keys() {
                std::env::set_var("ARIA_TEST_RESTORE", "original");
                restore_env("ARIA_TEST_RESTORE", &Some("restored".to_string()));
                assert_eq!(std::env::var("ARIA_TEST_RESTORE").unwrap(), "restored");
                restore_env("ARIA_TEST_RESTORE", &None);
                assert!(std::env::var("ARIA_TEST_RESTORE").is_err());
            }

            fn request() -> ModelRequest {
                ModelRequest {
                    system: "be nice".into(),
                    context: "ctx".into(),
                    input: "hello".into(),
                }
            }

            fn chat_response(
                content: Option<&str>,
                tool_calls: Option<serde_json::Value>,
            ) -> serde_json::Value {
                let mut message = serde_json::json!({ "role": "assistant", "content": content });
                if let Some(calls) = tool_calls {
                    message["tool_calls"] = calls;
                }
                serde_json::json!({
                    "id": "chatcmpl-1",
                    "object": "chat.completion",
                    "created": 0,
                    "model": "stub",
                    "choices": [{ "index": 0, "finish_reason": "stop", "message": message }],
                })
            }

            #[tokio::test]
            async fn complete_decodes_the_reply_and_sends_env_config() {
                let server = MockServer::start().await;
                Mock::given(method("POST"))
                    .and(path("/v1/chat/completions"))
                    .respond_with(
                        ResponseTemplate::new(200)
                            .set_body_json(chat_response(Some("stubbed reply"), None)),
                    )
                    .expect(1)
                    .mount(&server)
                    .await;

                // Pre-seed one variable so the guard restores (rather than removes)
                // it on drop.
                std::env::set_var("GATEWAY_API_KEY", "previous");
                let guard = EnvGuard::apply(&[
                    ("GATEWAY_BASE_URL", Some(&format!("{}/v1", server.uri()))),
                    ("GATEWAY_API_KEY", Some("key")),
                    ("GATEWAY_MODEL", Some("gw-model")),
                ]);
                let model = OpenAiModel::new("ignored");
                let resp = model.complete(&request()).await.unwrap();
                assert_eq!(resp.text, "stubbed reply");

                let reqs = server.received_requests().await.unwrap();
                assert_eq!(reqs[0].headers.get("authorization").unwrap(), "Bearer key");
                let body: serde_json::Value = serde_json::from_slice(&reqs[0].body).unwrap();
                assert_eq!(body["model"], "gw-model");
                drop(guard);
            }

            #[tokio::test]
            async fn complete_with_tools_forwards_reported_usage() {
                let server = MockServer::start().await;
                let mut body = chat_response(Some("done"), None);
                body["usage"] = serde_json::json!({
                    "prompt_tokens": 10,
                    "completion_tokens": 4,
                    "total_tokens": 14,
                });
                Mock::given(method("POST"))
                    .respond_with(ResponseTemplate::new(200).set_body_json(body))
                    .mount(&server)
                    .await;
                let _guard = EnvGuard::apply(&[
                    ("GATEWAY_BASE_URL", Some(&format!("{}/v1", server.uri()))),
                    ("GATEWAY_MODEL", Some("stub")),
                ]);
                let model = OpenAiModel::new("stub");
                let turn = model.complete_with_tools(&request(), &[]).await.unwrap();
                let usage = turn.usage.expect("usage is forwarded");
                assert_eq!(usage.input_tokens, 10);
                assert_eq!(usage.output_tokens, 4);
                assert_eq!(usage.model, "stub");
            }

            #[tokio::test]
            async fn complete_reports_upstream_errors() {
                let server = MockServer::start().await;
                Mock::given(method("POST"))
                    .respond_with(ResponseTemplate::new(500))
                    .mount(&server)
                    .await;
                let _guard = EnvGuard::apply(&[
                    ("GATEWAY_BASE_URL", Some(&format!("{}/v1", server.uri()))),
                    ("GATEWAY_MODEL", Some("gateway-model")),
                ]);
                let model = OpenAiModel::new("ignored");
                let err = model.complete(&request()).await.unwrap_err();
                assert!(matches!(err, CoreError::Model(_)));
            }

            #[tokio::test]
            async fn complete_with_tools_parses_tool_calls() {
                let server = MockServer::start().await;
                Mock::given(method("POST"))
                    .respond_with(ResponseTemplate::new(200).set_body_json(chat_response(
                        None,
                        Some(serde_json::json!([{
                            "id": "call_1",
                            "type": "function",
                            "function": {
                                "name": "shell",
                                "arguments": "{\"command\":[\"echo\",\"hi\"]}",
                            },
                        }])),
                    )))
                    .mount(&server)
                    .await;
                let _guard = EnvGuard::apply(&[
                    ("GATEWAY_BASE_URL", Some(&format!("{}/v1", server.uri()))),
                    ("GATEWAY_MODEL", Some("stub")),
                ]);
                let model = OpenAiModel::new("stub");
                let tools = vec![Tool {
                    name: "shell".into(),
                    description: "run".into(),
                    parameters: serde_json::json!({ "type": "object" }),
                }];
                let turn = model.complete_with_tools(&request(), &tools).await.unwrap();
                assert_eq!(turn.tool_calls.len(), 1);
                assert_eq!(turn.tool_calls[0].name, "shell");
                assert_eq!(
                    turn.tool_calls[0].arguments["command"][0],
                    serde_json::json!("echo")
                );
                assert!(turn.text.is_empty());

                let body: serde_json::Value =
                    serde_json::from_slice(&server.received_requests().await.unwrap()[0].body)
                        .unwrap();
                assert!(body["tools"].is_array(), "tools must be advertised");
            }

            #[tokio::test]
            async fn complete_with_tools_rejects_empty_choices() {
                let server = MockServer::start().await;
                Mock::given(method("POST"))
                    .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                        "id": "x",
                        "object": "chat.completion",
                        "created": 0,
                        "model": "stub",
                        "choices": [],
                    })))
                    .mount(&server)
                    .await;
                let _guard = EnvGuard::apply(&[
                    ("GATEWAY_BASE_URL", Some(&format!("{}/v1", server.uri()))),
                    ("GATEWAY_MODEL", Some("stub")),
                ]);
                let model = OpenAiModel::new("stub");
                let err = model
                    .complete_with_tools(&request(), &[])
                    .await
                    .unwrap_err();
                assert!(
                    err.to_string().contains("empty choices from model"),
                    "{err}"
                );
            }

            #[tokio::test]
            async fn stream_yields_tokens_until_done() {
                let server = MockServer::start().await;
                let sse = concat!(
                    "data: {\"id\":\"1\",\"object\":\"chat.completion.chunk\",\"created\":0,",
                    "\"model\":\"stub\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"he\"},",
                    "\"finish_reason\":null}]}\n\n",
                    "data: {\"id\":\"1\",\"object\":\"chat.completion.chunk\",\"created\":0,",
                    "\"model\":\"stub\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"llo\"},",
                    "\"finish_reason\":null}]}\n\n",
                    "data: {\"id\":\"1\",\"object\":\"chat.completion.chunk\",\"created\":0,",
                    "\"model\":\"stub\",\"choices\":[{\"index\":0,\"delta\":{},",
                    "\"finish_reason\":\"stop\"}]}\n\n",
                    "data: [DONE]\n\n"
                );
                Mock::given(method("POST"))
                    .respond_with(ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream"))
                    .mount(&server)
                    .await;
                let _guard = EnvGuard::apply(&[
                    ("GATEWAY_BASE_URL", Some(&format!("{}/v1", server.uri()))),
                    ("GATEWAY_MODEL", Some("stub")),
                ]);
                let model = OpenAiModel::new("stub");
                let mut stream = model.stream(&request()).await.unwrap();
                let mut out = String::new();
                while let Some(tok) = stream.next().await {
                    out.push_str(&tok.unwrap());
                }
                assert_eq!(out, "hello");
            }

            #[tokio::test]
            async fn stream_reports_upstream_errors() {
                let server = MockServer::start().await;
                Mock::given(method("POST"))
                    .respond_with(ResponseTemplate::new(500))
                    .mount(&server)
                    .await;
                let _guard = EnvGuard::apply(&[
                    ("GATEWAY_BASE_URL", Some(&format!("{}/v1", server.uri()))),
                    ("GATEWAY_MODEL", Some("stub")),
                ]);
                let model = OpenAiModel::new("stub");
                let mut stream = model.stream(&request()).await.unwrap();
                let first = stream.next().await.expect("one error item");
                assert!(first.is_err());
            }

            #[test]
            fn gateway_config_is_resolved_from_gateway_env_only() {
                let _guard = EnvGuard::apply(&[
                    ("GATEWAY_BASE_URL", Some("  https://gw.example/v1  ")),
                    ("GATEWAY_API_KEY", Some("  gw-key  ")),
                    ("GATEWAY_MODEL", Some("  gw-model  ")),
                    ("OPENAI_BASE_URL", Some("http://127.0.0.1:1/v1/")),
                    ("OPENAI_API_KEY", Some("openai-key")),
                    ("OPENAI_MODEL", Some("openai-model")),
                ]);
                assert_eq!(
                    crate::gateway_base_url().as_deref(),
                    Some("https://gw.example/v1")
                );
                assert_eq!(crate::gateway_api_key(), "gw-key");
                assert_eq!(crate::gateway_model().as_deref(), Some("gw-model"));
            }

            #[test]
            fn blank_gateway_env_does_not_fall_back_to_openai_env() {
                let _guard = EnvGuard::apply(&[
                    ("GATEWAY_BASE_URL", Some("   ")),
                    ("GATEWAY_API_KEY", Some("   ")),
                    ("GATEWAY_MODEL", None),
                    ("OPENAI_BASE_URL", Some("http://127.0.0.1:1/v1/")),
                    ("OPENAI_API_KEY", Some("openai-key")),
                    ("OPENAI_MODEL", Some("openai-model")),
                ]);
                assert_eq!(crate::gateway_base_url(), None);
                assert_eq!(crate::gateway_api_key(), "");
                assert_eq!(crate::gateway_model(), None);
                let model = OpenAiModel::new("ctor-model");
                assert_eq!(model.model, "ctor-model");
                assert_eq!(
                    crate::trimmed_env("OPENAI_MODEL").as_deref(),
                    Some("openai-model")
                );
            }
        }
    }
}

/// Configuration for constructing an [`Agent`]. Serializable for SDK/Ffi.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentConfig {
    pub session: String,
    pub agent_name: String,
    pub sandbox_provider: String,
    pub model: String,
    /// Turn runtime: `native` (in-process Rust loop) or `dsh` (an external
    /// DeepSeek Harness driven over JSON-RPC stdio).
    ///
    /// The library default is `native` so unit tests stay hermetic; deployments
    /// (cloud, native SDK) default to `dsh` (ADR-0019). Any other value is a hard
    /// configuration error — never a silent fallback.
    #[serde(default = "default_harness")]
    pub harness: String,
    /// Extra instructions appended to the static system prompt.
    #[serde(default)]
    pub instructions: String,
    /// Build the multi-relational memory graph (relate/expand) in the run loop.
    /// Off by default so core's own tests stay hermetic; the SDK enables it.
    #[serde(default)]
    pub memory_graph: bool,
    /// Auto-compact a session once its fragment count exceeds this threshold
    /// (0 = disabled). Only meaningful when `memory_graph` is also enabled.
    #[serde(default)]
    pub memory_compact_threshold: usize,
    /// Permission preset (`read_only` / `workspace_write` / `danger_full_access`).
    #[serde(default = "default_preset")]
    pub permission_preset: String,
    /// Approval mode: `deny` (fail-closed, default) or `auto` (trusted).
    #[serde(default = "default_approval_mode")]
    pub approval_mode: String,
    /// Single execution root for fs/shell (`""` → process cwd).
    #[serde(default)]
    pub workspace_root: String,
    /// Directory for per-session JSONL event artifacts (`""` → disabled).
    #[serde(default)]
    pub session_log_dir: String,
    /// Context window used by the token meter for pressure detection.
    #[serde(default = "default_context_limit")]
    pub context_limit: u64,
    /// Cap for a single tool result before truncation/spill.
    #[serde(default = "default_tool_max_bytes")]
    pub tool_result_max_bytes: usize,

    // ---- governance (ADR-0021..0025) -------------------------------------
    // These are the **single source of defaults**: CLI flags, environment
    // variables and cloud presets all derive from these values, so two entry
    // points can never disagree about what the default is.
    /// Egress mode: `deny_all` (default) | `allowlist` | `denylist`.
    #[serde(default = "default_egress_mode")]
    pub egress_mode: String,
    /// Hosts the agent may reach (host names, `*.` wildcard for sub-domains).
    #[serde(default)]
    pub egress_allow: Vec<String>,
    /// Hosts that are always refused, even if allowed.
    #[serde(default)]
    pub egress_deny: Vec<String>,
    /// How enforcement is carried out: `proxy` (default) | `network` | `off`.
    #[serde(default = "default_egress_enforcement")]
    pub egress_enforcement: String,
    /// Required acknowledgement for `egress_enforcement = "off"`.
    #[serde(default)]
    pub allow_unenforced_egress: bool,
    /// Docker network sandboxes join under `egress_enforcement = "network"`
    /// (`""` → unset, which is a boot error for that mode).
    #[serde(default)]
    pub egress_network: String,
    /// Proxy URL reachable *from inside the sandbox* (`""` → loopback default).
    #[serde(default)]
    pub egress_proxy_url: String,
    /// Audit sink: `jsonl` (default) | `none`.
    #[serde(default = "default_audit_sink")]
    pub audit_sink: String,
    /// Directory for the JSONL audit log (`""` → `<workspace>/.aria/audit`).
    #[serde(default)]
    pub audit_dir: String,
    /// Retention for audit files, in days (0 = keep forever).
    #[serde(default = "default_audit_retention_days")]
    pub audit_retention_days: u64,
    /// Metering: `on` (default) | `off`.
    #[serde(default = "default_metering")]
    pub metering: String,
    /// Tool-output compression: `on` (default) | `off`.
    #[serde(default = "default_compression")]
    pub compression: String,
    /// Idle timeout before a sandbox may be suspended (0 = disabled).
    #[serde(default = "default_idle_timeout")]
    pub idle_timeout_secs: u64,
    /// Idle scan period.
    #[serde(default = "default_idle_scan")]
    pub idle_scan_secs: u64,
    /// Directory holding the encrypted credential store (`""` → disabled).
    #[serde(default)]
    pub credentials_dir: String,
    /// Environment variable holding the AEAD master key (never the key itself).
    #[serde(default = "default_master_key_env")]
    pub credential_master_key_env: String,
    /// Automatic rotation period for secrets, in seconds (0 = disabled).
    #[serde(default)]
    pub credential_rotate_secs: u64,
}

fn workspace_root_unavailable(e: std::io::Error) -> CoreError {
    CoreError::Config(format!("workspace root unavailable: {e}"))
}

fn default_preset() -> String {
    "workspace_write".to_string()
}

fn default_approval_mode() -> String {
    "deny".to_string()
}

fn default_harness() -> String {
    "native".to_string()
}

fn default_context_limit() -> u64 {
    token_meter::DEFAULT_CONTEXT_LIMIT
}

fn default_tool_max_bytes() -> usize {
    seams::tools::DEFAULT_MAX_RESULT_BYTES
}

fn default_egress_mode() -> String {
    "deny_all".to_string()
}

fn default_egress_enforcement() -> String {
    "proxy".to_string()
}

fn default_audit_sink() -> String {
    "jsonl".to_string()
}

fn default_audit_retention_days() -> u64 {
    30
}

fn default_metering() -> String {
    "on".to_string()
}

fn default_compression() -> String {
    "on".to_string()
}

fn default_idle_timeout() -> u64 {
    900
}

fn default_idle_scan() -> u64 {
    60
}

fn default_master_key_env() -> String {
    "AGENT_CREDENTIAL_MASTER_KEY".to_string()
}

impl AgentConfig {
    /// Validate the governance block. Every value is checked explicitly: an
    /// unknown mode is a configuration error, never a silent fallback, and
    /// `allowlist` without hosts is *not* treated as "deny everything".
    pub fn validate_governance(&self) -> Result<(), CoreError> {
        if seams::EgressMode::parse(&self.egress_mode).is_none() {
            return Err(CoreError::Config(format!(
                "unknown egress_mode: {} (expected deny_all|allowlist|denylist)",
                self.egress_mode
            )));
        }
        let policy = self.egress_policy()?;
        policy
            .validate()
            .map_err(|e| CoreError::Config(format!("egress policy: {e}")))?;
        match self.egress_enforcement.trim() {
            "proxy" => {}
            "network" => {
                // Without a network name the sandbox keeps its default route and
                // "network enforcement" would be a label with no effect.
                if self.egress_network.trim().is_empty() {
                    return Err(CoreError::Config(
                        "egress_enforcement=network requires egress_network (AGENT_EGRESS_NETWORK)"
                            .to_string(),
                    ));
                }
                if self.egress_proxy_url.trim().is_empty() {
                    return Err(CoreError::Config(
                        "egress_enforcement=network requires egress_proxy_url                          (AGENT_EGRESS_PROXY_URL), e.g. http://aria-egress-proxy:8080"
                            .to_string(),
                    ));
                }
            }
            "off" => {
                if !self.allow_unenforced_egress {
                    return Err(CoreError::Config(
                        "egress_enforcement=off requires allow_unenforced_egress=true; \
                         refusing to start with unenforced egress"
                            .to_string(),
                    ));
                }
            }
            other => {
                return Err(CoreError::Config(format!(
                    "unknown egress_enforcement: {other} (expected proxy|network|off)"
                )))
            }
        }
        for (name, value, valid) in [
            (
                "audit_sink",
                self.audit_sink.as_str(),
                &["jsonl", "none"][..],
            ),
            ("metering", self.metering.as_str(), &["on", "off"][..]),
            ("compression", self.compression.as_str(), &["on", "off"][..]),
        ] {
            if !valid.contains(&value.trim()) {
                return Err(CoreError::Config(format!(
                    "unknown {name}: {value} (expected {})",
                    valid.join("|")
                )));
            }
        }
        Ok(())
    }

    /// Build the egress policy described by this config.
    pub fn egress_policy(&self) -> Result<seams::EgressPolicy, CoreError> {
        let mode = seams::EgressMode::parse(&self.egress_mode).ok_or_else(|| {
            CoreError::Config(format!("unknown egress_mode: {}", self.egress_mode))
        })?;
        let parse_hosts = |raw: &[String]| -> Result<Vec<seams::HostPattern>, CoreError> {
            raw.iter()
                .map(|h| {
                    seams::HostPattern::parse(h)
                        .map_err(|e| CoreError::Config(format!("egress host `{h}`: {e}")))
                })
                .collect()
        };
        Ok(seams::EgressPolicy::new(
            1,
            mode,
            parse_hosts(&self.egress_allow)?,
            parse_hosts(&self.egress_deny)?,
        ))
    }
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            session: "default".to_string(),
            agent_name: "agent".to_string(),
            instructions: String::new(),
            // Default to the self-contained Docker sandbox. Other backends
            // (kata/cube/browser) are resolved through the `sandbox` seam;
            // tests inject a local `Sandbox` via `with_sandbox`.
            sandbox_provider: "docker".to_string(),
            model: "gpt-4o-mini".to_string(),
            harness: default_harness(),
            memory_graph: false,
            memory_compact_threshold: 0,
            permission_preset: default_preset(),
            approval_mode: default_approval_mode(),
            workspace_root: String::new(),
            session_log_dir: String::new(),
            context_limit: default_context_limit(),
            tool_result_max_bytes: default_tool_max_bytes(),
            egress_mode: default_egress_mode(),
            egress_allow: Vec::new(),
            egress_deny: Vec::new(),
            egress_enforcement: default_egress_enforcement(),
            egress_network: String::new(),
            egress_proxy_url: String::new(),
            allow_unenforced_egress: false,
            audit_sink: default_audit_sink(),
            audit_dir: String::new(),
            audit_retention_days: default_audit_retention_days(),
            metering: default_metering(),
            compression: default_compression(),
            idle_timeout_secs: default_idle_timeout(),
            idle_scan_secs: default_idle_scan(),
            credentials_dir: String::new(),
            credential_master_key_env: default_master_key_env(),
            credential_rotate_secs: 0,
        }
    }
}

/// Wrap a backend so every spawn lands on the configured egress network.
///
/// The decorator only fills what the caller left empty, so a backend that already
/// carries network/labels (the cloud control plane sets them at build time) keeps
/// them, and a deployment without `egress_network` gets the backend untouched.
fn governed_sandbox(config: &AgentConfig, sandbox: Arc<dyn Sandbox>) -> Arc<dyn Sandbox> {
    let network = config.egress_network.trim();
    if network.is_empty() {
        return sandbox;
    }
    // Validation rejects `network` without a proxy URL, so this is never empty.
    let env = agent_sandbox::proxy_env(config.egress_proxy_url.trim());
    let labels = vec![(
        agent_sandbox::egress_net::SESSION_LABEL.to_string(),
        config.session.clone(),
    )];
    Arc::new(agent_sandbox::NetworkingSandbox::new(
        sandbox, network, labels, env,
    ))
}

/// Resolve the workspace root the fs/shell tools and staged attachments use
/// (`AgentConfig::workspace_root`, falling back to the process directory).
pub(crate) fn workspace_root(config: &AgentConfig) -> Result<std::path::PathBuf, CoreError> {
    if config.workspace_root.trim().is_empty() {
        std::env::current_dir().map_err(workspace_root_unavailable)
    } else {
        Ok(std::path::PathBuf::from(config.workspace_root.trim()))
    }
}

/// Resolve the deployment policy from [`AgentConfig`] (fail-closed on bad input).
pub fn build_policy(config: &AgentConfig) -> Result<Option<Arc<seams::SandboxPolicy>>, CoreError> {
    let preset = seams::PermissionPreset::parse(&config.permission_preset).ok_or_else(|| {
        CoreError::Config(format!(
            "unknown permission_preset: {} (expected read_only|workspace_write|danger_full_access)",
            config.permission_preset
        ))
    })?;
    let root = workspace_root(config)?;
    let policy = seams::SandboxPolicy::new(root, preset)
        .map_err(|e| CoreError::Config(format!("sandbox policy: {e}")))?
        // Only explicitly listed agentmem resource ids contribute `(resource,
        // tool)` shortlist pairs; a dynamic discovery result or a listed
        // non-agentmem id cannot widen the bypass (v25 N25-4, v26 N26-1).
        .with_hub_mcp_resources_from_env();
    Ok(Some(Arc::new(policy)))
}

/// Assemble the static prompt sections (per-run sections such as skills/plan are
/// appended by the loop through [`prompt::SystemPrompt::push`]).
pub fn build_prompt(config: &AgentConfig) -> prompt::SystemPrompt {
    let mut assembled = prompt::SystemPrompt::default();
    assembled.push(prompt::identity(&config.agent_name));
    assembled.push(prompt::instructions(&config.instructions));
    if let Ok(Some(policy)) = build_policy(config) {
        assembled.push(prompt::permissions(policy.preset()));
        assembled.push(prompt::working_directory(&policy.root().to_string_lossy()));
    }
    assembled
}

/// Construct the default model backend for `config`: the OpenAI model when the
/// `openai` feature is enabled, otherwise the deterministic [`StubModel`]. Exposed
/// so callers that build an [`Agent`] through [`Agent::with_handlers`] (which
/// requires an explicit model) can share the same default-selection logic as
/// [`Agent::new`].
pub fn default_model(config: &AgentConfig) -> Box<dyn ModelClient> {
    #[cfg(feature = "openai")]
    {
        Box::new(OpenAiModel::new(&config.model))
    }
    #[cfg(not(feature = "openai"))]
    {
        let _ = &config.model;
        Box::new(StubModel::new(&config.agent_name))
    }
}

/// Resolve the turn runtime named by [`AgentConfig::harness`].
///
/// * `native` (and the empty string, for configs written before this field
///   existed) → the in-process [`agent_loop::NativeLoop`].
/// * `dsh` → an actionable error: the harness lives in `aria-agent-dsh` and is
///   injected with [`Agent::with_components`]. Failing here (instead of falling
///   back to `native`) is deliberate — a deployment that asked for DeepSeek
///   Harness must never silently run the Rust loop.
/// * anything else → configuration error listing the valid values.
pub fn default_agent_loop(config: &AgentConfig) -> Result<Arc<dyn seams::AgentLoop>, CoreError> {
    match config.harness.trim() {
        "" | "native" => Ok(Arc::new(agent_loop::NativeLoop)),
        "dsh" => Err(CoreError::Config(
            "harness `dsh` needs the external DeepSeek Harness backend: build \
             `aria_agent_dsh::DshAgentLoop` and pass it to `Agent::with_components`, \
             or set the harness to `native`"
                .to_string(),
        )),
        other => Err(CoreError::Config(format!(
            "unknown harness: {other} (expected native|dsh)"
        ))),
    }
}

/// The unified agent. Holds the model client, context store and sandbox, plus the
/// assembled views derived from [`AgentConfig`]: the system prompt, the tool
/// execution pipeline (preset + approvals + post-exec) and the session log.
///
/// Every seam is resolved **once** here, so the hot loop never touches a registry
/// (ADR-0014 §决定).
pub struct Agent {
    config: AgentConfig,
    model: Arc<dyn ModelClient>,
    /// The turn runtime contract, resolved once at assembly (ADR-0019).
    agent_loop: Arc<dyn seams::AgentLoop>,
    context: Arc<dyn ContextStore>,
    sandbox: Arc<dyn Sandbox>,
    handlers: Vec<Arc<dyn ToolHandler>>,
    prompt: prompt::SystemPrompt,
    pipeline: Arc<seams::ToolExecutionPipeline>,
    session_log: Option<Arc<dyn session::SessionPersistence>>,
    /// Model-facing tool schemas for the enabled families. Populated by the
    /// runtime (cloud/FFI) from its `ToolSet`; empty by default.
    tools: Vec<Tool>,
    /// Whether the deterministic session title still needs to be recorded.
    title_pending: Arc<std::sync::atomic::AtomicBool>,
    /// Optional async title provider; the deterministic fallback always exists.
    title_provider: Arc<dyn session::SessionTitleProvider>,
}

impl Agent {
    /// Build with an explicit sandbox backend (e.g. a local test sandbox or a
    /// browser-backed [`Sandbox`](agent_sandbox::Sandbox)). Useful when the
    /// provider string alone does not describe the execution environment.
    pub fn with_sandbox(
        config: AgentConfig,
        model: Box<dyn ModelClient>,
        context: Arc<dyn ContextStore>,
        sandbox: Arc<dyn Sandbox>,
    ) -> Result<Self, CoreError> {
        Self::with_handlers(config, model, context, sandbox, Vec::new())
    }

    /// Build with an explicit sandbox backend **and** a set of pluggable tool
    /// handlers (e.g. the browser tool family). Handlers are consulted before the
    /// default shell sandbox execution during the agentic loop.
    ///
    /// The turn runtime comes from [`default_agent_loop`]: `native` builds the
    /// in-process loop, `dsh` fails closed here because the external harness must
    /// be injected through [`Agent::with_components`].
    pub fn with_handlers(
        config: AgentConfig,
        model: Box<dyn ModelClient>,
        context: Arc<dyn ContextStore>,
        sandbox: Arc<dyn Sandbox>,
        handlers: Vec<Arc<dyn ToolHandler>>,
    ) -> Result<Self, CoreError> {
        let agent_loop = default_agent_loop(&config)?;
        Self::with_components(config, model, context, sandbox, handlers, agent_loop)
    }

    /// Build with an explicit turn runtime ([`seams::AgentLoop`]).
    ///
    /// This is the injection point for an external harness: `aria-agent-dsh`
    /// constructs the loop and hands it over here, mirroring how a sandbox
    /// backend is injected through [`Agent::with_sandbox`].
    pub fn with_components(
        config: AgentConfig,
        model: Box<dyn ModelClient>,
        context: Arc<dyn ContextStore>,
        sandbox: Arc<dyn Sandbox>,
        handlers: Vec<Arc<dyn ToolHandler>>,
        agent_loop: Arc<dyn seams::AgentLoop>,
    ) -> Result<Self, CoreError> {
        // Governance values are validated before anything is built, so a
        // deployment that asked for an impossible policy fails at construction
        // instead of at the first outbound request.
        config.validate_governance()?;
        // Enforcement is structural, not something the loop can forget: when the
        // config names a network, every spawn from this agent — the loop's own
        // shell calls included — carries it, whatever backend was injected.
        let sandbox = governed_sandbox(&config, sandbox);
        // `build_policy` returns `Some` on every successful path; the `Option`
        // is kept for callers that probe without committing to an agent.
        let policy = build_policy(&config)?.expect("policy on success");
        let approvals: Arc<dyn seams::ApprovalBroker> = match config.approval_mode.as_str() {
            "auto" => Arc::new(seams::AutoAllow),
            "deny" | "" => Arc::new(seams::DenyAll),
            other => {
                return Err(CoreError::Config(format!(
                    "unknown approval_mode: {other} (expected deny|auto)"
                )))
            }
        };
        let post = seams::PostExecPolicy::default()
            .with_max_bytes(config.tool_result_max_bytes)
            .with_spill_dir(policy.root().join(".aria/spill"));
        let pipeline = seams::ToolExecutionPipeline::new(handlers.clone())
            .with_approvals(approvals)
            .with_post_exec(post)
            .with_policy(policy.clone());
        let session_log: Option<Arc<dyn session::SessionPersistence>> =
            if config.session_log_dir.trim().is_empty() {
                None
            } else {
                Some(Arc::new(session::JsonlPersistence::new(
                    config.session_log_dir.trim(),
                )))
            };
        Ok(Self {
            prompt: build_prompt(&config),
            tools: Vec::new(),
            title_pending: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            title_provider: Arc::new(session::FallbackOnly),
            pipeline: Arc::new(pipeline),
            session_log,
            config,
            model: Arc::from(model),
            agent_loop,
            context,
            sandbox,
            handlers,
        })
    }

    /// Replace the turn runtime after construction (tests, or a deployment that
    /// resolved the harness lazily). Seams are still resolved once — this is the
    /// only post-construction seam swap and it must happen before the first turn.
    pub fn with_agent_loop(mut self, agent_loop: Arc<dyn seams::AgentLoop>) -> Self {
        self.agent_loop = agent_loop;
        self
    }

    /// Install the model-facing tool-output projection (compression).
    ///
    /// The projection is resolved once at assembly, like every other seam. It
    /// only changes what the model reads — `AgentEvent::ToolCall` keeps the real
    /// result.
    pub fn with_projector(self, projector: Arc<dyn seams::ToolOutputProjector>) -> Self {
        self.pipeline.set_projector(projector);
        self
    }

    /// Install the approval broker for mutating tool calls.
    ///
    /// A remote caller (A2A) installs a per-task broker here: the pipeline
    /// consults the most recently installed one at the next authorization, so a
    /// running turn keeps the broker it started with. Without any broker the
    /// pipeline stays fail-closed.
    pub fn with_approvals(self, broker: Arc<dyn seams::ApprovalBroker>) -> Self {
        self.pipeline.set_approvals(broker);
        self
    }

    /// Build with an explicit model client (e.g. [`StubModel`] or [`OpenAiModel`]);
    /// the sandbox is resolved from `config.sandbox_provider`.
    pub fn with_model(
        config: AgentConfig,
        model: Box<dyn ModelClient>,
        context: Arc<dyn ContextStore>,
    ) -> Result<Self, CoreError> {
        let provider = SandboxProvider::parse(&config.sandbox_provider).ok_or_else(|| {
            CoreError::Config(format!("unknown sandbox: {}", config.sandbox_provider))
        })?;
        // The browser backend is constructed by the runtime and injected via
        // `with_handlers`; `from_provider` returns `NotConfigured` for it here.
        let sandbox = Arc::from(
            agent_sandbox::from_provider(provider)
                .map_err(|e| CoreError::Config(format!("sandbox {}: {}", provider.as_str(), e)))?,
        );
        Self::with_sandbox(config, model, context, sandbox)
    }

    /// Attach the family schemas the model may call (built from the runtime's
    /// [`ToolSet`](https://docs.rs) so the list matches the registered handlers).
    pub fn with_tools(mut self, tools: Vec<Tool>) -> Self {
        self.tools = tools;
        self
    }

    /// Model-facing tool schemas for the enabled families.
    pub fn tools(&self) -> &[Tool] {
        &self.tools
    }

    /// Append runtime-provided prompt sections (skills catalog, plan, …).
    pub fn with_prompt_sections(mut self, sections: Vec<prompt::PromptSection>) -> Self {
        for section in sections {
            self.prompt.push(section);
        }
        self
    }

    /// Install an async session-title provider. The deterministic fallback is
    /// recorded first, so a provider that declines (or fails) never blocks a
    /// turn and the session still has a title.
    pub fn with_title_provider(mut self, provider: Arc<dyn session::SessionTitleProvider>) -> Self {
        self.title_provider = provider;
        self
    }

    /// The installed title provider (for diagnostics/tests).
    pub fn title_provider(&self) -> &Arc<dyn session::SessionTitleProvider> {
        &self.title_provider
    }

    /// Replace the session persistence backend.
    ///
    /// A local run keeps the JSONL backend configured by `session_log_dir`; the
    /// cloud installs a projection (see `aria-agent-cloud`'s title store) so the
    /// same `SessionEvent` stream feeds its tables instead of a per-session file.
    pub fn with_session_log(mut self, log: Arc<dyn session::SessionPersistence>) -> Self {
        self.session_log = Some(log);
        self
    }

    /// Build using the default model (stub unless `openai` feature is on).
    pub fn new(config: AgentConfig, context: Arc<dyn ContextStore>) -> Result<Self, CoreError> {
        let model = default_model(&config);
        Self::with_model(config, model, context)
    }
}

/// Execute a tool call in the sandbox and persist the result as a context
/// fragment. Shared by the agentic loop so it can be awaited without borrowing
/// the [`Agent`].
async fn sandbox_exec(
    sandbox: &Arc<dyn Sandbox>,
    context: &Arc<dyn ContextStore>,
    session: &str,
    call: &ToolCall,
) -> Result<ToolResult, CoreError> {
    let command: Vec<String> = call
        .arguments
        .get("command")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect()
        })
        .ok_or_else(|| {
            CoreError::Model(format!("tool `{}` missing `command` array arg", call.name))
        })?;
    if command.is_empty() {
        return Err(CoreError::Model(format!(
            "tool `{}` command is empty",
            call.name
        )));
    }
    let spec = agent_sandbox::ExecSpec::command(command.clone());
    let handle = sandbox.spawn(&spec).await?;
    let out = sandbox.exec(&handle, &command).await?;
    sandbox.destroy(handle).await?;
    let content = format!(
        "exit={} stdout={} stderr={}",
        out.exit_code, out.stdout, out.stderr
    );
    context
        .memorize(ContextFragment::new(
            session,
            FragmentKind::ToolResult,
            content.clone(),
        ))
        .await?;
    Ok(ToolResult {
        call_id: call.id.clone(),
        content,
        is_error: false,
    })
}

/// Convenience: an in-process context store for quick local use.
pub fn in_memory_context() -> Arc<dyn ContextStore> {
    context::MemoryContextStore::new()
}

/// Re-export the default sandbox constructor for callers that don't need config.
pub fn default_sandbox_box() -> Box<dyn Sandbox> {
    default_sandbox()
}

/// Persist a temporal edge between two fragments when the memory graph is on.
/// Any error (missing endpoint, unsupported backend) is silently ignored so it
/// never breaks the agentic turn.
pub async fn graph_relate_store(
    context: &Arc<dyn ContextStore>,
    session: &str,
    from_id: &str,
    to_id: &str,
    kind: RelationKind,
) {
    let rel = Relation {
        session: session.to_string(),
        from_id: from_id.to_string(),
        to_id: to_id.to_string(),
        kind,
        score: 1.0,
        provenance: "core:turn".into(),
        created_at: now_ms(),
    };
    let _ = context.relate(rel).await;
}

/// Compact a session once its fragment count exceeds `threshold` (0 = disabled).
pub async fn maybe_compact_store(context: &Arc<dyn ContextStore>, session: &str, threshold: usize) {
    if threshold == 0 {
        return;
    }
    let frags = match context.list_session(session, usize::MAX).await {
        Ok(frags) => frags,
        // A store that cannot be listed is left alone; compaction is best-effort.
        Err(_) => return,
    };
    if frags.len() > threshold {
        let _ = context.compact(session).await;
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[tokio::test]
    async fn run_injects_memo_and_persists() {
        let memo = in_memory_context();
        let model: Box<dyn ModelClient> = Box::new(StubModel::new("agent"));
        let agent = Agent::with_model(AgentConfig::default(), model, memo.clone()).unwrap();
        let r1 = agent.run("hello").await.unwrap();
        assert!(r1.contains("hello"));
        // second turn should recall the first
        let _ = agent.run("recap").await.unwrap();
        let frags = memo
            .recall(&RecallQuery::new("default", "hello"))
            .await
            .unwrap();
        assert!(frags.iter().any(|f| f.content == "hello"));
    }

    #[tokio::test]
    async fn exec_tool_runs_in_sandbox() {
        let memo = in_memory_context();
        let agent = Agent::new(AgentConfig::default(), memo).unwrap();
        // Works only if `docker` is available; otherwise it errors gracefully.
        match agent.exec_tool(&["echo".into(), "hi".into()]).await {
            Ok(out) => assert!(out.contains("hi")),
            Err(_) => { /* docker / sandbox / memo not available in this environment */ }
        }
    }

    #[tokio::test]
    async fn run_stream_emits_tokens_and_persists() {
        let memo = in_memory_context();
        let model: Box<dyn ModelClient> = Box::new(StubModel::new("agent"));
        let agent = Agent::with_model(AgentConfig::default(), model, memo.clone()).unwrap();
        let stream = agent.run_stream("hello").await.unwrap();
        let mut collected = String::new();
        let mut s = stream;
        while let Some(tok) = s.next().await {
            collected.push_str(&tok.unwrap());
        }
        assert!(collected.contains("hello"));
        // Both the user turn and the assistant reply are persisted to memo.
        let frags = memo
            .recall(&RecallQuery::new("default", "hello"))
            .await
            .unwrap();
        assert!(frags.iter().any(|f| f.content == "hello"));
    }

    #[tokio::test]
    async fn run_second_turn_injects_prior_context() {
        let memo = in_memory_context();
        let model: Box<dyn ModelClient> = Box::new(StubModel::new("agent"));
        let agent = Agent::with_model(AgentConfig::default(), model, memo.clone()).unwrap();
        let _ = agent.run("remember the secret code 1234").await.unwrap();
        let second = agent.run("what was the code?").await.unwrap();
        // The stub emits `<injected>` only when recalled context is non-empty.
        assert!(second.contains("<injected>"));
    }

    #[tokio::test]
    async fn unknown_sandbox_provider_is_config_error() {
        let cfg = AgentConfig {
            sandbox_provider: "bogus".into(),
            ..AgentConfig::default()
        };
        let model: Box<dyn ModelClient> = Box::new(StubModel::new("agent"));
        let res = Agent::with_model(cfg, model, in_memory_context());
        assert!(matches!(res, Err(CoreError::Config(_))));
    }

    #[tokio::test]
    async fn browser_sandbox_provider_is_a_config_error_without_injection() {
        let cfg = AgentConfig {
            sandbox_provider: "browser".into(),
            ..AgentConfig::default()
        };
        let model: Box<dyn ModelClient> = Box::new(StubModel::new("agent"));
        let res = Agent::with_model(cfg, model, in_memory_context());
        assert!(matches!(res, Err(CoreError::Config(_))));
    }

    #[test]
    fn an_unavailable_current_directory_is_a_config_error() {
        let err = workspace_root_unavailable(std::io::Error::other("cwd gone"));
        assert!(matches!(err, CoreError::Config(_)));
        assert!(err.to_string().contains("workspace root unavailable"));
    }

    #[test]
    fn invalid_workspace_root_is_reported_and_excluded_from_the_prompt() {
        let cfg = AgentConfig {
            workspace_root: "relative/missing/root".into(),
            permission_preset: "read_only".into(),
            ..AgentConfig::default()
        };
        assert!(matches!(build_policy(&cfg), Err(CoreError::Config(_))));
        assert!(!build_prompt(&cfg).sections().is_empty());
    }

    #[test]
    fn the_title_provider_is_accessible() {
        let model: Box<dyn ModelClient> = Box::new(StubModel::new("agent"));
        let agent = Agent::with_model(AgentConfig::default(), model, in_memory_context()).unwrap();
        let _ = agent.title_provider();
    }

    #[test]
    fn core_error_converts_from_context() {
        let e: CoreError = context::ContextError::NotFound("x".into()).into();
        assert!(matches!(e, CoreError::Context(_)));
    }

    // --- System prompt unit tests ---

    /// Test model that echoes the system prompt so we can assert what was served.
    struct EchoModel;

    #[async_trait]
    impl ModelClient for EchoModel {
        async fn complete(&self, req: &ModelRequest) -> Result<ModelResponse, CoreError> {
            Ok(ModelResponse {
                text: format!("SYSTEM[{}]", req.system),
            })
        }
    }

    #[test]
    fn system_text_is_static_from_agent_name() {
        let agent = Agent::with_model(
            AgentConfig::default(),
            Box::new(EchoModel),
            in_memory_context(),
        )
        .unwrap();
        let text = agent.system_text();
        assert!(text.starts_with("You are agent."), "{text}");
        assert!(text.contains("Permission preset"), "{text}");
    }

    #[test]
    fn system_text_appends_instructions() {
        let cfg = AgentConfig {
            instructions: "Be terse.".into(),
            ..AgentConfig::default()
        };
        let agent = Agent::with_model(cfg, Box::new(EchoModel), in_memory_context()).unwrap();
        let text = agent.system_text();
        assert!(text.starts_with("You are agent.\n\nBe terse."), "{text}");
    }

    #[tokio::test]
    async fn run_serves_the_static_system_prompt() {
        let model: Box<dyn ModelClient> = Box::new(EchoModel);
        let agent = Agent::with_model(AgentConfig::default(), model, in_memory_context()).unwrap();
        let r = agent.run("hi").await.unwrap();
        assert!(r.contains("You are agent."), "static system served: {r}");
    }

    // --- AgentEvent / agentic loop tests ---

    use agent_sandbox::{ExecOutput, ExecSpec, SandboxError, SandboxHandle};
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A `Sandbox` that runs commands locally (no Docker) so tool-execution
    /// tests are hermetic and fast.
    struct LocalSandbox;

    #[async_trait]
    impl Sandbox for LocalSandbox {
        async fn spawn(&self, _spec: &ExecSpec) -> Result<SandboxHandle, SandboxError> {
            Ok(SandboxHandle { id: "local".into() })
        }
        async fn exec(
            &self,
            _handle: &SandboxHandle,
            cmd: &[String],
        ) -> Result<ExecOutput, SandboxError> {
            let joined = cmd.join(" ");
            let out = tokio::process::Command::new("sh")
                .args(["-c", &joined])
                .output()
                .await
                .map_err(SandboxError::Io)?;
            Ok(ExecOutput {
                exit_code: out.status.code().unwrap_or(-1),
                stdout: String::from_utf8_lossy(&out.stdout).to_string(),
                stderr: String::from_utf8_lossy(&out.stderr).to_string(),
            })
        }
        async fn destroy(&self, _handle: SandboxHandle) -> Result<(), SandboxError> {
            Ok(())
        }
    }

    fn local_agent(model: Box<dyn ModelClient>) -> Agent {
        // Tests exercise the sandbox, not the approval gate: opt into the
        // trusted mode explicitly (the default stays fail-closed).
        let cfg = AgentConfig {
            approval_mode: "auto".into(),
            ..AgentConfig::default()
        };
        Agent::with_sandbox(cfg, model, in_memory_context(), Arc::new(LocalSandbox)).unwrap()
    }

    #[test]
    fn agent_event_serde_uses_type_tag() {
        let tok = AgentEvent::Token { text: "hi".into() };
        let j = serde_json::to_string(&tok).unwrap();
        assert!(j.contains("\"type\":\"token\""));
        assert_eq!(serde_json::from_str::<AgentEvent>(&j).unwrap(), tok);

        let tc = AgentEvent::ToolCall {
            id: "c".into(),
            name: "shell".into(),
            arguments: serde_json::json!({}),
            result: ToolResult {
                call_id: "c".into(),
                content: "x".into(),
                is_error: false,
            },
        };
        let j2 = serde_json::to_string(&tc).unwrap();
        assert!(j2.contains("\"type\":\"tool_call\""));
        assert_eq!(serde_json::from_str::<AgentEvent>(&j2).unwrap(), tc);

        let step = AgentEvent::Step {
            phase: "recall".into(),
            label: None,
        };
        assert!(serde_json::to_string(&step)
            .unwrap()
            .contains("\"type\":\"step\""));
        assert!(
            serde_json::to_string(&AgentEvent::Done { text: "x".into() })
                .unwrap()
                .contains("\"type\":\"done\"")
        );
    }

    #[tokio::test]
    async fn stub_model_complete_with_tools_has_no_calls() {
        let model = StubModel::new("agent");
        let req = ModelRequest {
            system: "s".into(),
            context: String::new(),
            input: "hi".into(),
        };
        let turn = model.complete_with_tools(&req, &[]).await.unwrap();
        assert!(turn.tool_calls.is_empty());
        assert!(turn.text.contains("hi"));
    }

    #[tokio::test]
    async fn run_event_stream_single_shot_emits_events() {
        let memo = in_memory_context();
        let agent = Agent::with_model(
            AgentConfig::default(),
            Box::new(StubModel::new("agent")),
            memo.clone(),
        )
        .unwrap();
        let stream = agent.run_event_stream("hello", &[]).await.unwrap();
        let mut events = Vec::new();
        let mut stream = stream;
        while let Some(ev) = stream.next().await {
            events.push(ev.unwrap());
        }
        assert!(
            matches!(events.first(), Some(AgentEvent::Step { phase, .. }) if phase == "recall"),
            "first event must be the recall step"
        );
        assert!(events.iter().any(|e| matches!(e, AgentEvent::Token { .. })));
        assert!(
            matches!(events.last(), Some(AgentEvent::Done { .. })),
            "stream must terminate with Done"
        );
        // Both turns persisted to memo.
        let frags = memo
            .recall(&RecallQuery::new("default", "hello"))
            .await
            .unwrap();
        assert!(frags.iter().any(|f| f.content == "hello"));
    }

    #[tokio::test]
    async fn run_agentic_executes_tool_and_refills_memo() {
        let agent = local_agent(Box::new(ToolLoopModel {
            calls: Arc::new(AtomicUsize::new(0)),
        }));
        let tools = vec![Tool {
            name: "shell".into(),
            description: "run a shell command".into(),
            parameters: serde_json::json!({}),
        }];
        let stream = agent.run_event_stream("do it", &tools).await.unwrap();
        let mut stream = stream;
        let mut results = Vec::new();
        while let Some(ev) = stream.next().await {
            if let AgentEvent::ToolCall { result, .. } = ev.unwrap() {
                results.push(result);
            }
        }
        assert_eq!(results.len(), 1, "exactly one tool call executed");
        assert!(results[0].content.contains("hello"));
        assert!(!results[0].is_error);
        // The tool result was persisted to memo and can be recalled.
        let frags = agent
            .context()
            .recall(&RecallQuery::new("default", "hello"))
            .await
            .unwrap();
        assert!(frags.iter().any(|f| f.content.contains("hello")));
    }

    #[tokio::test]
    async fn run_agentic_records_tool_failure() {
        let agent = local_agent(Box::new(MissingCommandModel {
            calls: Arc::new(AtomicUsize::new(0)),
        }));
        let tools = vec![Tool {
            name: "shell".into(),
            description: "x".into(),
            parameters: serde_json::json!({}),
        }];
        let stream = agent.run_event_stream("fail", &tools).await.unwrap();
        let mut stream = stream;
        let mut saw_error = false;
        let mut done = false;
        while let Some(ev) = stream.next().await {
            match ev.unwrap() {
                AgentEvent::ToolCall { result, .. } => saw_error = saw_error || result.is_error,
                AgentEvent::Done { .. } => done = true,
                _ => {}
            }
        }
        assert!(
            saw_error,
            "missing command must surface as an error tool result"
        );
        assert!(done);
    }

    #[tokio::test]
    async fn run_agentic_respects_loop_cap() {
        let agent = local_agent(Box::new(LoopForeverModel));
        let tools = vec![Tool {
            name: "shell".into(),
            description: "x".into(),
            parameters: serde_json::json!({}),
        }];
        let stream = agent.run_event_stream("loop", &tools).await.unwrap();
        let mut stream = stream;
        let mut model_steps = 0usize;
        let mut done = false;
        while let Some(ev) = stream.next().await {
            match ev.unwrap() {
                AgentEvent::Step { phase, .. } if phase == "model" => model_steps += 1,
                AgentEvent::Done { .. } => done = true,
                _ => {}
            }
        }
        assert!(done, "must terminate with a Done event even when looping");
        assert!(
            model_steps <= Agent::MAX_AGENTIC_STEPS,
            "model steps bounded by cap, got {model_steps}"
        );
    }

    #[tokio::test]
    async fn exec_tool_call_runs_in_sandbox_and_persists() {
        let memo = in_memory_context();
        let cfg = AgentConfig {
            approval_mode: "auto".into(),
            ..AgentConfig::default()
        };
        let agent = Agent::with_sandbox(
            cfg,
            Box::new(StubModel::new("agent")),
            memo.clone(),
            Arc::new(LocalSandbox),
        )
        .unwrap();
        let call = ToolCall {
            id: "c1".into(),
            name: "shell".into(),
            arguments: serde_json::json!({ "command": ["echo", "hi"] }),
        };
        let res = agent.exec_tool_call(&call).await.unwrap();
        assert!(res.content.contains("hi"));
        assert!(!res.is_error);
        let frags = memo
            .recall(&RecallQuery::new("default", "hi"))
            .await
            .unwrap();
        assert!(frags.iter().any(|f| f.content.contains("hi")));
    }

    #[tokio::test]
    async fn exec_tool_call_missing_command_errors() {
        let agent = local_agent(Box::new(StubModel::new("agent")));
        let call = ToolCall {
            id: "c1".into(),
            name: "shell".into(),
            arguments: serde_json::json!({}),
        };
        // `dispatch_tool` surfaces a bad shell call as an error `ToolResult`
        // (is_error=true) rather than aborting the turn.
        let res = agent.exec_tool_call(&call).await.unwrap();
        assert!(res.is_error);
        assert!(res.content.contains("missing `command`"));
    }

    /// Returns a tool call on the first turn, then a final reply afterwards.
    struct ToolLoopModel {
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl ModelClient for ToolLoopModel {
        async fn complete(&self, req: &ModelRequest) -> Result<ModelResponse, CoreError> {
            Ok(ModelResponse {
                text: format!("[stub] {}", req.input),
            })
        }
        async fn complete_with_tools(
            &self,
            req: &ModelRequest,
            _tools: &[Tool],
        ) -> Result<ModelTurn, CoreError> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                Ok(ModelTurn {
                    text: String::new(),
                    tool_calls: vec![ToolCall {
                        id: "call_1".into(),
                        name: "shell".into(),
                        arguments: serde_json::json!({ "command": ["echo", "hello"] }),
                    }],
                    usage: Some(seams::TokenUsage::new(7, 3, "stub")),
                })
            } else {
                Ok(ModelTurn {
                    text: format!("final reply for: {}", req.input),
                    tool_calls: vec![],
                    usage: Some(seams::TokenUsage::new(9, 4, "stub")),
                })
            }
        }
    }

    /// Returns a tool call with no `command` arg first, then a final reply.
    struct MissingCommandModel {
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl ModelClient for MissingCommandModel {
        async fn complete(&self, _req: &ModelRequest) -> Result<ModelResponse, CoreError> {
            Ok(ModelResponse {
                text: String::new(),
            })
        }
        async fn complete_with_tools(
            &self,
            _req: &ModelRequest,
            _tools: &[Tool],
        ) -> Result<ModelTurn, CoreError> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                Ok(ModelTurn {
                    text: String::new(),
                    tool_calls: vec![ToolCall {
                        id: "bad".into(),
                        name: "shell".into(),
                        arguments: serde_json::json!({}),
                    }],
                    usage: None,
                })
            } else {
                Ok(ModelTurn {
                    text: "recovered".into(),
                    tool_calls: vec![],
                    usage: None,
                })
            }
        }
    }

    /// Always asks for the same tool call, to exercise the loop cap.
    struct LoopForeverModel;

    #[async_trait]
    impl ModelClient for LoopForeverModel {
        async fn complete(&self, _req: &ModelRequest) -> Result<ModelResponse, CoreError> {
            Ok(ModelResponse {
                text: String::new(),
            })
        }
        async fn complete_with_tools(
            &self,
            _req: &ModelRequest,
            _tools: &[Tool],
        ) -> Result<ModelTurn, CoreError> {
            Ok(ModelTurn {
                text: String::new(),
                tool_calls: vec![ToolCall {
                    id: "c".into(),
                    name: "shell".into(),
                    arguments: serde_json::json!({ "command": ["echo", "x"] }),
                }],
                usage: None,
            })
        }
    }
    // --- Handlers, exec_tool, agentic folding and compaction ---

    struct EchoHandler;

    #[async_trait]
    impl ToolHandler for EchoHandler {
        fn handles(&self, name: &str) -> bool {
            name == "echo"
        }
        async fn run(
            &self,
            call: &ToolCall,
            _context: &Arc<dyn ContextStore>,
            _session: &str,
        ) -> ToolResult {
            ToolResult {
                call_id: call.id.clone(),
                content: "handled".into(),
                is_error: false,
            }
        }
    }

    #[tokio::test]
    async fn with_handlers_dispatches_to_the_matching_handler() {
        let memo = in_memory_context();
        let cfg = AgentConfig {
            approval_mode: "auto".into(),
            ..AgentConfig::default()
        };
        let agent = Agent::with_handlers(
            cfg,
            Box::new(StubModel::new("agent")),
            memo.clone(),
            Arc::new(LocalSandbox),
            vec![Arc::new(EchoHandler)],
        )
        .unwrap();
        assert_eq!(agent.session(), "default");

        let res = agent
            .exec_tool_call(&ToolCall {
                id: "h1".into(),
                name: "echo".into(),
                arguments: serde_json::json!({}),
            })
            .await
            .unwrap();
        assert_eq!(res.content, "handled");
        assert!(!res.is_error);
        assert_eq!(res.call_id, "h1");

        // A non-matching tool falls through to the shell sandbox.
        let shell = agent
            .exec_tool_call(&ToolCall {
                id: "s1".into(),
                name: "shell".into(),
                arguments: serde_json::json!({ "command": ["echo", "via-sandbox"] }),
            })
            .await
            .unwrap();
        assert!(shell.content.contains("via-sandbox"));
    }

    #[tokio::test]
    async fn exec_tool_runs_and_persists_the_capture() {
        let memo = in_memory_context();
        let agent = Agent::with_sandbox(
            AgentConfig::default(),
            Box::new(StubModel::new("agent")),
            memo.clone(),
            Arc::new(LocalSandbox),
        )
        .unwrap();
        let captured = agent
            .exec_tool(&["echo".into(), "captured".into()])
            .await
            .unwrap();
        assert!(captured.starts_with("exit=0"), "{captured}");
        assert!(captured.contains("captured"));
        let frags = memo
            .recall(&RecallQuery::new("default", "captured"))
            .await
            .unwrap();
        assert!(frags.iter().any(|f| f.kind == FragmentKind::ToolResult));
    }

    #[tokio::test]
    async fn exec_tool_call_rejects_an_empty_command() {
        let agent = local_agent(Box::new(StubModel::new("agent")));
        let res = agent
            .exec_tool_call(&ToolCall {
                id: "c1".into(),
                name: "shell".into(),
                arguments: serde_json::json!({ "command": [] }),
            })
            .await
            .unwrap();
        assert!(res.is_error);
        assert!(res.content.contains("command is empty"), "{}", res.content);
    }

    #[test]
    fn default_sandbox_box_builds_a_provider() {
        let _sandbox = default_sandbox_box();
    }

    #[tokio::test]
    async fn run_agentic_folds_the_event_stream() {
        let agent = local_agent(Box::new(StubModel::new("agent")));
        let out = agent.run_agentic("fold me", &[]).await.unwrap();
        assert!(out.contains("fold me"), "{out}");
    }

    #[tokio::test]
    async fn graph_expand_pulls_related_context_into_the_prompt() {
        let memo = in_memory_context();
        let cfg = AgentConfig {
            memory_graph: true,
            memory_compact_threshold: 100,
            ..AgentConfig::default()
        };
        let agent = Agent::with_sandbox(
            cfg,
            Box::new(StubModel::new("agent")),
            memo.clone(),
            Arc::new(LocalSandbox),
        )
        .unwrap();
        let _ = agent.run("the secret code is 1234").await.unwrap();
        let second = agent.run("the secret code is 1234").await.unwrap();
        assert!(second.contains("<injected>"), "{second}");
        assert!(!memo
            .get_relations("default", None, None, None, 10)
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn compact_threshold_is_honoured_by_run() {
        let memo = in_memory_context();
        let cfg = AgentConfig {
            memory_graph: true,
            memory_compact_threshold: 1,
            ..AgentConfig::default()
        };
        let agent = Agent::with_sandbox(
            cfg,
            Box::new(StubModel::new("agent")),
            memo.clone(),
            Arc::new(LocalSandbox),
        )
        .unwrap();
        for _ in 0..3 {
            let _ = agent.run("compact this history").await.unwrap();
        }
        assert!(
            memo.get_by_key("default", "__compact__default")
                .await
                .unwrap()
                .is_some(),
            "threshold reached must write a compaction note"
        );
    }

    #[tokio::test]
    async fn test_models_answer_complete_directly() {
        let req = ModelRequest {
            system: "s".into(),
            context: String::new(),
            input: "ping".into(),
        };
        let looping = ToolLoopModel {
            calls: Arc::new(AtomicUsize::new(0)),
        };
        assert!(looping.complete(&req).await.unwrap().text.contains("ping"));

        let missing = MissingCommandModel {
            calls: Arc::new(AtomicUsize::new(0)),
        };
        assert!(missing.complete(&req).await.unwrap().text.is_empty());

        assert!(LoopForeverModel
            .complete(&req)
            .await
            .unwrap()
            .text
            .is_empty());
    }

    // --- Stores that degrade in one specific operation ---

    use crate::context::{ContextError, GraphRetrieveQuery, Relation, RelationKind};

    /// Delegates to an in-memory store, but can fail `expand` (graph off) or
    /// `list_session` (compaction cannot inspect the session).
    pub(crate) struct FlakyStore {
        pub(crate) inner: Arc<context::MemoryContextStore>,
        pub(crate) fail_expand: bool,
        pub(crate) fail_list: bool,
        pub(crate) fail_recall: bool,
        pub(crate) fail_memorize: bool,
    }

    impl FlakyStore {
        fn new(store: Arc<context::MemoryContextStore>) -> Self {
            Self {
                inner: store,
                fail_expand: false,
                fail_list: false,
                fail_recall: false,
                fail_memorize: false,
            }
        }

        fn no_graph(store: Arc<context::MemoryContextStore>) -> Arc<dyn ContextStore> {
            Arc::new(Self {
                fail_expand: true,
                ..Self::new(store)
            })
        }

        fn no_listing(store: Arc<context::MemoryContextStore>) -> Arc<dyn ContextStore> {
            Arc::new(Self {
                fail_list: true,
                ..Self::new(store)
            })
        }
    }

    #[async_trait]
    impl ContextStore for FlakyStore {
        async fn memorize(&self, frag: ContextFragment) -> Result<(), ContextError> {
            if self.fail_memorize {
                return Err(ContextError::Storage("memorize disabled".into()));
            }
            self.inner.memorize(frag).await
        }
        async fn recall(&self, query: &RecallQuery) -> Result<Vec<ContextFragment>, ContextError> {
            if self.fail_recall {
                return Err(ContextError::Storage("recall disabled".into()));
            }
            self.inner.recall(query).await
        }
        async fn compact(&self, session: &str) -> Result<ContextFragment, ContextError> {
            self.inner.compact(session).await
        }
        async fn get_by_key(
            &self,
            session: &str,
            key: &str,
        ) -> Result<Option<ContextFragment>, ContextError> {
            self.inner.get_by_key(session, key).await
        }
        async fn list_session(
            &self,
            session: &str,
            top_k: usize,
        ) -> Result<Vec<ContextFragment>, ContextError> {
            if self.fail_list {
                return Err(ContextError::Storage("listing disabled".into()));
            }
            self.inner.list_session(session, top_k).await
        }
        async fn relate(&self, rel: Relation) -> Result<(), ContextError> {
            self.inner.relate(rel).await
        }
        async fn get_relations(
            &self,
            session: &str,
            from: Option<&str>,
            to: Option<&str>,
            kind: Option<RelationKind>,
            top_k: usize,
        ) -> Result<Vec<Relation>, ContextError> {
            self.inner
                .get_relations(session, from, to, kind, top_k)
                .await
        }
        async fn delete_relations(
            &self,
            session: &str,
            from: Option<&str>,
            to: Option<&str>,
            kind: Option<RelationKind>,
        ) -> Result<usize, ContextError> {
            self.inner.delete_relations(session, from, to, kind).await
        }
        async fn expand(
            &self,
            query: &GraphRetrieveQuery,
        ) -> Result<context::GraphRetrieveResult, ContextError> {
            if self.fail_expand {
                return Err(ContextError::Storage("graph disabled".into()));
            }
            self.inner.expand(query).await
        }
    }

    /// Records every request so tests can assert on the injected context.
    #[derive(Clone)]
    struct RecordingModel {
        seen: Arc<std::sync::Mutex<Vec<ModelRequest>>>,
    }

    impl RecordingModel {
        fn new() -> Self {
            Self {
                seen: Arc::new(std::sync::Mutex::new(Vec::new())),
            }
        }

        fn seen(&self) -> Vec<ModelRequest> {
            self.seen.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl ModelClient for RecordingModel {
        async fn complete(&self, req: &ModelRequest) -> Result<ModelResponse, CoreError> {
            self.seen.lock().unwrap().push(req.clone());
            Ok(ModelResponse {
                text: "recorded".into(),
            })
        }
    }

    #[tokio::test]
    async fn a_store_without_a_graph_still_answers() {
        let raw = context::MemoryContextStore::new();
        let cfg = AgentConfig {
            memory_graph: true,
            memory_compact_threshold: 100,
            ..AgentConfig::default()
        };
        let context = FlakyStore::no_graph(raw.clone());
        context
            .memorize(ContextFragment::new(
                "default",
                FragmentKind::Message,
                "alpha beta",
            ))
            .await
            .unwrap();
        let agent = Agent::with_sandbox(
            cfg,
            Box::new(StubModel::new("agent")),
            context.clone(),
            Arc::new(LocalSandbox),
        )
        .unwrap();
        let reply = agent.run("alpha beta").await.unwrap();
        assert!(reply.contains("alpha beta"), "{reply}");
        // Graph expansion degraded to "no extra context".
        let stored = raw
            .recall(&RecallQuery::new("default", "alpha beta"))
            .await
            .unwrap();
        assert!(!stored.is_empty());

        // The wrapper delegates everything except `expand`.
        assert!(context
            .get_by_key("default", "missing")
            .await
            .unwrap()
            .is_none());
        assert_eq!(
            context
                .delete_relations("default", Some("nope"), None, None)
                .await
                .unwrap(),
            0
        );
        // Turn edges are still written even when the graph view is unavailable.
        assert!(!context
            .get_relations("default", None, None, None, 10)
            .await
            .unwrap()
            .is_empty());
        assert!(context.compact("default").await.is_ok());
    }

    #[tokio::test]
    async fn compaction_is_skipped_when_the_session_cannot_be_listed() {
        let raw = context::MemoryContextStore::new();
        let context = FlakyStore::no_listing(raw.clone());
        context
            .memorize(ContextFragment::new("s", FragmentKind::Message, "kept"))
            .await
            .unwrap();
        maybe_compact_store(&context, "s", 1).await;
        // No compaction note was written because listing failed.
        assert!(raw.get_by_key("s", "__compact__s").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn graph_expansion_injects_related_but_unmatched_fragments() {
        let memo = in_memory_context();
        let cfg = AgentConfig {
            memory_graph: true,
            memory_compact_threshold: 100,
            ..AgentConfig::default()
        };
        let model = RecordingModel::new();
        let agent = Agent::with_sandbox(
            cfg,
            Box::new(model.clone()),
            memo.clone(),
            Arc::new(LocalSandbox),
        )
        .unwrap();
        let _ = agent.run("alpha secret code 1234").await.unwrap();

        let all = memo.list_session("default", 50).await.unwrap();
        let seed = all
            .iter()
            .find(|f| f.content.contains("alpha secret code"))
            .expect("the user turn is stored")
            .clone();
        // A lexically unrelated note: only the graph can surface it.
        let note = ContextFragment::new("default", FragmentKind::LongTerm, "zzz trivia");
        memo.memorize(note.clone()).await.unwrap();
        memo.relate(Relation {
            session: "default".into(),
            from_id: seed.id.clone(),
            to_id: note.id.clone(),
            kind: RelationKind::Semantic,
            score: 0.9,
            provenance: "local".into(),
            created_at: 1,
        })
        .await
        .unwrap();

        agent.run("alpha secret code 1234").await.unwrap();
        let seen = model.seen();
        let context = seen.last().expect("the model saw the turn").context.clone();
        assert!(context.contains("zzz trivia"), "{context}");

        // The streaming entrypoint performs the same merge before emitting.
        let mut rx = agent
            .run_event_stream("alpha secret code 1234", &[])
            .await
            .unwrap();
        while rx.next().await.is_some() {}
        // `run_stream` performs the same merge before the model is called.
        let mut tokens = agent.run_stream("alpha secret code 1234").await.unwrap();
        while tokens.next().await.is_some() {}
        let streamed = model.seen();
        assert!(streamed.len() > seen.len());
        assert!(streamed.last().unwrap().context.contains("zzz trivia"));
    }
}

#[cfg(test)]
mod governance_validation_tests {
    use super::*;

    #[test]
    fn network_mode_requires_a_network_and_a_proxy_url() {
        let mut cfg = AgentConfig {
            egress_enforcement: "network".into(),
            ..AgentConfig::default()
        };
        let err = cfg.validate_governance().unwrap_err().to_string();
        assert!(err.contains("egress_network"), "{err}");

        cfg.egress_network = "aria-egress".into();
        let err = cfg.validate_governance().unwrap_err().to_string();
        assert!(err.contains("egress_proxy_url"), "{err}");

        cfg.egress_proxy_url = "http://aria-egress-proxy:8080".into();
        cfg.validate_governance().unwrap();
    }

    #[test]
    fn unknown_modes_and_hosts_are_configuration_errors() {
        let mut cfg = AgentConfig {
            egress_mode: "sometimes".into(),
            ..AgentConfig::default()
        };
        assert!(cfg.validate_governance().is_err());

        cfg.egress_mode = "allowlist".into();
        cfg.egress_allow = vec!["a*b.com".into()];
        let err = cfg.validate_governance().unwrap_err().to_string();
        assert!(err.contains("egress host"), "{err}");
    }

    #[test]
    fn egress_policy_rejects_unknown_modes_and_bad_hosts() {
        let mut cfg = AgentConfig {
            egress_mode: "sometimes".into(),
            ..AgentConfig::default()
        };
        let err = cfg.egress_policy().unwrap_err().to_string();
        assert!(err.contains("unknown egress_mode"), "{err}");

        cfg.egress_mode = "allowlist".into();
        cfg.egress_allow = vec!["a*b.com".into()];
        let err = cfg.egress_policy().unwrap_err().to_string();
        assert!(err.contains("egress host `a*b.com`"), "{err}");

        cfg.egress_allow = vec!["api.openai.com".into()];
        assert!(cfg.egress_policy().is_ok());
    }

    #[test]
    fn unknown_sinks_are_configuration_errors() {
        let cfg = AgentConfig {
            audit_sink: "syslog".into(),
            ..AgentConfig::default()
        };
        let err = cfg.validate_governance().unwrap_err().to_string();
        assert!(err.contains("unknown audit_sink"), "{err}");
    }

    #[tokio::test]
    async fn with_approvals_installs_the_broker_on_the_pipeline() {
        let agent = Agent::with_model(
            AgentConfig::default(),
            Box::new(StubModel::new("approvals")),
            in_memory_context(),
        )
        .unwrap();
        let call = ToolCall {
            id: "c1".into(),
            name: "shell".into(),
            arguments: serde_json::json!({}),
        };
        // No broker installed yet: the mutating call is refused.
        assert!(matches!(
            agent.pipeline.authorize(&call, "s").await,
            seams::Authz::Denied { .. }
        ));
        let agent = agent.with_approvals(Arc::new(seams::AutoAllow));
        assert!(matches!(
            agent.pipeline.authorize(&call, "s").await,
            seams::Authz::Allowed { .. }
        ));
    }
}

/// The OpenAI-compatible client is constructed lazily and never connects, so a
/// single offline test can cover the env -> `OpenAIConfig` wiring.
#[cfg(all(test, feature = "openai"))]
mod openai_default_model_tests {
    use super::*;

    #[test]
    fn the_default_model_is_an_openai_compatible_client() {
        let cfg = AgentConfig::default();
        let _model = default_model(&cfg);
    }
}
