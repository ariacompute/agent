//! dsh runtime lifecycle: spawn, handshake, prompt, and per-session pooling.
//!
//! Why a pool: `initialize` has a 30 s handshake bound in dsh's own SDK, so a
//! cold start per turn is not viable. One runtime is reused per **session**, and
//! the session itself lives in `DSH_HOME`, so an evicted runtime is resumed by
//! the next `session/prompt` instead of losing context.
//!
//! Isolation (AGENTS rule 7): the harness home and workspace are derived from
//! the session id under a caller-provided root. Nothing is shared mutably across
//! sessions and `~/.dsh` is never discovered implicitly (dsh requires an explicit
//! `DSH_HOME`, and so do we).

use async_trait::async_trait;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, Mutex};

use agent_core::CoreError;

use crate::plugins::{seed_host_home, PluginSeed};
use crate::rpc::{
    RpcClient, ServerRequestHandler, UnsupportedRequests, DEFAULT_NOTIFICATION_CAPACITY,
    METHOD_INITIALIZE, METHOD_SESSION_PROMPT,
};
use crate::sandbox::DshSandbox;
use crate::transport::{RpcTransport, StdioTransport, DEFAULT_MAX_FRAME_BYTES};

/// dsh `sdk` profile flag (`dsh --profile sdk` owns the JSON-RPC server).
pub const SDK_PROFILE: &str = "sdk";
/// Provider route shipped with `@deepseek-ai/dsh` 0.4.1-alpha.2.
pub const DEFAULT_DSH_PROVIDER: &str = "deepseek-official";
/// Permission presets the `sdk` profile accepts.
pub const PERMISSION_MODES: [&str; 3] = ["read-only", "workspace-write", "danger-full-access"];

fn provider_from_env(value: Option<String>) -> String {
    value
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_DSH_PROVIDER.to_string())
}

/// `DSH_CA_CERT`, with blank values treated as "not configured".
fn ca_cert_from_env() -> Option<PathBuf> {
    ca_cert_from_var(std::env::var("DSH_CA_CERT").ok())
}

/// Normalise the variable's value without touching the process environment, so
/// the trimming/blank rules are testable in isolation.
fn ca_cert_from_var(value: Option<String>) -> Option<PathBuf> {
    value
        .map(|raw| PathBuf::from(raw.trim()))
        .filter(|path| !path.as_os_str().is_empty())
}

pub(crate) fn dsh_base_url(base_url: &str) -> String {
    let base = base_url.trim().trim_end_matches('/');
    if base.is_empty() {
        return String::new();
    }
    // Gateways expose Anthropic Messages either under a dedicated
    // `/anthropic/v1` namespace or directly at the shared `/v1` API base
    // (`/v1/messages`). Keep whichever base the operator configured instead of
    // turning an explicit `/v1` into `/anthropic/v1`.
    if base.ends_with("/v1") {
        return base.to_string();
    }
    format!("{base}/anthropic/v1")
}

/// `session/prompt` payload.
///
/// The preset is **not** sent here: dsh 0.2.x composes the session's own mode
/// (`workspace-write`) and ignores `permissionMode` on both `initialize` and
/// `session/prompt` (`session/resume` needs an existing session). What a
/// deployment allows is therefore enforced at the approval gate — dsh asks
/// before escalating a mutating call, and the installed broker answers
/// (ADR-0029).
fn prompt_params(session: &str, input: &str) -> Value {
    json!({
        "sessionId": session,
        "contentBlocks": [{"type": "text", "text": input}],
    })
}

/// `initialize` handshake payload.
///
/// camelCase throughout. dsh's SDK sends `approvalRequests` (the snake_case
/// spelling is silently ignored) and only adds `capabilities.userQuestions`
/// when the host can actually answer a question. Without the capability the
/// runtime keeps its own answerers and reports a question as "no
/// user-questions answerer accepted the request" without ever sending
/// `user-question/ask` — advertising it unconditionally made headless runs
/// wait for an answer nobody could give (v19 F8).
fn initialize_params(cfg: &DshConfig, handler: &dyn ServerRequestHandler) -> Value {
    let mut params = json!({
        "cwd": cfg.cwd.to_string_lossy(),
        "provider": cfg.provider,
        "model": cfg.model,
        "approvalRequests": true,
    });
    if handler.supports_user_questions() {
        params["capabilities"] = json!({"userQuestions": true});
    }
    params
}

/// Live resolver for the agenthub MCP bridge credential. `Debug` is redacted
/// and `DshConfig`'s own `Debug` redacts credential-bearing `extra_env` entries,
/// so neither the resolver nor a resolved key can reach a log.
#[derive(Clone)]
pub struct HubMcpApiKeyProvider(Arc<dyn Fn() -> Option<String> + Send + Sync>);

impl HubMcpApiKeyProvider {
    pub fn new(provider: impl Fn() -> Option<String> + Send + Sync + 'static) -> Self {
        Self(Arc::new(provider))
    }

    pub fn resolve(&self) -> Option<String> {
        (self.0)()
    }
}

impl std::fmt::Debug for HubMcpApiKeyProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HubMcpApiKeyProvider(..)")
    }
}

/// Whether an environment entry carries a credential that must never appear in
/// `DshConfig`'s `Debug` output.
fn is_secret_env_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    upper == "AGENTHUB_MCP_API_KEY"
        || ["API_KEY", "SECRET", "TOKEN", "PASSWORD"]
            .iter()
            .any(|part| upper.contains(part))
}

/// Everything needed to start one harness runtime.
#[derive(Clone)]
pub struct DshConfig {
    /// Executable (defaults to `DSH_BIN`, else `dsh` on `PATH`).
    pub bin: String,
    /// Harness home — **must** be per-session; never `~/.dsh`.
    pub home: PathBuf,
    /// Agent workspace (the child's cwd).
    pub cwd: PathBuf,
    /// Provider route inside dsh (defaults to [`DEFAULT_DSH_PROVIDER`]).
    pub provider: String,
    /// Model id inside that provider.
    pub model: String,
    /// dsh permission preset the deployment asked for.
    ///
    /// Validated against [`PERMISSION_MODES`], but dsh 0.2.x does not let the
    /// client set a session's mode (`initialize` and `session/prompt` ignore it,
    /// `session/resume` needs an existing session), so what a deployment allows
    /// is enforced at the approval gate — see [`crate::approval`] and ADR-0029.
    pub permission_mode: String,
    /// Handshake bound (dsh's own default is 30 s).
    pub init_timeout: Duration,
    /// Per-request bound.
    pub request_timeout: Duration,
    /// Maximum accepted frame size.
    pub max_frame_bytes: usize,
    /// Extra environment entries (allow-listed; the child never inherits).
    pub extra_env: Vec<(String, String)>,
    /// Shared skill catalog to mirror into the workspace. `None` resolves
    /// [`agent_core::seams::shared_skill_catalog`] (the same directory the
    /// `skills` tool family and RSI's sink use); tests and non-standard
    /// deployments pin it explicitly.
    pub skills: Option<PathBuf>,
    /// MCP resource ids exposed to dsh through the agenthub bridge. Empty means
    /// discover every MCP resource agenthub exposes to the configured key.
    pub hub_mcp_resources: Vec<String>,
    /// Whether the agenthub bridge is active. Set by `with_hub_mcp_resources`;
    /// an empty list with this flag on still discovers resources at runtime.
    pub hub_mcp_enabled: bool,
    /// Optional per-session resolver for `AGENTHUB_MCP_API_KEY`. Called by
    /// `for_session_like` so a key provisioned or rotated after startup
    /// reaches newly connected dsh runtimes without recreating the pool.
    pub hub_mcp_api_key_provider: Option<HubMcpApiKeyProvider>,
    /// PEM bundle trusted by the harness (intranet / private-CA gateways).
    ///
    /// Host mode forwards it as `NODE_EXTRA_CA_CERTS`; sandbox mode uploads the
    /// same bytes into the session volume and points the container at
    /// `<DSH_SANDBOX_ROOT>/ca.pem`. The thinking-filter proxy loads this file
    /// too, so one knob covers both halves of the model path.
    pub ca_cert: Option<PathBuf>,
    /// Deployment-owned root the per-session directories are derived from.
    ///
    /// Kept explicitly so `acquire` can re-derive a session's `home`/`cwd`
    /// without nesting `.aria/dsh` a second time.
    pub session_root: PathBuf,
    /// Session this config belongs to (drives the volume/bind name).
    pub session: String,
    /// Run the harness in a sandbox container instead of on the host.
    pub sandbox: Option<DshSandbox>,
    /// Deployment-wide golden profile seed carrying external dsh plugins.
    ///
    /// Host mode unpacks it into `home` once; sandbox mode uploads its tar into
    /// the session volume before starting the harness (ADR-0030).
    pub plugin_seed: Option<PluginSeed>,
}

impl std::fmt::Debug for DshConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let extra_env: Vec<(&str, &str)> = self
            .extra_env
            .iter()
            .map(|(name, value)| {
                (
                    name.as_str(),
                    if is_secret_env_name(name) {
                        "[redacted]"
                    } else {
                        value.as_str()
                    },
                )
            })
            .collect();
        f.debug_struct("DshConfig")
            .field("bin", &self.bin)
            .field("home", &self.home)
            .field("cwd", &self.cwd)
            .field("provider", &self.provider)
            .field("model", &self.model)
            .field("permission_mode", &self.permission_mode)
            .field("init_timeout", &self.init_timeout)
            .field("request_timeout", &self.request_timeout)
            .field("max_frame_bytes", &self.max_frame_bytes)
            .field("extra_env", &extra_env)
            .field("skills", &self.skills)
            .field("hub_mcp_resources", &self.hub_mcp_resources)
            .field("hub_mcp_enabled", &self.hub_mcp_enabled)
            .field("hub_mcp_api_key_provider", &self.hub_mcp_api_key_provider)
            .field("ca_cert", &self.ca_cert)
            .field("session_root", &self.session_root)
            .field("session", &self.session)
            .field("sandbox", &self.sandbox)
            .finish()
    }
}

impl DshConfig {
    /// Build a config for one session under `root`.
    ///
    /// `root` is a deployment-owned directory (the sandbox workspace); the
    /// per-session subdirectory is derived deterministically so a resumed
    /// session finds its own home again.
    pub fn for_session(root: &Path, session: &str, model: &str) -> Self {
        let base = Self {
            bin: std::env::var("DSH_BIN").unwrap_or_else(|_| "dsh".to_string()),
            home: PathBuf::new(),
            cwd: PathBuf::new(),
            provider: provider_from_env(std::env::var("DSH_PROVIDER").ok()),
            model: model.to_string(),
            permission_mode: std::env::var("DSH_PERMISSION_MODE")
                .unwrap_or_else(|_| "workspace-write".to_string()),
            init_timeout: Duration::from_secs(30),
            request_timeout: Duration::from_secs(120),
            max_frame_bytes: DEFAULT_MAX_FRAME_BYTES,
            extra_env: Vec::new(),
            skills: None,
            hub_mcp_resources: Vec::new(),
            hub_mcp_enabled: false,
            hub_mcp_api_key_provider: None,
            ca_cert: ca_cert_from_env(),
            session_root: root.to_path_buf(),
            session: session.to_string(),
            sandbox: None,
            plugin_seed: None,
        };
        base.for_session_like(session)
    }

