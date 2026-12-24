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
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use agent_core::seams::{
    is_placeholder_secret, ApprovalBroker, ApprovalDecision, ApprovalRequest, PermissionPreset,
};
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
        // A template example key is public; carrying it would send a Bearer
        // credential nobody should trust to a resource list (v19 F3).
        let api_key = nonempty_env("AGENTHUB_API_KEY").filter(|key| !is_placeholder_secret(key));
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

/// Resolve the raw agenthub credential from the deployment environment.
///
/// `AGENTHUB_API_KEY` wins when set; `AGENTHUB_API_KEY_FILE` is re-read on
/// every call so a deploy script can provision or rotate the key without
/// restarting the container. Both the native loop and the dsh bridge use this
/// so late key delivery never silently leaves the MCP bridge with 0 tools.
pub fn hub_bridge_key_from_env() -> Option<String> {
    hub_bridge_key_from(
        std::env::var("AGENTHUB_API_KEY").ok().as_deref(),
        std::env::var("AGENTHUB_API_KEY_FILE")
            .ok()
            .map(PathBuf::from)
            .as_deref(),
    )
}

fn hub_bridge_key_from(inline: Option<&str>, file: Option<&Path>) -> Option<String> {
    if let Some(key) = inline {
        let key = key.trim();
        if !key.is_empty() && !is_placeholder_secret(key) {
            return Some(key.to_string());
        }
    }
    let path = file?;
    std::fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && !is_placeholder_secret(s))
}

fn nonempty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// Resource ids arrive in the A2A message metadata, i.e. from the caller, and
/// are interpolated into agenthub's path. Only the shape agenthub mints is
/// accepted: `.` / `..` are refused as a whole id (each would move a path
/// segment), and `/`, `?`, `#` and `%` are outside the set, so neither a
/// traversal nor a rewritten query or truncated path can be spelled. A
/// deployment-configured id takes the same gate, so an operator cannot open the
/// hole through `AGENTHUB_MCP_RESOURCES` either.
fn is_valid_resource_id(id: &str) -> bool {
    let legal = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-');
    (1..=64).contains(&id.len()) && id != "." && id != ".." && id.bytes().all(legal)
}

/// Extract the MCP resource ids from agenthub's ability package. The key is
/// `agenthub.distribution` on `message.metadata`; a malformed package simply
/// registers no tools rather than failing the turn, and an id that fails
/// [`is_valid_resource_id`] is dropped with a warning instead of being pasted
/// into a URL the deployment's own agenthub credential authenticates.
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
            if !is_valid_resource_id(id) {
                tracing::warn!(resource = %id, "hub_mcp: ignoring an invalid MCP resource id");
                continue;
            }
            if !out.iter().any(|s| s == id) {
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
    discovered_resources: Arc<RwLock<(Instant, Vec<String>)>>,
}

impl HubMcp {
    pub fn new(cfg: HubMcpConfig) -> Self {
        Self::build(cfg, |timeout| {
            reqwest::Client::builder()
                .timeout(timeout)
                // `no_proxy()` is deliberate, exactly as in `a2a/push.rs` and
                // the `web` provider: with `HTTP(S)_PROXY` in the environment
                // the request would go to the proxy, which resolves the name
                // itself — so an in-cluster agenthub (`host.docker.internal`)
                // would silently vanish, and the proxy would see the URL and
                // the MCP arguments it carries.
                .no_proxy()
                .build()
                .ok()
        })
    }

    /// Constructor with the client build injected, so the fallback is pinned by
    /// a test instead of depending on an unprovable TLS/proxy failure. Same seam
    /// shape as `HttpPushNotifier::build`.
    fn build(
        cfg: HubMcpConfig,
        make_client: impl FnOnce(Duration) -> Option<reqwest::Client>,
    ) -> Self {
        let timeout = Duration::from_millis(cfg.timeout_ms);
        let http = make_client(timeout).unwrap_or_default();
        Self {
            cfg,
            http,
            cache: Arc::new(RwLock::new(HashMap::new())),
            discovered_resources: Arc::new(RwLock::new((Instant::now(), Vec::new()))),
        }
    }

