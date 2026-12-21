//! Application wiring: shared state, agent construction and the HTTP router.
//!
//! Everything here is library code so it can be driven by tests through
//! `tower::ServiceExt::oneshot` — no listening socket, no database, no model
//! provider required.

use std::convert::Infallible;
use std::sync::Arc;

use agent_browser::{BrowserCatalog, BrowserSandbox, BrowserToolHandler};
use agent_core::context::ContextStore;
#[cfg(feature = "web")]
use agent_core::seams::{EgressMode, EgressPolicy};
use agent_core::seams::{PermissionPreset, PlaybookStore, RsiConfig};
use agent_core::seams::{SeamError, SeamResult, SubagentRequest, Subagents};
use agent_core::session::{
    ChainPersistence, SessionError, SessionEvent, SessionPersistence, SessionRecord, SessionResult,
    SOURCE_FIRST_PROMPT,
};
use agent_core::{Agent, AgentConfig, CoreError, ModelClient, Tool};
use agent_sandbox::{Sandbox, SandboxProvider};
use aria_agent_orchestrator::{InProcessSubagents, SubagentFactory};
use aria_agent_rsi::{RsiLedger, RsiSweep};
use async_trait::async_trait;
use axum::http::StatusCode;
use axum::middleware::from_fn_with_state;
use axum::response::sse::Event;
use axum::response::{sse::Sse, IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use futures::StreamExt;
use serde_json::{json, Value};

use crate::api;
use crate::auth::{require_auth, KeyCache, Principal};
use crate::governance::GovernanceStore;
use crate::store::{AgentStore, ApiKeyStore, RsiStore, SessionStore, TitleRow, TitleStore};
use crate::AppError;

/// Model used when neither the request nor deployment overrides it.
pub const DEFAULT_MODEL: &str = "gpt-4o-mini";

/// Path of the unauthenticated liveness probe (see [`healthz`]).
pub const HEALTH_PATH: &str = "/healthz";

/// Model factory (real OpenAI in prod, stub in tests).
pub type MakeModel = Arc<dyn Fn() -> Box<dyn ModelClient> + Send + Sync>;
/// Sandbox factory for the default (`docker`) provider: the real Docker Engine
/// backend in production, a cheap in-process stub in tests.
pub type MakeSandbox = Arc<dyn Fn() -> Arc<dyn Sandbox> + Send + Sync>;
/// Context-store factory: one tenant-scoped store per principal.
pub type MakeContext = Arc<dyn Fn(&Principal) -> Arc<dyn ContextStore> + Send + Sync>;
/// Turn-runtime factory: one `AgentLoop` per (principal, config).
///
/// Installed by the deployment so a `harness = "dsh"` run gets the external
/// DeepSeek Harness loop; `None` means only the native loop is available and a
/// `dsh` run fails closed with an actionable error (ADR-0019).
pub type MakeHarness =
    Arc<dyn Fn(&Principal, &AgentConfig) -> Arc<dyn agent_core::seams::AgentLoop> + Send + Sync>;

/// Stop a session's harness runtime. For dsh this is how a cancelled A2A task
/// really stops: the runtime owns the sandbox container, so dropping the Rust
/// future is not enough (`DshPool::evict` → `shutdown` → `destroy`).
pub type CancelHarness =
    Arc<dyn Fn(Principal, String) -> futures::future::BoxFuture<'static, ()> + Send + Sync>;

#[derive(Clone)]
pub struct AppState {
    pub agents: Arc<dyn AgentStore>,
    pub sessions: Arc<dyn SessionStore>,
    pub keys: Arc<dyn ApiKeyStore>,
    /// Agent teams (`principal_id`-scoped in every provider).
    pub teams: Arc<dyn aria_agent_orchestrator::teams::TeamStore>,
    /// Scheduled jobs (`principal_id`-scoped in every provider).
    pub schedule: Arc<dyn agent_core::seams::ScheduleSeam>,
    /// Session titles: the `SessionEvent::TitleSet` projection.
    pub titles: Arc<dyn TitleStore>,
    /// Tenant egress policy, same store the `/v1/governance/egress-policy` routes use.
    /// Agent assembly seeds from it so a runtime tightening reaches `web_*`.
    pub governance: Arc<dyn GovernanceStore>,
    /// In-memory cache for API-key resolution (with revocation TTL).
    pub key_cache: KeyCache,
    pub make_model: MakeModel,
    pub make_sandbox: MakeSandbox,
    pub make_context: MakeContext,
    /// External harness factory (`None` in tests / native-only deployments).
    pub harness: Option<MakeHarness>,
    /// Recursive self-improvement: reports, playbook versions, optional sweep.
    pub rsi: RsiState,
    /// A2A server surface (ADR-0028). [`crate::a2a::A2aState::disabled`] keeps
    /// the routes mounted but answers nothing can be started.
    pub a2a: crate::a2a::A2aState,
    /// Stop the session's harness runtime on `tasks/cancel`; `None` when runs are
    /// native and aborting the future is enough.
    pub cancel_harness: Option<CancelHarness>,
    /// Admin-triggered reclaim for dsh sandbox containers and volumes.
    pub dsh_reclaimer: Option<Arc<crate::dsh_reclaim::DshReclaimer>>,
}

/// Everything the RSI endpoints and the session-log chain need, in one field.
///
/// Grouped rather than spread across `AppState` so a deployment that does not
/// want RSI touches exactly one line, and so every existing test state literal
/// stays a one-liner (`RsiState::disabled()`).
#[derive(Clone)]
pub struct RsiState {
    pub store: Arc<dyn RsiStore>,
    pub playbooks: Arc<dyn PlaybookStore>,
    /// `None` when the sweep is not configured; every sweep endpoint then
    /// answers `503` instead of pretending to run.
    pub sweep: Option<Arc<RsiSweep>>,
    /// `None` keeps the ledger out of the session-log chain entirely.
    pub ledger: Option<Arc<RsiLedger>>,
    pub config: RsiConfig,
}

impl RsiState {
    pub fn new(
        store: Arc<dyn RsiStore>,
        playbooks: Arc<dyn PlaybookStore>,
        sweep: Option<Arc<RsiSweep>>,
        ledger: Option<Arc<RsiLedger>>,
        config: RsiConfig,
    ) -> Self {
        Self {
            store,
            playbooks,
            sweep,
            ledger,
            config,
        }
    }

    /// Off, with empty in-memory providers: reads answer "nothing yet" and the
    /// sweep is unavailable. No ledger, so no turn pays for the feature.
    pub fn disabled() -> Self {
        // `RsiConfig::default()` is on; this constructor is the explicit off
        // switch that the API tests and the `503` path rely on.
        let config = RsiConfig {
            enabled: false,
            ..RsiConfig::default()
        };
        Self::new(
            Arc::new(crate::store::MemoryStore::new()),
            Arc::new(aria_agent_rsi::MemoryPlaybooks::new()),
            None,
            None,
            config,
        )
    }

    pub fn enabled(&self) -> bool {
        self.config.enabled
    }
}

/// The session-log sink for one run: titles (authoritative) plus, when RSI is on,
/// the tenant-scoped ledger (best effort).
pub(crate) fn rsi_session_log(state: &AppState, principal: &Principal) -> ChainPersistence {
    let mut sinks: Vec<Arc<dyn SessionPersistence>> = Vec::with_capacity(2);
    sinks.push(Arc::new(TitleProjection {
        store: state.titles.clone(),
        principal: principal.clone(),
    }));
    if let Some(ledger) = state.rsi.ledger.as_ref() {
        sinks.push(Arc::new(ledger.sink(principal.id.clone())));
    }
    ChainPersistence::new(sinks)
}

impl AppState {
    /// Context store scoped to a principal.
    ///
    /// Conversational / long-term context lives in Postgres
    /// (`context_fragments`), sharded by `principal_id` — every query in
    /// `context::pg` filters on it.
    pub fn context_for(&self, p: &Principal) -> Arc<dyn ContextStore> {
        (self.make_context)(p)
    }
}

/// The frozen agentic toolset handed to every cloud run.
///
/// A `shell` exec tool whose `command` is a `[program, ...args]` array —
/// exactly the shape `Agent::run_event_stream` feeds to the sandbox. Execution
/// is delegated to the pluggable `sandbox` seam (selected via [`agent_config`]).
/// The browser tool family is appended too: every run gets a
/// `BrowserToolHandler` (its container always comes from the Docker backend,
/// ADR-0012), so the table never offers a `browser_*` name nothing can serve.
pub fn agent_tools() -> Vec<Tool> {
    let mut tools = vec![Tool {
        name: "shell".into(),
        description:
            "Execute a shell command inside the agent sandbox and return its combined output."
                .into(),
        parameters: json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Program followed by its arguments, e.g. [\"ls\", \"-la\"]."
                }
            },
            "required": ["command"],
            "additionalProperties": false
        }),
    }];
    tools.extend(agent_browser::browser_tools());
    tools
}

