//! MCP tools reached through agenthub (A2A).
//!
//! An agenthub agent receives its bound MCP resources in the A2A message
//! metadata. This module turns those bindings into real tools: each MCP tool is
//! registered with the schema the server advertises, and every call is sent
//! back through agenthub's A2A surface. The agent never holds an agentmem
//! credential — agenthub owns that side of the connection.
//!
//! Mutating tools honour the same approval seam as every other tool family:
//! `read_only` tools are not offered, and a write without an approver or the
//! full-access preset is refused before any HTTP request leaves the process.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use agent_core::seams::{ApprovalBroker, ApprovalDecision, ApprovalRequest, PermissionPreset};
use agent_core::{Tool, ToolCall, ToolHandler, ToolResult};
use aria_agent_a2a::{Message, Part, Task, TaskState};
use async_trait::async_trait;
use serde_json::{json, Value};

const TOOLS_TTL: Duration = Duration::from_secs(60);
const MAX_TOOLS: usize = 128;

/// One advertised MCP tool: (name, description, input schema).
type ToolSpec = (String, String, Value);
/// A cached tool list paired with the instant it was fetched.
type CachedTools = (Instant, Vec<ToolSpec>);

/// The five tools agentmem registers only when writes are enabled.
const MUTATING_TOOLS: &[&str] = &[
    "put_knowledge",
    "put_graph_node",
    "append_graph_edge",
    "run_computation",
    "rebuild_graph_index",
];

/// Deployment configuration. An absent `AGENTHUB_BASE_URL` disables the whole
/// bridge, which keeps every existing deployment byte-identical.
#[derive(Debug, Clone, Default)]
pub struct HubMcpConfig {
    pub base_url: String,
    pub api_key: Option<String>,
    pub api_key_file: Option<PathBuf>,
    pub resources: Vec<String>,
    pub timeout_ms: u64,
}