    /// Clone this config for `session`, re-deriving only the paths.
    ///
    /// Every other setting (provider, timeouts, sandbox wiring, skill catalog) is
    /// inherited: the pool used to rebuild the config from scratch, which dropped
    /// the mounted catalog and doubled the `.aria/dsh` prefix.
    pub fn for_session_like(&self, session: &str) -> Self {
        let mut cfg = self.clone();
        cfg.session = session.to_string();
        match &cfg.sandbox {
            // Inside a container both paths live on the session volume, so they
            // are the same for every session (the volume carries identity).
            Some(sandbox) => {
                let (home, cwd) = sandbox.paths();
                cfg.home = PathBuf::from(home);
                cfg.cwd = PathBuf::from(cwd);
            }
            None => {
                let leaf = session_dir_name(session);
                cfg.home = cfg.session_root.join(".aria/dsh").join(&leaf);
                cfg.cwd = cfg.session_root.join(".aria/dsh-workspaces").join(leaf);
            }
        }
        if let Some(provider) = &cfg.hub_mcp_api_key_provider {
            let key = provider.resolve();
            cfg.extra_env
                .retain(|(name, _)| name != "AGENTHUB_MCP_API_KEY");
            if let Some(key) = key {
                cfg.extra_env
                    .push(("AGENTHUB_MCP_API_KEY".to_string(), key));
            }
        }
        cfg
    }

    /// Run this session in a sandbox container.
    ///
    /// Also re-derives `home`/`cwd` to the container's volume paths: leaving the
    /// host paths behind would point the harness at a directory it cannot see.
    pub fn with_sandbox(mut self, sandbox: DshSandbox) -> Self {
        let (home, cwd) = sandbox.paths();
        self.home = PathBuf::from(home);
        self.cwd = PathBuf::from(cwd);
        self.sandbox = Some(sandbox);
        self
    }

    /// Override the executable (tests / non-standard installs).
    pub fn with_bin(mut self, bin: impl Into<String>) -> Self {
        self.bin = bin.into();
        self
    }

    /// Append an environment entry passed to the child.
    pub fn with_env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.extra_env.push((key.into(), value.into()));
        self
    }

    /// Bind agenthub MCP resources into this dsh session through the bridge.
    /// An empty list discovers every MCP resource agenthub exposes to the key.
    pub fn with_hub_mcp_resources(mut self, resources: Vec<String>) -> Self {
        self.hub_mcp_resources = resources;
        self.hub_mcp_enabled = true;
        self
    }

    /// Resolve `AGENTHUB_MCP_API_KEY` for each session from a live source.
    pub fn with_hub_mcp_api_key_provider(
        mut self,
        provider: impl Fn() -> Option<String> + Send + Sync + 'static,
    ) -> Self {
        self.hub_mcp_api_key_provider = Some(HubMcpApiKeyProvider::new(provider));
        self
    }

    /// Bridge the deployment's unified `GATEWAY_*` config into the names the
    /// external dsh binary reads in its allow-listed child environment.
    ///
    /// The shared `GATEWAY_BASE_URL` is the gateway root; dsh needs the
    /// Anthropic Messages API base (the configured `/v1` base when present,
    /// otherwise `/anthropic/v1`) while the native loop uses the OpenAI one.
    pub fn with_gateway_env(mut self, base_url: &str, api_key: &str) -> Self {
        let base_url = dsh_base_url(base_url);
        if !base_url.is_empty() {
            self = self.with_env("DEEPSEEK_BASE_URL", &base_url);
        }
        if !api_key.is_empty() {
            self = self.with_env("DEEPSEEK_API_KEY", api_key);
        }
        self
    }

    /// Replace the permission preset.
    pub fn with_permission_mode(mut self, mode: impl Into<String>) -> Self {
        self.permission_mode = mode.into();
        self
    }

    /// Trust an additional PEM bundle (intranet / private-CA gateways).
    pub fn with_ca_cert(mut self, path: impl Into<PathBuf>) -> Self {
        self.ca_cert = Some(path.into());
        self
    }

    /// Attach the deployment's pre-installed external plugin profile seed.
    pub fn with_plugin_seed(mut self, seed: PluginSeed) -> Self {
        self.plugin_seed = Some(seed);
        self
    }

    /// Fail closed on anything dsh would reject only after a 30 s handshake.
    pub fn validate(&self) -> Result<(), CoreError> {
        if !PERMISSION_MODES.contains(&self.permission_mode.as_str()) {
            return Err(CoreError::Config(format!(
                "unknown dsh permission mode: {} (expected {})",
                self.permission_mode,
                PERMISSION_MODES.join("|")
            )));
        }
        if self.home.as_os_str().is_empty() {
            return Err(CoreError::Config(
                "dsh home is empty: set DSH_HOME or pass a session root".into(),
            ));
        }
        if self.model.trim().is_empty() {
            return Err(CoreError::Config("dsh model is empty".into()));
        }
        if let Some(ca) = &self.ca_cert {
            // `is_file()` accepted an empty, DER or otherwise unparsable bundle;
            // the PEM check lives here so it runs in both filter modes.
            crate::thinking_proxy::validate_ca_bundle(ca)?;
        }
        if let Some(seed) = &self.plugin_seed {
            if seed.tar.is_empty() {
                return Err(CoreError::Config(format!(
                    "dsh plugin seed `{}` is empty",
                    seed.dir.display()
                )));
            }
        }
        if let Some(sandbox) = &self.sandbox {
            if sandbox.image.trim().is_empty() {
                return Err(CoreError::Config(
                    "dsh sandbox image is empty (set DSH_SANDBOX_IMAGE)".into(),
                ));
            }
            if sandbox.bin.trim().is_empty() {
                return Err(CoreError::Config(
                    "dsh sandbox executable is empty (set DSH_SANDBOX_BIN)".into(),
                ));
            }
            if !sandbox.root.starts_with('/') {
                return Err(CoreError::Config(format!(
                    "dsh sandbox root must be absolute, got `{}`",
                    sandbox.root
                )));
            }
        }
        Ok(())
    }

    /// Pin the shared skill catalog instead of resolving it from the process
    /// environment (tests, non-standard installs).
    pub fn with_skills_catalog(mut self, catalog: impl Into<PathBuf>) -> Self {
        self.skills = Some(catalog.into());
        self
    }

    /// The shared skill catalog this session should see.
    ///
    /// One catalog for every consumer: `FilesystemSkills` reads it, RSI's sink
    /// writes it, and [`link_skill_catalog`] mirrors it into the workspace at
    /// `<cwd>/.dsh/skills` where dsh looks. Resolution lives in
    /// [`agent_core::seams::shared_skill_catalog`] so the three cannot drift
    /// apart (ADR-0026).
    pub fn skill_catalog(&self) -> PathBuf {
        self.skills
            .clone()
            .unwrap_or_else(agent_core::seams::shared_skill_catalog)
    }

    /// The child environment: an allow-list, never the whole process env.
    ///
    /// Only `DSH_HOME`, `PATH` (so a bare `dsh` resolves) and the explicit
    /// [`DshConfig::with_env`] entries are forwarded. Provider credentials are
    /// **not** inherited implicitly: the deployment decides what the harness may
    /// see, which is also what keeps unrelated secrets out of it.
    fn child_env(&self) -> Vec<(String, String)> {
        // Defaults first, explicit entries last: a deployment that sets `PATH`
        // or `DSH_HOME` through `with_env` always wins.
        let mut env = vec![
            (
                "DSH_HOME".to_string(),
                self.home.to_string_lossy().to_string(),
            ),
            // Always set `PATH` (possibly empty) so a bare `dsh` resolves exactly
            // as the deployment intends and never inherits an unrelated path.
            (
                "PATH".to_string(),
                std::env::var("PATH").unwrap_or_default(),
            ),
        ];
        // A host-mode harness reads the operator's PEM directly. Sandboxed runs
        // use the uploaded copy, so the host path must not leak into a container.
        if self.sandbox.is_none() {
            if let Some(ca) = &self.ca_cert {
                env.push((
                    "NODE_EXTRA_CA_CERTS".to_string(),
                    ca.to_string_lossy().to_string(),
                ));
            }
        }
        env.extend(self.extra_env.iter().cloned());
        env
    }

    /// The **container** environment: the image's `PATH`, never the host's.
    pub(crate) fn container_env(&self) -> Vec<(String, String)> {
        // Derived from the sandbox mount when present so a caller that forgot to
        // re-derive `home` cannot hand dsh a host path.
        let home = match &self.sandbox {
            Some(sandbox) => PathBuf::from(sandbox.paths().0),
            None => self.home.clone(),
        };
        let mut env = vec![
            ("DSH_HOME".to_string(), home.to_string_lossy().to_string()),
            (
                "PATH".to_string(),
                crate::sandbox::CONTAINER_PATH.to_string(),
            ),
        ];
        // `prepare()` uploads the operator's PEM to this exact path before the
        // harness starts; the value is a container path, never the host's.
        if let Some(sandbox) = &self.sandbox {
            if self.ca_cert.is_some() {
                env.push((
                    "NODE_EXTRA_CA_CERTS".to_string(),
                    crate::sandbox::container_path(&sandbox.root, "ca.pem"),
                ));
            }
        }
        env.extend(self.extra_env.iter().cloned());
        env
    }
}

/// Mirror the shared skill catalog into a session workspace.
///
/// Best effort by design: a session must still start when the catalog cannot be
/// linked, because a missing skill degrades capability rather than invalidating a
/// turn. dsh 0.3 discovers project skills from `<cwd>/.dsh/skills` (and
/// `<cwd>/.agents/skills`), so mirroring the shared catalog there is the whole
/// integration — aria's own tool family reads the catalog directly and needs no
/// link.
fn link_skill_catalog(cfg: &DshConfig) {
    let catalog = cfg.skill_catalog();
    if !catalog.is_dir() {
        // Nothing distilled yet: an empty directory would only make
        // `skill_list` look configured when it is not.
        return;
    }
    let parent = cfg.cwd.join(".dsh");
    let link = parent.join("skills");
    if std::fs::symlink_metadata(&link).is_ok() {
        return;
    }
    if let Err(e) = prepare_link(&catalog, &parent, &link) {
        tracing::warn!(catalog = %catalog.display(), error = %e, "cannot share the skill catalog with dsh");
    }
}

/// Create the parent directory and then the link itself.
fn prepare_link(catalog: &Path, parent: &Path, link: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(parent)?;
    link_dir(catalog, link)
}

#[cfg(unix)]
fn link_dir(catalog: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(catalog, link)
}

#[cfg(not(unix))]
fn link_dir(catalog: &Path, link: &Path) -> std::io::Result<()> {
    copy_tree(catalog, link)
}

#[cfg(not(unix))]
fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