/// Build an [`Agent`] for the given run body: resolves the agent name from the
/// metadata store, wires the model, the principal-scoped context store and the
/// sandbox selected by [`agent_config`].
pub async fn build_agent(
    state: &AppState,
    name: &str,
    instructions: &str,
    session: &str,
    principal: &Principal,
) -> Result<Agent, AppError> {
    build_agent_with_config(state, agent_config(name, instructions, session), principal).await
}

/// Same as [`build_agent`] but with an explicit [`AgentConfig`].
///
/// Kept separate so every `sandbox_provider` branch (`browser`, docker-family,
/// unknown) is reachable from tests without a live container: constructing a
/// provider is side-effect free, only `exec` touches a daemon.
pub async fn build_agent_with_config(
    state: &AppState,
    cfg: AgentConfig,
    principal: &Principal,
) -> Result<Agent, AppError> {
    build_agent_inner(state, cfg, principal, true).await
}

/// Put a backend on the governed network when enforcement is on.
///
/// The decorator only fills fields the caller left empty, so an explicit
/// `network` from a caller still wins (and `CliSandbox` refuses it loudly).
fn governed(
    sandbox: Arc<dyn Sandbox>,
    network: &Option<String>,
    labels: &[(String, String)],
    env: &[(String, String)],
) -> Arc<dyn Sandbox> {
    match network {
        Some(name) => Arc::new(agent_sandbox::NetworkingSandbox::new(
            sandbox,
            name,
            labels.to_vec(),
            env.to_vec(),
        )),
        None => sandbox,
    }
}

/// The agent-loop seams a caller may inject. Both default to "not installed",
/// which is the behaviour every non-A2A run keeps: approvals follow the
/// deployment preset and `ask_user` is not offered (ADR-0016).
#[derive(Default, Clone)]
pub(crate) struct RunSeams {
    pub approvals: Option<Arc<dyn agent_core::seams::ApprovalBroker>>,
    pub questions: Option<Arc<dyn agent_core::seams::UserQuestions>>,
    /// MCP resources attached to this run by agenthub's A2A ability package.
    pub mcp_resources: Vec<String>,
}

/// A failure while wiring a built-in tool family is a configuration problem,
/// not a request error: `AppError::BadRequest` (the `SeamError` conversion used
/// on the request path) would wrongly blame the caller.
fn config_error(error: impl std::fmt::Display) -> AppError {
    AppError::Core(CoreError::Config(error.to_string()))
}

/// Whether the resolved egress policy can reach **any** public host.
///
/// The `web_*` family is only offered when a fetch can succeed: a deny-all
/// policy would give the model two tools whose every call ends in "denied"
/// (v9 F1), which is exactly the "never offer a tool the deployment cannot
/// serve" invariant of ADR-0016. Counting allowlist *entries* was not enough
/// (v10 F3): a list that names only `localhost` / `127.0.0.1` mounts a family
/// whose every call is refused by the public-target gate. A wildcards base is
/// judged without the `*.` label. `denylist` can reach everything it does not
/// name, and cannot be enumerated here.
#[cfg(feature = "web")]
fn web_family_is_servable(policy: &EgressPolicy) -> bool {
    match policy.mode {
        EgressMode::DenyAll => false,
        EgressMode::Allowlist => policy.allowed.iter().any(|host| {
            let bare = host.as_str().strip_prefix("*.").unwrap_or(host.as_str());
            agent_core::seams::is_public_url(&format!("https://{bare}"))
        }),
        EgressMode::Denylist => true,
    }
}

/// The real constructor: `allow_subagents = false` builds a **child** agent.
///
/// Children never spawn children, so delegation depth is exactly one and the
/// fan-out stays bounded (`InProcessSubagents` also caps concurrency at
/// `DEFAULT_MAX_CONCURRENT`). Everything else — model, sandbox, context,
/// permission preset — is inherited from the parent config, and the child's own
/// session id (namespaced `<parent>::sub::<id>`) keeps its events separate
/// (ADR-0017).
pub(crate) async fn build_agent_inner(
    state: &AppState,
    cfg: AgentConfig,
    principal: &Principal,
    allow_subagents: bool,
) -> Result<Agent, AppError> {
    build_agent_inner_with(state, cfg, principal, allow_subagents, RunSeams::default()).await
}

