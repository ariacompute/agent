//! End-to-end dynamic dsh pool sizing through the real HTTP router.
//!
//! The production server builds one `DshPool` per tenant from the current
//! sizing limit and shares the same `DshPoolSizing` controller with a periodic
//! sampler. This scenario drives that wiring over a real loopback socket:
//! turns stream through `DshAgentLoop` + `DshPool`, a held turn keeps its
//! lease, and a CPU-pressure refresh shrinks the pool to `DSH_POOL_MIN`,
//! reclaiming only idle runtimes. Restoring the load widens the pool again so
//! new sessions succeed without a restart.
//!
//! The harness runtime is a scripted in-process double (no model/network) and
//! the load files are temporary — no external dependency is required.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_core::context::{ContextStore, MemoryContextStore};
use agent_core::seams::AgentLoop;
use agent_core::{CoreError, ModelClient};
use agent_sandbox::{ExecOutput, ExecSpec, Sandbox, SandboxError, SandboxHandle};
use aria_agent_cloud::app::MakeHarness;
use aria_agent_cloud::dsh_pool_sizing::{
    DshPoolLoadScope, DshPoolSizing, DshPoolSizingConfig, LoadPaths, SystemLoadSampler,
};
use aria_agent_cloud::dsh_reclaim::DshPoolRegistry;
use aria_agent_cloud::governance::global_store;
use aria_agent_cloud::{
    A2aState, AppState, KeyCache, MakeContext, MakeModel, MakeSandbox, MemoryStore, Principal,
    RsiState,
};
use aria_agent_dsh::{
    no_bridge, DshAgentLoop, DshConfig, DshPool, HarnessRuntime, RuntimeConnector,
    ServerRequestHandler,
};
use async_trait::async_trait;
use axum::Router;
use reqwest::{Client, Method, StatusCode};
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

/// Owns the spawned server task; aborting it releases the port on drop.
struct Server {
    task: JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct StubSandbox;

#[async_trait]
impl Sandbox for StubSandbox {
    async fn spawn(&self, _spec: &ExecSpec) -> Result<SandboxHandle, SandboxError> {
        Ok(SandboxHandle { id: "stub".into() })
    }

    async fn exec(
        &self,
        _handle: &SandboxHandle,
        _cmd: &[String],
    ) -> Result<ExecOutput, SandboxError> {
        Ok(ExecOutput {
            exit_code: 0,
            stdout: String::new(),
            stderr: String::new(),
        })
    }

    async fn destroy(&self, _handle: SandboxHandle) -> Result<(), SandboxError> {
        Ok(())
    }
}

/// Scripted dsh runtime: streams `turn/start`, optionally waits for the hold
/// gate, then emits the assistant answer and `turn/end`.
struct ScriptedDshRuntime {
    releases: Arc<tokio::sync::Semaphore>,
    shutdowns: Arc<AtomicUsize>,
}

#[async_trait]
impl HarnessRuntime for ScriptedDshRuntime {
    async fn prompt(
        &self,
        _session: &str,
        input: &str,
    ) -> Result<tokio::sync::mpsc::Receiver<Value>, CoreError> {
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        let input = input.to_string();
        let releases = self.releases.clone();
        tokio::spawn(async move {
            if tx
                .send(json!({"jsonrpc":"2.0","method":"turn/start","params":{}}))
                .await
                .is_err()
            {
                return;
            }
            if input.contains("hold") {
                let Ok(Ok(permit)) =
                    tokio::time::timeout(Duration::from_secs(10), releases.acquire()).await
                else {
                    return;
                };
                permit.forget();
            }
            let _ = tx
                .send(json!({
                    "jsonrpc":"2.0",
                    "method":"assistant/message",
                    "params":{"content": format!("dsh echo: {input}")}
                }))
                .await;
            let _ = tx
                .send(json!({
                    "jsonrpc":"2.0",
                    "method":"turn/end",
                    "params":{"reason":{"kind":"completed"}}
                }))
                .await;
        });
        Ok(rx)
    }