/// A live harness runtime the loop can prompt.
#[async_trait]
pub trait HarnessRuntime: Send + Sync {
    /// Queue `input` into `session` and return the notification stream.
    async fn prompt(&self, session: &str, input: &str) -> Result<mpsc::Receiver<Value>, CoreError>;
    /// Make files visible in this runtime's workspace before a prompt.
    ///
    /// The default is a no-op for runtimes that own no workspace; `DshRuntime`
    /// writes them to the host directory or uploads them into the container.
    async fn stage_files(
        &self,
        _files: &[agent_core::seams::WorkspaceFile],
    ) -> Result<(), CoreError> {
        Ok(())
    }
    /// Terminate the runtime.
    async fn shutdown(&self) -> Result<(), CoreError>;
}

/// One `dsh --profile sdk` child process.
pub struct DshRuntime {
    client: RpcClient,
    cfg: DshConfig,
}

impl DshRuntime {
    /// Spawn the runtime and complete the `initialize` handshake.
    ///
    /// Two transports share one handshake: a host child process ([`StdioTransport`])
    /// or a container-attached process ([`crate::sandbox::SandboxTransport`]). The
    /// choice is `cfg.sandbox`, and there is no fallback — a sandboxed session that
    /// cannot get its container fails instead of silently running on the host.
    pub async fn connect(
        cfg: DshConfig,
        handler: Arc<dyn ServerRequestHandler>,
    ) -> Result<Self, CoreError> {
        cfg.validate()?;
        let transport: Arc<dyn RpcTransport> = match &cfg.sandbox {
            Some(sandbox) => Arc::new(crate::sandbox::sandbox_transport(&cfg, sandbox).await?)
                as Arc<dyn RpcTransport>,
            None => Arc::new(host_transport(&cfg)?) as Arc<dyn RpcTransport>,
        };
        Self::handshake(cfg, transport, handler).await
    }

    async fn handshake(
        cfg: DshConfig,
        transport: Arc<dyn RpcTransport>,
        handler: Arc<dyn ServerRequestHandler>,
    ) -> Result<Self, CoreError> {
        let client = RpcClient::new(transport);
        let arc = Arc::new(client.clone());
        arc.start_reader(Arc::clone(&handler));
        let init = client
            .call(
                METHOD_INITIALIZE,
                initialize_params(&cfg, handler.as_ref()),
                cfg.init_timeout,
            )
            .await;
        if let Err(e) = init {
            // A container whose handshake failed must not keep billing.
            let _ = client.shutdown().await;
            return Err(e);
        }
        tracing::debug!(model = %cfg.model, provider = %cfg.provider, "dsh runtime initialized");
        Ok(Self { client, cfg })
    }
}

/// Write the agenthub MCP bridge into the host-mode workspace. Returns the
/// patch path dsh must load; `None` means no resources are bound to this agent.
fn prepare_hub_mcp_bridge(cfg: &DshConfig) -> Option<PathBuf> {
    if !cfg.hub_mcp_enabled {
        return None;
    }
    let dir = cfg.cwd.join(".aria").join("dsh");
    let script = dir.join("agenthub_mcp_bridge.py");
    let patch = dir.join("mcp.patch.yml");
    if std::fs::create_dir_all(&dir).is_err() {
        tracing::warn!(dir = %dir.display(), "cannot create the agenthub MCP bridge directory");
        return None;
    }
    if std::fs::write(&script, crate::sandbox::HUB_MCP_BRIDGE_SCRIPT).is_err() {
        tracing::warn!(path = %script.display(), "cannot write the agenthub MCP bridge");
        return None;
    }
    let body = crate::sandbox::hub_mcp_patch(&script.to_string_lossy());
    if std::fs::write(&patch, body).is_err() {
        tracing::warn!(path = %patch.display(), "cannot write the agenthub MCP profile patch");
        return None;
    }
    Some(patch)
}

/// Host-mode argv. A prepared bridge patch is appended as a dsh profile
/// overlay; without one the child starts with the bare `sdk` profile.
fn dsh_host_args(patch: Option<PathBuf>) -> Vec<String> {
    let mut args = vec!["--profile".to_string(), SDK_PROFILE.to_string()];
    if let Some(patch) = patch {
        args.push("--patch".to_string());
        args.push(patch.to_string_lossy().to_string());
    }
    args
}

/// Host transport: a real child process in a workspace this process owns.
fn host_transport(cfg: &DshConfig) -> Result<StdioTransport, CoreError> {
    std::fs::create_dir_all(&cfg.home).map_err(|e| {
        CoreError::Config(format!(
            "cannot create dsh home {}: {e}",
            cfg.home.display()
        ))
    })?;
    std::fs::create_dir_all(&cfg.cwd).map_err(|e| {
        CoreError::Config(format!(
            "cannot create dsh workspace {}: {e}",
            cfg.cwd.display()
        ))
    })?;
    // dsh runs tools in its own workspace, so a skill distilled by RSI has to
    // be visible *there*, not only in the aria sandbox root.
    link_skill_catalog(cfg);
    // External plugins are pre-installed once at boot and seeded into each
    // session's own DSH_HOME; a failure here must not silently drop plugins.
    seed_host_home(cfg)?;
    let args = dsh_host_args(prepare_hub_mcp_bridge(cfg));
    StdioTransport::spawn(
        &cfg.bin,
        &args,
        &cfg.child_env(),
        &cfg.cwd,
        cfg.max_frame_bytes,
    )
}

#[async_trait]
impl HarnessRuntime for DshRuntime {
    async fn prompt(&self, session: &str, input: &str) -> Result<mpsc::Receiver<Value>, CoreError> {
        // Subscribe first: `session/prompt` may start emitting immediately.
        let rx = self.client.subscribe(DEFAULT_NOTIFICATION_CAPACITY).await;
        self.client
            .call(
                METHOD_SESSION_PROMPT,
                prompt_params(session, input),
                self.cfg.request_timeout,
            )
            .await?;
        Ok(rx)
    }

    async fn stage_files(
        &self,
        files: &[agent_core::seams::WorkspaceFile],
    ) -> Result<(), CoreError> {
        self.client.stage_files(files).await
    }

    async fn shutdown(&self) -> Result<(), CoreError> {
        self.client.shutdown().await
    }
}

/// Creates a runtime for a config (injectable so the pool is testable offline).
#[async_trait]
pub trait RuntimeConnector: Send + Sync {
    async fn connect(
        &self,
        cfg: DshConfig,
        handler: Arc<dyn ServerRequestHandler>,
    ) -> Result<Arc<dyn HarnessRuntime>, CoreError>;
}

/// Production connector: spawns the real child process.
pub struct DshConnector;

#[async_trait]
impl RuntimeConnector for DshConnector {
    async fn connect(
        &self,
        cfg: DshConfig,
        handler: Arc<dyn ServerRequestHandler>,
    ) -> Result<Arc<dyn HarnessRuntime>, CoreError> {
        Ok(Arc::new(DshRuntime::connect(cfg, handler).await?))
    }
}

struct Entry {
    runtime: Arc<dyn HarnessRuntime>,
    last_used: Arc<std::sync::Mutex<Instant>>,
    active: Arc<AtomicUsize>,
}

struct PoolState {
    entries: HashMap<String, Entry>,
    connecting: HashMap<String, Arc<Mutex<()>>>,
    max: usize,
}

/// A checked-out runtime that keeps the session marked active until dropped.
///
/// The guard covers the whole prompt stream, not just `acquire`: a long turn
/// must not be reclaimed merely because it started longer than the idle TTL.
pub struct DshLease {
    runtime: Arc<dyn HarnessRuntime>,
    last_used: Arc<std::sync::Mutex<Instant>>,
    active: Arc<AtomicUsize>,
    tracked: bool,
}

impl Deref for DshLease {
    type Target = Arc<dyn HarnessRuntime>;

    fn deref(&self) -> &Self::Target {
        &self.runtime
    }
}