/// [`build_agent_inner`] with injectable agent-loop seams (A2A, ADR-0028).
///
/// The A2A path installs the same `PausingHitl` as both seams, so a remote
/// caller's approval pauses the task instead of auto-approving it.
pub(crate) async fn build_agent_inner_with(
    state: &AppState,
    cfg: AgentConfig,
    principal: &Principal,
    allow_subagents: bool,
    seams: RunSeams,
) -> Result<Agent, AppError> {
    let context = state.context_for(principal);
    let tenant = principal.id.as_str();
    let session = cfg.session.as_str();
    #[rustfmt::skip]
    tracing::debug!(principal = tenant, session, "context: store resolved for principal");
    // The `docker` provider is resolved through the injected factory so tests can
    // substitute an in-process sandbox without a daemon. The browser family is
    // orthogonal to that choice: its container always comes from the Docker
    // backend (ADR-0012), and `sandbox_provider` only selects the backend for the
    // agent's *shell* sandbox. So the family is built and injected for every
    // provider — otherwise the table would advertise eight `browser_*` tools
    // nothing can serve (ADR-0016 §4).
    let provider = SandboxProvider::parse(&cfg.sandbox_provider).ok_or_else(|| {
        AppError::Core(CoreError::Config(format!(
            "unknown sandbox: {} (the `codex` backend was removed; use docker/kata/cube/browser)",
            cfg.sandbox_provider
        )))
    })?;
    // Governance is resolved once per agent: egress decisions, credential
    // substitution and model-facing projection all come from the same stack, so
    // the audit trail cannot have a gap between "policy" and "what left".
    let governance = agent_governance::GovernanceStack::from_resolved(
        agent_governance::GovernanceConfig::from_agent_config(&cfg).map_err(AppError::Core)?,
        tenant,
    )
    .map_err(|e| AppError::BadRequest(format!("governance: {e}")))?;
    // The tenant policy is authoritative for this agent, not just for the egress
    // proxy: seed the resolved stack from the same store the governance routes
    // write, so `PATCH /v1/governance/egress-policy` also tightens `web_fetch` (v10 F5).
    // `seed` keeps the store's revision, so audit records and the governance API agree.
    //
    // A tenant with **no** stored row keeps the `AGENT_EGRESS_*` policy resolved
    // above — seeding `deny_all` over it made the documented env path unreachable
    // (v11 F1). The log names which source is in force, because the line printed
    // by `from_resolved` only describes the config/env half.
    let bootstrap = governance.policy_store().snapshot();
    let (in_force, source) = match state.governance.stored_policy(tenant).await? {
        Some(tenant_policy) => (
            governance
                .policy_store()
                .seed(tenant_policy)
                .map_err(config_error)?,
            "tenant_store",
        ),
        None => (bootstrap, "env_bootstrap"),
    };
    tracing::info!(tenant, egress = %in_force.describe(), source, "tenant egress policy in force");
    let projector = governance.projector();

    // Network enforcement: every sandbox joins an internal network (no default
    // route), carries the labels the proxy reads, and gets the proxy URL that is
    // reachable from *inside* the container. All three come from one config.
    let network = Some(cfg.egress_network.clone()).filter(|n| !n.trim().is_empty());
    let sandbox_env = if cfg.egress_proxy_url.trim().is_empty() {
        Vec::new()
    } else {
        governance.sandbox_proxy_env(cfg.egress_proxy_url.trim())
    };
    let labels: Vec<(String, String)> = if network.is_some() {
        vec![
            ("aria.tenant_id".to_string(), tenant.to_string()),
            ("aria.session_id".to_string(), cfg.session.clone()),
        ]
    } else {
        Vec::new()
    };
    // The browser backend spawns its own container from a `Box<dyn Sandbox>`.
    // Wrap that inner backend with the governed network too, or the browser
    // would keep the default bridge one level down (ADR-0024 / ADR-0025).
    let browser_backend: Box<dyn Sandbox> = match &network {
        Some(net) => Box::new(agent_sandbox::NetworkingSandbox::new(
            Arc::new(agent_sandbox::DockerSandbox::new()),
            net,
            labels.clone(),
            sandbox_env.clone(),
        )),
        None => Box::new(agent_sandbox::DockerSandbox::new()),
    };
    let browser = Arc::new(BrowserSandbox::with_catalog(
        browser_backend,
        BrowserCatalog::builtin(),
        BrowserCatalog::default_kind(),
    ));
    let sandbox: Arc<dyn Sandbox> = match provider {
        SandboxProvider::Docker => {
            governed((state.make_sandbox)(), &network, &labels, &sandbox_env)
        }
        // The shell fallback stays on the default Docker sandbox, on the same
        // governed network but as a separate instance from the browser's.
        SandboxProvider::Browser => governed(
            Arc::new(agent_sandbox::DockerSandbox::new()),
            &network,
            &labels,
            &sandbox_env,
        ),
        other => governed(
            Arc::from(agent_sandbox::from_provider(other)?),
            &network,
            &labels,
            &sandbox_env,
        ),
    };
    let mut handlers: Vec<Arc<dyn agent_core::ToolHandler>> =
        vec![Arc::new(BrowserToolHandler::new(browser))];
    // Built-in tool families: every family talks to a capability seam, and the
    // fs/shell/jobs families are rooted at the single policy root. Families whose
    // seam is missing are simply not registered, so the model is never offered a
    // tool the deployment cannot serve (ADR-0016).
    let policy = agent_core::build_policy(&cfg)
        .map_err(AppError::Core)?
        .expect("policy on success");
    let mut set = aria_agent_tools::ToolSet::local(policy, sandbox.clone(), context.clone())
        .with_egress(governance.egress())
        .with_sandbox_transport(network, labels, sandbox_env);
    // The `web_*` family ships with this binary (feature `web`, on by default),
    // but it is only registered when the governed egress policy can actually
    // serve a fetch (v9 F1). Under the default `deny_all` every call would end
    // in a denial, so the model would be offered tools the deployment cannot
    // serve — the same rule that keeps `ask_user` out unless somebody can answer
    // it (ADR-0016). `snapshot()` is the resolved policy, so the
    // `AGENT_EGRESS_MODE` / `_ALLOW` / `_DENY` overrides are honoured.
    #[cfg(feature = "web")]
    if web_family_is_servable(&governance.policy_store().snapshot()) {
        set = set.with_http_web().map_err(config_error)?;
    }
    // The `ask_user` family exists only when somebody can answer it: an A2A run
    // installs its per-task pauser, every other run offers no such tool.
    if let Some(questions) = seams.questions.clone() {
        set = set.with_questions(questions);
    }
    handlers.extend(set.handlers());
    let mut tools = set.tools();
    // Paired with the `BrowserToolHandler` pushed above: the table and the
    // handlers agree for every provider, so no `browser_*` name is a dead end.
    tools.extend(agent_browser::browser_tools());
    // Orchestration families: only the ones this deployment can serve are
    // offered (ADR-0017). Sub-agents are backed by the in-process provider with a
    // cloud child-agent factory; a child itself runs with `allow_subagents =
    // false`, so the tool family disappears one level down.
    let subagents: Option<Arc<dyn Subagents>> = if allow_subagents {
        Some(Arc::new(InProcessSubagents::new(Arc::new(
            CloudSubagentsFactory {
                state: state.clone(),
                principal: principal.clone(),
                base: cfg.clone(),
            },
        ))))
    } else {
        None
    };
    let orchestrator = aria_agent_orchestrator::Orchestrator {
        subagents,
        teams: Some(state.teams.clone()),
        schedule: Some(state.schedule.clone()),
        owner: Some(principal.id.clone()),
    };
    handlers.extend(orchestrator.handlers());
    tools.extend(orchestrator.tools());

    // MCP resources bound to this agent are reached through agenthub, not
    // through a local MCP client. Tools are registered only when the hub is
    // reachable and actually advertises them, so a dead binding never puts a
    // dead tool in front of the model (ADR-0016).
    if let Some(hub) = &state.a2a.hub_mcp {
        let preset =
            agent_core::seams::PermissionPreset::parse(&cfg.permission_preset).unwrap_or_default();
        // `specs` is infallible: an unreachable resource is warned about and
        // skipped inside it, so a dead binding never fails the whole build.
        let (specs, handler) = hub
            .specs(
                &seams.mcp_resources,
                seams.approvals.clone(),
                preset,
                &cfg.session,
            )
            .await;
        tools.extend(specs);
        handlers.push(Arc::new(handler));
    }

    // Turn runtime: an external harness when the config asks for one and the
    // deployment installed a factory; otherwise the native loop. A `dsh` config
    // without a factory is a hard error from `with_handlers` (ADR-0019).
    let harness_loop = match (&state.harness, cfg.harness.trim()) {
        (Some(make), "dsh") => Some(make(principal, &cfg)),
        _ => None,
    };
    let built = match harness_loop {
        Some(loop_) => {
            Agent::with_components(cfg, (state.make_model)(), context, sandbox, handlers, loop_)
        }
        None => Agent::with_handlers(cfg, (state.make_model)(), context, sandbox, handlers),
    };
    let approvals = seams.approvals.clone();
    built
        // Session titles are projected into `session_titles` instead of a local
        // JSONL artifact: the cloud keeps its audit trail in Postgres.
        .map(|agent| {
            let agent = agent
                .with_projector(projector)
                .with_tools(tools)
                .with_session_log(Arc::new(rsi_session_log(state, principal)));
            match approvals {
                Some(broker) => agent.with_approvals(broker),
                None => agent,
            }
        })
        .map_err(AppError::Core)
}

