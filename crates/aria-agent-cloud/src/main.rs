//! `aria-agent` binary — CLI parsing and process startup. All request handling,
//! storage, plugin assembly and upgrade logic lives in the library
//! (`aria_agent_cloud`).
//!
//! This file is **excluded from the coverage gate**: it is the process entry
//! point (`main` / `run` / `cmd_*`) and signal/stdio interaction, neither of
//! which can be exercised in-process.

use std::collections::HashMap;
use std::io::{self, IsTerminal};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use agent_core::seams::{
    shared_skill_catalog, ApprovalBroker, AutoAllow, DenyAll, NoQuestions, PermissionPreset,
    PlaybookStore, RsiConfig, RsiScope,
};
use agent_core::{gateway_api_key, gateway_base_url, gateway_model, ModelClient, OpenAiModel};
use agent_sandbox::Sandbox;
use aria_agent_cloud::app::{AppState, DEFAULT_MODEL};
use aria_agent_cloud::cli_config;
use aria_agent_cloud::context::PgContextStore;
use aria_agent_cloud::rsi_rerun::ModelRerunProbe;
use aria_agent_cloud::store::{ensure_schema, PgStore};
use aria_agent_cloud::{build_router, upgrade, KeyCache, Principal};
use aria_agent_dsh::{
    parse_filter_mode, DshAgentLoop, DshConfig, DshPool, SeamApprovalBridge, ThinkingFilterProxy,
};
use aria_agent_rsi::{DeterministicReflection, FilesystemSkillSink, RsiLedger, RsiSweep};
use clap::{ArgAction, Args, Parser, Subcommand};
use sqlx::postgres::PgPoolOptions;

use aria_agent_cloud::version::AGENT_VERSION;

#[derive(Parser)]
#[command(
    name = "aria-agent",
    about = "Agents Cloud API + CLI",
    version = AGENT_VERSION,
    arg_required_else_help = false,
    disable_version_flag = true
)]
struct Cli {
    /// Print version
    #[arg(short = 'v', long = "version", action = ArgAction::Version)]
    _version: (),
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Write CLI config (~/.ariacompute/agent-cli.yml)
    Setup(SetupArgs),
    /// Replace this CLI + libaria-agent_ffi from Releases
    Upgrade {
        /// Target version (default: latest stable)
        version: Option<String>,
        /// Override the upgrade_url from config
        #[arg(long)]
        url: Option<String>,
    },
    /// Start the cloud HTTP server
    Serve {
        /// Listen port (default: CLOUD_PORT env or 3000)
        #[arg(long)]
        port: Option<u16>,
    },
    /// Print version
    Version,
}

#[derive(Args)]
struct SetupArgs {
    /// Show CLI config status
    #[arg(long)]
    status: bool,
    /// Remove the CLI config file
    #[arg(long)]
    clear: bool,
}

#[tokio::main]
async fn main() {
    if let Err(e) = run().await {
        eprintln!("{e}");
        std::process::exit(1);
    }
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    match cli.command {
        Some(Command::Setup(args)) => cmd_setup(args)?,
        Some(Command::Upgrade { version, url }) => {
            let cfg = cli_config::load_cli_config()?;
            let upgrade_url = upgrade::resolve_upgrade_url(url.as_deref(), &cfg.upgrade_url)?;
            let targets = upgrade::InstallTargets {
                staging_root: cli_config::ensure_aria_home()?,
                cli_dest: std::env::current_exe()?,
                lib_dir: cli_config::lib_dir()?,
            };
            upgrade::upgrade_into(
                &targets,
                &upgrade_url,
                None,
                version.as_deref(),
                AGENT_VERSION,
            )
            .await?;
        }
        Some(Command::Serve { port }) => cmd_serve(resolve_port(port)).await?,
        None => cmd_serve(resolve_port(None)).await?,
        Some(Command::Version) => println!("aria-agent {AGENT_VERSION}"),
    }
    Ok(())
}

fn cmd_setup(args: SetupArgs) -> Result<(), Box<dyn std::error::Error>> {
    if args.status {
        return cmd_setup_status();
    }
    if args.clear {
        return cmd_setup_clear();
    }

    // The Releases source is configured only via interactive mode.
    let upgrade_url = if std::io::stdin().is_terminal() {
        let ans = prompt("Releases source (1=github, 2=gitee) [1]: ")?;
        match ans.trim() {
            "" | "1" | "github" | "gh" => cli_config::upgrade_url_for_site("github"),
            "2" | "gitee" => cli_config::upgrade_url_for_site("gitee"),
            other => {
                return Err(format!("unknown source: {other} (expected github or gitee)").into())
            }
        }
    } else {
        // Non-interactive: fall back to the GitHub default.
        cli_config::upgrade_url_for_site("github")
    };

    let path = cli_config::save_cli_config(&cli_config::AgentCliConfig {
        upgrade_url: upgrade_url.clone(),
    })?;
    println!("wrote {} (upgrade_url={upgrade_url})", path.display());
    Ok(())
}

/// Read one line from stdin (used by interactive `setup`).
fn prompt(q: &str) -> io::Result<String> {
    use std::io::Write;
    print!("{q}");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    Ok(line)
}