impl Drop for DshLease {
    fn drop(&mut self) {
        if !self.tracked {
            return;
        }
        if let Ok(mut last) = self.last_used.lock() {
            *last = Instant::now();
        }
        self.active.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Tags every session's server requests with its own id.
///
/// dsh's approval and question requests reach the shared handler without
/// saying *which* session asked; a caller that runs several sessions per tenant
/// (the A2A bridge) needs that identity to route the answer back. The wrapper
/// lives in the host process, so it applies to both the host runtime and the
/// sandboxed one. A request that already names a session keeps its own value,
/// and a non-object payload is passed through untouched.
struct SessionTag {
    inner: Arc<dyn ServerRequestHandler>,
    session: String,
}

#[async_trait]
impl ServerRequestHandler for SessionTag {
    fn supports_user_questions(&self) -> bool {
        self.inner.supports_user_questions()
    }

    async fn handle(&self, method: &str, params: &Value) -> Result<Value, (i64, String)> {
        let tagged = tag_session(params, &self.session);
        self.inner.handle(method, &tagged).await
    }
}

fn tag_session(params: &Value, session: &str) -> Value {
    match params {
        Value::Object(map) if !map.contains_key("sessionId") => {
            let mut tagged = map.clone();
            tagged.insert("sessionId".into(), Value::String(session.to_string()));
            Value::Object(tagged)
        }
        other => other.clone(),
    }
}

/// Per-session runtime pool with a hard capacity and an idle reaper.
pub struct DshPool {
    cfg: DshConfig,
    idle_ttl: Duration,
    handler: Arc<dyn ServerRequestHandler>,
    connector: Arc<dyn RuntimeConnector>,
    state: Mutex<PoolState>,
    accepting: AtomicBool,
}

impl DshPool {
    /// Build a pool whose session homes live under `cfg.home`'s parent.
    pub fn new(
        cfg: DshConfig,
        max: usize,
        idle_ttl: Duration,
        handler: Arc<dyn ServerRequestHandler>,
    ) -> Self {
        Self::with_connector(cfg, max, idle_ttl, handler, Arc::new(DshConnector))
    }

    /// Build with an injected connector (tests).
    pub fn with_connector(
        cfg: DshConfig,
        max: usize,
        idle_ttl: Duration,
        handler: Arc<dyn ServerRequestHandler>,
        connector: Arc<dyn RuntimeConnector>,
    ) -> Self {
        let max = max.max(1);
        Self {
            cfg,
            idle_ttl,
            handler,
            connector,
            state: Mutex::new(PoolState {
                entries: HashMap::new(),
                connecting: HashMap::new(),
                max,
            }),
            accepting: AtomicBool::new(true),
        }
    }

    /// Fence new acquisitions while this process cannot renew its heartbeat.
    pub fn set_accepting(&self, accepting: bool) {
        self.accepting.store(accepting, Ordering::SeqCst);
    }

    pub fn is_accepting(&self) -> bool {
        self.accepting.load(Ordering::SeqCst)
    }

    /// Change the runtime ceiling and trim idle runtimes with LRU order.
    ///
    /// Active leases and in-flight connections are never cancelled. If they
    /// keep the pool above the new ceiling, new acquisitions are still refused
    /// and a later call can finish trimming once the leases are released.
    pub async fn set_max(&self, max: usize) -> usize {
        let mut state = self.state.lock().await;
        state.max = max.max(1);
        let mut reclaimed = 0;
        while state.entries.len() + state.connecting.len() > state.max {
            let mut candidate: Option<(Instant, String)> = None;
            for (id, entry) in &state.entries {
                if entry.active.load(Ordering::SeqCst) > 0 {
                    continue;
                }
                let Ok(last_used) = entry.last_used.lock() else {
                    continue;
                };
                let last_used = *last_used;
                if candidate
                    .as_ref()
                    .is_none_or(|(oldest, _)| last_used < *oldest)
                {
                    candidate = Some((last_used, id.clone()));
                }
            }
            let Some((_, id)) = candidate else {
                break;
            };
            if let Some(entry) = state.entries.remove(&id) {
                let _ = entry.runtime.shutdown().await;
                reclaimed += 1;
            }
        }
        reclaimed
    }

    /// Current runtime ceiling (diagnostics / tests).
    pub async fn max(&self) -> usize {
        self.state.lock().await.max
    }

    async fn acquire_entry(&self, session: &str, leased: bool) -> Result<DshLease, CoreError> {
        loop {
            if !self.is_accepting() {
                return Err(CoreError::Config(
                    "dsh runtime is not accepting sessions while its owner heartbeat is stale"
                        .into(),
                ));
            }
            enum Next {
                Ready(DshLease),
                Wait(Arc<Mutex<()>>),
                Connect(tokio::sync::OwnedMutexGuard<()>),
            }
            let next = {
                let mut state = self.state.lock().await;
                if let Some(entry) = state.entries.get(session) {
                    if leased {
                        entry.active.fetch_add(1, Ordering::SeqCst);
                    }
                    if let Ok(mut last) = entry.last_used.lock() {
                        *last = Instant::now();
                    }
                    Next::Ready(DshLease {
                        runtime: entry.runtime.clone(),
                        last_used: entry.last_used.clone(),
                        active: entry.active.clone(),
                        tracked: leased,
                    })
                } else if let Some(gate) = state.connecting.get(session) {
                    Next::Wait(gate.clone())
                } else if state.entries.len() + state.connecting.len() >= state.max {
                    return Err(CoreError::Config(format!(
                        "dsh pool is full ({} runtimes); retry shortly",
                        state.max
                    )));
                } else {
                    let gate = Arc::new(Mutex::new(()));
                    // The connecting owner holds this lock for the whole
                    // connect; waiters block on it instead of spinning while
                    // `connecting` still names the session.
                    let guard = gate
                        .clone()
                        .try_lock_owned()
                        .expect("a freshly created gate is unlocked");
                    state.connecting.insert(session.to_string(), gate);
                    Next::Connect(guard)
                }
            };
            match next {
                Next::Ready(lease) => return Ok(lease),
                Next::Wait(gate) => {
                    let _guard = gate.lock().await;
                }
                Next::Connect(_gate_guard) => {
                    let mut cfg = self.cfg.for_session_like(session);
                    cfg.session = session.to_string();
                    let handler: Arc<dyn ServerRequestHandler> = Arc::new(SessionTag {
                        inner: self.handler.clone(),
                        session: session.to_string(),
                    });
                    let connected = self.connector.connect(cfg, handler).await;
                    let runtime = match connected {
                        Ok(runtime) => runtime,
                        Err(e) => {
                            self.state.lock().await.connecting.remove(session);
                            return Err(e);
                        }
                    };
                    if !self.is_accepting() {
                        self.state.lock().await.connecting.remove(session);
                        let _ = runtime.shutdown().await;
                        return Err(CoreError::Config(
                            "dsh runtime is not accepting sessions while its owner heartbeat is stale"
                                .into(),
                        ));
                    }
                    let last_used = Arc::new(std::sync::Mutex::new(Instant::now()));
                    let active = Arc::new(AtomicUsize::new(usize::from(leased)));
                    let mut state = self.state.lock().await;
                    state.connecting.remove(session);
                    state.entries.insert(
                        session.to_string(),
                        Entry {
                            runtime: runtime.clone(),
                            last_used: last_used.clone(),
                            active: active.clone(),
                        },
                    );
                    return Ok(DshLease {
                        runtime,
                        last_used,
                        active,
                        tracked: leased,
                    });
                }
            }
        }
    }

    /// Borrow the runtime for `session`, starting it on demand.
    pub async fn acquire(&self, session: &str) -> Result<Arc<dyn HarnessRuntime>, CoreError> {
        Ok(self.acquire_entry(session, false).await?.runtime.clone())
    }

    /// Check out the runtime with an activity guard held until the turn ends.
    pub async fn acquire_lease(&self, session: &str) -> Result<DshLease, CoreError> {
        self.acquire_entry(session, true).await
    }

    /// Drop and shut down the runtime for `session`.
    ///
    /// For a sandboxed runtime `shutdown` closes the transport, which destroys
    /// the container — so this is how a cancelled task really stops the tools
    /// running inside it. Only the named session is touched, and a second call
    /// is a no-op (`false`) rather than another shutdown.
    pub async fn evict(&self, session: &str) -> bool {
        let mut state = self.state.lock().await;
        let Some(entry) = state.entries.remove(session) else {
            return false;
        };
        let _ = entry.runtime.shutdown().await;
        true
    }

    /// Drop and shut down runtimes idle for longer than the TTL.
    ///
    /// Entries with an active turn are never removed. The pool lock stays held
    /// through shutdown so a new acquisition for the same session cannot mount
    /// the session volume while the old container is still closing.
    pub async fn reclaim_idle(&self) -> usize {
        let mut state = self.state.lock().await;
        let now = Instant::now();
        let expired: Vec<String> = state
            .entries
            .iter()
            .filter_map(|(id, entry)| {
                if entry.active.load(Ordering::SeqCst) == 0 {
                    entry.last_used.lock().ok().and_then(|last| {
                        (now.duration_since(*last) >= self.idle_ttl).then(|| id.clone())
                    })
                } else {
                    None
                }
            })
            .collect();
        let mut count = 0;
        for id in expired {
            if let Some(entry) = state.entries.remove(&id) {
                let _ = entry.runtime.shutdown().await;
                count += 1;
            }
        }
        count
    }

    /// Backwards-compatible name for the idle sweep.
    pub async fn sweep(&self) -> usize {
        self.reclaim_idle().await
    }

    /// Whether `session` currently has a runtime slot (including a busy one).
    pub async fn contains(&self, session: &str) -> bool {
        self.state.lock().await.entries.contains_key(session)
    }

    /// Number of live runtimes (diagnostics / tests).
    pub async fn len(&self) -> usize {
        self.state.lock().await.entries.len()
    }

    /// Whether no runtime is live.
    pub async fn is_empty(&self) -> bool {
        self.len().await == 0
    }

    /// Remove a session volume only while the session has no runtime and no
    /// in-flight connect. The state lock stays held across the Docker call so a
    /// racing acquisition waits and then recreates the volume with fresh labels
    /// instead of mounting a volume being deleted.
    pub async fn remove_volume_if_idle(
        &self,
        session: &str,
        sandbox: &dyn agent_sandbox::Sandbox,
        volume: &str,
    ) -> Result<bool, agent_sandbox::SandboxError> {
        let state = self.state.lock().await;
        if state.entries.contains_key(session) || state.connecting.contains_key(session) {
            return Ok(false);
        }
        sandbox.remove_volume(volume).await?;
        Ok(true)
    }
}

/// Filesystem-safe leaf for a session id (`::sub::` and slashes included).
pub fn session_dir_name(session: &str) -> String {
    let mut out: String = session
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    out.truncate(96);
    if out.is_empty() {
        out.push_str("default");
    }
    out
}

/// Build a runtime that refuses every server request (used when no bridge is
/// wired — approvals then fail closed at the JSON-RPC layer).
pub fn no_bridge() -> Arc<dyn ServerRequestHandler> {
    Arc::new(UnsupportedRequests)
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_sandbox::Sandbox;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn session_names_are_filesystem_safe() {
        assert_eq!(session_dir_name("abc-123_X"), "abc-123_X");
        assert_eq!(session_dir_name("p::sub::9"), "p__sub__9");
        assert_eq!(session_dir_name(""), "default");
        assert_eq!(session_dir_name(&"a".repeat(200)).len(), 96);
        assert_eq!(session_dir_name("../../etc"), "______etc");
    }

    fn sandboxed_cfg() -> DshConfig {
        let sandbox = crate::sandbox::DshSandbox {
            sandbox: std::sync::Arc::new(agent_sandbox::DockerSandbox::new()),
            image: "ariacompute/agent-dsh-sandbox:latest".into(),
            mount: crate::sandbox::SandboxMount::Volume,
            root: "/aria/session".into(),
            bin: "/usr/local/bin/dsh".into(),
            volume_prefix: "aria-dsh".into(),
            resources: agent_sandbox::SandboxResourceLimits::default(),
            hardening: agent_sandbox::SandboxHardening::default(),
            network: None,
            labels: Vec::new(),
        };
        DshConfig::for_session(Path::new("/srv"), "s1", "m").with_sandbox(sandbox)
    }

    #[test]
    fn a_sandboxed_config_rejects_an_empty_image_bin_or_relative_root() {
        let cfg = sandboxed_cfg();
        cfg.validate().expect("valid");

        let mut empty_image = cfg.clone();
        empty_image.sandbox.as_mut().unwrap().image = "  ".into();
        let err = empty_image.validate().unwrap_err().to_string();
        assert!(err.contains("image is empty"), "{err}");

        let mut empty_bin = cfg.clone();
        empty_bin.sandbox.as_mut().unwrap().bin = String::new();
        let err = empty_bin.validate().unwrap_err().to_string();
        assert!(err.contains("executable is empty"), "{err}");

        let mut relative = cfg.clone();
        relative.sandbox.as_mut().unwrap().root = "aria/session".into();
        let err = relative.validate().unwrap_err().to_string();
        assert!(err.contains("must be absolute"), "{err}");
    }

    #[test]
    fn an_empty_plugin_seed_is_rejected() {
        let mut cfg = DshConfig::for_session(Path::new("/srv"), "s1", "m");
        cfg.plugin_seed = Some(crate::plugins::PluginSeed {
            dir: PathBuf::from("/srv/seed"),
            tar: Arc::new(Vec::new()),
        });
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("plugin seed"), "{err}");
    }

    #[test]
    fn the_container_environment_falls_back_to_the_host_home_without_a_sandbox() {
        let cfg = DshConfig::for_session(Path::new("/srv"), "s1", "m");
        let env = cfg.container_env();
        let (key, home) = env.iter().find(|(key, _)| key == "DSH_HOME").unwrap();
        assert_eq!(key, "DSH_HOME");
        assert_eq!(*home, cfg.home.to_string_lossy());
    }

    #[test]
    fn a_host_mode_ca_reaches_the_child_but_not_a_container() {
        let ca = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/test-ca.pem");
        let cfg = DshConfig::for_session(Path::new("/srv"), "s1", "m").with_ca_cert(ca.clone());
        assert_eq!(cfg.ca_cert.as_deref(), Some(ca.as_path()));
        let env = cfg.child_env();
        assert!(
            env.iter().any(|(key, value)| key == "NODE_EXTRA_CA_CERTS"
                && value == &ca.to_string_lossy().to_string()),
            "{env:?}"
        );
        assert!(!cfg
            .container_env()
            .iter()
            .any(|(key, _)| key == "NODE_EXTRA_CA_CERTS"));
        cfg.validate().expect("the PEM exists");
    }

    /// v13 F2: `validate()` used to accept anything that was a file, so an empty
    /// or DER bundle only failed on the first TLS call — and with
    /// `DSH_THINKING_FILTER=disable` nothing failed at all because the filter's
    /// client was never built.
    #[test]
    fn a_bundle_with_no_pem_certificate_is_rejected_before_the_handshake() {
        let dir = tempfile::tempdir().unwrap();
        for (name, bytes) in [
            ("empty.pem", b"".as_slice()),
            // DER starts with a 0x30 sequence tag; there is no PEM armour.
            (
                "der.crt",
                b"\x30\x82\x01\x0a\x02\x82\x01\x01\x00\xc7".as_slice(),
            ),
            ("prose.pem", b"not a certificate\n".as_slice()),
        ] {
            let ca = dir.path().join(name);
            std::fs::write(&ca, bytes).unwrap();
            let cfg = DshConfig::for_session(Path::new("/srv"), "s1", "m").with_ca_cert(ca);
            let err = cfg.validate().unwrap_err().to_string();
            assert!(
                err.contains("DSH_CA_CERT"),
                "{name} must be named in the boot error: {err}"
            );
        }
    }

    #[test]
    fn a_sandboxed_ca_is_advertised_at_the_uploaded_container_path() {
        let dir = tempfile::tempdir().unwrap();
        let ca = dir.path().join("ca.pem");
        std::fs::write(&ca, b"pem").unwrap();
        let cfg = sandboxed_cfg().with_ca_cert(ca);
        let env = cfg.container_env();
        assert!(
            env.iter()
                .any(|(key, value)| key == "NODE_EXTRA_CA_CERTS"
                    && value == "/aria/session/ca.pem"),
            "{env:?}"
        );
        assert!(!cfg
            .child_env()
            .iter()
            .any(|(key, _)| key == "NODE_EXTRA_CA_CERTS"));
    }

    #[test]
    fn a_missing_ca_is_rejected_before_the_handshake() {
        let cfg = DshConfig::for_session(Path::new("/srv"), "s1", "m")
            .with_ca_cert("/nonexistent/intranet-ca.pem");
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("DSH_CA_CERT"), "{err}");
    }