/// Build an [`Agent`] for one A2A task (ADR-0028).
///
/// The same [`super::a2a::hitl::PausingHitl`] answers both seams: a tool call
/// that needs permission parks the task on `input-required` until
/// `tasks/resume`, instead of being auto-approved by the deployment preset.
pub async fn build_agent_for_a2a(
    state: &AppState,
    cfg: AgentConfig,
    principal: &Principal,
    approvals: Arc<dyn agent_core::seams::ApprovalBroker>,
    questions: Arc<dyn agent_core::seams::UserQuestions>,
    mcp_resources: Vec<String>,
) -> Result<Agent, AppError> {
    build_agent_inner_with(
        state,
        cfg,
        principal,
        true,
        RunSeams {
            approvals: Some(approvals),
            questions: Some(questions),
            mcp_resources,
        },
    )
    .await
}

/// Runs one child agent through [`build_agent_inner`] (depth one).
struct CloudSubagentsFactory {
    state: AppState,
    principal: Principal,
    /// Parent config; only the session id / agent name change for the child.
    base: AgentConfig,
}

#[async_trait]
impl SubagentFactory for CloudSubagentsFactory {
    async fn run(&self, req: &SubagentRequest, session: &str) -> SeamResult<String> {
        let mut cfg = self.base.clone();
        cfg.session = session.to_string();
        cfg.agent_name = req
            .agent_name
            .clone()
            .unwrap_or_else(|| format!("{}-child", self.base.agent_name));
        // The child is bounded by the loop guard (`MAX_AGENTIC_STEPS`) rather than
        // `req.max_steps`: the loop owns its own iteration cap, and a silent
        // second cap that the provider cannot enforce would be a lie.
        let child = build_agent_inner(&self.state, cfg, &self.principal, false)
            .await
            .map_err(|e| SeamError::Io(format!("child agent: {e:?}")))?;
        child
            .run(&req.task)
            .await
            .map_err(|e| SeamError::Io(format!("child run: {e}")))
    }
}

/// Projects `SessionEvent::TitleSet` into the `session_titles` table.
///
/// Write-only on purpose: the stream stays the source of truth and titles are
/// read back through `GET /v1/agents/sessions/{id}/title` (ADR-0015).
struct TitleProjection {
    store: Arc<dyn TitleStore>,
    principal: Principal,
}

#[async_trait]
impl SessionPersistence for TitleProjection {
    async fn append(&self, session: &str, records: &[SessionRecord]) -> SessionResult<()> {
        for record in records {
            if let SessionEvent::TitleSet { title, source } = &record.event {
                // Each cloud turn builds a fresh `Agent`, so the deterministic
                // fallback is re-emitted every time. Once a title exists it must
                // not be replaced by a later first-prompt (the first input is the
                // session's identity); a provider override still wins.
                if source == SOURCE_FIRST_PROMPT {
                    let existing = self
                        .store
                        .get_title(&self.principal, session)
                        .await
                        .map_err(|e| SessionError::Io(format!("title projection: {e:?}")))?;
                    if existing.is_some() {
                        continue;
                    }
                }
                let row = TitleRow {
                    session_id: session.to_string(),
                    title: title.clone(),
                    source: source.clone(),
                    updated_at: record.at_ms,
                };
                self.store
                    .put_title(&self.principal, &row)
                    .await
                    // A projection failure keeps the batch so the next flush
                    // retries it instead of losing the title.
                    .map_err(|e| SessionError::Io(format!("title projection: {e:?}")))?;
            }
        }
        Ok(())
    }

    async fn read(&self, _session: &str, _from_seq: u64) -> SessionResult<Vec<SessionRecord>> {
        Err(SessionError::Io(
            "the cloud title projection is write-only; read titles from the session API".into(),
        ))
    }
}

/// Wrap a translated frame stream into an SSE response.
///
/// Every streaming endpoint shares this single wire path: the frame stream is
/// produced by [`crate::event_envelope::EventEnvelope`], and this helper only
/// performs SSE encoding. No `[DONE]` sentinel is appended — the terminal
/// `agent.turn.completed` / `agent.turn.failed` frame is the end-of-stream
/// marker.
pub fn build_sse_stream(frames: impl futures::Stream<Item = Value> + Send + 'static) -> Response {
    // `frame` is already a `serde_json::Value`, so encoding it cannot fail:
    // `Event::data` writes the same `data: <json>` line `json_data` would.
    let sse = frames.map(|frame| Ok::<Event, Infallible>(Event::default().data(frame.to_string())));
    Sse::new(Box::pin(sse)).into_response()
}

/// Deployment turn runtime (`AGENT_HARNESS`: `dsh` or `native`).
///
/// The library default stays `native` so unit tests and local embeds are
/// hermetic; the cloud binary sets `AGENT_HARNESS=dsh` at boot unless the
/// operator chose a runtime (ADR-0019).
pub fn harness_from_env() -> String {
    harness_from_value(std::env::var("AGENT_HARNESS").ok())
}

/// Pure half of [`harness_from_env`] (a blank value means "unset").
fn harness_from_value(value: Option<String>) -> String {
    value
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "native".to_string())
}

/// Deployment tool-permission preset (`AGENT_PERMISSION_PRESET`).
///
/// Which tools may run at all is deployment policy, not a per-request choice, so
/// it is read here — the single construction point for cloud runs — and the
/// value is also validated at boot so a typo fails the process instead of
/// silently narrowing every turn back to `workspace_write` (ADR-0029).
///
/// `DSH_PERMISSION_MODE` is accepted as the dsh-scoped alias it has always been
/// documented as; it used to be read by `DshConfig` and then overwritten by this
/// preset, which made the documented knob a no-op.
pub fn permission_preset_from_env() -> Result<Option<String>, String> {
    deployment_preset_from(
        std::env::var("AGENT_PERMISSION_PRESET").ok(),
        &harness_from_env(),
        std::env::var("DSH_PERMISSION_MODE").ok(),
    )
}