    async fn shutdown(&self) -> Result<(), CoreError> {
        self.shutdowns.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

struct ScriptedDshConnector {
    releases: Arc<tokio::sync::Semaphore>,
    shutdowns: Arc<AtomicUsize>,
}

#[async_trait]
impl RuntimeConnector for ScriptedDshConnector {
    async fn connect(
        &self,
        _cfg: DshConfig,
        _handler: Arc<dyn ServerRequestHandler>,
    ) -> Result<Arc<dyn HarnessRuntime>, CoreError> {
        Ok(Arc::new(ScriptedDshRuntime {
            releases: self.releases.clone(),
            shutdowns: self.shutdowns.clone(),
        }))
    }
}

fn bootstrap_token() -> Option<String> {
    std::env::var("AGENT_CLOUD_API_KEY")
        .ok()
        .filter(|key| !key.trim().is_empty())
}

async fn send(
    client: &Client,
    base: &str,
    method: Method,
    path: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = client.request(method, format!("{base}{path}"));
    if let Some(token) = token {
        req = req.bearer_auth(token);
    }
    if let Some(body) = body {
        req = req.json(&body);
    }
    let resp = req.send().await.expect("request reaches the e2e server");
    let status = resp.status();
    let text = resp.text().await.expect("response body");
    let value = serde_json::from_str(&text).unwrap_or(Value::Null);
    (status, value)
}

fn set_load(paths: &LoadPaths, loadavg: &str) {
    std::fs::write(&paths.loadavg, loadavg).expect("write loadavg");
}

async fn create_session(
    client: &Client,
    base: &str,
    token: Option<&str>,
    agent_id: &str,
) -> String {
    let (status, body) = send(
        client,
        base,
        Method::POST,
        "/v1/agents/sessions",
        token,
        Some(json!({"agent_id": agent_id})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["id"].as_str().expect("session id").to_string()
}

#[tokio::test]
async fn dynamic_dsh_pool_sizing_shrinks_and_restores_sessions_over_a_real_socket() {
    // The harness is selected from the deployment env when each agent is built.
    std::env::set_var("AGENT_HARNESS", "dsh");

    let load_dir = tempfile::tempdir().expect("load fixture dir");
    let paths = LoadPaths {
        online_cpus: load_dir.path().join("online"),
        cpuinfo: load_dir.path().join("cpuinfo"),
        loadavg: load_dir.path().join("loadavg"),
        meminfo: load_dir.path().join("meminfo"),
        self_cgroup: load_dir.path().join("self_cgroup"),
        cgroup_root: load_dir.path().join("cgroup"),
    };
    std::fs::write(&paths.online_cpus, "0-3\n").expect("write online CPUs");
    std::fs::write(
        &paths.meminfo,
        "MemTotal: 1048576 kB\nMemAvailable: 900000 kB\n",
    )
    .expect("write meminfo");
    set_load(&paths, "0.00 0.00 0.00\n");

    let lookups: HashMap<String, String> = [
        ("DSH_POOL_MIN", "1"),
        ("DSH_POOL_MAX", "2"),
        ("DSH_POOL_DYNAMIC", "1"),
        ("DSH_POOL_SAMPLE_INTERVAL_SEC", "60"),
        ("DSH_POOL_CPU_LOAD_LOW", "0.50"),
        ("DSH_POOL_CPU_LOAD_HIGH", "1.00"),
        ("DSH_POOL_MEMORY_LOW", "0.70"),
        ("DSH_POOL_MEMORY_HIGH", "0.90"),
        ("DSH_POOL_LOAD_SCOPE", "host"),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_string(), value.to_string()))
    .collect();
    let config =
        DshPoolSizingConfig::from_lookup_with_paths(|key| lookups.get(key).cloned(), paths.clone())
            .expect("valid sizing config");
    assert_eq!(config.max, 2);

    let registry: DshPoolRegistry = Arc::new(Mutex::new(HashMap::new()));
    let sizing = Arc::new(DshPoolSizing::new(
        registry.clone(),
        config,
        Arc::new(SystemLoadSampler::new(
            DshPoolLoadScope::Host,
            paths.clone(),
        )),
    ));
    // Boot seeds the initial target before tenant pools exist.
    assert_eq!(sizing.apply_once().await.expect("initial target").target, 2);

    let releases = Arc::new(tokio::sync::Semaphore::new(0));
    let shutdowns = Arc::new(AtomicUsize::new(0));
    let connector: Arc<dyn RuntimeConnector> = Arc::new(ScriptedDshConnector {
        releases: releases.clone(),
        shutdowns: shutdowns.clone(),
    });
    let make_harness: MakeHarness = {
        let registry = registry.clone();
        let sizing = sizing.clone();
        let connector = connector.clone();
        Arc::new(
            move |principal: &Principal, _cfg: &agent_core::AgentConfig| {
                let pool = {
                    let mut guard = registry.lock().expect("dsh pool registry poisoned");
                    guard
                        .entry(principal.id.clone())
                        .or_insert_with(|| {
                            Arc::new(DshPool::with_connector(
                                DshConfig::for_session(Path::new("/srv"), "seed", "m"),
                                sizing.current_limit(),
                                Duration::from_secs(60),
                                no_bridge(),
                                connector.clone(),
                            ))
                        })
                        .clone()
                };
                Arc::new(DshAgentLoop::new(pool)) as Arc<dyn AgentLoop>
            },
        )
    };

    let store = Arc::new(MemoryStore::new());
    let make_model: MakeModel =
        Arc::new(|| Box::new(agent_core::StubModel::new("e2e")) as Box<dyn ModelClient>);
    let make_sandbox: MakeSandbox = Arc::new(|| Arc::new(StubSandbox) as Arc<dyn Sandbox>);
    let make_context: MakeContext = Arc::new(|_p: &Principal| {
        let store: Arc<dyn ContextStore> = MemoryContextStore::new();
        store
    });
    let state = AppState {
        agents: store.clone(),
        sessions: store.clone(),
        keys: store.clone(),
        teams: Arc::new(aria_agent_orchestrator::MemoryTeams::new()),
        schedule: Arc::new(aria_agent_orchestrator::MemorySchedule::new()),
        titles: store.clone(),
        governance: global_store(),
        key_cache: KeyCache::new(Duration::from_secs(60)),
        make_model,
        make_sandbox,
        make_context,
        harness: Some(make_harness),
        rsi: RsiState::disabled(),
        a2a: A2aState::disabled(),
        cancel_harness: None,
        dsh_reclaimer: None,
    };

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr: SocketAddr = listener.local_addr().expect("local addr");
    let router: Router = aria_agent_cloud::build_router(state);
    let task = tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, router).await {
            eprintln!("e2e server stopped: {e}");
        }
    });
    let _server = Server { task };
    let base = format!("http://{addr}");
    let client = Client::new();
    let token = bootstrap_token();
    let auth = token.as_deref();