/// `aria-agent setup --status`: print where the CLI config lives + its values.
fn cmd_setup_status() -> Result<(), Box<dyn std::error::Error>> {
    let path = cli_config::cli_config_path()?;
    if path.exists() {
        println!("config: {}", path.display());
        let cli = cli_config::load_cli_config()?;
        if cli.upgrade_url.is_empty() {
            println!("upgrade_url: (not set)");
        } else {
            println!("upgrade_url: {}", cli.upgrade_url);
        }
    } else {
        println!(
            "config: {} (missing; run `aria-agent setup`)",
            path.display()
        );
    }
    println!("lib: {}", cli_config::lib_dir()?.display());
    Ok(())
}

/// `aria-agent setup --clear`: delete the CLI config file.
fn cmd_setup_clear() -> Result<(), Box<dyn std::error::Error>> {
    match cli_config::clear_cli_config()? {
        Some(path) => println!("cleared {}", path.display()),
        None => println!("(nothing to clear)"),
    }
    Ok(())
}

/// Resolve the cloud listen port: explicit `--port`, else `CLOUD_PORT` env (from
/// `.env`), else 3000.
fn resolve_port(explicit: Option<u16>) -> u16 {
    if let Some(p) = explicit {
        return p;
    }
    std::env::var("CLOUD_PORT")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(3000)
}

/// Parse an unsigned environment value, falling back to `default`.
fn env_u64(key: &str, default: u64) -> u64 {
    std::env::var(key)
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(default)
}

/// Parse a boolean environment value (`1`/`true`/`yes`/`on`), else `default`.
fn env_flag(key: &str, default: bool) -> bool {
    match std::env::var(key) {
        Ok(raw) => matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        Err(_) => default,
    }
}

/// Map the shared permission preset onto dsh's `sdk` profile presets.
fn dsh_permission_mode(preset: PermissionPreset) -> &'static str {
    match preset {
        PermissionPreset::ReadOnly => "read-only",
        PermissionPreset::WorkspaceWrite => "workspace-write",
        PermissionPreset::FullAccess => "danger-full-access",
    }
}

/// A2A deployment configuration (`A2A_DEFAULT_AGENT` / `A2A_PUBLIC_URL` /
/// `A2A_CARDS_FILE` / `A2A_PUSH_ALLOW_HOSTS`).
///
/// A card's `url` cannot be inferred from the request, so a missing
/// `A2A_PUBLIC_URL` falls back to a loopback origin and says so: discovery still
/// works on this host, and the operator is told why a remote orchestrator would
/// be given an unreachable address. A malformed `A2A_CARDS_FILE` is a boot error
/// rather than a silently ignored one. Push targets must be public; an operator
/// that pushes into its own network lists those hosts in
/// `A2A_PUSH_ALLOW_HOSTS` and hears about it at boot.
fn a2a_config_from_env(port: u16) -> Result<aria_agent_cloud::A2aConfig, String> {
    let default_agent = std::env::var("A2A_DEFAULT_AGENT")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    let public_url = match std::env::var("A2A_PUBLIC_URL") {
        Ok(raw) if !raw.trim().is_empty() => raw.trim().trim_end_matches('/').to_string(),
        _ => {
            let fallback = format!("http://127.0.0.1:{port}");
            tracing::warn!(
                public_url = %fallback,
                "A2A_PUBLIC_URL is not set: cards advertise a loopback origin that a \
                 remote orchestrator cannot reach"
            );
            fallback
        }
    };
    let cards = match std::env::var("A2A_CARDS_FILE") {
        Ok(path) if !path.trim().is_empty() => {
            let raw = std::fs::read_to_string(path.trim())
                .map_err(|e| format!("A2A_CARDS_FILE `{path}`: {e}"))?;
            aria_agent_cloud::a2a::card::CardOverrides::from_json(&raw)?
        }
        _ => Default::default(),
    };
    if default_agent.is_none() {
        tracing::warn!(
            "A2A_DEFAULT_AGENT is not set: `/a2a` and `/.well-known/agent-card.json` \
             answer agent_not_found (the per-agent routes still work)"
        );
    }
    let push_raw = std::env::var("A2A_PUSH_ALLOW_HOSTS").unwrap_or_default();
    let push_targets = aria_agent_cloud::a2a::push::PushTargets::from_csv(&push_raw);
    if !push_raw.trim().is_empty() {
        // An escape hatch, not a default: say so once at boot.
        tracing::warn!(
            allow = %push_raw.trim(),
            "a2a: A2A_PUSH_ALLOW_HOSTS lets push notifications reach these \
             non-public targets"
        );
    }
    Ok(aria_agent_cloud::A2aConfig {
        default_agent,
        public_url,
        cards,
        push_targets,
    })
}