impl HubMcpConfig {
    pub fn from_env() -> Option<Self> {
        let base_url = std::env::var("AGENTHUB_BASE_URL")
            .ok()?
            .trim()
            .trim_end_matches('/')
            .to_string();
        if base_url.is_empty() {
            return None;
        }
        let api_key = nonempty_env("AGENTHUB_API_KEY");
        let api_key_file = nonempty_env("AGENTHUB_API_KEY_FILE").map(PathBuf::from);
        let resources = nonempty_env("AGENTHUB_MCP_RESOURCES")
            .map(|raw| {
                raw.split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let timeout_ms = nonempty_env("AGENTHUB_TIMEOUT_MS")
            .and_then(|raw| raw.parse::<u64>().ok())
            .filter(|ms| *ms > 0)
            .unwrap_or(30_000);
        Some(Self {
            base_url,
            api_key,
            api_key_file,
            resources,
            timeout_ms,
        })
    }
}

fn nonempty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// Extract the MCP resource ids from agenthub's ability package. The key is
/// `agenthub.distribution` on `message.metadata`; a malformed package simply
/// registers no tools rather than failing the turn.
pub fn resources_from_message(message: &Message) -> Vec<String> {
    let Some(meta) = &message.metadata else {
        return Vec::new();
    };
    let Some(dist) = meta.get("agenthub.distribution") else {
        return Vec::new();
    };
    let Some(bindings) = dist.get("mcp").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for binding in bindings {
        if let Some(id) = binding.get("id").and_then(Value::as_str) {
            if !id.trim().is_empty() && !out.iter().any(|s| s == id) {
                out.push(id.to_string());
            }
        }
    }
    out
}

#[derive(Debug, Clone)]
struct Route {
    resource: String,
    tool: String,
    mutating: bool,
}

#[derive(Clone)]
pub struct HubMcp {
    cfg: HubMcpConfig,
    http: reqwest::Client,
    cache: Arc<RwLock<HashMap<String, CachedTools>>>,
}

impl HubMcp {
    pub fn new(cfg: HubMcpConfig) -> Self {
        let timeout = Duration::from_millis(cfg.timeout_ms);
        let http = reqwest::Client::builder()
            .timeout(timeout)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            cfg,
            http,
            cache: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// Resolve the raw agenthub credential. The file is read per call so the
    /// deploy script can rotate the key without restarting the container.
    fn api_key(&self) -> Option<String> {
        if let Some(key) = &self.cfg.api_key {
            if !key.trim().is_empty() {
                return Some(key.trim().to_string());
            }
        }
        let path = self.cfg.api_key_file.as_ref()?;
        std::fs::read_to_string(path)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }

    async fn list_tools(&self, resource: &str) -> Result<Vec<ToolSpec>, String> {
        if let Ok(cache) = self.cache.read() {
            if let Some((at, tools)) = cache.get(resource) {
                if at.elapsed() < TOOLS_TTL {
                    return Ok(tools.clone());
                }
            }
        }
        let url = format!("{}/api/resources/{}/mcp/tools", self.cfg.base_url, resource);
        let mut req = self.http.get(url);
        if let Some(key) = self.api_key() {
            req = req.bearer_auth(key);
        }
        let response = req
            .send()
            .await
            .map_err(|e| format!("agenthub tools/list unreachable: {e}"))?;
        if !response.status().is_success() {
            return Err(format!("agenthub tools/list status {}", response.status()));
        }
        let payload: Value = response
            .json()
            .await
            .map_err(|e| format!("agenthub tools/list invalid JSON: {e}"))?;
        let tools = payload
            .get("tools")
            .and_then(Value::as_array)
            .ok_or_else(|| "agenthub tools/list has no tools array".to_string())?;
        let mut out = Vec::new();
        for tool in tools {
            let Some(name) = tool.get("name").and_then(Value::as_str) else {
                continue;
            };
            let description = tool
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let schema = tool
                .get("inputSchema")
                .cloned()
                .unwrap_or_else(|| json!({"type":"object"}));
            out.push((name.to_string(), description, schema));
        }
        if let Ok(mut cache) = self.cache.write() {
            cache.insert(resource.to_string(), (Instant::now(), out.clone()));
        }
        Ok(out)
    }

    /// Build the tool table for one run. Resources come from the static config
    /// plus the A2A distribution package, de-duplicated in that order.
    pub async fn specs(
        &self,
        extra_resources: &[String],
        approvals: Option<Arc<dyn ApprovalBroker>>,
        preset: PermissionPreset,
        session: &str,
    ) -> Result<(Vec<Tool>, HubMcpHandler), String> {
        let mut resources = self.cfg.resources.clone();
        for id in extra_resources {
            if !resources.iter().any(|s| s == id) {
                resources.push(id.clone());
            }
        }
        let mut tools = Vec::new();
        let mut routes = HashMap::new();
        for resource in &resources {
            let listed = match self.list_tools(resource).await {
                Ok(listed) => listed,
                Err(err) => {
                    tracing::warn!(resource = %resource, error = %err, "hub_mcp: skipping unreachable MCP resource");
                    continue;
                }
            };
            for (name, description, schema) in listed {
                if tools.len() >= MAX_TOOLS {
                    tracing::warn!(limit = MAX_TOOLS, "hub_mcp: tool table truncated");
                    break;
                }
                let mutating = MUTATING_TOOLS.contains(&name.as_str());
                if mutating && !preset.allows_mutation() {
                    continue;
                }
                if mutating && !preset.auto_approves_mutation() && approvals.is_none() {
                    continue;
                }
                let tool_name = tool_name(resource, &name);
                if routes.contains_key(&tool_name) {
                    continue;
                }
                tools.push(Tool {
                    name: tool_name.clone(),
                    description: format!("[via agenthub:{resource}] {description}"),
                    parameters: schema,
                });
                routes.insert(
                    tool_name,
                    Route {
                        resource: resource.clone(),
                        tool: name,
                        mutating,
                    },
                );
            }
        }
        Ok((
            tools,
            HubMcpHandler {
                hub: self.clone(),
                routes,
                approvals,
                preset,
                session: session.to_string(),
            },
        ))
    }

    async fn call(&self, route: &Route, arguments: &Value) -> Result<String, String> {
        let url = format!("{}/a2a", self.cfg.base_url);
        let mut req = self
            .http
            .post(url)
            .header("content-type", "application/json")
            .json(&json!({
                "jsonrpc": "2.0",
                "id": "hub-mcp-call",
                "method": "message/send",
                "params": {
                    "message": {
                        "kind": "message",
                        "role": "user",
                        "messageId": new_id(),
                        "parts": [{"kind": "text", "text": route.tool}],
                    },
                    "metadata": {
                        "resourceId": route.resource,
                        "mcpTool": route.tool,
                        "mcpArgs": arguments,
                    }
                }
            }));
        if let Some(key) = self.api_key() {
            req = req.bearer_auth(key);
        }
        let response = req
            .send()
            .await
            .map_err(|e| format!("agenthub A2A unreachable: {e}"))?;
        if !response.status().is_success() {
            return Err(format!("agenthub A2A status {}", response.status()));
        }
        let envelope: Value = response
            .json()
            .await
            .map_err(|e| format!("agenthub A2A invalid JSON: {e}"))?;
        if let Some(error) = envelope.get("error") {
            return Err(format!("agenthub A2A error: {error}"));
        }
        let task: Task = serde_json::from_value(
            envelope
                .get("result")
                .cloned()
                .ok_or_else(|| "agenthub A2A response has no result".to_string())?,
        )
        .map_err(|e| format!("agenthub A2A invalid task: {e}"))?;
        if task.status.state != TaskState::Completed {
            let note = task
                .status
                .message
                .as_ref()
                .and_then(|m| m.parts.iter().find_map(Part::as_text))
                .unwrap_or(task.status.state.as_str());
            return Err(format!("agenthub A2A {}: {note}", task.status.state));
        }
        for artifact in &task.artifacts {
            if artifact.name.as_deref() != Some("mcp.call") {
                continue;
            }
            for part in &artifact.parts {
                if let Part::Data(data) = part {
                    if let Some(result) = data.get("result") {
                        return Ok(result.to_string());
                    }
                }
            }
        }
        Ok(json!({"status": "completed", "artifacts": task.artifacts}).to_string())
    }
}

fn new_id() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("hub-mcp-{nanos:x}")
}

fn tool_name(resource: &str, tool: &str) -> String {
    let clean = |s: &str| -> String {
        s.chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect()
    };
    format!("hub__{}__{}", clean(resource), clean(tool))
}

#[derive(Clone)]
pub struct HubMcpHandler {
    hub: HubMcp,
    routes: HashMap<String, Route>,
    approvals: Option<Arc<dyn ApprovalBroker>>,
    preset: PermissionPreset,
    session: String,
}

#[async_trait]
impl ToolHandler for HubMcpHandler {
    fn handles(&self, name: &str) -> bool {
        self.routes.contains_key(name)
    }

    async fn run(
        &self,
        call: &ToolCall,
        _ctx: &Arc<dyn agent_core::context::ContextStore>,
        _session: &str,
    ) -> ToolResult {
        let route = match self.routes.get(&call.name) {
            Some(route) => route,
            None => return error_result(call, "unknown hub MCP tool"),
        };
        if route.mutating {
            if !self.preset.allows_mutation() {
                return error_result(call, "permission preset forbids this write");
            }
            if !self.preset.auto_approves_mutation() {
                let request =
                    ApprovalRequest::new(&call.name, &self.session, call.arguments.clone())
                        .with_preset(self.preset);
                let decision = match &self.approvals {
                    Some(broker) => broker.decide(&request).await,
                    None => ApprovalDecision::Unavailable {
                        reason: "no approval provider is configured".into(),
                    },
                };
                if !decision.is_allowed() {
                    return error_result(call, &decision.reason());
                }
            }
        }
        match self.hub.call(route, &call.arguments).await {
            Ok(content) => ToolResult {
                call_id: call.id.clone(),
                content,
                is_error: false,
            },
            Err(reason) => error_result(call, &reason),
        }
    }
}

fn error_result(call: &ToolCall, reason: &str) -> ToolResult {
    ToolResult {
        call_id: call.id.clone(),
        content: format!("ERROR [hub_mcp] {reason}"),
        is_error: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::State;
    use axum::response::Json;
    use axum::routing::{get, post};
    use axum::Router;
    use tokio::net::TcpListener;

    fn cfg(base: &str) -> HubMcpConfig {
        HubMcpConfig {
            base_url: base.to_string(),
            timeout_ms: 2000,
            ..HubMcpConfig::default()
        }
    }

    #[derive(Clone)]
    struct Fixture {
        fail_write: bool,
    }

    async fn tools(State(_): State<Fixture>) -> Json<Value> {
        Json(json!({"id":"agentmem", "tools":[
            {"name":"graph_stats","description":"stats","inputSchema":{"type":"object"}},
            {"name":"put_knowledge","description":"write","inputSchema":{"type":"object","required":["concept_id"]}}
        ]}))
    }

    async fn send(State(fx): State<Fixture>, Json(req): Json<Value>) -> Json<Value> {
        let params = req.get("params").unwrap();
        let meta = params.get("metadata").unwrap();
        let tool = meta.get("mcpTool").and_then(Value::as_str).unwrap_or("");
        if fx.fail_write && tool == "put_knowledge" {
            return Json(json!({"result":{"id":"t1","status":{"state":"failed"}}}));
        }
        Json(json!({"result":{
            "id":"t1",
            "status":{"state":"completed"},
            "artifacts":[{"name":"mcp.call","parts":[{"kind":"data","data":{"tool":tool,"result":{"ok":true,"tool":tool}}}]}]
        }}))
    }

    async fn spawn(fail_write: bool) -> (String, tokio::task::JoinHandle<()>) {
        let app = Router::new()
            .route("/api/resources/agentmem/mcp/tools", get(tools))
            .route("/a2a", post(send))
            .with_state(Fixture { fail_write });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (format!("http://{addr}"), handle)
    }

    #[test]
    fn resources_from_distribution_metadata() {
        let message = Message::new(aria_agent_a2a::Role::User, vec![Part::text("hello")]);
        assert!(resources_from_message(&message).is_empty());
        let message = Message::new(aria_agent_a2a::Role::User, vec![Part::text("hello")]);
        let mut message = message;
        message.metadata = Some(json!({"agenthub.distribution":{"mcp":[
            {"id":"agentmem"},{"id":"other"},{"id":"agentmem"}
        ]}}));
        assert_eq!(
            resources_from_message(&message),
            vec!["agentmem".to_string(), "other".to_string()]
        );
    }

    #[tokio::test]
    async fn registers_read_and_write_tools_with_approval() {
        let (base, server) = spawn(false).await;
        let hub = HubMcp::new(cfg(&base));
        let (tools, handler) = hub
            .specs(
                &["agentmem".into()],
                Some(Arc::new(DenyAll)),
                PermissionPreset::FullAccess,
                "s1",
            )
            .await
            .unwrap();
        assert_eq!(tools.len(), 2);
        assert!(handler.handles("hub__agentmem__put_knowledge"));
        let call = ToolCall {
            id: "c1".into(),
            name: "hub__agentmem__graph_stats".into(),
            arguments: json!({}),
        };
        let ctx: Arc<dyn agent_core::context::ContextStore> =
            agent_core::context::MemoryContextStore::new();
        let result = handler.run(&call, &ctx, "s1").await;
        assert!(!result.is_error, "{}", result.content);
        assert!(result.content.contains("\"tool\":\"graph_stats\""));
        server.abort();
    }

    #[tokio::test]
    async fn write_requires_approval() {
        let (base, server) = spawn(false).await;
        let hub = HubMcp::new(cfg(&base));
        let (_, handler) = hub
            .specs(
                &["agentmem".into()],
                Some(Arc::new(DenyAll)),
                PermissionPreset::WorkspaceWrite,
                "s1",
            )
            .await
            .unwrap();
        let ctx: Arc<dyn agent_core::context::ContextStore> =
            agent_core::context::MemoryContextStore::new();
        let call = ToolCall {
            id: "c2".into(),
            name: "hub__agentmem__put_knowledge".into(),
            arguments: json!({"concept_id":"x"}),
        };
        let denied = handler.run(&call, &ctx, "s1").await;
        assert!(denied.is_error);
        assert!(denied.content.contains("approval unavailable"));
        server.abort();
    }

    #[tokio::test]
    async fn failed_hub_task_becomes_tool_error() {
        let (base, server) = spawn(true).await;
        let hub = HubMcp::new(cfg(&base));
        let (_, handler) = hub
            .specs(
                &["agentmem".into()],
                Some(Arc::new(DenyAll)),
                PermissionPreset::FullAccess,
                "s1",
            )
            .await
            .unwrap();
        let ctx: Arc<dyn agent_core::context::ContextStore> =
            agent_core::context::MemoryContextStore::new();
        let call = ToolCall {
            id: "c3".into(),
            name: "hub__agentmem__put_knowledge".into(),
            arguments: json!({"concept_id":"x"}),
        };
        let failed = handler.run(&call, &ctx, "s1").await;
        assert!(failed.is_error);
        assert!(failed.content.contains("failed"));
        server.abort();
    }

    #[tokio::test]
    async fn read_only_preset_hides_write_tools() {
        let (base, server) = spawn(false).await;
        let hub = HubMcp::new(cfg(&base));
        let (tools, _) = hub
            .specs(&["agentmem".into()], None, PermissionPreset::ReadOnly, "s1")
            .await
            .unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "hub__agentmem__graph_stats");
        server.abort();
    }

    use agent_core::seams::DenyAll;
}