/// Pure half of [`permission_preset_from_env`].
///
/// Precedence: `AGENT_PERMISSION_PRESET` (deployment-wide) beats
/// `DSH_PERMISSION_MODE` (dsh only). `Ok(None)` means "keep `AgentConfig`'s
/// default"; the returned spelling is normalised through
/// [`PermissionPreset::as_str`] so callers compare one form.
fn deployment_preset_from(
    explicit: Option<String>,
    harness: &str,
    dsh_mode: Option<String>,
) -> Result<Option<String>, String> {
    let candidate = match non_blank(explicit) {
        Some(value) => Some(value),
        None if harness == "dsh" => non_blank(dsh_mode),
        None => None,
    };
    let Some(raw) = candidate else {
        return Ok(None);
    };
    match PermissionPreset::parse(&raw) {
        Some(preset) => Ok(Some(preset.as_str().to_string())),
        None => Err(format!(
            "unknown permission preset `{raw}` \
             (expected read_only|workspace_write|danger_full_access)"
        )),
    }
}

/// A value that is present but blank means "unset".
fn non_blank(value: Option<String>) -> Option<String> {
    value
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// Deployment default for one run.
///
/// Egress enforcement is deployment policy, so it is read from the environment
/// here — the single construction point for cloud runs. Boot (`internal_egress`)
/// publishes `AGENT_EGRESS_NETWORK` / `AGENT_EGRESS_PROXY_URL` only after the
/// internal network and proxy are up; if either is missing the run fails
/// validation instead of silently keeping the default route (ADR-0024).
pub fn agent_config(name: &str, instructions: &str, session: &str) -> AgentConfig {
    let (enforcement, network, proxy_url, allow_unenforced) = egress_defaults(
        std::env::var("AGENT_EGRESS_ENFORCEMENT").ok(),
        std::env::var("AGENT_EGRESS_NETWORK").ok(),
        std::env::var("AGENT_EGRESS_PROXY_URL").ok(),
        std::env::var("AGENT_ALLOW_UNENFORCED_EGRESS").ok(),
    );
    let default_preset = AgentConfig::default().permission_preset;
    // Boot calls `permission_preset_from_env` and refuses to start on a bad
    // spelling, so the fallback below is unreachable in the binary; narrowing to
    // the default is the safe half if a long-lived process ever needs it.
    let permission_preset = permission_preset_from_env()
        .ok()
        .flatten()
        .unwrap_or(default_preset);
    AgentConfig {
        session: session.to_string(),
        agent_name: name.to_string(),
        instructions: instructions.to_string(),
        harness: harness_from_env(),
        // Docker is the default sandbox backend (ADR-0003); kata/cube/browser
        // remain selectable per run.
        sandbox_provider: "docker".into(),
        model: DEFAULT_MODEL.into(),
        // The cloud keeps the memory graph off by default (its context store
        // supports it; enable per-deployment if desired). The SDK enables it.
        memory_graph: false,
        memory_compact_threshold: 0,
        // Deployment trust decision: the cloud has no interactive approval
        // channel, so tool calls are pre-approved by the deployment preset. With
        // an interactive channel a broker is injected instead (ADR-0016).
        approval_mode: "auto".into(),
        permission_preset,
        egress_enforcement: enforcement,
        egress_network: network,
        egress_proxy_url: proxy_url,
        allow_unenforced_egress: allow_unenforced,
        ..AgentConfig::default()
    }
}

/// Pure half of the egress defaults: trimmed non-empty values, with `proxy` as
/// the enforcement default (the historical behaviour).
fn egress_defaults(
    enforcement: Option<String>,
    network: Option<String>,
    proxy_url: Option<String>,
    allow_unenforced: Option<String>,
) -> (String, String, String, bool) {
    let value = |raw: Option<String>| raw.map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
    (
        value(enforcement).unwrap_or_else(|| "proxy".to_string()),
        value(network).unwrap_or_default(),
        value(proxy_url).unwrap_or_default(),
        matches!(
            value(allow_unenforced)
                .map(|v| v.to_ascii_lowercase())
                .as_deref(),
            Some("1") | Some("true")
        ),
    )
}

/// `"off"` disables a feature; anything else (including unset) enables it.
fn flag_from(value: Option<String>, default: bool) -> bool {
    match value {
        Some(raw) => !raw.trim().eq_ignore_ascii_case("off"),
        None => default,
    }
}

/// Attach the credential store when the deployment configured one.
fn attach_credentials(
    gov: crate::governance::GovernanceState,
    credentials: Option<Arc<dyn agent_core::seams::CredentialsSeam>>,
) -> crate::governance::GovernanceState {
    match credentials {
        Some(credentials) => gov.with_credentials(credentials),
        None => gov,
    }
}

/// The proxy's internal surface only exists under network enforcement.
fn internal_routes(state: Option<crate::internal_egress::InternalEgressState>) -> Router {
    match state {
        Some(state) => crate::internal_egress::router(state),
        None => Router::new(),
    }
}

pub fn build_router(state: AppState) -> Router {
    Router::new()
        // --- beta Agents resource (OpenAI-compatible) ---
        .route(
            "/v1/agents",
            post(api::agents::create_agent).get(api::agents::list_agents),
        )
        .route(
            "/v1/agents/:agent_id",
            get(api::agents::get_agent)
                .post(api::agents::update_agent)
                .delete(api::agents::delete_agent),
        )
        .route(
            "/v1/agents/sessions",
            post(api::sessions::create_session).get(api::sessions::list_sessions),
        )
        .route(
            "/v1/agents/sessions/:session_id",
            get(api::sessions::get_session)
                .post(api::sessions::update_session)
                .delete(api::sessions::delete_session),
        )
        .route(
            "/v1/agents/sessions/:session_id/events",
            post(api::sessions::create_session_events),
        )
        .route(
            "/v1/agents/sessions/:session_id/events/stream",
            post(api::sessions::stream_session_events),
        )
        .route(
            "/v1/agents/sessions/:session_id/items",
            get(api::sessions::list_session_items),
        )
        .route(
            "/v1/agents/sessions/:session_id/turns",
            get(api::sessions::list_session_turns),
        )
        .route(
            "/v1/agents/sessions/:session_id/turns/:turn_id",
            get(api::sessions::get_session_turn),
        )
        .route(
            "/v1/agents/sessions/:session_id/memory",
            post(api::sessions::put_session_memory).get(api::sessions::search_session_memory),
        )
        .route(
            "/v1/agents/sessions/:session_id/memory/:key",
            get(api::sessions::get_session_memory),
        )
        .route(
            "/v1/agents/sessions/:session_id/memory/relations",
            post(api::sessions::create_session_memory_relation)
                .get(api::sessions::list_session_memory_relations)
                .delete(api::sessions::delete_session_memory_relations),
        )
        .route(
            "/v1/agents/sessions/:session_id/memory/relations/graph",
            get(api::sessions::graph_session_memory_relations),
        )
        .route(
            "/v1/agents/sessions/:session_id/subagents",
            get(api::sessions::list_subagents),
        )
        .route(
            "/v1/agents/sessions/:session_id/subagents/:subagent_id",
            get(api::sessions::get_subagent),
        )
        .route(
            "/v1/agents/sessions/:session_id/subagents/:subagent_id/items",
            get(api::sessions::list_subagent_items),
        )
        .route(
            "/v1/agents/sessions/:session_id/subagents/:subagent_id/turns",
            get(api::sessions::list_subagent_turns),
        )
        .route(
            "/v1/agents/sessions/:session_id/title",
            get(api::sessions::get_session_title),
        )
        // --- orchestration: agent teams + scheduled jobs ---
        .route(
            "/v1/agent-teams",
            post(api::orchestration::create_team).get(api::orchestration::list_teams),
        )
        .route(
            "/v1/agent-teams/:team_id",
            get(api::orchestration::get_team),
        )
        .route(
            "/v1/agent-teams/:team_id/tasks/:task_id/claim",
            post(api::orchestration::claim_task),
        )
        .route(
            "/v1/agent-teams/:team_id/tasks/:task_id/complete",
            post(api::orchestration::complete_task),
        )
        .route(
            "/v1/scheduled-jobs",
            post(api::orchestration::create_job).get(api::orchestration::list_jobs),
        )
        .route(
            "/v1/scheduled-jobs/:job_id",
            delete(api::orchestration::delete_job),
        )
        .route(
            "/v1/agents/sessions/:session_id/subagents/:subagent_id/turns/:turn_id",
            get(api::sessions::get_subagent_turn),
        )
        // --- recursive self-improvement (ADR-0026) ---
        .route("/v1/rsi/status", get(api::rsi::status))
        .route("/v1/rsi/sweep", post(api::rsi::sweep))
        .route("/v1/rsi/reports", get(api::rsi::list_reports))
        .route("/v1/rsi/reports/:report_id", get(api::rsi::get_report))
        .route("/v1/rsi/proposals", get(api::rsi::list_proposals))
        .route(
            "/v1/rsi/proposals/:proposal_id/promote",
            post(api::rsi::promote),
        )
        .route(
            "/v1/rsi/proposals/:proposal_id/discard",
            post(api::rsi::discard),
        )
        .route("/v1/rsi/playbooks/:key", get(api::rsi::current_playbook))
        .route(
            "/v1/rsi/playbooks/:key/versions",
            get(api::rsi::list_versions),
        )
        .route("/v1/rsi/playbooks/:key/adapt", post(api::rsi::adapt))
        // --- recognised but unimplemented (501) ---
        .route(
            "/v1/vaults",
            get(api::stubs::vaults).post(api::stubs::vaults),
        )
        .route("/v1/vaults/:vault_id", get(api::stubs::vaults))
        .route(
            "/v1/vaults/:vault_id/credentials",
            get(api::stubs::vault_credentials),
        )
        .route(
            "/v1/agents/environments",
            get(api::stubs::environments).post(api::stubs::environments),
        )
        .route(
            "/v1/agents/environments/:environment_id",
            get(api::stubs::environments),
        )
        .route(
            "/v1/agents/environments/:environment_id/files",
            get(api::stubs::environment_files).post(api::stubs::environment_files),
        )
        .route(
            "/v1/agents/environments/templates",
            get(api::stubs::environment_templates),
        )
        .route(
            "/v1/agents/sessions/:session_id/artifacts",
            get(api::stubs::session_artifacts),
        )
        // --- self-serve API keys (admin only) ---
        .route(
            "/v1/api-keys",
            post(api::keys::create_api_key).get(api::keys::list_api_keys),
        )
        .route("/v1/api-keys/:id", delete(api::keys::revoke_api_key))
        .route(
            "/v1/admin/dsh-sandboxes/reclaim",
            post(api::dsh_reclaim::reclaim),
        )
        .route(
            "/v1/admin/runtime-version",
            get(api::runtime_version::runtime_version),
        )
        // --- A2A JSON-RPC + replay (ADR-0028) ---
        // Registered here, before the auth layer, so every method inherits Bearer
        // auth; the agent cards are merged *after* it (like `/healthz`) because a
        // caller must be able to discover an agent before it holds a key.
        .merge(crate::a2a::protected_router())
        .with_state(state.clone())
        // Auth gate (Bearer / ApiKey); open when AGENT_CLOUD_API_KEY is unset.
        // `from_fn_with_state` threads `AppState` into the middleware closure.
        .layer(from_fn_with_state(state.clone(), require_auth))
        // Governance surface: egress policy revisions, audit list/export, usage,
        // credential metadata, checkpoints. It has its own state type, so it is
        // merged after the agent router is finalised and gets the same auth gate.
        .merge({
            let gov = crate::governance::GovernanceState::from_global(
                std::env::var("AGENT_EGRESS_ENFORCEMENT").unwrap_or_else(|_| "proxy".to_string()),
                flag_from(std::env::var("AGENT_COMPRESSION").ok(), true),
                flag_from(std::env::var("AGENT_METERING").ok(), true),
            );
            let gov = attach_credentials(gov, crate::governance::credentials_from_env());
            crate::governance::router(gov).layer(from_fn_with_state(state.clone(), require_auth))
        })
        // Internal surface for the network-enforcement proxy: token-authenticated
        // (not tenant-authenticated), and only mounted when enforcement=network.
        .merge(internal_routes(crate::internal_egress::state_from_env()))
        // Public A2A discovery: agent cards carry no secret, and an orchestrator
        // must be able to read one before it has a key.
        .merge(crate::a2a::public_router().with_state(state.clone()))
        // Liveness probe for container orchestration. Registered *after* the
        // auth layer on purpose: `layer` only wraps the routes added before it,
        // so `/healthz` answers 200 without credentials (see `healthz`).
        .route(HEALTH_PATH, get(healthz))
}

/// Unauthenticated liveness probe used by Docker/Compose health checks and
/// upstream load balancers.
///
/// Returns `200 ok` as soon as the process accepts HTTP. It deliberately does
/// **not** touch the database: a transient DB blip must not flap the container
/// (Postgres has its own healthcheck and `cloud` already waits for it via
/// `depends_on`).
pub async fn healthz() -> Response {
    (StatusCode::OK, "ok\n").into_response()
}

/// `Json` helper used by the API-key handlers (kept here so the response type
/// stays identical across handlers).
pub type JsonResponse<T> = Json<T>;

/// The HTTP surface: the OpenAI beta Agents resource plus self-serve API keys.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::api_tests::{harness, harness_with};
    use crate::auth::{ApiKeyScopes, PrincipalKind};
    use agent_core::session::SessionError;

    fn principal() -> Principal {
        Principal {
            id: "tenant".into(),
            kind: PrincipalKind::User,
            scopes: ApiKeyScopes::read_write(),
        }
    }

    #[test]
    fn tool_wiring_failures_keep_the_config_classification() {
        let err = config_error("http client: tls backend");
        assert!(
            matches!(&err, AppError::Core(CoreError::Config(m)) if m == "http client: tls backend"),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn a_configured_hub_registers_its_tools_on_the_agent() {
        let mut state = harness().state;
        let (base, server) = crate::hub_mcp::test_support::spawn(false).await;
        state.a2a.hub_mcp = Some(Arc::new(crate::hub_mcp::HubMcp::new(
            crate::hub_mcp::HubMcpConfig {
                base_url: base,
                resources: vec!["agentmem".into()],
                timeout_ms: 2000,
                ..Default::default()
            },
        )));
        let agent = build_agent_inner_with(
            &state,
            agent_config("agent", "", "session-hub"),
            &principal(),
            false,
            RunSeams {
                mcp_resources: vec!["agentmem".into()],
                ..Default::default()
            },
        )
        .await
        .expect("a configured hub must not fail the agent build");
        assert!(
            agent
                .tools()
                .iter()
                .any(|t| t.name == "hub__agentmem__graph_stats"),
            "hub-discovered tools must be offered by the built agent"
        );
        server.abort();
    }

    #[cfg(feature = "web")]
    #[test]
    fn the_web_family_is_offered_only_when_egress_can_serve_it() {
        use agent_core::seams::{EgressMode, EgressPolicy, HostPattern};

        let host = || HostPattern::parse("example.com").unwrap();
        assert!(
            !web_family_is_servable(&EgressPolicy::deny_all()),
            "deny-all cannot serve a fetch"
        );
        assert!(
            !web_family_is_servable(&EgressPolicy::new(
                1,
                EgressMode::Allowlist,
                Vec::new(),
                Vec::new()
            )),
            "an empty allowlist reaches nothing"
        );
        assert!(
            web_family_is_servable(&EgressPolicy::new(
                1,
                EgressMode::Allowlist,
                vec![host()],
                Vec::new()
            )),
            "one public allowlisted host is enough"
        );
        for internal in ["localhost", "127.0.0.1", "10.0.0.5", "*.localhost"] {
            assert!(
                !web_family_is_servable(&EgressPolicy::new(
                    1,
                    EgressMode::Allowlist,
                    vec![HostPattern::parse(internal).unwrap()],
                    Vec::new()
                )),
                "an allowlist of only `{internal}` cannot serve any fetch"
            );
        }
        assert!(
            web_family_is_servable(&EgressPolicy::new(
                1,
                EgressMode::Allowlist,
                vec![HostPattern::parse("*.example.com").unwrap()],
                Vec::new()
            )),
            "a wildcard over public names is servable"
        );
        assert!(
            web_family_is_servable(&EgressPolicy::new(
                1,
                EgressMode::Allowlist,
                vec![HostPattern::parse("localhost").unwrap(), host()],
                Vec::new()
            )),
            "one public host is enough even when an internal one is listed"
        );
        assert!(
            web_family_is_servable(&EgressPolicy::new(
                1,
                EgressMode::Denylist,
                Vec::new(),
                Vec::new()
            )),
            "denylist reaches every host it does not name"
        );
    }

    struct FailingTitles {
        fail_get: bool,
        fail_put: bool,
    }

    #[async_trait]
    impl TitleStore for FailingTitles {
        async fn put_title(&self, _p: &Principal, _row: &TitleRow) -> Result<(), AppError> {
            if self.fail_put {
                return Err(AppError::Core(CoreError::Config("put failed".into())));
            }
            Ok(())
        }
        async fn get_title(
            &self,
            _p: &Principal,
            _session: &str,
        ) -> Result<Option<TitleRow>, AppError> {
            if self.fail_get {
                return Err(AppError::Core(CoreError::Config("get failed".into())));
            }
            Ok(None)
        }
    }

    #[tokio::test]
    async fn a_governance_failure_refuses_to_build_an_agent() {
        let state = harness().state;
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::app::agent_config("agent", "", "session-gov");
        cfg.credentials_dir = dir.path().join("creds").to_string_lossy().to_string();
        // A credential store without a master key must fail the build, not fall
        // back to an ungoverned agent.
        cfg.credential_master_key_env = "GOV_TEST_ABSENT_MASTER_KEY".into();
        std::env::remove_var("GOV_TEST_ABSENT_MASTER_KEY");
        let err = crate::app::build_agent_inner(&state, cfg, &principal(), false)
            .await
            .err()
            .expect("governance must fail closed");
        let debug = format!("{err:?}");
        assert!(debug.contains("BadRequest"), "{debug}");
        assert!(debug.contains("governance"), "{debug}");
    }

    #[test]
    fn agent_tools_include_the_shell_and_browser_families() {
        let tools = agent_tools();
        assert!(tools.iter().any(|t| t.name == "shell"));
        assert!(tools.iter().any(|t| t.name.starts_with("browser_")));
    }

    #[test]
    fn egress_defaults_trim_and_default_to_proxy() {
        assert_eq!(
            egress_defaults(None, None, None, None),
            ("proxy".into(), String::new(), String::new(), false)
        );
        assert_eq!(
            egress_defaults(
                Some(" network ".into()),
                Some(" aria-egress ".into()),
                Some(" http://aria-egress-proxy:8080 ".into()),
                Some("TRUE".into()),
            ),
            (
                "network".into(),
                "aria-egress".into(),
                "http://aria-egress-proxy:8080".into(),
                true
            )
        );
        // Blank values mean "unset" — never an empty network name.
        let blank = egress_defaults(
            Some("  ".into()),
            Some("".into()),
            Some("   ".into()),
            Some("0".into()),
        );
        assert_eq!(blank, ("proxy".into(), String::new(), String::new(), false));
    }

    #[test]
    fn permission_preset_is_absent_unless_configured() {
        assert_eq!(deployment_preset_from(None, "dsh", None).unwrap(), None);
        // Blank is "unset", not an empty preset.
        assert_eq!(
            deployment_preset_from(Some("  ".into()), "dsh", Some("".into())).unwrap(),
            None
        );
    }

    #[test]
    fn permission_preset_normalises_every_accepted_spelling() {
        for (raw, expected) in [
            ("read-only", "read_only"),
            (" READ_ONLY ", "read_only"),
            ("workspace-write", "workspace_write"),
            ("write", "workspace_write"),
            ("DANGER-FULL-ACCESS", "danger_full_access"),
            ("full_access", "danger_full_access"),
        ] {
            assert_eq!(
                deployment_preset_from(Some(raw.into()), "native", None).unwrap(),
                Some(expected.to_string()),
                "raw = {raw:?}"
            );
        }
    }

    #[test]
    fn explicit_preset_beats_the_dsh_alias() {
        assert_eq!(
            deployment_preset_from(
                Some("danger_full_access".into()),
                "dsh",
                Some("read-only".into())
            )
            .unwrap(),
            Some("danger_full_access".to_string())
        );
        // The alias is dsh-scoped: a native run keeps `AgentConfig`'s default
        // rather than inheriting a `DSH_`-prefixed variable.
        assert_eq!(
            deployment_preset_from(None, "native", Some("danger-full-access".into())).unwrap(),
            None
        );
        assert_eq!(
            deployment_preset_from(None, "dsh", Some("danger-full-access".into())).unwrap(),
            Some("danger_full_access".to_string())
        );
    }

    #[test]
    fn an_unknown_permission_preset_is_an_error_naming_the_choices() {
        let err = deployment_preset_from(Some("root".into()), "dsh", None).unwrap_err();
        assert!(err.contains("`root`"), "{err}");
        for expected in ["read_only", "workspace_write", "danger_full_access"] {
            assert!(err.contains(expected), "{err} misses {expected}");
        }
        // An invalid explicit value is an error even when the alias is valid: it
        // must not be silently replaced by the fallback spelling.
        assert!(
            deployment_preset_from(Some("wat".into()), "dsh", Some("read_only".into())).is_err()
        );
    }

    /// Records the spec the backend was asked to spawn.
    #[derive(Default)]
    struct CaptureSandbox {
        last: std::sync::Mutex<Option<agent_sandbox::ExecSpec>>,
    }

    #[async_trait]
    impl Sandbox for CaptureSandbox {
        async fn spawn(
            &self,
            spec: &agent_sandbox::ExecSpec,
        ) -> Result<agent_sandbox::SandboxHandle, agent_sandbox::SandboxError> {
            *self.last.lock().unwrap() = Some(spec.clone());
            Ok(agent_sandbox::SandboxHandle { id: "sbx".into() })
        }
        async fn exec(
            &self,
            _handle: &agent_sandbox::SandboxHandle,
            _cmd: &[String],
        ) -> Result<agent_sandbox::ExecOutput, agent_sandbox::SandboxError> {
            Err(agent_sandbox::SandboxError::Exec("not used".into()))
        }
        async fn destroy(
            &self,
            _handle: agent_sandbox::SandboxHandle,
        ) -> Result<(), agent_sandbox::SandboxError> {
            Ok(())
        }
    }

    #[test]
    fn deployment_flags_default_on_and_off_means_off() {
        assert!(flag_from(None, true));
        assert!(!flag_from(None, false));
        assert!(flag_from(Some("on".into()), false));
        assert!(!flag_from(Some(" off ".into()), true));
        assert!(!flag_from(Some("OFF".into()), true));
    }

    #[tokio::test]
    async fn credentials_and_internal_routes_are_wired_only_when_present() {
        let gov = attach_credentials(
            crate::governance::GovernanceState::new(Arc::new(
                crate::governance::MemoryGovernanceStore::new(),
            )),
            None,
        );
        assert!(gov.credentials.is_none());

        let internal = crate::internal_egress::InternalEgressState {
            token: "t".into(),
            store: crate::governance::global_store(),
            bootstrap: agent_core::seams::EgressPolicy::deny_all(),
            credentials: None,
            peers: Arc::new(crate::internal_egress::DockerPeerLookup::new(
                Arc::new(agent_sandbox::DockerSandbox::new()),
                "aria-egress",
            )),
        };
        let gov = attach_credentials(
            crate::governance::GovernanceState::new(Arc::new(
                crate::governance::MemoryGovernanceStore::new(),
            )),
            Some(Arc::new(agent_core::seams::NoCredentials)),
        );
        assert!(gov.credentials.is_some());
        // Both arms of the internal-router switch build a router.
        let _ = internal_routes(None);
        let _ = internal_routes(Some(internal));
    }

    #[tokio::test]
    async fn an_invalid_governance_block_fails_the_build() {
        let h = harness();
        let mut cfg = agent_config("a", "", "s");
        cfg.egress_enforcement = "trust".into();
        match crate::app::build_agent_with_config(&h.state, cfg, &principal()).await {
            Err(err) => assert!(matches!(err, AppError::Core(_)), "{err:?}"),
            Ok(_) => panic!("an invalid governance block must fail the build"),
        }
    }

    #[tokio::test]
    async fn network_enforcement_wraps_every_backend_under_a_real_config() {
        let h = harness();
        let mut cfg = agent_config("a", "", "s");
        cfg.egress_enforcement = "network".into();
        cfg.egress_network = "aria-egress".into();
        cfg.egress_proxy_url = "http://aria-egress-proxy:8080".into();
        assert!(
            crate::app::build_agent_with_config(&h.state, cfg.clone(), &principal())
                .await
                .is_ok()
        );

        // The browser family wraps its own inner Docker backend, not just the
        // shell fallback — and it is built that way for every provider.
        cfg.sandbox_provider = "browser".into();
        assert!(
            crate::app::build_agent_with_config(&h.state, cfg, &principal())
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn governed_backends_get_the_network_labels_and_proxy_env() {
        let capture = Arc::new(CaptureSandbox::default());
        let spec = agent_sandbox::ExecSpec::command(vec!["true".into()]);
        let labels = vec![("aria.tenant_id".to_string(), "tenant".to_string())];
        let env = vec![(
            "HTTP_PROXY".to_string(),
            "http://aria-egress-proxy:8080".to_string(),
        )];

        let wrapped = governed(
            capture.clone(),
            &Some("aria-egress".to_string()),
            &labels,
            &env,
        );
        wrapped.spawn(&spec).await.unwrap();
        let seen = capture.last.lock().unwrap().clone().unwrap();
        assert_eq!(seen.network.as_deref(), Some("aria-egress"));
        assert_eq!(seen.labels, labels);
        assert_eq!(seen.env, env);

        // Proxy mode passes the backend through untouched.
        let plain = governed(capture.clone(), &None, &labels, &env);
        plain.spawn(&spec).await.unwrap();
        let seen = capture.last.lock().unwrap().clone().unwrap();
        assert!(seen.network.is_none());
        assert!(seen.labels.is_empty());
        assert!(seen.env.is_empty());

        let handle = agent_sandbox::SandboxHandle { id: "sbx".into() };
        assert!(matches!(
            plain.exec(&handle, &["true".to_string()]).await,
            Err(agent_sandbox::SandboxError::Exec(_))
        ));
        plain.destroy(handle).await.unwrap();
    }

    #[tokio::test]
    async fn subagent_factory_reports_build_and_run_failures() {
        let h = harness();
        let bad_build = CloudSubagentsFactory {
            state: h.state.clone(),
            principal: principal(),
            base: AgentConfig {
                sandbox_provider: "bogus".into(),
                ..AgentConfig::default()
            },
        };
        let err = bad_build
            .run(
                &SubagentRequest {
                    parent_session: "parent".into(),
                    task: "hi".into(),
                    agent_name: None,
                    max_steps: 0,
                },
                "child",
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("child agent"), "{err}");

        let h = harness_with(|| Box::new(crate::api_tests::FailingModel));
        let bad_run = CloudSubagentsFactory {
            state: h.state.clone(),
            principal: principal(),
            base: agent_config("parent", "", "parent"),
        };
        let err = bad_run
            .run(
                &SubagentRequest {
                    parent_session: "parent".into(),
                    task: "hi".into(),
                    agent_name: None,
                    max_steps: 0,
                },
                "child",
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("child run"), "{err}");
    }

    #[tokio::test]
    async fn title_projection_surfaces_store_failures_and_is_write_only() {
        use agent_core::session::SessionPersistence;

        let record = |source: &str| SessionRecord {
            seq: 1,
            at_ms: 0,
            event: SessionEvent::TitleSet {
                title: "t".into(),
                source: source.into(),
            },
        };
        let projection = |fail_get: bool, fail_put: bool| TitleProjection {
            store: Arc::new(FailingTitles { fail_get, fail_put }),
            principal: principal(),
        };
        let err = projection(true, false)
            .append("s", &[record(SOURCE_FIRST_PROMPT)])
            .await
            .unwrap_err();
        assert!(matches!(err, SessionError::Io(_)), "{err:?}");
        let err = projection(false, true)
            .append("s", &[record("provider")])
            .await
            .unwrap_err();
        assert!(matches!(err, SessionError::Io(_)), "{err:?}");
        let err = projection(false, false).read("s", 0).await.unwrap_err();
        assert!(matches!(err, SessionError::Io(_)), "{err:?}");
    }
}

#[cfg(test)]
mod harness_tests {
    use super::harness_from_value;

    #[test]
    fn blank_values_mean_unset() {
        assert_eq!(harness_from_value(None), "native");
        assert_eq!(harness_from_value(Some("   ".into())), "native");
        assert_eq!(harness_from_value(Some(" dsh ".into())), "dsh");
        assert_eq!(harness_from_value(Some("native".into())), "native");
    }
}