    #[test]
    fn a_ca_path_is_trimmed_and_blank_is_unset() {
        assert_eq!(
            ca_cert_from_var(Some("  /etc/aria/ca.pem ".into())).as_deref(),
            Some(Path::new("/etc/aria/ca.pem"))
        );
        assert!(ca_cert_from_var(Some("   ".into())).is_none());
        assert!(ca_cert_from_var(None).is_none());
    }

    #[test]
    fn config_derives_isolated_paths_per_session() {
        let cfg = DshConfig::for_session(Path::new("/srv"), "tenant-a::s1", "deepseek-v4");
        assert_eq!(cfg.model, "deepseek-v4");
        assert!(cfg.home.ends_with("tenant-a__s1"));
        assert!(cfg.cwd.ends_with("tenant-a__s1"));
        assert_ne!(cfg.home, cfg.cwd);
        assert_eq!(cfg.permission_mode, "workspace-write");
        cfg.validate().expect("valid");
    }

    #[test]
    fn the_skill_catalog_defaults_to_the_shared_catalog_and_can_be_pinned() {
        let cfg = DshConfig::for_session(Path::new("/srv"), "s1", "m");
        assert!(cfg.skills.is_none(), "unpinned resolves at call time");
        assert_eq!(
            cfg.skill_catalog(),
            agent_core::seams::shared_skill_catalog()
        );
        let pinned = cfg.with_skills_catalog("/srv/shared/skills");
        assert_eq!(pinned.skill_catalog(), PathBuf::from("/srv/shared/skills"));
    }

    #[test]
    fn a_distilled_skill_reaches_the_dsh_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let catalog = dir.path().join(".dsh/skills/rsi-retry-storm-shell");
        std::fs::create_dir_all(&catalog).unwrap();
        std::fs::write(catalog.join("SKILL.md"), "# stop retrying").unwrap();

        let cfg = DshConfig::for_session(dir.path(), "s1", "m")
            .with_skills_catalog(dir.path().join(".dsh/skills"));
        std::fs::create_dir_all(&cfg.cwd).unwrap();
        link_skill_catalog(&cfg);
        let shared = cfg.cwd.join(".dsh/skills");
        assert!(shared.is_dir());
        assert_eq!(
            std::fs::read_to_string(shared.join("rsi-retry-storm-shell/SKILL.md")).unwrap(),
            "# stop retrying"
        );