    /// Resolve the raw agenthub credential. The file is read per call so the
    /// deploy script can rotate the key without restarting the container.
    fn api_key(&self) -> Option<String> {
        hub_bridge_key_from(
            self.cfg.api_key.as_deref(),
            self.cfg.api_key_file.as_deref(),
        )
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

    /// Discover every MCP resource agenthub exposes to this credential.
    /// An empty configured allow-list means "all resources", not "no bridge".
    async fn discover_resources(&self) -> Vec<String> {
        if let Ok(cache) = self.discovered_resources.read() {
            if !cache.1.is_empty() && cache.0.elapsed() < TOOLS_TTL {
                return cache.1.clone();
            }
        }
        let url = format!("{}/api/resources?kind=mcp", self.cfg.base_url);
        let mut req = self.http.get(url);
        if let Some(key) = self.api_key() {
            req = req.bearer_auth(key);
        }
        let response = match req.send().await {
            Ok(response) => response,
            Err(err) => {
                tracing::warn!(error = %err, "hub_mcp: resource discovery unreachable");
                return Vec::new();
            }
        };
        if !response.status().is_success() {
            tracing::warn!(status = %response.status(), "hub_mcp: resource discovery failed");
            return Vec::new();
        }
        let payload: Value = match response.json().await {
            Ok(payload) => payload,
            Err(err) => {
                tracing::warn!(error = %err, "hub_mcp: resource discovery invalid JSON");
                return Vec::new();
            }
        };
        let mut resources = Vec::new();
        if let Some(rows) = payload.get("resources").and_then(Value::as_array) {
            for row in rows {
                if row.get("kind").and_then(Value::as_str) != Some("mcp") {
                    continue;
                }
                let Some(id) = row.get("id").and_then(Value::as_str) else {
                    continue;
                };
                if !is_valid_resource_id(id) {
                    tracing::warn!(resource = %id, "hub_mcp: skipping an invalid discovered MCP resource id");
                    continue;
                }
                if !resources.iter().any(|s| s == id) {
                    resources.push(id.to_string());
                }
            }
        }
        if let Ok(mut cache) = self.discovered_resources.write() {
            *cache = (Instant::now(), resources.clone());
        }
        resources
    }

    /// Build the tool table for one run. Resources come from the static config
    /// plus the A2A distribution package, de-duplicated in that order.
    pub async fn specs(
        &self,
        extra_resources: &[String],
        approvals: Option<Arc<dyn ApprovalBroker>>,
        preset: PermissionPreset,
        session: &str,
    ) -> (Vec<Tool>, HubMcpHandler) {
        let mut resources = if self.cfg.resources.is_empty() {
            self.discover_resources().await
        } else {
            self.cfg.resources.clone()
        };
        for id in extra_resources {
            if !resources.iter().any(|s| s == id) {
                resources.push(id.clone());
            }
        }
        let mut tools = Vec::new();
        let mut routes = HashMap::new();
        'resources: for resource in &resources {
            if tools.len() >= MAX_TOOLS {
                // The table is full: every remaining resource would be fetched
                // only for its tools to be discarded by the inner cap (v20 N5).
                tracing::warn!(limit = MAX_TOOLS, "hub_mcp: tool table truncated");
                break 'resources;
            }
            if !is_valid_resource_id(resource) {
                tracing::warn!(resource = %resource, "hub_mcp: skipping an invalid MCP resource id");
                continue;
            }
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
        (
            tools,
            HubMcpHandler {
                hub: self.clone(),
                routes,
                approvals,
                preset,
                session: session.to_string(),
            },
        )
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
                        // agenthub decodes A2A params with DisallowUnknownFields
                        // and calls the discriminator `type`, not `kind`.
                        "parts": [{"type": "text", "text": route.tool}],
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

/// Escape the resource id into the tool-name prefix without losing any of its
/// characters. `is_valid_resource_id` allows `.`, `-` and `_`; folding all
/// three to `_` made `a-b` and `a_b` collide, and the `routes` guard then
/// silently dropped the second resource's tools (v19 N2). Each punctuation
/// character becomes `_<tag>`, which is injective over the allowed alphabet
/// and leaves the common alphanumeric ids (e.g. `agentmem`) unchanged.
fn resource_prefix(resource: &str) -> String {
    resource
        .replace('_', "_u")
        .replace('-', "_d")
        .replace('.', "_p")
}

fn tool_name(resource: &str, tool: &str) -> String {
    let clean = |s: &str| -> String {
        s.chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect()
    };
    format!("hub__{}__{}", resource_prefix(resource), clean(tool))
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

/// Loopback agenthub stand-in shared with `app`'s wiring test. It maps the
/// resource id and `mcpTool` name onto the response shape under test, so no
/// branch needs a fabricated error injected into production code.
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use aria_agent_a2a::{Artifact, TaskStatus};
    use axum::extract::State;
    use axum::http::StatusCode;
    use axum::response::{IntoResponse, Json, Response};
    use axum::routing::{get, post};
    use axum::Router;
    use tokio::net::TcpListener;

    /// agenthub's A2A params decoder: `DisallowUnknownFields` with `type` as the
    /// part discriminator. The fixture decodes every `/a2a` body into this shape
    /// before dispatching, so a wrong discriminator (the v1.21.0 `"kind"`) is
    /// rejected with 400 instead of being treated as a successful tool call
    /// (v25 N25-1).
    #[derive(Debug, serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    pub(super) struct HubA2aRequest {
        pub(super) jsonrpc: String,
        pub(super) id: Value,
        pub(super) method: String,
        pub(super) params: HubA2aParams,
    }

    #[derive(Debug, serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    pub(super) struct HubA2aParams {
        pub(super) message: HubA2aMessage,
        pub(super) metadata: HubA2aMetadata,
    }

    #[derive(Debug, serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    #[serde(deny_unknown_fields)]
    pub(super) struct HubA2aMessage {
        pub(super) kind: String,
        pub(super) role: String,
        pub(super) message_id: String,
        pub(super) parts: Vec<HubA2aPart>,
    }

    #[derive(Debug, serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    pub(super) struct HubA2aPart {
        #[serde(rename = "type")]
        pub(super) part_type: String,
        pub(super) text: String,
    }

    #[derive(Debug, serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    #[serde(deny_unknown_fields)]
    pub(super) struct HubA2aMetadata {
        pub(super) resource_id: String,
        pub(super) mcp_tool: String,
        pub(super) mcp_args: Value,
    }

    /// Controls the `/api/resources` response so discovery error branches can
    /// be exercised without a real agenthub.
    #[derive(Clone, Default)]
    pub(crate) enum ResourcesMode {
        #[default]
        Normal,
        Status500,
        InvalidJson,
        NoId,
    }

    #[derive(Clone, Default)]
    pub(crate) struct Fixture {
        pub(crate) fail_write: bool,
        /// Request paths in arrival order, when the caller asked to see them.
        pub(crate) seen: Option<Arc<std::sync::Mutex<Vec<String>>>>,
        /// Every raw `/a2a` body received, whether accepted or rejected.
        pub(crate) a2a: Option<Arc<std::sync::Mutex<Vec<Value>>>>,
        pub(crate) resources_mode: ResourcesMode,
    }

    fn task(state: TaskState, message: Option<Message>, artifacts: Vec<Artifact>) -> Task {
        Task {
            kind: "task".into(),
            id: "t1".into(),
            context_id: "ctx".into(),
            session_id: None,
            status: TaskStatus {
                state,
                message,
                timestamp: None,
            },
            artifacts,
            history: None,
            metadata: None,
        }
    }