    let (status, agent) = send(
        &client,
        &base,
        Method::POST,
        "/v1/agents",
        auth,
        Some(json!({"name": "dsh-sizing-e2e"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{agent}");
    let agent_id = agent["id"].as_str().expect("agent id").to_string();

    let s1 = create_session(&client, &base, auth, &agent_id).await;
    let s2 = create_session(&client, &base, auth, &agent_id).await;
    let s3 = create_session(&client, &base, auth, &agent_id).await;

    // Hold one live turn open so its pool lease stays active during the shrink.
    let mut hold_req = client
        .post(format!("{base}/v1/agents/sessions/{s1}/events/stream"))
        .json(&json!({"input": "hold please"}));
    if let Some(token) = auth {
        hold_req = hold_req.bearer_auth(token);
    }
    let mut hold_resp = hold_req.send().await.expect("hold stream opens");
    assert_eq!(hold_resp.status(), StatusCode::OK);
    let mut hold_text = String::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let chunk = hold_resp
                .chunk()
                .await
                .expect("hold stream stays readable")
                .expect("hold stream emits a first chunk");
            if !chunk.is_empty() {
                hold_text.push_str(&String::from_utf8_lossy(&chunk));
                break;
            }
        }
    })
    .await
    .expect("held turn starts streaming");
    assert!(hold_text.contains("agent.turn."), "{hold_text}");

    // A second session completes a quick turn and becomes the idle entry.
    let (status, quick) = send(
        &client,
        &base,
        Method::POST,
        &format!("/v1/agents/sessions/{s2}/events"),
        auth,
        Some(json!({"input": "quick"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{quick}");
    assert_eq!(quick["status"], "completed", "{quick}");
    assert!(quick["output"]
        .as_str()
        .unwrap_or_default()
        .contains("dsh echo: quick"));

    let pool = {
        let guard = registry.lock().expect("dsh pool registry poisoned");
        guard
            .values()
            .next()
            .cloned()
            .expect("tenant pool created on first turn")
    };
    assert_eq!(pool.len().await, 2);
    assert!(pool.contains(&s1).await);
    assert!(pool.contains(&s2).await);

    // CPU pressure reaches the high threshold: target drops to DSH_POOL_MIN.
    // The idle s2 runtime is reclaimed; the active s1 turn is preserved.
    set_load(&paths, "8.00 8.00 8.00\n");
    let report = sizing.apply_once().await.expect("target computed");
    assert_eq!(report.target, 1);
    assert_eq!(report.previous, 2);
    assert_eq!(report.reclaimed, 1);
    assert_eq!(shutdowns.load(Ordering::SeqCst), 1);
    assert_eq!(pool.max().await, 1);
    assert_eq!(pool.len().await, 1);
    assert!(pool.contains(&s1).await);
    assert!(!pool.contains(&s2).await);

    // The active lease occupies the only slot: another session is refused
    // until either the lease ends or the ceiling widens again.
    let (status, refused) = send(
        &client,
        &base,
        Method::POST,
        &format!("/v1/agents/sessions/{s3}/events"),
        auth,
        Some(json!({"input": "too many"})),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{refused}");
    assert!(
        refused.to_string().contains("pool is full (1 runtimes)"),
        "{refused}"
    );

    // Release the held turn: it still completes on its preserved runtime.
    releases.add_permits(1);
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(chunk) = hold_resp
            .chunk()
            .await
            .expect("hold stream stays readable after release")
        {
            hold_text.push_str(&String::from_utf8_lossy(&chunk));
        }
    })
    .await
    .expect("held stream completes after release");
    let hold_frames: Vec<Value> = hold_text
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|data| serde_json::from_str(data).ok())
        .collect();
    assert_eq!(
        hold_frames.last().expect("terminal frame")["type"],
        "agent.turn.completed",
        "{hold_text}"
    );
    assert!(hold_text.contains("dsh echo: hold please"), "{hold_text}");

    // Load drops: the ceiling widens immediately and a new session succeeds.
    set_load(&paths, "0.00 0.00 0.00\n");
    let report = sizing.apply_once().await.expect("target computed");
    assert_eq!(report.target, 2);
    assert_eq!(report.previous, 1);
    assert_eq!(report.reclaimed, 0);
    assert_eq!(pool.max().await, 2);
    let (status, allowed) = send(
        &client,
        &base,
        Method::POST,
        &format!("/v1/agents/sessions/{s3}/events"),
        auth,
        Some(json!({"input": "after widen"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{allowed}");
    assert_eq!(allowed["status"], "completed", "{allowed}");
    assert!(allowed["output"]
        .as_str()
        .unwrap_or_default()
        .contains("dsh echo: after widen"));
    assert_eq!(pool.len().await, 2);
}