async fn cmd_serve(port: u16) -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    // Prefer CLI config from ~/.ariacompute/agent-cli.yml.
    let _ = cli_config::ensure_aria_home();
    let cli = cli_config::load_cli_config()?;
    if cli.upgrade_url.is_empty() {
        tracing::info!("agent-cli: no upgrade_url configured (run `aria-agent setup`)");
    } else {
        tracing::info!("agent-cli: upgrade_url={}", cli.upgrade_url);
    }
    // Expose the installed libaria-agent_ffi to native SDKs unless overridden.
    if std::env::var("ARIA_AGENT_FFI_LIB").is_err() {
        if let Ok(lib) = cli_config::lib_dir() {
            std::env::set_var("ARIA_AGENT_FFI_LIB", lib);
        }
    }

    let db_url = std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgres://postgres:postgres@localhost:5432/agent".into());
    let pool = PgPoolOptions::new()
        .max_connections(5)
        .connect(&db_url)
        .await?;
    ensure_schema(&pool).await?;

    // Context memory is Postgres-backed (`context_fragments`, pgvector) and
    // sharded per principal — no local/embedded store is opened here.
    tracing::info!("context: postgres + pgvector (per-principal scoping)");

    // In-memory API-key resolution cache (TTL-gated; revoked keys are purged).
    let key_cache_ttl = std::env::var("API_KEY_CACHE_TTL_SEC")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(60);
    let key_cache = KeyCache::new(Duration::from_secs(key_cache_ttl));
    // Real model for production; tests inject a stub via `make_model`.
    let make_model: aria_agent_cloud::MakeModel =
        Arc::new(|| Box::new(OpenAiModel::new(DEFAULT_MODEL)) as Box<dyn ModelClient>);
    // Tool execution goes through the pluggable sandbox seam. Docker is the
    // default backend (ADR-0003); the run body may still select kata/cube/browser.
    let make_sandbox: aria_agent_cloud::MakeSandbox =
        Arc::new(|| Arc::new(agent_sandbox::DockerSandbox::new()) as Arc<dyn Sandbox>);
    // Tenant-scoped Postgres context stores.
    let context_pool = pool.clone();
    let make_context: aria_agent_cloud::MakeContext = Arc::new(move |p| {
        PgContextStore::new(context_pool.clone(), p.id.clone())
            as Arc<dyn agent_core::context::ContextStore>
    });

    // --- Turn runtime: DeepSeek Harness by default (ADR-0019) ---
    // The operator may pin `AGENT_HARNESS=native`; anything else is validated by
    // `default_agent_loop` at construction time (never a silent fallback).
    if std::env::var("AGENT_HARNESS").is_err() {
        std::env::set_var("AGENT_HARNESS", "dsh");
    }
    let harness_name = aria_agent_cloud::app::harness_from_env();
    // Deployment tool policy, resolved once and validated here: a typo must fail
    // the process, not silently narrow every turn back to `workspace_write`
    // (ADR-0029). `agent_config` re-reads the same value per run.
    let permission_preset = aria_agent_cloud::app::permission_preset_from_env()
        .map_err(|e| format!("AGENT_PERMISSION_PRESET: {e}"))?
        .unwrap_or_else(|| agent_core::AgentConfig::default().permission_preset);
    tracing::info!(preset = %permission_preset, "tool-permission preset in force");
    if permission_preset == PermissionPreset::FullAccess.as_str() {
        if harness_name == "native" {
            tracing::warn!(
                "tool-permission preset `danger_full_access` on the native harness: tool \
                 calls run in this process with the workspace-root restriction lifted"
            );
        } else {
            tracing::warn!(
                "tool-permission preset `danger_full_access`: the harness runs tools with no \
                 inner sandbox, so the container is the only boundary (ADR-0029)"
            );
        }
    }
    // One pool registry per process, shared by two consumers: the harness factory
    // (a tenant reuses its pool) and `cancel_harness` (an A2A cancel evicts just
    // that one session's runtime, which for dsh *is* its container).
    let pools: aria_agent_cloud::dsh_reclaim::DshPoolRegistry =
        Arc::new(std::sync::Mutex::new(HashMap::new()));
    // Created only when the sandboxed dsh runtime is enabled; the admin
    // reclaim endpoint answers 503 otherwise.
    let mut dsh_reclaimer: Option<Arc<aria_agent_cloud::dsh_reclaim::DshReclaimer>> = None;
    let mut sandbox_backend: Option<Arc<dyn Sandbox>> = None;
    // The A2A runtime is created before the factory: dsh's approval/question
    // requests are routed through `RoutingBridge` to whichever A2A task parks on
    // that session (ADR-0028).
    let a2a_runtime = Arc::new(aria_agent_cloud::a2a::runtime::A2aRuntime::new());
    let make_harness: Option<aria_agent_cloud::app::MakeHarness> = if harness_name == "native" {
        None
    } else {
        let dsh_root = std::env::var("DSH_HOME_ROOT").unwrap_or_else(|_| ".aria/dsh".into());
        let pool_sizing = aria_agent_cloud::dsh_pool_sizing::DshPoolSizingConfig::from_env()
            .map_err(|e| format!("dsh pool sizing configuration: {e}"))?;
        let idle = Duration::from_secs(env_u64("DSH_IDLE_TTL_SEC", 900));
        let bin = std::env::var("DSH_BIN").ok();
        // External dsh plugins are installed once into a golden profile seed
        // (ADR-0030): `DSH_PLUGINS` accepts `file:` bundles and registry specs,
        // while `DSH_PLUGIN_SEED` points at a pre-baked seed directory.
        let (plugin_seed_dir, plugin_seed_explicit) = aria_agent_dsh::resolve_seed_dir(
            std::env::var("DSH_PLUGIN_SEED").ok().as_deref(),
            &PathBuf::from(&dsh_root),
        );
        let plugin_specs =
            aria_agent_dsh::PluginSpec::parse_list(std::env::var("DSH_PLUGINS").ok().as_deref())
                .map_err(|e| e.to_string())?;
        let plugin_seed = if !plugin_specs.is_empty() {
            let seed_bin = bin.clone().unwrap_or_else(|| "dsh".to_string());
            let pnpm = std::env::var("DSH_PLUGIN_PNPM_COMMAND").ok();
            let env = aria_agent_dsh::seed_env_from_process(&plugin_seed_dir, pnpm.as_deref())
                .map_err(|e| e.to_string())?;
            let seed = aria_agent_dsh::prepare_seed(
                &plugin_specs,
                &plugin_seed_dir,
                &seed_bin,
                &env,
                &aria_agent_dsh::ProcessSeedRunner,
            )
            .map_err(|e| {
                format!("{e}; install pnpm or set DSH_PRIMARY_RUNTIME / DSH_PLUGIN_PNPM_COMMAND")
            })?;
            tracing::info!(
                specs = plugin_specs.len(),
                dir = %plugin_seed_dir.display(),
                "dsh plugin seed ready (installed or reused)"
            );
            Some(seed)
        } else {
            match aria_agent_dsh::load_existing_seed(&plugin_seed_dir, plugin_seed_explicit)
                .map_err(|e| format!("dsh plugin seed: {e}"))?
            {
                Some(seed) => {
                    tracing::info!(dir = %plugin_seed_dir.display(), "dsh plugin seed loaded");
                    Some(seed)
                }
                None => None,
            }
        };
        // Intranet / private-CA gateways: one PEM bundle covers both the
        // thinking-filter proxy (control plane) and the harness (host or the
        // uploaded copy inside the sandbox). Fail at boot, not on turn one — and
        // fail on the *content*, not just the path: with
        // `DSH_THINKING_FILTER=disable` the filter's client is never built, so an
        // `is_file()` check let an empty/DER bundle through (v13 F2).
        let ca_cert = std::env::var("DSH_CA_CERT")
            .ok()
            .map(|raw| std::path::PathBuf::from(raw.trim()))
            .filter(|path| !path.as_os_str().is_empty());
        if let Some(path) = &ca_cert {
            aria_agent_dsh::validate_ca_bundle(path).map_err(|e| e.to_string())?;
        }
        // Both harnesses are configured from the same GATEWAY_* values.
        let model_override = gateway_model();
        let gateway_base = gateway_base_url();
        let gateway_key = gateway_api_key();
        // --- Sandboxed runtime (ADR-0027) ---
        // On by default: with `harness = dsh` the harness executes the tools, so
        // the host process would *be* the boundary. `DSH_SANDBOX=0` is the
        // explicit, logged escape hatch.
        let sandboxed = aria_agent_cloud::dsh_sandbox::SandboxedDshConfig::from_env()
            .map_err(|e| format!("dsh sandbox configuration: {e}"))?;
        if let Some(cfg) = &sandboxed {
            let backend: Arc<dyn Sandbox> = Arc::new(agent_sandbox::DockerSandbox::new());
            aria_agent_cloud::dsh_sandbox::preflight(backend.as_ref(), cfg)
                .await
                .map_err(|e| format!("dsh sandbox preflight: {e}"))?;
            tracing::info!(
                image = %cfg.image,
                mount = ?cfg.mount,
                root = %cfg.root,
                "dsh runs in a sandbox container (volume-backed session workspace)"
            );
            let reclaim_cfg = aria_agent_cloud::dsh_reclaim::DshReclaimConfig::from_env()
                .map_err(|e| format!("dsh reclaim configuration: {e}"))?;
            let reclaimer = Arc::new(aria_agent_cloud::dsh_reclaim::DshReclaimer::new(
                backend.clone(),
                pools.clone(),
                pool.clone(),
                reclaim_cfg,
            ));
            tracing::info!(
                instance = %reclaimer.instance_id(),
                heartbeat_sec = reclaimer.config().heartbeat_interval.as_secs(),
                stale_sec = reclaimer.config().owner_stale_after.as_secs(),
                grace_sec = reclaimer.config().creation_grace.as_secs(),
                scan_sec = reclaimer.config().scan_interval.as_secs(),
                orphan_age_factor = reclaimer.config().orphan_age_factor,
                "dsh sandbox reclaim heartbeat and built-in scan started"
            );
            tokio::spawn(reclaimer.clone().heartbeat_loop());
            // The admin route stays available for an agenthub-triggered pass;
            // this loop makes a compose-only deployment reclaim on its own.
            tokio::spawn(reclaimer.clone().reclaim_loop());
            dsh_reclaimer = Some(reclaimer);
            sandbox_backend = Some(backend);
        } else {
            tracing::warn!(
                "DSH_SANDBOX=0: the dsh session runs on the host; dsh's permission \
                 preset is the only boundary (ADR-0019)"
            );
            if permission_preset == PermissionPreset::FullAccess.as_str() {
                tracing::warn!(
                    "the host session also has `danger_full_access`: shell tools run \
                     directly on this machine with no inner sandbox (ADR-0029)"
                );
            }
        }
        // `deepseek-official` cannot replay an Anthropic `redacted_thinking`
        // block (second turn => UNSUPPORTED_CONTENT). With
        // `DSH_THINKING_FILTER=enable` (the default) dsh talks to a proxy that
        // strips the block in both directions; `disable` connects straight to the
        // gateway, for a dsh build whose adapter handles it.
        let thinking_filter =
            parse_filter_mode(std::env::var("DSH_THINKING_FILTER").ok().as_deref())?;
        // Parse the request-rewrite knobs at boot in every mode, not only when
        // the proxy starts: with `DSH_THINKING_FILTER=disable` or an empty
        // `GATEWAY_BASE_URL` no proxy is constructed, yet a malformed value
        // must still fail boot and a configured-but-inert knob must be logged
        // (v30 N30-2).
        let (rewrite_max_tokens_cap, rewrite_reasoning_effort, rewrite_stream_retries) =
            aria_agent_dsh::parse_rewrite_options_from_env().map_err(|e| e.to_string())?;
        let rewrite_configured = rewrite_max_tokens_cap.is_some()
            || rewrite_reasoning_effort.is_some()
            || rewrite_stream_retries > 0;
        let proxy_active = thinking_filter
            && gateway_base
                .as_deref()
                .is_some_and(|base| !base.trim().is_empty());
        if rewrite_configured && !proxy_active {
            tracing::warn!(
                ?rewrite_max_tokens_cap,
                ?rewrite_reasoning_effort,
                rewrite_stream_retries,
                "thinking filter rewrite knobs are ignored (filter disabled or GATEWAY_BASE_URL empty)"
            );
        }
        // Intranet diagnostic: with the filter disabled, a sandboxed dsh dials the
        // gateway itself on the governed network, so the env bootstrap policy
        // must allow that host. A tenant row can still allow it, so this warns
        // instead of failing a boot that may be perfectly serviceable.
        if let Some(host) = gateway_base
            .as_deref()
            .and_then(aria_agent_cloud::dsh_sandbox::host_of)
        {
            let bootstrap = agent_governance::GovernanceConfig::from_agent_config(
                &agent_core::AgentConfig::default(),
            )
            .map_err(|e| format!("governance configuration: {e}"))?;
            if let Some(warning) = aria_agent_cloud::dsh_sandbox::gateway_egress_warning(
                Some(host),
                &bootstrap.egress,
                bootstrap.enforcement,
                thinking_filter,
                sandboxed.is_some(),
            ) {
                tracing::warn!(
                    %warning,
                    "dsh model gateway may be unreachable under the egress policy"
                );
            }
        }
        // A sandboxed harness cannot reach the control plane's loopback, so the
        // bind address is configurable and the advertised URL is separate.
        let filter_bind = std::env::var("DSH_THINKING_FILTER_BIND")
            .ok()
            .map(|raw| raw.trim().to_string())
            .filter(|raw| !raw.is_empty());
        let thinking_proxy = if thinking_filter {
            match gateway_base.as_deref().map(str::trim) {
                Some(base) if !base.is_empty() => {
                    let proxy = match filter_bind.as_deref() {
                        Some(raw) => {
                            let addr: std::net::SocketAddr = raw.parse().map_err(|_| {
                                format!(
                                    "DSH_THINKING_FILTER_BIND `{raw}` is not an address \
                                     (expected e.g. 0.0.0.0:8787)"
                                )
                            })?;
                            ThinkingFilterProxy::start_on_with_ca(base, addr, ca_cert.as_deref())
                                .await?
                        }
                        None => {
                            ThinkingFilterProxy::start_with_ca(base, ca_cert.as_deref()).await?
                        }
                    };
                    tracing::info!(
                        local = %proxy.local_base_url(),
                        "thinking filter proxy enabled (strips redacted_thinking)"
                    );
                    Some(proxy)
                }
                _ => {
                    // Nothing to proxy in stub/offline runs: keep the direct
                    // (empty) base instead of failing a boot that never calls a
                    // model.
                    tracing::info!(
                        "GATEWAY_BASE_URL is empty; dsh connects directly (no thinking filter)"
                    );
                    None
                }
            }
        } else {
            tracing::info!("DSH_THINKING_FILTER=disable: dsh connects to the gateway directly");
            None
        };
        // The proxy's accept loop runs in its own task, so the handle may be
        // dropped after the base URL is derived.
        let dsh_gateway_base = aria_agent_cloud::dsh_sandbox::thinking_filter_base(
            thinking_filter,
            sandboxed.is_some(),
            thinking_proxy
                .as_ref()
                .map(ThinkingFilterProxy::local_base_url)
                .as_deref(),
            std::env::var("DSH_THINKING_FILTER_URL").ok().as_deref(),
        )
        .map_err(|e| format!("thinking filter: {e}"))?
        .or_else(|| gateway_base.clone());
        // One pool per tenant: session homes never cross tenants (AGENTS rule 7).
        // Pool limits share one system-derived target. The sampler starts only
        // when dynamic sizing is enabled; a disabled controller still seeds
        // new pools from the resolved static ceiling.
        match pool_sizing.load_scope {
            aria_agent_cloud::dsh_pool_sizing::DshPoolLoadScope::Host => tracing::info!(
                max = pool_sizing.max,
                source = ?pool_sizing.max_source,
                min = pool_sizing.min,
                dynamic = pool_sizing.dynamic,
                sample_interval_sec = pool_sizing.sample_interval.as_secs(),
                load_scope = pool_sizing.load_scope.as_str(),
                "dsh pool sizing: host-wide CPU/memory (Compose dsh sandboxes are sibling containers outside this cgroup)"
            ),
            aria_agent_cloud::dsh_pool_sizing::DshPoolLoadScope::Container => tracing::warn!(
                max = pool_sizing.max,
                source = ?pool_sizing.max_source,
                min = pool_sizing.min,
                dynamic = pool_sizing.dynamic,
                sample_interval_sec = pool_sizing.sample_interval.as_secs(),
                load_scope = pool_sizing.load_scope.as_str(),
                "dsh pool sizing: container scope samples only the agent-cloud process cgroup; Docker dsh sandbox siblings are excluded"
            ),
        }
        let sizing = Arc::new(aria_agent_cloud::dsh_pool_sizing::DshPoolSizing::new(
            pools.clone(),
            pool_sizing.clone(),
            Arc::new(aria_agent_cloud::dsh_pool_sizing::SystemLoadSampler::new(
                pool_sizing.load_scope,
                aria_agent_cloud::dsh_pool_sizing::LoadPaths::default(),
            )),
        ));
        if pool_sizing.dynamic {
            // Establish the first target before tenant pools can be created.
            let _ = sizing.apply_once().await;
            tokio::spawn(sizing.clone().run_loop());
        }
        let sizing = sizing.clone();
        let pools = pools.clone();
        let a2a_runtime = a2a_runtime.clone();
        let sandbox_backend = sandbox_backend.clone();
        let reclaimer = dsh_reclaimer.clone();
        // Resources bound through agenthub are also handed to the dsh child as
        // an MCP server. The native loop has its own handlers; without this the
        // dsh loop only sees its 32 built-in tools and never calls agentmem.
        let hub_bridge_resources: Vec<String> = std::env::var("AGENTHUB_MCP_RESOURCES")
            .ok()
            .map(|raw| {
                raw.split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        // Keep `host.docker.internal` as-is: Compose maps it on the container
        // that runs the bridge, and the bridge client bypasses HTTP proxies.
        let hub_bridge_base = std::env::var("AGENTHUB_MCP_BRIDGE_BASE_URL")
            .ok()
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                std::env::var("AGENTHUB_BASE_URL")
                    .ok()
                    .map(|s| s.trim().trim_end_matches('/').to_string())
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or_default();
        let plugin_seed = plugin_seed.clone();
        Some(Arc::new(move |principal, cfg| {
            let tenant = principal.id.clone();
            let mut registry = pools.lock().expect("dsh pool registry poisoned");
            // Read the target while holding the registry lock: an apply pass
            // either sees this new pool or this pool sees the new target.
            let pool_max = sizing.current_limit();
            let pool = registry.entry(tenant.clone()).or_insert_with(|| {
                let preset = PermissionPreset::parse(&cfg.permission_preset)
                    .unwrap_or(PermissionPreset::WorkspaceWrite);
                // `approval_mode = "auto"` pre-approves what the *deployment*
                // allows. dsh asks before escalating a mutating call; under
                // `workspace_write` no inner backend exists, so that request is
                // literally "may I run unconfined?" — and only a deployment that
                // chose `danger_full_access` has said yes (ADR-0029). A2A tasks
                // still reach a human through `RoutingBridge` + `PausingHitl`.
                let approvals: Arc<dyn ApprovalBroker> = match (cfg.approval_mode.as_str(), preset)
                {
                    ("auto", PermissionPreset::FullAccess) => Arc::new(AutoAllow),
                    _ => Arc::new(DenyAll),
                };
                let fallback = Arc::new(SeamApprovalBridge::new(
                    approvals,
                    Arc::new(NoQuestions),
                    cfg.session.clone(),
                    preset,
                ));
                // A request that names a session with a parked A2A task goes to
                // that task; everything else keeps the deployment defaults.
                let bridge: Arc<dyn aria_agent_dsh::rpc::ServerRequestHandler> = Arc::new(
                    aria_agent_cloud::a2a::hitl::RoutingBridge::new(a2a_runtime.clone(), fallback),
                );
                let dsh_model = model_override
                    .as_deref()
                    .unwrap_or(cfg.model.as_str())
                    .to_string();
                let mut dsh = DshConfig::for_session(
                    &PathBuf::from(&dsh_root).join(&tenant),
                    &cfg.session,
                    &dsh_model,
                )
                // Records (and validates) the preset the deployment asked for.
                // dsh 0.2.x composes the session's own mode and ignores this in
                // `initialize` / `session/prompt`, so what actually decides is
                // the approval broker above — keep both in step (ADR-0029).
                .with_permission_mode(dsh_permission_mode(preset));
                if !hub_bridge_base.is_empty() {
                    dsh = dsh
                        .with_hub_mcp_resources(hub_bridge_resources.clone())
                        .with_env("AGENTHUB_MCP_BASE_URL", &hub_bridge_base)
                        .with_hub_mcp_api_key_provider(
                            aria_agent_cloud::hub_mcp::hub_bridge_key_from_env,
                        )
                        .with_env("AGENTHUB_MCP_RESOURCES", hub_bridge_resources.join(","));
                }
                if let Some(bin) = &bin {
                    dsh = dsh.with_bin(bin.clone());
                }
                if let Some(seed) = &plugin_seed {
                    dsh = dsh.with_plugin_seed(seed.clone());
                }
                // The child env is an allow-list: bridge the deployment's
                // GATEWAY_* values into the names dsh reads, never inheriting
                // the parent environment.
                dsh = dsh.with_gateway_env(
                    dsh_gateway_base.as_deref().unwrap_or_default(),
                    gateway_key.as_str(),
                );
                if let Some(sandboxed) = &sandboxed {
                    // The container is a sandbox session like any other: it joins
                    // the governed network, carries the tenant/session labels and
                    // reaches the internet only through the proxy.
                    let network =
                        Some(cfg.egress_network.clone()).filter(|name| !name.trim().is_empty());
                    let mut labels = vec![(
                        aria_agent_dsh::sandbox::TENANT_LABEL.to_string(),
                        tenant.clone(),
                    )];
                    if let Some(reclaimer) = &reclaimer {
                        labels.push((
                            aria_agent_dsh::sandbox::OWNER_LABEL.to_string(),
                            reclaimer.instance_id().to_string(),
                        ));
                    }
                    for (key, value) in sandboxed
                        .container_proxy_env(&cfg.egress_proxy_url, dsh_gateway_base.as_deref())
                    {
                        dsh = dsh.with_env(key, value);
                    }
                    let backend = sandbox_backend
                        .as_ref()
                        .expect("sandbox backend exists when dsh sandbox is enabled")
                        .clone();
                    dsh = dsh.with_sandbox(sandboxed.to_dsh_sandbox(backend, network, labels));
                }
                let pool = Arc::new(DshPool::new(dsh, pool_max, idle, bridge));
                if let Some(reclaimer) = &reclaimer {
                    pool.set_accepting(reclaimer.is_healthy());
                }
                pool
            });
            Arc::new(DshAgentLoop::new(pool.clone()))
        }))
    };

    // A2A `tasks/cancel` reaches the session's harness runtime through this
    // hook. The native path has no container, so aborting the run is enough and
    // the hook stays `None`.
    let cancel_harness: Option<aria_agent_cloud::CancelHarness> = if harness_name == "native" {
        None
    } else {
        let pools = pools.clone();
        Some(Arc::new(move |principal: Principal, session: String| {
            let pools = pools.clone();
            Box::pin(async move {
                let pool = {
                    let registry = pools.lock().expect("dsh pool registry poisoned");
                    registry.get(&principal.id).cloned()
                };
                match pool {
                    Some(pool) => {
                        let evicted = pool.evict(&session).await;
                        tracing::info!(session, evicted, "a2a cancel: session runtime evicted");
                    }
                    None => tracing::debug!(
                        session,
                        tenant = principal.id.as_str(),
                        "a2a cancel: tenant has no harness pool"
                    ),
                }
            }) as futures::future::BoxFuture<'static, ()>
        }))
    };

    // One Postgres store implements the metadata, team and schedule seams; each
    // table is `principal_id`-scoped, so no extra wiring is needed here.
    // Governance state lives in Postgres too: policy revisions, audit events,
    // usage intervals and checkpoint records must survive a restart and stay
    // `principal_id`-scoped (ADR-0021/0022).
    aria_agent_cloud::governance::install_store(Arc::new(
        aria_agent_cloud::store::PgGovernanceStore::new(pool.clone()),
    ));
    // Egress enforcement is brought up before anything can run: `network`
    // creates the internal network and sidecar, `proxy` probes an operator-run
    // proxy. Any failure is fatal — starting without a working proxy would be a
    // silent bypass (ADR-0024, v19 F6).
    match aria_agent_cloud::internal_egress::bootstrap().await {
        Ok(Some(info)) => {
            aria_agent_cloud::governance::install_proxy_info(info);
        }
        Ok(None) => {}
        Err(e) => {
            return Err(format!(
                "AGENT_EGRESS_ENFORCEMENT is not usable: {e}. \
                 Fix the proxy/network or set AGENT_EGRESS_ENFORCEMENT=off together with AGENT_ALLOW_UNENFORCED_EGRESS=1"
            )
            .into());
        }
    }
    // --- A2A server surface (ADR-0028) ---
    // Always on: every method reuses the existing Bearer auth and scopes, so it
    // is the same trust boundary as `/v1/agents`. Without `A2A_DEFAULT_AGENT`
    // there is simply no agent behind `/a2a`; the per-agent routes still work.
    let a2a_config = a2a_config_from_env(port)?;
    let a2a_tasks: Arc<dyn aria_agent_cloud::a2a::store::A2aTaskStore> =
        Arc::new(aria_agent_cloud::a2a::pg::PgA2aTasks::new(pool.clone()));
    // A task whose run died with the previous process must not look alive.
    match a2a_tasks
        .fail_orphans(
            "process restarted; task cannot continue",
            aria_agent_cloud::util::now_ms(),
        )
        .await
    {
        Ok(0) => {}
        Ok(closed) => tracing::warn!(closed, "a2a: closed tasks orphaned by a restart"),
        Err(e) => tracing::warn!(error = ?e, "a2a: could not close orphaned tasks"),
    }
    let a2a_push: Arc<dyn aria_agent_cloud::a2a::push::PushNotifier> = Arc::new(
        aria_agent_cloud::a2a::push::HttpPushNotifier::with_targets(
            a2a_config.push_targets.clone(),
        )
        .map_err(|e| format!("a2a push notifications: {e}"))?,
    );
    let a2a = aria_agent_cloud::A2aState {
        runtime: a2a_runtime.clone(),
        tasks: a2a_tasks,
        push: a2a_push,
        config: Arc::new(a2a_config),
        enabled: true,
        hub_mcp: aria_agent_cloud::hub_mcp::HubMcpConfig::from_env()
            .map(|cfg| Arc::new(aria_agent_cloud::hub_mcp::HubMcp::new(cfg))),
    };

    let pg = Arc::new(PgStore::new(pool));
    let teams: Arc<dyn aria_agent_orchestrator::teams::TeamStore> = pg.clone();
    let schedule: Arc<dyn agent_core::seams::ScheduleSeam> = pg.clone();
    let titles: Arc<dyn aria_agent_cloud::store::TitleStore> = pg.clone();

    // --- Recursive self-improvement (ADR-0026) ---
    // On by default: the ledger, the sweep and the diagnosis are cheap. The one
    // paid step (`AGENT_RSI_REAL_RERUN`) stays off, and setting
    // `AGENT_RSI_ENABLED=false` restores the single-sink, no-sweep path.
    let rsi_config = RsiConfig {
        enabled: env_flag("AGENT_RSI_ENABLED", true),
        auto_promote: env_flag("AGENT_RSI_AUTO_PROMOTE", false),
        real_rerun: env_flag("AGENT_RSI_REAL_RERUN", false),
        real_rerun_timeout_ms: env_u64(
            "AGENT_RSI_RERUN_TIMEOUT_MS",
            RsiConfig::default().real_rerun_timeout_ms,
        )
        .max(1_000),
        sweep_threshold: env_u64("AGENT_RSI_SWEEP_THRESHOLD", 3).max(1) as usize,
        ..RsiConfig::default()
    };
    rsi_config.validate()?;
    let rsi_ledger = if rsi_config.enabled {
        Some(Arc::new(RsiLedger::new(&rsi_config)))
    } else {
        None
    };
    let rsi_store: Arc<dyn aria_agent_cloud::store::RsiStore> = pg.clone();
    let playbooks: Arc<dyn PlaybookStore> = pg.clone();
    let rsi_sweep = match (&rsi_ledger, rsi_config.enabled) {
        (Some(ledger), true) => {
            let mut reflection = DeterministicReflection::new(rsi_config.clone());
            if rsi_config.real_rerun {
                // The only gate that spends model calls: one real turn under the
                // candidate playbook, with every attempt receipted in
                // `rsi_reruns`.
                reflection = reflection.with_rerun(Arc::new(ModelRerunProbe::new(
                    ledger.clone(),
                    make_model.clone(),
                    rsi_store.clone(),
                    Duration::from_millis(rsi_config.real_rerun_timeout_ms),
                )));
            }
            let mut sweep = RsiSweep::new(
                ledger.clone(),
                Arc::new(reflection),
                playbooks.clone(),
                rsi_config.clone(),
            )
            .with_reports(Arc::new(aria_agent_cloud::store::StoreReportSink::new(
                rsi_store.clone(),
            )));
            // Distilled skills land in the one catalog every consumer reads:
            // `FilesystemSkills`, the dsh workspace link and the RSI sink.
            sweep = sweep.with_skills(Arc::new(FilesystemSkillSink::new(shared_skill_catalog())));
            Some(Arc::new(sweep))
        }
        _ => None,
    };
    // Optional periodic sweep. Default 0 = the deployment drives sweeps through
    // `POST /v1/rsi/sweep` from its own scheduler; the in-process timer exists for
    // single-binary installs that have no scheduler at all.
    let sweep_secs = env_u64("AGENT_RSI_SWEEP_SECS", 0);
    if let (Some(sweep), true) = (rsi_sweep.clone(), sweep_secs > 0) {
        let domain = std::env::var("AGENT_RSI_DOMAIN").unwrap_or_else(|_| "default".into());
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(sweep_secs.max(5)));
            loop {
                tick.tick().await;
                for principal in sweep.ledger().principals() {
                    let scope = RsiScope::new(principal, domain.clone());
                    match sweep.sweep_principal(&scope).await {
                        Ok(outcome) if outcome.busy => {}
                        Ok(outcome) => tracing::info!(
                            sessions = outcome.sessions,
                            reports = outcome.reports,
                            promoted = outcome.promoted,
                            "rsi sweep finished"
                        ),
                        Err(e) => tracing::warn!(error = %e, "rsi sweep failed"),
                    }
                }
            }
        });
    }
    tracing::info!(
        enabled = rsi_config.enabled,
        auto_promote = rsi_config.auto_promote,
        real_rerun = rsi_config.real_rerun,
        sweep_secs,
        "rsi: {}",
        if rsi_config.enabled {
            "enabled"
        } else {
            "disabled"
        }
    );
    let rsi =
        aria_agent_cloud::RsiState::new(rsi_store, playbooks, rsi_sweep, rsi_ledger, rsi_config);

    let state = AppState {
        agents: pg.clone(),
        sessions: pg.clone(),
        keys: pg,
        teams,
        schedule,
        titles,
        governance: aria_agent_cloud::governance::global_store(),
        key_cache,
        make_model,
        make_sandbox,
        make_context,
        harness: make_harness,
        rsi,
        a2a,
        cancel_harness,
        dsh_reclaimer,
    };

    // A default agent that does not exist is not fatal (the deployment may
    // create it on first boot), but it is the one misconfiguration an operator
    // will otherwise only find through a 404 card.
    if let Some(agent) = state.a2a.config.default_agent.clone() {
        match state.agents.get_agent(&Principal::admin(), &agent).await {
            Ok(_) => tracing::info!(
                agent,
                public_url = %state.a2a.config.public_url,
                "a2a: default agent"
            ),
            Err(_) => tracing::warn!(
                agent,
                "a2a: A2A_DEFAULT_AGENT does not exist; the well-known card 404s and \
                 `/a2a` answers agent_not_found"
            ),
        }
    }

    let app = build_router(state);

    let addr = std::net::SocketAddr::from(([0, 0, 0, 0], port));
    tracing::info!("agent-cloud listening on http://{addr}");
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app).await?;
    Ok(())
}