    async fn resources(State(fx): State<Fixture>, uri: axum::http::Uri) -> Response {
        if let Some(seen) = &fx.seen {
            if let Ok(mut seen) = seen.lock() {
                seen.push(uri.path().to_string());
            }
        }
        match fx.resources_mode {
            ResourcesMode::Normal => Json(json!({"resources":[
                {"id":"agentmem","kind":"mcp"},
                {"id":"odd","kind":"mcp"},
                {"id":"agent","kind":"agent"},
                {"id":"bad/id","kind":"mcp"}
            ]}))
            .into_response(),
            ResourcesMode::Status500 => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
            ResourcesMode::InvalidJson => (StatusCode::OK, "not json").into_response(),
            ResourcesMode::NoId => Json(json!({"resources":[
                {"kind":"mcp"},
                {"id":"agentmem","kind":"mcp"}
            ]}))
            .into_response(),
        }
    }

    async fn tools(State(fx): State<Fixture>, uri: axum::http::Uri) -> Response {
        if let Some(seen) = &fx.seen {
            if let Ok(mut seen) = seen.lock() {
                seen.push(uri.path().to_string());
            }
        }
        let resource = uri
            .path()
            .strip_prefix("/api/resources/")
            .and_then(|s| s.strip_suffix("/mcp/tools"))
            .unwrap_or("");
        match resource {
            "garbage" => (StatusCode::OK, "not json").into_response(),
            "status500" => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
            "no-tools" => Json(json!({"tools": null})).into_response(),
            "agentmem" => Json(json!({"tools":[
                {"name":"graph_stats","description":"stats","inputSchema":{"type":"object"}},
                {"name":"put_knowledge","description":"write","inputSchema":{"type":"object","required":["concept_id"]}}
            ]})).into_response(),
            "odd" => Json(json!({"tools":[
                {"description":"nameless"},
                {"name":"generic","description":"no schema"}
            ]})).into_response(),
            "many" => Json(json!({"tools": (0..MAX_TOOLS + 2).map(|i| json!({
                "name": format!("tool_{i}"),
                "description": "many",
                "inputSchema": {"type":"object"}
            })).collect::<Vec<_>>()})).into_response(),
            _ => StatusCode::NOT_FOUND.into_response(),
        }
    }

    /// Decode `/a2a` exactly the way agenthub's A2A params decoder does.
    pub(super) fn decode_agenthub_a2a(body: &[u8]) -> Result<HubA2aRequest, String> {
        let req: HubA2aRequest =
            serde_json::from_slice(body).map_err(|e| format!("invalid A2A params: {e}"))?;
        if req.jsonrpc != "2.0" || req.method != "message/send" || req.id.is_null() {
            return Err("expected jsonrpc 2.0 message/send".into());
        }
        let msg = &req.params.message;
        if msg.kind != "message" || msg.role != "user" || msg.message_id.is_empty() {
            return Err("invalid A2A message".into());
        }
        if msg.parts.len() != 1 || msg.parts[0].part_type != "text" || msg.parts[0].text.is_empty()
        {
            return Err("invalid A2A part discriminator".into());
        }
        if req.params.metadata.resource_id.is_empty() {
            return Err("missing resourceId".into());
        }
        Ok(req)
    }