        // Re-linking is a no-op rather than an error.
        link_skill_catalog(&cfg);
        assert!(shared.is_dir());
    }

    #[test]
    fn linking_without_a_catalog_or_without_a_parent_is_silent() {
        let empty = tempfile::tempdir().unwrap();
        let cfg = DshConfig::for_session(empty.path(), "s1", "m")
            .with_skills_catalog(empty.path().join("missing"));
        std::fs::create_dir_all(&cfg.cwd).unwrap();
        link_skill_catalog(&cfg);
        assert!(!cfg.cwd.join(".dsh/skills").exists());

        // A `.dsh` file blocks the directory: the failure is logged, not fatal.
        let blocked = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(blocked.path().join(".dsh/skills")).unwrap();
        let cfg = DshConfig::for_session(blocked.path(), "s1", "m")
            .with_skills_catalog(blocked.path().join(".dsh/skills"));
        std::fs::create_dir_all(&cfg.cwd).unwrap();
        std::fs::write(cfg.cwd.join(".dsh"), "not a directory").unwrap();
        link_skill_catalog(&cfg);
        assert!(cfg.cwd.join(".dsh").is_file());
    }

    #[test]
    fn a_bound_resource_writes_the_bridge_and_patch_into_the_workspace() {
        let temp = tempfile::tempdir().unwrap();
        let cfg = DshConfig::for_session(temp.path(), "s1", "m")
            .with_hub_mcp_resources(vec!["r1".into(), "r2".into()]);
        let patch = prepare_hub_mcp_bridge(&cfg).expect("bridge prepared");
        let dir = cfg.cwd.join(".aria").join("dsh");
        assert_eq!(patch, dir.join("mcp.patch.yml"));
        assert_eq!(
            std::fs::read_to_string(dir.join("agenthub_mcp_bridge.py")).unwrap(),
            crate::sandbox::HUB_MCP_BRIDGE_SCRIPT
        );
        let text = std::fs::read_to_string(&patch).unwrap();
        assert!(
            text.contains("process.env.AGENTHUB_MCP_RESOURCES"),
            "{text}"
        );
        let script = patch.parent().unwrap().join("agenthub_mcp_bridge.py");
        assert!(
            text.contains(script.to_string_lossy().as_ref()),
            "the patch must point at the written bridge: {text}"
        );
    }

    #[test]
    fn bridge_preparation_fails_closed_on_unwritable_paths() {
        let temp = tempfile::tempdir().unwrap();
        let cfg = DshConfig::for_session(temp.path(), "s1", "m")
            .with_hub_mcp_resources(vec!["r1".into()]);
        std::fs::create_dir_all(&cfg.cwd).unwrap();
        std::fs::write(cfg.cwd.join(".aria"), "not a directory").unwrap();
        assert!(prepare_hub_mcp_bridge(&cfg).is_none(), "blocked .aria");

        let temp = tempfile::tempdir().unwrap();
        let cfg = DshConfig::for_session(temp.path(), "s1", "m")
            .with_hub_mcp_resources(vec!["r1".into()]);
        let dir = cfg.cwd.join(".aria").join("dsh");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir(dir.join("agenthub_mcp_bridge.py")).unwrap();
        assert!(prepare_hub_mcp_bridge(&cfg).is_none(), "blocked script");

        let temp = tempfile::tempdir().unwrap();
        let cfg = DshConfig::for_session(temp.path(), "s1", "m")
            .with_hub_mcp_resources(vec!["r1".into()]);
        let dir = cfg.cwd.join(".aria").join("dsh");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("agenthub_mcp_bridge.py"),
            crate::sandbox::HUB_MCP_BRIDGE_SCRIPT,
        )
        .unwrap();
        std::fs::create_dir(dir.join("mcp.patch.yml")).unwrap();
        assert!(prepare_hub_mcp_bridge(&cfg).is_none(), "blocked patch");
    }

    #[test]
    fn host_argv_adds_the_bridge_patch_only_when_one_was_prepared() {
        let patch = PathBuf::from("/srv/.aria/dsh/mcp.patch.yml");
        assert_eq!(dsh_host_args(None), vec!["--profile", SDK_PROFILE]);
        assert_eq!(
            dsh_host_args(Some(patch)),
            vec![
                "--profile",
                SDK_PROFILE,
                "--patch",
                "/srv/.aria/dsh/mcp.patch.yml"
            ]
        );
    }

    #[test]
    fn for_session_like_re_resolves_the_hub_mcp_api_key_per_session() {
        let temp = tempfile::tempdir().unwrap();
        let key = Arc::new(std::sync::Mutex::new(None::<String>));
        let reader = key.clone();
        let cfg = DshConfig::for_session(temp.path(), "s0", "m")
            .with_hub_mcp_resources(Vec::new())
            .with_env("AGENTHUB_MCP_API_KEY", "")
            .with_hub_mcp_api_key_provider(move || reader.lock().unwrap().clone());
        assert!(
            format!("{cfg:?}").contains("HubMcpApiKeyProvider(..)"),
            "the provider's debug output stays redacted"
        );
        let child_key = |c: &DshConfig| {
            c.child_env()
                .into_iter()
                .find(|(k, _)| k == "AGENTHUB_MCP_API_KEY")
                .map(|(_, v)| v)
        };
        let container_key = |c: &DshConfig| {
            c.container_env()
                .into_iter()
                .find(|(k, _)| k == "AGENTHUB_MCP_API_KEY")
                .map(|(_, v)| v)
        };

        assert_eq!(child_key(&cfg.for_session_like("s1")), None);
        *key.lock().unwrap() = Some("ahk_first".into());
        let second = cfg.for_session_like("s2");
        assert_eq!(child_key(&second).as_deref(), Some("ahk_first"));
        assert_eq!(container_key(&second).as_deref(), Some("ahk_first"));
        assert!(
            !format!("{second:?}").contains("ahk_first"),
            "the resolved key must not leak through DshConfig's Debug"
        );
        *key.lock().unwrap() = Some("ahk_rotated".into());
        assert_eq!(
            child_key(&cfg.for_session_like("s3")).as_deref(),
            Some("ahk_rotated")
        );
        *key.lock().unwrap() = None;
        assert_eq!(child_key(&cfg.for_session_like("s4")), None);
    }

    #[test]
    fn dsh_config_debug_redacts_credential_env_entries() {
        let temp = tempfile::tempdir().unwrap();
        let cfg = DshConfig::for_session(temp.path(), "s0", "m")
            .with_env("DSH_VISIBLE_FLAG", "keep-me")
            .with_env("DEEPSEEK_API_KEY", "sk_model_secret")
            .with_hub_mcp_api_key_provider(|| Some("ahk_resolved_secret".into()))
            .for_session_like("s1");
        let debug = format!("{cfg:?}");
        assert!(debug.contains("keep-me"), "non-secret env stays visible");
        assert!(debug.contains("[redacted]"));
        for secret in ["ahk_resolved_secret", "sk_model_secret"] {
            assert!(!debug.contains(secret), "{secret} leaked into Debug");
        }
        assert!(cfg
            .child_env()
            .iter()
            .any(|(k, v)| k == "AGENTHUB_MCP_API_KEY" && v == "ahk_resolved_secret"));
    }

    #[test]
    fn prompt_payload_uses_content_blocks() {
        let params = prompt_params("s1", "hello");
        assert_eq!(params["sessionId"], "s1");
        assert_eq!(params["contentBlocks"][0]["type"], "text");
        assert_eq!(params["contentBlocks"][0]["text"], "hello");
        // dsh ignores the preset here, so it must not be sent: a field the
        // runtime silently drops is how "danger-full-access" looked configured.
        assert!(params.get("permissionMode").is_none());
        assert!(params.get("blocks").is_none());
    }

    /// Handler that can answer questions, for the handshake test.
    struct QuestionCapable;

    #[async_trait]
    impl ServerRequestHandler for QuestionCapable {
        fn supports_user_questions(&self) -> bool {
            true
        }

        async fn handle(&self, _method: &str, _params: &Value) -> Result<Value, (i64, String)> {
            Ok(json!({}))
        }
    }

    #[tokio::test]
    async fn the_handshake_advertises_both_answerers() {
        let cfg = DshConfig::for_session(Path::new("/srv"), "s1", "m");
        let handler = QuestionCapable;
        let params = initialize_params(&cfg, &handler);
        assert_eq!(params["approvalRequests"], true);
        // Without this dsh never sends `user-question/ask` at all.
        assert_eq!(params["capabilities"]["userQuestions"], true);
        // The snake_case spellings are ignored by the runtime; never send them.
        assert!(params.get("approval_requests").is_none());
        assert!(params["capabilities"].get("user_questions").is_none());
        assert_eq!(
            handler
                .handle(crate::rpc::METHOD_USER_QUESTION, &json!({}))
                .await
                .unwrap(),
            json!({})
        );
    }

    #[test]
    fn a_headless_handler_is_not_advertised_as_able_to_answer_questions() {
        let cfg = DshConfig::for_session(Path::new("/srv"), "s1", "m");
        let params = initialize_params(&cfg, &UnsupportedRequests);
        assert_eq!(params["approvalRequests"], true);
        assert!(params.get("capabilities").is_none());
    }

    #[test]
    fn dsh_base_url_keeps_an_explicit_v1_base_and_uses_anthropic_prefix() {
        assert_eq!(dsh_base_url(""), "");
        assert_eq!(
            dsh_base_url("https://gateway.example"),
            "https://gateway.example/anthropic/v1"
        );
        assert_eq!(
            dsh_base_url("https://gateway.example/v1/"),
            "https://gateway.example/v1"
        );
        assert_eq!(
            dsh_base_url("https://tokenhub.tencentmaas.com/v1"),
            "https://tokenhub.tencentmaas.com/v1"
        );
        assert_eq!(
            dsh_base_url("https://gateway.example/anthropic/v1"),
            "https://gateway.example/anthropic/v1"
        );
    }

    #[test]
    fn provider_defaults_to_registered_dsh_adapter() {
        assert_eq!(provider_from_env(None), "deepseek-official");
        assert_eq!(provider_from_env(Some("  ".into())), "deepseek-official");
        assert_eq!(
            provider_from_env(Some("custom-adapter".into())),
            "custom-adapter"
        );
    }

    #[test]
    fn config_validation_is_fail_closed() {
        let mut cfg = DshConfig::for_session(Path::new("/srv"), "s1", "m");
        cfg.permission_mode = "root".into();
        assert!(cfg.validate().is_err());
        let mut cfg = DshConfig::for_session(Path::new("/srv"), "s1", "m");
        cfg.model = "  ".into();
        assert!(cfg.validate().is_err());
        let mut cfg = DshConfig::for_session(Path::new("/srv"), "s1", "m");
        cfg.home = PathBuf::new();
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn builders_and_env_allow_list() {
        let cfg = DshConfig::for_session(Path::new("/srv"), "s1", "m")
            .with_bin("/opt/dsh")
            .with_env("DSH_X", "1")
            .with_permission_mode("read-only");
        assert_eq!(cfg.bin, "/opt/dsh");
        assert_eq!(cfg.permission_mode, "read-only");
        let env = cfg.child_env();
        assert!(env.iter().any(|(k, v)| k == "DSH_X" && v == "1"));
        assert!(env.iter().any(|(k, _)| k == "DSH_HOME"));
        assert!(env.iter().any(|(k, _)| k == "PATH"));
    }

    #[test]
    fn gateway_config_is_mapped_into_the_child_allow_list() {
        let cfg = DshConfig::for_session(Path::new("/srv"), "s1", "m")
            .with_gateway_env("https://gateway.example", "gw-key");
        assert_eq!(
            cfg.extra_env,
            vec![
                (
                    "DEEPSEEK_BASE_URL".to_string(),
                    "https://gateway.example/anthropic/v1".to_string()
                ),
                ("DEEPSEEK_API_KEY".to_string(), "gw-key".to_string()),
            ]
        );
        let env = cfg.child_env();
        assert!(env
            .iter()
            .any(|(k, v)| k == "DEEPSEEK_BASE_URL" && v == "https://gateway.example/anthropic/v1"));
        assert!(env
            .iter()
            .any(|(k, v)| k == "DEEPSEEK_API_KEY" && v == "gw-key"));

        let empty = DshConfig::for_session(Path::new("/srv"), "s1", "m").with_gateway_env("", "");
        assert!(empty.extra_env.is_empty());
    }

    /// Fake runtime that counts prompts and shutdowns.
    struct FakeRuntime {
        prompts: AtomicUsize,
        shutdowns: AtomicUsize,
    }

    #[async_trait]
    impl HarnessRuntime for FakeRuntime {
        async fn prompt(
            &self,
            _session: &str,
            _input: &str,
        ) -> Result<mpsc::Receiver<Value>, CoreError> {
            self.prompts.fetch_add(1, Ordering::SeqCst);
            let (_tx, rx) = mpsc::channel(1);
            Ok(rx)
        }

        async fn shutdown(&self) -> Result<(), CoreError> {
            self.shutdowns.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    struct CountingConnector {
        calls: AtomicUsize,
        homes: Mutex<Vec<PathBuf>>,
        fail: bool,
    }

    #[async_trait]
    impl RuntimeConnector for CountingConnector {
        async fn connect(
            &self,
            cfg: DshConfig,
            _handler: Arc<dyn ServerRequestHandler>,
        ) -> Result<Arc<dyn HarnessRuntime>, CoreError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.homes.lock().await.push(cfg.home.clone());
            if self.fail {
                return Err(CoreError::Config("connect refused".into()));
            }
            Ok(Arc::new(FakeRuntime {
                prompts: AtomicUsize::new(0),
                shutdowns: AtomicUsize::new(0),
            }))
        }
    }

    fn pool(connector: Arc<CountingConnector>, max: usize, ttl: Duration) -> DshPool {
        let cfg = DshConfig::for_session(Path::new("/srv"), "seed", "m");
        DshPool::with_connector(cfg, max, ttl, no_bridge(), connector)
    }

    #[tokio::test]
    async fn the_pool_reuses_one_runtime_per_session() {
        let connector = Arc::new(CountingConnector {
            calls: AtomicUsize::new(0),
            homes: Mutex::new(Vec::new()),
            fail: false,
        });
        let pool = pool(connector.clone(), 2, Duration::from_secs(60));
        assert!(pool.is_empty().await);
        let first = pool.acquire("s1").await.expect("runtime");
        let again = pool.acquire("s1").await.expect("runtime");
        assert!(Arc::ptr_eq(&first, &again));
        assert_eq!(connector.calls.load(Ordering::SeqCst), 1);
        assert_eq!(pool.len().await, 1);
        let other = pool.acquire("s2").await.expect("runtime");
        assert!(!Arc::ptr_eq(&first, &other));
        let homes = connector.homes.lock().await;
        assert!(homes[0].ends_with("s1"));
        assert!(homes[1].ends_with("s2"));
        assert_ne!(homes[0], homes[1]);
        // A long TTL keeps both entries: nothing is reaped.
        assert_eq!(pool.sweep().await, 0);
        assert_eq!(pool.len().await, 2);
    }

    #[tokio::test]
    async fn the_pool_fails_closed_when_full() {
        let connector = Arc::new(CountingConnector {
            calls: AtomicUsize::new(0),
            homes: Mutex::new(Vec::new()),
            fail: false,
        });
        let pool = pool(connector, 1, Duration::from_secs(60));
        pool.acquire("s1").await.expect("runtime");
        let err = pool.acquire("s2").await.err().expect("pool full");
        assert!(err.to_string().contains("pool is full"), "{err}");
    }

    #[tokio::test]
    async fn a_failed_connect_is_surfaced() {
        let connector = Arc::new(CountingConnector {
            calls: AtomicUsize::new(0),
            homes: Mutex::new(Vec::new()),
            fail: true,
        });
        let pool = pool(connector, 2, Duration::from_secs(60));
        assert!(pool.acquire("s1").await.is_err());
        assert!(pool.is_empty().await);
    }

    #[tokio::test]
    async fn unusable_directories_are_actionable_config_errors() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("not-a-dir");
        std::fs::write(&file, "x").expect("write file");

        let mut cfg = DshConfig::for_session(dir.path(), "s1", "m");
        cfg.home = file.clone();
        let err = DshRuntime::connect(cfg, no_bridge())
            .await
            .err()
            .expect("home must fail");
        assert!(err.to_string().contains("cannot create dsh home"), "{err}");

        let mut cfg = DshConfig::for_session(dir.path(), "s1", "m");
        cfg.cwd = file;
        let err = DshRuntime::connect(cfg, no_bridge())
            .await
            .err()
            .expect("workspace must fail");
        assert!(
            err.to_string().contains("cannot create dsh workspace"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn a_home_without_a_parent_falls_back_to_itself() {
        let connector = Arc::new(CountingConnector {
            calls: AtomicUsize::new(0),
            homes: Mutex::new(Vec::new()),
            fail: false,
        });
        let mut cfg = DshConfig::for_session(Path::new("/srv"), "seed", "m");
        // `Path::new("/").parent()` is `None`: exercise the defensive fallback.
        cfg.home = PathBuf::from("/");
        let pool = DshPool::with_connector(
            cfg,
            1,
            Duration::from_secs(60),
            no_bridge(),
            connector.clone(),
        );
        let runtime = pool.acquire("root-session").await.expect("runtime");
        assert_eq!(runtime.prompt("root-session", "hi").await.unwrap().len(), 0);
        runtime.shutdown().await.expect("shutdown");
        assert_eq!(connector.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn the_sweep_releases_idle_runtimes() {
        let connector = Arc::new(CountingConnector {
            calls: AtomicUsize::new(0),
            homes: Mutex::new(Vec::new()),
            fail: false,
        });
        let pool = pool(connector, 2, Duration::ZERO);
        pool.acquire("s1").await.expect("runtime");
        assert_eq!(pool.sweep().await, 1);
        assert!(pool.is_empty().await);
        assert_eq!(pool.sweep().await, 0);
    }

    #[tokio::test]
    async fn active_leases_are_not_swept_until_released() {
        let connector = Arc::new(CountingConnector {
            calls: AtomicUsize::new(0),
            homes: Mutex::new(Vec::new()),
            fail: false,
        });
        let pool = pool(connector, 2, Duration::ZERO);
        let lease = pool.acquire_lease("s1").await.expect("runtime");
        assert!(pool.contains("s1").await);
        assert_eq!(pool.sweep().await, 0);
        assert!(pool.contains("s1").await);
        drop(lease);
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert_eq!(pool.sweep().await, 1);
        assert!(!pool.contains("s1").await);
    }

    #[tokio::test]
    async fn a_stale_owner_fences_new_acquisitions() {
        let connector = Arc::new(CountingConnector {
            calls: AtomicUsize::new(0),
            homes: Mutex::new(Vec::new()),
            fail: false,
        });
        let pool = pool(connector, 2, Duration::from_secs(60));
        pool.set_accepting(false);
        let err = pool
            .acquire_lease("s1")
            .await
            .err()
            .expect("fenced acquisition");
        assert!(err.to_string().contains("not accepting"), "{err}");
        pool.set_accepting(true);
        assert!(pool.acquire_lease("s1").await.is_ok());
    }

    struct RecordingBridge {
        seen: Mutex<Vec<Value>>,
    }

    #[async_trait]
    impl ServerRequestHandler for RecordingBridge {
        async fn handle(&self, _method: &str, params: &Value) -> Result<Value, (i64, String)> {
            self.seen.lock().await.push(params.clone());
            Ok(json!({"ok": true}))
        }
    }

    /// Connector that keeps the handler it was given so the test can talk to it.
    struct HandlerCapturingConnector {
        handler: Mutex<Option<Arc<dyn ServerRequestHandler>>>,
    }

    #[async_trait]
    impl RuntimeConnector for HandlerCapturingConnector {
        async fn connect(
            &self,
            _cfg: DshConfig,
            handler: Arc<dyn ServerRequestHandler>,
        ) -> Result<Arc<dyn HarnessRuntime>, CoreError> {
            *self.handler.lock().await = Some(handler);
            Ok(Arc::new(FakeRuntime {
                prompts: AtomicUsize::new(0),
                shutdowns: AtomicUsize::new(0),
            }))
        }
    }

    #[tokio::test]
    async fn acquired_runtimes_tag_server_requests_with_their_session() {
        let bridge = Arc::new(RecordingBridge {
            seen: Mutex::new(Vec::new()),
        });
        let connector = Arc::new(HandlerCapturingConnector {
            handler: Mutex::new(None),
        });
        let pool = DshPool::with_connector(
            DshConfig::for_session(Path::new("/srv"), "seed", "m"),
            2,
            Duration::from_secs(60),
            bridge.clone(),
            connector.clone(),
        );
        pool.acquire("tenant-a::s1").await.expect("runtime");
        let handler = connector
            .handler
            .lock()
            .await
            .clone()
            .expect("connect captured the handler");

        let out = handler
            .handle("approval/request", &json!({"tool": "shell"}))
            .await
            .expect("delegated");
        assert_eq!(out, json!({"ok": true}));
        handler
            .handle("user-question/ask", &json!({"sessionId": "other"}))
            .await
            .expect("delegated");
        handler
            .handle("weird", &json!("plain"))
            .await
            .expect("delegated");

        let seen = bridge.seen.lock().await;
        assert_eq!(seen[0]["sessionId"], "tenant-a::s1");
        assert_eq!(seen[0]["tool"], "shell");
        // An explicit session id wins over the pool's.
        assert_eq!(seen[1]["sessionId"], "other");
        // A non-object payload is passed through untouched.
        assert_eq!(seen[2], json!("plain"));
    }

    struct SharedRuntimeConnector {
        runtimes: Mutex<Vec<Arc<FakeRuntime>>>,
    }

    #[async_trait]
    impl RuntimeConnector for SharedRuntimeConnector {
        async fn connect(
            &self,
            _cfg: DshConfig,
            _handler: Arc<dyn ServerRequestHandler>,
        ) -> Result<Arc<dyn HarnessRuntime>, CoreError> {
            let runtime = Arc::new(FakeRuntime {
                prompts: AtomicUsize::new(0),
                shutdowns: AtomicUsize::new(0),
            });
            self.runtimes.lock().await.push(runtime.clone());
            Ok(runtime)
        }
    }

    #[tokio::test]
    async fn evict_stops_only_the_named_session_and_starts_fresh_afterwards() {
        let connector = Arc::new(SharedRuntimeConnector {
            runtimes: Mutex::new(Vec::new()),
        });
        let pool = DshPool::with_connector(
            DshConfig::for_session(Path::new("/srv"), "seed", "m"),
            4,
            Duration::from_secs(60),
            no_bridge(),
            connector.clone(),
        );
        pool.acquire("s1").await.expect("runtime");
        pool.acquire("s2").await.expect("runtime");
        assert!(pool.evict("s1").await);
        assert_eq!(pool.len().await, 1);
        {
            let runtimes = connector.runtimes.lock().await;
            assert_eq!(runtimes[0].shutdowns.load(Ordering::SeqCst), 1);
            assert_eq!(runtimes[1].shutdowns.load(Ordering::SeqCst), 0);
        }
        // A second evict is a no-op, not a second shutdown.
        assert!(!pool.evict("s1").await);
        assert_eq!(
            connector.runtimes.lock().await[0]
                .shutdowns
                .load(Ordering::SeqCst),
            1
        );
        // The next acquire for the same session is a cold start.
        pool.acquire("s1").await.expect("runtime");
        assert_eq!(connector.runtimes.lock().await.len(), 3);
    }

    #[tokio::test]
    async fn set_max_trims_idle_runtimes_in_lru_order_and_keeps_active_leases() {
        let connector = Arc::new(SharedRuntimeConnector {
            runtimes: Mutex::new(Vec::new()),
        });
        let pool = DshPool::with_connector(
            DshConfig::for_session(Path::new("/srv"), "seed", "m"),
            3,
            Duration::from_secs(60),
            no_bridge(),
            connector.clone(),
        );
        let active = pool.acquire_lease("active").await.expect("runtime");
        tokio::time::sleep(Duration::from_millis(2)).await;
        pool.acquire("idle-old").await.expect("runtime");
        tokio::time::sleep(Duration::from_millis(2)).await;
        pool.acquire("idle-new").await.expect("runtime");

        // The active lease is the oldest entry, but must survive; LRU skips it
        // and reclaims the oldest idle runtime instead.
        assert_eq!(pool.set_max(2).await, 1);
        assert_eq!(pool.max().await, 2);
        assert!(pool.contains("active").await);
        assert!(!pool.contains("idle-old").await);
        assert!(pool.contains("idle-new").await);
        {
            let runtimes = connector.runtimes.lock().await;
            assert_eq!(runtimes[0].shutdowns.load(Ordering::SeqCst), 0);
            assert_eq!(runtimes[1].shutdowns.load(Ordering::SeqCst), 1);
            assert_eq!(runtimes[2].shutdowns.load(Ordering::SeqCst), 0);
        }

        // Zero is still clamped to one, and the remaining idle runtime is
        // reclaimed while the active lease is preserved.
        assert_eq!(pool.set_max(0).await, 1);
        assert_eq!(pool.max().await, 1);
        assert!(pool.contains("active").await);
        assert!(!pool.contains("idle-new").await);
        drop(active);
        assert_eq!(pool.len().await, 1);
    }

    #[tokio::test]
    async fn set_max_tracks_over_limit_leases_until_they_release() {
        let connector = Arc::new(SharedRuntimeConnector {
            runtimes: Mutex::new(Vec::new()),
        });
        let pool = DshPool::with_connector(
            DshConfig::for_session(Path::new("/srv"), "seed", "m"),
            2,
            Duration::from_secs(60),
            no_bridge(),
            connector,
        );
        let first = pool.acquire_lease("s1").await.expect("runtime");
        let second = pool.acquire_lease("s2").await.expect("runtime");

        // Both are active: the ceiling drops immediately, but nothing is
        // interrupted and new sessions are refused.
        assert_eq!(pool.set_max(1).await, 0);
        assert_eq!(pool.len().await, 2);
        let err = pool
            .acquire("s3")
            .await
            .err()
            .expect("pool must enforce the new ceiling");
        assert!(
            err.to_string().contains("pool is full (1 runtimes)"),
            "{err}"
        );

        // Releasing a lease makes that runtime idle; a later refresh with the
        // same target trims it.
        drop(first);
        assert_eq!(pool.set_max(1).await, 1);
        assert_eq!(pool.len().await, 1);
        assert!(pool.contains("s2").await);
        assert!(!pool.contains("s1").await);

        // Widening takes effect immediately, with no restart.
        assert_eq!(pool.set_max(2).await, 0);
        assert!(pool.acquire("s3").await.is_ok());
        drop(second);
    }

    struct GatedConnector {
        gate_prefix: &'static str,
        entered: tokio::sync::Semaphore,
        release: tokio::sync::Semaphore,
        runtimes: Mutex<Vec<Arc<FakeRuntime>>>,
    }

    impl GatedConnector {
        fn new(gate_prefix: &'static str) -> Self {
            Self {
                gate_prefix,
                entered: tokio::sync::Semaphore::new(0),
                release: tokio::sync::Semaphore::new(0),
                runtimes: Mutex::new(Vec::new()),
            }
        }

        async fn wait_entered(&self) {
            self.entered
                .acquire()
                .await
                .expect("entered semaphore stays open")
                .forget();
        }

        fn release(&self, permits: usize) {
            self.release.add_permits(permits);
        }
    }

    #[async_trait]
    impl RuntimeConnector for GatedConnector {
        async fn connect(
            &self,
            cfg: DshConfig,
            _handler: Arc<dyn ServerRequestHandler>,
        ) -> Result<Arc<dyn HarnessRuntime>, CoreError> {
            if cfg.session.starts_with(self.gate_prefix) {
                self.entered.add_permits(1);
                self.release
                    .acquire()
                    .await
                    .expect("release semaphore stays open")
                    .forget();
            }
            let runtime = Arc::new(FakeRuntime {
                prompts: AtomicUsize::new(0),
                shutdowns: AtomicUsize::new(0),
            });
            self.runtimes.lock().await.push(runtime.clone());
            Ok(runtime)
        }
    }

    fn gated_pool(connector: Arc<GatedConnector>, max: usize) -> Arc<DshPool> {
        Arc::new(DshPool::with_connector(
            DshConfig::for_session(Path::new("/srv"), "seed", "m"),
            max,
            Duration::from_secs(60),
            no_bridge(),
            connector,
        ))
    }

    #[tokio::test]
    async fn set_max_keeps_inflight_connections_and_accounts_for_them_in_capacity() {
        let connector = Arc::new(GatedConnector::new("slow"));
        let pool = gated_pool(connector.clone(), 3);
        pool.acquire("idle-old").await.expect("runtime");
        tokio::time::sleep(Duration::from_millis(2)).await;
        pool.acquire("idle-new").await.expect("runtime");

        let connecting = {
            let pool = pool.clone();
            tokio::spawn(async move { pool.acquire("slow").await })
        };
        connector.wait_entered().await;

        // Shrinking counts the in-flight connection, so it trims an idle runtime.
        assert_eq!(pool.set_max(2).await, 1);
        assert_eq!(pool.max().await, 2);
        assert!(!pool.contains("idle-old").await);
        assert!(pool.contains("idle-new").await);
        let err = pool
            .acquire("blocked")
            .await
            .err()
            .expect("the connecting slot is taken");
        assert!(
            err.to_string().contains("pool is full (2 runtimes)"),
            "{err}"
        );
        {
            let runtimes = connector.runtimes.lock().await;
            assert_eq!(runtimes.len(), 2);
            assert_eq!(runtimes[0].shutdowns.load(Ordering::SeqCst), 1);
            assert_eq!(runtimes[1].shutdowns.load(Ordering::SeqCst), 0);
        }

        connector.release(1);
        let slow = connecting.await.expect("task").expect("connect completes");
        assert!(pool.contains("slow").await);
        assert_eq!(pool.len().await, 2);
        let _ = slow;
        {
            let runtimes = connector.runtimes.lock().await;
            assert_eq!(runtimes.len(), 3);
            assert_eq!(runtimes[2].shutdowns.load(Ordering::SeqCst), 0);
        }
    }

    #[tokio::test]
    async fn set_max_never_cancels_inflight_connections_even_when_over_limit() {
        let connector = Arc::new(GatedConnector::new("s"));
        let pool = gated_pool(connector.clone(), 2);
        let first = {
            let pool = pool.clone();
            tokio::spawn(async move { pool.acquire("s1").await })
        };
        connector.wait_entered().await;
        let second = {
            let pool = pool.clone();
            tokio::spawn(async move { pool.acquire("s2").await })
        };
        connector.wait_entered().await;

        // Both in-flight connections survive a shrink even though the pool is
        // then over its new ceiling: cancelling either would fail a live user.
        assert_eq!(pool.set_max(1).await, 0);
        assert_eq!(pool.max().await, 1);
        assert!(pool.is_empty().await);
        let err = pool
            .acquire("s3")
            .await
            .err()
            .expect("pool must refuse while over the ceiling");
        assert!(
            err.to_string().contains("pool is full (1 runtimes)"),
            "{err}"
        );

        connector.release(2);
        let first = first.await.expect("task").expect("first connects");
        let second = second.await.expect("task").expect("second connects");
        assert_eq!(pool.len().await, 2);
        assert!(pool.contains("s1").await);
        assert!(pool.contains("s2").await);
        assert_eq!(
            connector.runtimes.lock().await[0]
                .shutdowns
                .load(Ordering::SeqCst),
            0
        );

        // Both connections are idle now: a later refresh trims one runtime
        // down to the new ceiling without touching the other.
        let _ = (first, second);
        assert_eq!(pool.set_max(1).await, 1);
        assert_eq!(pool.len().await, 1);
        let shutdowns: Vec<usize> = connector
            .runtimes
            .lock()
            .await
            .iter()
            .map(|runtime| runtime.shutdowns.load(Ordering::SeqCst))
            .collect();
        assert_eq!(shutdowns.iter().filter(|count| **count == 1).count(), 1);
        assert_eq!(shutdowns.iter().filter(|count| **count == 0).count(), 1);
    }

    #[tokio::test]
    async fn a_second_lease_on_one_runtime_counts_both_holders() {
        let connector = Arc::new(CountingConnector {
            calls: AtomicUsize::new(0),
            homes: Mutex::new(Vec::new()),
            fail: false,
        });
        let pool = pool(connector.clone(), 2, Duration::from_secs(60));
        let first = pool.acquire_lease("s1").await.expect("runtime");
        let second = pool.acquire_lease("s1").await.expect("runtime");
        assert_eq!(connector.calls.load(Ordering::SeqCst), 1);
        assert_eq!(pool.len().await, 1);
        drop((first, second));
        assert_eq!(pool.set_max(1).await, 0);
    }

    #[tokio::test]
    async fn waiters_share_one_inflight_connect() {
        let connector = Arc::new(GatedConnector::new("same"));
        let pool = gated_pool(connector.clone(), 4);
        let first = tokio::spawn({
            let pool = pool.clone();
            async move { pool.acquire("same").await }
        });
        connector.wait_entered().await;
        let second = tokio::spawn({
            let pool = pool.clone();
            async move { pool.acquire("same").await }
        });
        // Give the waiter a chance to observe `connecting` and wait on the gate.
        tokio::time::sleep(Duration::from_millis(20)).await;
        connector.release(1);
        assert!(first.await.expect("task").is_ok());
        assert!(second.await.expect("task").is_ok());
        assert_eq!(connector.runtimes.lock().await.len(), 1);
    }

    #[tokio::test]
    async fn fencing_during_connect_shuts_the_new_runtime_down() {
        let connector = Arc::new(GatedConnector::new("slow"));
        let pool = gated_pool(connector.clone(), 2);
        let task = tokio::spawn({
            let pool = pool.clone();
            async move { pool.acquire("slow").await }
        });
        connector.wait_entered().await;
        pool.set_accepting(false);
        connector.release(1);
        let err = task.await.expect("task").err().expect("fenced mid-connect");
        assert!(err.to_string().contains("not accepting"), "{err}");
        assert_eq!(
            connector.runtimes.lock().await[0]
                .shutdowns
                .load(Ordering::SeqCst),
            1
        );
        assert!(pool.is_empty().await);
    }

    #[tokio::test]
    async fn a_poisoned_timestamp_does_not_block_trimming() {
        let connector = Arc::new(CountingConnector {
            calls: AtomicUsize::new(0),
            homes: Mutex::new(Vec::new()),
            fail: false,
        });
        let pool = pool(connector, 2, Duration::from_secs(60));
        pool.acquire("s1").await.expect("runtime");
        pool.acquire("s2").await.expect("runtime");
        let poisoned = {
            let state = pool.state.lock().await;
            state.entries.get("s1").unwrap().last_used.clone()
        };
        let _ = std::thread::spawn(move || {
            let _guard = poisoned.lock().unwrap();
            panic!("poison the last-used timestamp");
        })
        .join();
        assert_eq!(pool.set_max(1).await, 1);
        assert!(pool.contains("s1").await);
        assert!(!pool.contains("s2").await);
    }

    #[tokio::test]
    async fn removing_a_volume_requires_an_idle_session() {
        struct VolumeSandbox {
            removed: AtomicUsize,
        }

        #[async_trait]
        impl agent_sandbox::Sandbox for VolumeSandbox {
            async fn spawn(
                &self,
                _spec: &agent_sandbox::ExecSpec,
            ) -> Result<agent_sandbox::SandboxHandle, agent_sandbox::SandboxError> {
                Err(agent_sandbox::SandboxError::Unsupported("fake".into()))
            }

            async fn exec(
                &self,
                _handle: &agent_sandbox::SandboxHandle,
                _cmd: &[String],
            ) -> Result<agent_sandbox::ExecOutput, agent_sandbox::SandboxError> {
                Err(agent_sandbox::SandboxError::Unsupported("fake".into()))
            }

            async fn destroy(
                &self,
                _handle: agent_sandbox::SandboxHandle,
            ) -> Result<(), agent_sandbox::SandboxError> {
                Ok(())
            }

            async fn remove_volume(&self, _name: &str) -> Result<(), agent_sandbox::SandboxError> {
                self.removed.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }

        let connector = Arc::new(CountingConnector {
            calls: AtomicUsize::new(0),
            homes: Mutex::new(Vec::new()),
            fail: false,
        });
        let pool = pool(connector, 2, Duration::from_secs(60));
        let sandbox = VolumeSandbox {
            removed: AtomicUsize::new(0),
        };
        let spec = agent_sandbox::ExecSpec::command(vec!["true".into()]);
        assert!(sandbox.spawn(&spec).await.is_err());
        let handle = agent_sandbox::SandboxHandle { id: "v".into() };
        assert!(sandbox.exec(&handle, &["true".into()]).await.is_err());
        sandbox.destroy(handle).await.unwrap();

        pool.acquire_lease("live").await.expect("runtime");
        assert!(!pool
            .remove_volume_if_idle("live", &sandbox, "v")
            .await
            .unwrap());
        assert_eq!(sandbox.removed.load(Ordering::SeqCst), 0);
        assert!(pool
            .remove_volume_if_idle("idle", &sandbox, "v")
            .await
            .unwrap());
        assert_eq!(sandbox.removed.load(Ordering::SeqCst), 1);
    }

    struct StagingTransport {
        staged: std::sync::Mutex<Vec<agent_core::seams::WorkspaceFile>>,
    }

    #[async_trait]
    impl crate::transport::RpcTransport for StagingTransport {
        async fn send_line(&self, _line: &str) -> Result<(), CoreError> {
            Ok(())
        }

        async fn recv_line(&self) -> Result<Option<String>, CoreError> {
            Ok(None)
        }

        async fn close(&self) -> Result<(), CoreError> {
            Ok(())
        }

        async fn stage_files(
            &self,
            files: &[agent_core::seams::WorkspaceFile],
        ) -> Result<(), CoreError> {
            self.staged.lock().unwrap().extend_from_slice(files);
            Ok(())
        }
    }

    #[tokio::test]
    async fn dsh_runtime_stages_files_through_its_transport() {
        let transport = Arc::new(StagingTransport {
            staged: std::sync::Mutex::new(Vec::new()),
        });
        let runtime = DshRuntime {
            client: crate::rpc::RpcClient::new(transport.clone()),
            cfg: DshConfig::for_session(Path::new("/srv"), "s1", "m"),
        };
        runtime
            .stage_files(&[agent_core::seams::WorkspaceFile {
                name: "test.md".into(),
                bytes: b"# note".to_vec(),
            }])
            .await
            .unwrap();
        let staged = transport.staged.lock().unwrap().clone();
        assert_eq!(staged.len(), 1);
        assert_eq!(staged[0].name, "test.md");

        // The trait's default is a no-op for runtimes that own no workspace.
        let plain = FakeRuntime {
            prompts: AtomicUsize::new(0),
            shutdowns: AtomicUsize::new(0),
        };
        plain.stage_files(&[]).await.unwrap();
        transport.send_line("").await.unwrap();
        assert!(transport.recv_line().await.unwrap().is_none());
        transport.close().await.unwrap();
    }
}