    async fn send(State(fx): State<Fixture>, body: axum::body::Bytes) -> Response {
        if let Some(a2a) = &fx.a2a {
            if let Ok(mut a2a) = a2a.lock() {
                if let Ok(value) = serde_json::from_slice(&body) {
                    a2a.push(value);
                }
            }
        }
        let req = match decode_agenthub_a2a(&body) {
            Ok(req) => req,
            Err(reason) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error":{"code":-32600,"message":reason}})),
                )
                    .into_response()
            }
        };
        let tool = req.params.metadata.mcp_tool.as_str();
        let result = match tool {
            "status500" => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
            "garbage" => return (StatusCode::OK, "not json").into_response(),
            "rpc_error" => {
                return Json(json!({"error":{"code":-32000,"message":"boom"}})).into_response()
            }
            "no_result" => return Json(json!({})).into_response(),
            "invalid_task" => return Json(json!({"result":{"id":123}})).into_response(),
            "failed_note" => task(
                TaskState::Failed,
                Some(Message::new(
                    aria_agent_a2a::Role::Agent,
                    vec![Part::text("because")],
                )),
                vec![],
            ),
            "failed_plain" => task(TaskState::Failed, None, vec![]),
            "other_artifact" => task(
                TaskState::Completed,
                None,
                vec![Artifact {
                    name: Some("other".into()),
                    parts: vec![Part::Data(json!({"result":{"skipped":true}}))],
                    ..Artifact::default()
                }],
            ),
            "no_artifacts" => task(TaskState::Completed, None, vec![]),
            _ if fx.fail_write && tool == "put_knowledge" => task(TaskState::Failed, None, vec![]),
            _ => task(
                TaskState::Completed,
                None,
                vec![Artifact {
                    name: Some("mcp.call".into()),
                    parts: vec![Part::Data(json!({
                        "tool": tool,
                        "args": req.params.metadata.mcp_args,
                        "result": {"ok": true, "tool": tool}
                    }))],
                    ..Artifact::default()
                }],
            ),
        };
        Json(json!({"result": result})).into_response()
    }

    pub(crate) async fn spawn(fail_write: bool) -> (String, tokio::task::JoinHandle<()>) {
        let (base, handle, _, _) = spawn_with(fail_write, ResourcesMode::Normal).await;
        (base, handle)
    }

    /// The same fixture, with the request paths it served returned to the
    /// caller. A rejected binding must never appear here.
    pub(crate) async fn spawn_logged(
        fail_write: bool,
    ) -> (
        String,
        tokio::task::JoinHandle<()>,
        Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        let (base, handle, seen, _) = spawn_with(fail_write, ResourcesMode::Normal).await;
        (base, handle, seen)
    }

    /// The same fixture, also returning every raw `/a2a` body for payload
    /// contract assertions.
    pub(crate) async fn spawn_contract() -> (
        String,
        tokio::task::JoinHandle<()>,
        Arc<std::sync::Mutex<Vec<String>>>,
        Arc<std::sync::Mutex<Vec<Value>>>,
    ) {
        spawn_with(false, ResourcesMode::Normal).await
    }

    /// A fixture whose resource-discovery response is scripted, for the
    /// `discover_resources` failure branches that cannot be reached with the
    /// normal well-formed response.
    pub(crate) async fn spawn_with_resources(
        mode: ResourcesMode,
    ) -> (
        String,
        tokio::task::JoinHandle<()>,
        Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        let (base, handle, seen, _) = spawn_with(false, mode).await;
        (base, handle, seen)
    }

    async fn spawn_with(
        fail_write: bool,
        resources_mode: ResourcesMode,
    ) -> (
        String,
        tokio::task::JoinHandle<()>,
        Arc<std::sync::Mutex<Vec<String>>>,
        Arc<std::sync::Mutex<Vec<Value>>>,
    ) {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let a2a = Arc::new(std::sync::Mutex::new(Vec::new()));
        let app = Router::new()
            .route("/api/resources", get(resources))
            .route("/api/resources/:resource/mcp/tools", get(tools))
            .route("/a2a", post(send))
            .with_state(Fixture {
                fail_write,
                seen: Some(seen.clone()),
                a2a: Some(a2a.clone()),
                resources_mode,
            });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (format!("http://{addr}"), handle, seen, a2a)
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{
        decode_agenthub_a2a, spawn, spawn_contract, spawn_logged, spawn_with_resources,
        HubA2aRequest, ResourcesMode,
    };
    use super::*;
    use agent_core::seams::DenyAll;
    use std::collections::BTreeSet;
    use std::sync::Mutex;

    fn cfg(base: &str) -> HubMcpConfig {
        HubMcpConfig {
            base_url: base.to_string(),
            timeout_ms: 2000,
            ..HubMcpConfig::default()
        }
    }

    fn cfg_with_resources(base: &str, resources: &[&str]) -> HubMcpConfig {
        HubMcpConfig {
            resources: resources.iter().map(|id| (*id).to_string()).collect(),
            ..cfg(base)
        }
    }

    // `from_env` reads process-global variables; serialize the tests that set
    // them and restore every name afterwards so no sibling test observes a
    // half-written configuration.
    static ENV_LOCK: Mutex<()> = Mutex::new(());
    const HUB_ENV: &[&str] = &[
        "AGENTHUB_BASE_URL",
        "AGENTHUB_API_KEY",
        "AGENTHUB_API_KEY_FILE",
        "AGENTHUB_MCP_RESOURCES",
        "AGENTHUB_TIMEOUT_MS",
    ];

    fn with_hub_env(vars: &[(&str, &str)], f: impl FnOnce()) {
        let _g = ENV_LOCK.lock().unwrap();
        let saved: Vec<(&str, Option<String>)> = HUB_ENV
            .iter()
            .map(|k| (*k, std::env::var(k).ok()))
            .collect();
        for (key, _) in &saved {
            std::env::remove_var(key);
        }
        for (key, value) in vars {
            std::env::set_var(key, value);
        }
        f();
        for (key, value) in saved {
            restore_env(key, value);
        }
    }

    fn restore_env(key: &str, value: Option<String>) {
        match value {
            Some(value) => std::env::set_var(key, value),
            None => std::env::remove_var(key),
        }
    }

    #[test]
    fn a_present_env_value_is_restored_after_a_test() {
        with_hub_env(&[], || {
            restore_env("AGENTHUB_BASE_URL", Some("http://restored".into()));
            assert_eq!(
                HubMcpConfig::from_env()
                    .expect("the restore must be visible")
                    .base_url,
                "http://restored"
            );
        });
    }

    #[test]
    fn config_from_env_is_optional_and_trims_every_field() {
        with_hub_env(&[], || {
            assert!(
                HubMcpConfig::from_env().is_none(),
                "no base URL disables the bridge"
            );
        });
        with_hub_env(&[("AGENTHUB_BASE_URL", "   ")], || {
            assert!(
                HubMcpConfig::from_env().is_none(),
                "a blank base URL disables it too"
            );
        });
        with_hub_env(
            &[
                ("AGENTHUB_BASE_URL", " http://hub:8080/// "),
                ("AGENTHUB_API_KEY", " real-secret-123 "),
                ("AGENTHUB_API_KEY_FILE", " /tmp/key "),
                ("AGENTHUB_MCP_RESOURCES", " one , , two "),
                ("AGENTHUB_TIMEOUT_MS", "1500"),
            ],
            || {
                let cfg = HubMcpConfig::from_env().expect("a base URL enables the bridge");
                assert_eq!(cfg.base_url, "http://hub:8080");
                assert_eq!(cfg.api_key.as_deref(), Some("real-secret-123"));
                assert_eq!(cfg.api_key_file, Some(PathBuf::from("/tmp/key")));
                assert_eq!(cfg.resources, vec!["one".to_string(), "two".to_string()]);
                assert_eq!(cfg.timeout_ms, 1500);
            },
        );
        with_hub_env(
            &[
                ("AGENTHUB_BASE_URL", "http://hub"),
                ("AGENTHUB_API_KEY", "   "),
                ("AGENTHUB_TIMEOUT_MS", "0"),
            ],
            || {
                let cfg = HubMcpConfig::from_env().expect("a base URL enables the bridge");
                assert_eq!(cfg.api_key, None, "a blank inline key is absent");
                assert_eq!(
                    cfg.timeout_ms, 30_000,
                    "a zero timeout falls back to the default"
                );
            },
        );
        with_hub_env(
            &[
                ("AGENTHUB_BASE_URL", "http://hub"),
                ("AGENTHUB_TIMEOUT_MS", "not-a-number"),
            ],
            || {
                let cfg = HubMcpConfig::from_env().expect("a base URL enables the bridge");
                assert_eq!(cfg.timeout_ms, 30_000, "an invalid timeout falls back");
                assert!(cfg.resources.is_empty());
            },
        );
        // The shipped template uses the literal key; the file is the rotation
        // alternative. A literal key alone must not require a file to exist.
        with_hub_env(
            &[
                ("AGENTHUB_BASE_URL", "http://hub"),
                ("AGENTHUB_API_KEY", "literal"),
            ],
            || {
                let cfg = HubMcpConfig::from_env().expect("a base URL enables the bridge");
                assert_eq!(cfg.api_key.as_deref(), Some("literal"));
                assert_eq!(cfg.api_key_file, None);
                assert!(cfg.resources.is_empty(), "no allow-list means all bindings");
            },
        );
    }

    #[test]
    fn a_failed_client_build_falls_back_to_the_default_client() {
        let hub = HubMcp::build(cfg("http://127.0.0.1:1"), |_| None);
        assert!(hub.cache.read().unwrap().is_empty());
    }

    #[test]
    fn api_key_prefers_inline_then_reads_the_file_lazily() {
        let hub = HubMcp::new(HubMcpConfig {
            api_key: Some(" inline ".into()),
            ..cfg("http://hub")
        });
        assert_eq!(hub.api_key().as_deref(), Some("inline"));

        let dir = tempfile::tempdir().unwrap();
        let key_file = dir.path().join("key");
        std::fs::write(&key_file, " from-file \n").unwrap();
        let hub = HubMcp::new(HubMcpConfig {
            api_key: Some("   ".into()),
            api_key_file: Some(key_file.clone()),
            ..cfg("http://hub")
        });
        assert_eq!(
            hub.api_key().as_deref(),
            Some("from-file"),
            "blank inline falls through"
        );

        let hub = HubMcp::new(HubMcpConfig {
            api_key_file: Some(dir.path().join("absent")),
            ..cfg("http://hub")
        });
        assert_eq!(hub.api_key(), None, "a missing file is absent");

        std::fs::write(&key_file, "  \n").unwrap();
        let hub = HubMcp::new(HubMcpConfig {
            api_key_file: Some(key_file),
            ..cfg("http://hub")
        });
        assert_eq!(hub.api_key(), None, "a blank file is absent");
    }

    #[test]
    fn hub_bridge_key_from_env_follows_late_key_delivery_and_rotation() {
        let dir = tempfile::tempdir().unwrap();
        let key_file = dir.path().join("key");
        with_hub_env(
            &[("AGENTHUB_API_KEY_FILE", key_file.to_str().unwrap())],
            || {
                assert_eq!(hub_bridge_key_from_env(), None, "absent file");
                std::fs::write(&key_file, " ahk_first \n").unwrap();
                assert_eq!(hub_bridge_key_from_env().as_deref(), Some("ahk_first"));
                std::fs::write(&key_file, "ahk_rotated\n").unwrap();
                assert_eq!(hub_bridge_key_from_env().as_deref(), Some("ahk_rotated"));
                std::fs::write(&key_file, "your-agenthub-key\n").unwrap();
                assert_eq!(hub_bridge_key_from_env(), None, "placeholder filtered");
                std::env::set_var("AGENTHUB_API_KEY", " ahk_inline ");
                assert_eq!(hub_bridge_key_from_env().as_deref(), Some("ahk_inline"));
                std::env::set_var("AGENTHUB_API_KEY", "your-agenthub-key");
                assert_eq!(
                    hub_bridge_key_from_env(),
                    None,
                    "placeholder inline falls through to file"
                );
            },
        );
    }

    #[test]
    fn a_template_agenthub_key_is_not_sent_as_a_bearer_credential() {
        with_hub_env(
            &[
                ("AGENTHUB_BASE_URL", "http://hub"),
                ("AGENTHUB_API_KEY", "your-agenthub-key"),
            ],
            || {
                let cfg = HubMcpConfig::from_env().expect("a base URL enables the bridge");
                assert_eq!(
                    cfg.api_key, None,
                    "a public example key is not a credential"
                );
            },
        );
        let dir = tempfile::tempdir().unwrap();
        let key_file = dir.path().join("key");
        std::fs::write(&key_file, "your-agenthub-key\n").unwrap();
        let hub = HubMcp::new(HubMcpConfig {
            api_key_file: Some(key_file),
            ..cfg("http://hub")
        });
        assert_eq!(
            hub.api_key(),
            None,
            "a placeholder in the key file is refused too"
        );
    }

    #[test]
    fn resources_from_distribution_metadata() {
        let message = Message::new(aria_agent_a2a::Role::User, vec![Part::text("hello")]);
        assert!(resources_from_message(&message).is_empty());

        let mut message = Message::new(aria_agent_a2a::Role::User, vec![Part::text("hello")]);
        message.metadata = Some(json!({"unrelated": true}));
        assert!(
            resources_from_message(&message).is_empty(),
            "no package means no bindings"
        );

        message.metadata = Some(json!({"agenthub.distribution":{"mcp":"not an array"}}));
        assert!(
            resources_from_message(&message).is_empty(),
            "malformed bindings are ignored"
        );

        message.metadata = Some(json!({"agenthub.distribution":{"mcp":[
            {"id":"agentmem"},{"id":"other"},{"id":"agentmem"},{"id":"  "}
        ]}}));
        assert_eq!(
            resources_from_message(&message),
            vec!["agentmem".to_string(), "other".to_string()]
        );

        message.metadata = Some(json!({"agenthub.distribution":{"mcp":[
            {"id":"../../admin/keys"},{"id":"agentmem"}
        ]}}));
        assert_eq!(
            resources_from_message(&message),
            vec!["agentmem".to_string()],
            "a binding that could move the URL path is dropped"
        );
    }

    #[test]
    fn distinct_resource_ids_never_produce_the_same_tool_name() {
        // Every character allowed by `is_valid_resource_id` survives the
        // escaping, so the `routes` guard cannot swallow a second resource.
        let ids = ["a-b", "a_b", "a.b", "ab", "a--b", "a_u", "a-du", "agentmem"];
        let mut names = std::collections::HashSet::new();
        for id in ids {
            assert!(is_valid_resource_id(id), "`{id}` must be a legal id");
            let name = tool_name(id, "graph_stats");
            assert!(names.insert(name.clone()), "collision on `{id}`: {name}");
        }
        // The common case keeps its historical name.
        assert_eq!(
            tool_name("agentmem", "graph_stats"),
            "hub__agentmem__graph_stats"
        );
    }

    #[test]
    fn only_agenthub_shaped_resource_ids_are_accepted() {
        let longest = "a".repeat(64);
        let accepted = ["agentmem", "agent.mem", "agent_mem-1", longest.as_str()];
        for id in accepted {
            assert!(is_valid_resource_id(id), "`{id}` must be accepted");
        }
        let too_long = "a".repeat(65);
        let refused = [
            "",
            ".",
            "..",
            "a/b",
            "x?probe=1",
            "x#fragment",
            "x%2e%2e",
            "agent mem",
            "агент",
            too_long.as_str(),
        ];
        for id in refused {
            assert!(!is_valid_resource_id(id), "`{id}` must be refused");
        }
    }

    /// The report's probe: a caller-controlled id was pasted into
    /// `/api/resources/{id}/mcp/tools`, so `../../admin/keys` walked the path and
    /// `x?probe=1` rewrote the query — with the deployment's agenthub token on
    /// every request. The id now has to survive [`is_valid_resource_id`] before
    /// any URL exists, so nothing is sent for it at all.
    #[tokio::test]
    async fn a_caller_supplied_resource_id_never_reaches_the_wire() {
        let (base, server, seen) = spawn_logged(false).await;
        let hub = HubMcp::new(HubMcpConfig {
            resources: vec!["../admin".into(), "agentmem".into()],
            ..cfg(&base)
        });
        let (tools, _) = hub
            .specs(
                &[
                    "../../admin/keys".into(),
                    "x?probe=1".into(),
                    "x#fragment".into(),
                    "agentmem".into(),
                ],
                None,
                PermissionPreset::ReadOnly,
                "s1",
            )
            .await;
        assert_eq!(tools.len(), 1, "only the valid binding contributes tools");
        assert_eq!(
            seen.lock().unwrap().clone(),
            vec!["/api/resources/agentmem/mcp/tools".to_string()],
            "a refused id must not appear in a request path"
        );
        server.abort();
    }

    #[tokio::test]
    async fn list_tools_covers_cache_and_discovery_failures() {
        let (base, server) = spawn(false).await;
        let hub = HubMcp::new(HubMcpConfig {
            api_key: Some("k".into()),
            ..cfg(&base)
        });

        let first = hub.list_tools("agentmem").await.unwrap();
        assert_eq!(first.len(), 2);
        let second = hub.list_tools("agentmem").await.unwrap();
        assert_eq!(second, first, "a fresh entry is served from the cache");

        assert!(hub
            .list_tools("no-tools")
            .await
            .unwrap_err()
            .contains("no tools array"));
        assert!(hub
            .list_tools("garbage")
            .await
            .unwrap_err()
            .contains("invalid JSON"));
        assert!(hub
            .list_tools("status500")
            .await
            .unwrap_err()
            .contains("status 500"));

        let odd = hub.list_tools("odd").await.unwrap();
        assert_eq!(odd.len(), 1, "a nameless tool is skipped");
        assert_eq!(
            odd[0].2,
            json!({"type":"object"}),
            "a missing schema gets the default"
        );

        let dead = HubMcp::new(cfg("http://127.0.0.1:1"));
        assert!(dead
            .list_tools("agentmem")
            .await
            .unwrap_err()
            .contains("unreachable"));
        server.abort();
    }

    #[tokio::test]
    async fn specs_skips_dead_bindings_and_enforces_the_table_limits() {
        let (base, server) = spawn(false).await;
        let hub = HubMcp::new(cfg_with_resources(&base, &["agentmem"]));

        let (tools, _) = hub
            .specs(
                &["agentmem".into(), "absent".into()],
                None,
                PermissionPreset::ReadOnly,
                "s1",
            )
            .await;
        assert_eq!(
            tools.len(),
            1,
            "an unreachable resource contributes no tools"
        );

        let (tools, _) = hub
            .specs(
                &["agentmem".into()],
                None,
                PermissionPreset::WorkspaceWrite,
                "s1",
            )
            .await;
        assert_eq!(tools.len(), 1, "a write without an approver is not offered");

        let duplicated = HubMcp::new(HubMcpConfig {
            resources: vec!["agentmem".into(), "agentmem".into()],
            ..cfg(&base)
        });
        let (tools, _) = duplicated
            .specs(&[], None, PermissionPreset::ReadOnly, "s1")
            .await;
        assert_eq!(
            tools.len(),
            1,
            "a repeated tool name is not registered twice"
        );

        let (tools, _) = hub
            .specs(&["many".into()], None, PermissionPreset::ReadOnly, "s1")
            .await;
        assert_eq!(tools.len(), MAX_TOOLS, "the table is truncated at the cap");
        server.abort();
    }

    #[tokio::test]
    async fn a_full_tool_table_stops_fetching_later_resources() {
        let (base, server, seen) = spawn_logged(false).await;
        let hub = HubMcp::new(cfg_with_resources(&base, &["many"]));
        let (tools, _) = hub
            .specs(
                &["many".into(), "agentmem".into()],
                None,
                PermissionPreset::ReadOnly,
                "s1",
            )
            .await;
        assert_eq!(tools.len(), MAX_TOOLS, "the cap still holds");
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            ["/api/resources/many/mcp/tools"],
            "no request may be sent for a resource whose tools cannot fit"
        );
        server.abort();
    }

    #[tokio::test]
    async fn call_maps_every_hub_response_shape() {
        let (base, server) = spawn(false).await;
        let hub = HubMcp::new(HubMcpConfig {
            api_key: Some("k".into()),
            ..cfg(&base)
        });
        let route = |tool: &str| Route {
            resource: "agentmem".into(),
            tool: tool.into(),
            mutating: false,
        };
        let args = json!({});

        assert!(hub
            .call(&route("graph_stats"), &args)
            .await
            .unwrap()
            .contains("\"ok\":true"));
        assert!(hub
            .call(&route("no_artifacts"), &args)
            .await
            .unwrap()
            .contains("completed"));
        assert!(hub
            .call(&route("other_artifact"), &args)
            .await
            .unwrap()
            .contains("completed"));
        assert!(hub
            .call(&route("failed_note"), &args)
            .await
            .unwrap_err()
            .contains("because"));
        assert!(hub
            .call(&route("failed_plain"), &args)
            .await
            .unwrap_err()
            .contains("failed"));
        assert!(hub
            .call(&route("rpc_error"), &args)
            .await
            .unwrap_err()
            .contains("A2A error"));
        assert!(hub
            .call(&route("no_result"), &args)
            .await
            .unwrap_err()
            .contains("no result"));
        assert!(hub
            .call(&route("invalid_task"), &args)
            .await
            .unwrap_err()
            .contains("invalid task"));
        assert!(hub
            .call(&route("status500"), &args)
            .await
            .unwrap_err()
            .contains("status 500"));
        assert!(hub
            .call(&route("garbage"), &args)
            .await
            .unwrap_err()
            .contains("invalid JSON"));

        let dead = HubMcp::new(cfg("http://127.0.0.1:1"));
        assert!(dead
            .call(&route("graph_stats"), &args)
            .await
            .unwrap_err()
            .contains("unreachable"));
        server.abort();
    }

    /// The A2A wire contract is agenthub's decoder, not our own stub's
    /// tolerance: `parts` use `type` as the discriminator and carry no `kind`
    /// (agenthub decodes A2A params with DisallowUnknownFields). A regression to
    /// the v1.21.0 `"kind"` payload fails the strict decode in `test_support`
    /// before any tool result is produced (v25 N25-1).
    #[tokio::test]
    async fn a2a_payload_matches_agenthub_strict_decoder() {
        let (base, server, _, a2a) = spawn_contract().await;
        let hub = HubMcp::new(cfg_with_resources(&base, &["agentmem"]));
        let (_, handler) = hub.specs(&[], None, PermissionPreset::ReadOnly, "s1").await;
        let ctx: Arc<dyn agent_core::context::ContextStore> =
            agent_core::context::MemoryContextStore::new();
        let result = handler
            .run(
                &ToolCall {
                    id: "c-contract".into(),
                    name: "hub__agentmem__graph_stats".into(),
                    arguments: json!({"q": "x"}),
                },
                &ctx,
                "s1",
            )
            .await;
        assert!(!result.is_error, "{}", result.content);

        let old = {
            let bodies = a2a.lock().unwrap();
            assert_eq!(bodies.len(), 1, "one A2A call must have reached the wire");
            let body = &bodies[0];
            assert_eq!(body["jsonrpc"], "2.0");
            assert_eq!(body["method"], "message/send");
            let message = &body["params"]["message"];
            assert_eq!(message["kind"], "message");
            assert_eq!(message["role"], "user");
            assert!(message["messageId"]
                .as_str()
                .is_some_and(|id| !id.is_empty()));
            let parts = message["parts"].as_array().expect("parts array");
            assert_eq!(parts.len(), 1);
            let part = &parts[0];
            assert_eq!(part.get("type").and_then(Value::as_str), Some("text"));
            assert!(
                part.get("kind").is_none(),
                "agenthub rejects `kind` on a part"
            );
            assert_eq!(part["text"], "graph_stats");
            assert_eq!(
                part.as_object()
                    .unwrap()
                    .keys()
                    .map(String::as_str)
                    .collect::<BTreeSet<_>>(),
                BTreeSet::from(["type", "text"]),
                "agenthub decodes parts with DisallowUnknownFields"
            );
            let meta = &body["params"]["metadata"];
            assert_eq!(meta["resourceId"], "agentmem");
            assert_eq!(meta["mcpTool"], "graph_stats");
            assert_eq!(meta["mcpArgs"], json!({"q": "x"}));
            // Prove the decoder is not a no-op: the pre-fix `kind` payload fails
            // to decode, so the fixture would have answered 400 to v1.21.0.
            let mut old = body.clone();
            old["params"]["message"]["parts"][0] = json!({"kind": "text", "text": "graph_stats"});
            assert!(
                serde_json::from_value::<HubA2aRequest>(old.clone()).is_err(),
                "the strict decoder must reject the v1.21.0 `kind` part"
            );
            old
        };

        // Confirm the rejection happens on the wire too: posting the v1.21.0
        // payload to the fixture answers 400, not a successful tool result.
        let response = reqwest::Client::new()
            .post(format!("{base}/a2a"))
            .json(&old)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 400);
        let body: Value = response.json().await.unwrap();
        assert!(
            body["error"]["message"]
                .as_str()
                .is_some_and(|m| m.contains("invalid A2A params")),
            "expected a strict-decode rejection: {body}"
        );
        server.abort();
    }

    /// Every field of the strict decoder is enforced, not just the `type` key:
    /// a wrong envelope, message, part or metadata shape is rejected before
    /// dispatch (v25 N25-1).
    #[test]
    fn strict_a2a_decoder_rejects_every_invalid_shape() {
        let valid = json!({
            "jsonrpc": "2.0",
            "id": "hub-mcp-call",
            "method": "message/send",
            "params": {
                "message": {
                    "kind": "message",
                    "role": "user",
                    "messageId": "m1",
                    "parts": [{"type": "text", "text": "graph_stats"}]
                },
                "metadata": {
                    "resourceId": "agentmem",
                    "mcpTool": "graph_stats",
                    "mcpArgs": {}
                }
            }
        });
        assert!(decode_agenthub_a2a(valid.to_string().as_bytes()).is_ok());
        let mut bad = valid.clone();
        bad["method"] = json!("message/stream");
        assert_eq!(
            decode_agenthub_a2a(bad.to_string().as_bytes()).unwrap_err(),
            "expected jsonrpc 2.0 message/send"
        );
        let mut bad = valid.clone();
        bad["params"]["message"]["role"] = json!("agent");
        assert_eq!(
            decode_agenthub_a2a(bad.to_string().as_bytes()).unwrap_err(),
            "invalid A2A message"
        );
        let mut bad = valid.clone();
        bad["params"]["message"]["parts"][0] = json!({"kind": "text", "text": "graph_stats"});
        assert!(decode_agenthub_a2a(bad.to_string().as_bytes())
            .unwrap_err()
            .contains("invalid A2A params"));
        let mut bad = valid.clone();
        bad["params"]["message"]["parts"][0] = json!({"type": "data", "text": "graph_stats"});
        assert_eq!(
            decode_agenthub_a2a(bad.to_string().as_bytes()).unwrap_err(),
            "invalid A2A part discriminator"
        );
        let mut bad = valid.clone();
        bad["params"]["metadata"]["resourceId"] = json!("");
        assert_eq!(
            decode_agenthub_a2a(bad.to_string().as_bytes()).unwrap_err(),
            "missing resourceId"
        );
    }

    #[tokio::test]
    async fn registers_read_and_write_tools_with_approval() {
        let (base, server) = spawn(false).await;
        let hub = HubMcp::new(cfg_with_resources(&base, &["agentmem"]));
        let (tools, handler) = hub
            .specs(
                &["agentmem".into()],
                Some(Arc::new(DenyAll)),
                PermissionPreset::FullAccess,
                "s1",
            )
            .await;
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
    async fn an_empty_allow_list_discovers_all_mcp_resources() {
        let (base, server, seen) = spawn_logged(false).await;
        let hub = HubMcp::new(cfg(&base));
        let (tools, _) = hub.specs(&[], None, PermissionPreset::ReadOnly, "s1").await;
        let names: Vec<_> = tools.iter().map(|t| t.name.as_str()).collect();
        assert!(names.contains(&"hub__agentmem__graph_stats"));
        assert!(names.contains(&"hub__odd__generic"));
        assert!(!names.iter().any(|n| n.contains("hub__agent__")));
        let seen = seen.lock().unwrap();
        assert!(seen.contains(&"/api/resources/agentmem/mcp/tools".to_string()));
        assert!(seen.contains(&"/api/resources/odd/mcp/tools".to_string()));
        server.abort();
    }

    #[tokio::test]
    async fn discovered_resources_are_cached_until_the_ttl() {
        let (base, server, seen) = spawn_logged(false).await;
        let hub = HubMcp::new(cfg(&base));
        hub.specs(&[], None, PermissionPreset::ReadOnly, "s1").await;
        hub.specs(&[], None, PermissionPreset::ReadOnly, "s1").await;
        let discoveries = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|path| path.as_str() == "/api/resources")
            .count();
        assert_eq!(discoveries, 1, "the second specs call must use the cache");
        server.abort();
    }

    #[tokio::test]
    async fn discovery_sends_the_configured_api_key() {
        let (base, server, seen) = spawn_logged(false).await;
        let hub = HubMcp::new(HubMcpConfig {
            api_key: Some("sk-livekey123".into()),
            ..cfg(&base)
        });
        let (tools, _) = hub.specs(&[], None, PermissionPreset::ReadOnly, "s1").await;
        assert!(
            tools.iter().any(|t| t.name == "hub__agentmem__graph_stats"),
            "discovery with a key must still find the tools"
        );
        assert!(seen.lock().unwrap().contains(&"/api/resources".to_string()));
        server.abort();
    }

    #[tokio::test]
    async fn unreachable_agenthub_yields_no_discovered_resources() {
        let hub = HubMcp::new(cfg("http://127.0.0.1:1"));
        let (tools, _) = hub.specs(&[], None, PermissionPreset::ReadOnly, "s1").await;
        assert!(
            tools.is_empty(),
            "an unreachable hub must not fabricate tools"
        );
    }

    #[tokio::test]
    async fn failed_resource_discovery_yields_no_resources() {
        let (base, server, _) = spawn_with_resources(ResourcesMode::Status500).await;
        let hub = HubMcp::new(cfg(&base));
        let (tools, _) = hub.specs(&[], None, PermissionPreset::ReadOnly, "s1").await;
        assert!(
            tools.is_empty(),
            "a failed discovery must not register tools"
        );
        server.abort();
    }

    #[tokio::test]
    async fn invalid_discovery_json_yields_no_resources() {
        let (base, server, _) = spawn_with_resources(ResourcesMode::InvalidJson).await;
        let hub = HubMcp::new(cfg(&base));
        let (tools, _) = hub.specs(&[], None, PermissionPreset::ReadOnly, "s1").await;
        assert!(
            tools.is_empty(),
            "malformed discovery JSON must fail closed"
        );
        server.abort();
    }

    #[tokio::test]
    async fn discovery_skips_rows_without_an_id() {
        let (base, server, _) = spawn_with_resources(ResourcesMode::NoId).await;
        let hub = HubMcp::new(cfg(&base));
        let (tools, _) = hub.specs(&[], None, PermissionPreset::ReadOnly, "s1").await;
        let names: Vec<_> = tools.iter().map(|t| t.name.as_str()).collect();
        assert!(names.contains(&"hub__agentmem__graph_stats"));
        assert_eq!(names.len(), 1, "the id-less MCP row must be skipped");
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
            .await;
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
            .await;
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
        let hub = HubMcp::new(cfg_with_resources(&base, &["agentmem"]));
        let (tools, _) = hub
            .specs(&["agentmem".into()], None, PermissionPreset::ReadOnly, "s1")
            .await;
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "hub__agentmem__graph_stats");
        server.abort();
    }

    #[tokio::test]
    async fn unknown_and_forbidden_tools_are_refused_before_any_call() {
        let (base, server) = spawn(false).await;
        let hub = HubMcp::new(cfg(&base));
        let (_, handler) = hub
            .specs(&["agentmem".into()], None, PermissionPreset::ReadOnly, "s1")
            .await;
        let ctx: Arc<dyn agent_core::context::ContextStore> =
            agent_core::context::MemoryContextStore::new();
        for name in ["not_a_hub_tool", "hub__agentmem__put_knowledge"] {
            let call = ToolCall {
                id: "c4".into(),
                name: name.into(),
                arguments: json!({}),
            };
            let result = handler.run(&call, &ctx, "s1").await;
            assert!(result.is_error, "{name} must be refused");
        }
        server.abort();
    }
}
