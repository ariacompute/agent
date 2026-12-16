//! End-to-end coverage for the standalone `docker compose` deployment.
//!
//! `e2e_http` drives the production router in-process. This file deploys the
//! stack the way a fresh host does — copy the committed `.env.example` to
//! `.env`, then compose — and asserts what that template promises.
//!
//! * Always: render the stack from that copy with `docker compose config`. No
//!   daemon, image or network is needed, so it runs anywhere the compose plugin
//!   exists.
//! * `ARIA_E2E_COMPOSE=1`: boot `postgres` + `cloud` from the same copy on free
//!   host ports, then prove the process is actually serving — `GET /healthz`,
//!   `POST /v1/agents` (the schema is real), the A2A card advertising the
//!   template's `A2A_PUBLIC_URL` — and that the container received the bridge
//!   knobs plus the `host.docker.internal` gateway mapping it depends on.
//!
//! Missing `docker compose`, an unreachable daemon or a locally cached image are
//! skipped with a reason. The live layer never pulls: E2E stays offline, and the
//! `ARIA_E2E_DOCKER` scenario in `e2e_http` owns real container execution.
//!
//! ```text
//! ARIA_E2E_COMPOSE=1 cargo test -p agent-tests --test e2e_compose -- --nocapture
//! ```

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use serde_json::Value;

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

/// A private copy of the committed deployment: `docker-compose.yml`, the nginx
/// config it mounts, and `.env` written from `.env.example`. Running in a
/// scratch directory is what keeps the developer's git-ignored `.env` — with a
/// real gateway key and host-specific ports — out of the test.
struct Stack {
    dir: PathBuf,
    project: String,
}

impl Stack {
    fn from_template(tag: &str) -> Option<Self> {
        let probe = Command::new("docker")
            .args(["compose", "version"])
            .output()
            .map(|out| out.status.success())
            .unwrap_or(false);
        if !probe {
            eprintln!("skip: `docker compose` is unavailable");
            return None;
        }
        let id = uuid::Uuid::new_v4().to_string();
        let dir = std::env::temp_dir().join(format!("aria-compose-e2e-{tag}-{id}"));
        std::fs::create_dir_all(dir.join("nginx")).expect("create the scratch project");
        let root = repo();
        std::fs::copy(
            root.join("docker-compose.yml"),
            dir.join("docker-compose.yml"),
        )
        .expect("copy docker-compose.yml");
        std::fs::copy(
            root.join("nginx/default.conf"),
            dir.join("nginx/default.conf"),
        )
        .expect("copy nginx/default.conf");
        std::fs::copy(root.join(".env.example"), dir.join(".env")).expect("copy the template");
        Some(Self {
            dir,
            project: format!("aria-e2e-{tag}-{}", &id[..8]),
        })
    }

    fn compose(&self, args: &[&str], envs: &[(&str, String)]) -> Command {
        let mut cmd = Command::new("docker");
        cmd.arg("compose")
            .args(["-p", self.project.as_str(), "-f", "docker-compose.yml"])
            .args(args)
            .current_dir(&self.dir);
        for (key, value) in envs {
            cmd.env(key, value);
        }
        cmd
    }

    fn output(&self, args: &[&str], envs: &[(&str, String)]) -> String {
        let out: Output = self
            .compose(args, envs)
            .output()
            .unwrap_or_else(|e| panic!("docker compose {args:?} could not run: {e}"));
        assert!(
            out.status.success(),
            "`docker compose {args:?}` failed:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// The value the template assigns to `key`, so assertions compare against
    /// the shipped file instead of a literal that can drift.
    fn template_value(&self, key: &str) -> String {
        let body =
            std::fs::read_to_string(self.dir.join(".env")).expect("read the copied template");
        body.lines()
            .filter_map(|line| line.split_once('='))
            .find(|(name, _)| name.trim() == key)
            .map(|(_, value)| value.trim().to_string())
            .unwrap_or_else(|| panic!("the template has no `{key}=` line"))
    }

    fn has_image(&self, image: &str) -> bool {
        Command::new("docker")
            .args(["image", "inspect", image])
            .output()
            .map(|out| out.status.success())
            .unwrap_or(false)
    }
}

impl Drop for Stack {
    fn drop(&mut self) {
        // `-v` drops the pgdata and credentials volumes this project created.
        let _ = self
            .compose(&["down", "-v", "--remove-orphans"], &[])
            .output();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// `n` distinct free loopback ports. The listeners stay open until every port is
/// picked, so the OS cannot hand the same one out twice.
fn free_ports(n: usize) -> Vec<u16> {
    let listeners: Vec<TcpListener> = (0..n)
        .map(|_| TcpListener::bind("127.0.0.1:0").expect("bind loopback"))
        .collect();
    let ports = listeners
        .iter()
        .map(|l| l.local_addr().expect("local addr").port())
        .collect();
    drop(listeners);
    ports
}

/// The template alone must render a complete stack: it is the only deployment
/// documentation a fresh host gets, and every knob the cloud reads has to reach
/// the container through it.
#[test]
fn the_committed_template_renders_a_standalone_stack() {
    let Some(stack) = Stack::from_template("render") else {
        return;
    };
    let rendered = stack.output(&["config"], &[]);

    // Values that come from `env_file`, so a stray shell variable cannot supply
    // them: the assertion is about the template, not the developer's terminal.
    for key in [
        "AGENTHUB_BASE_URL",
        "AGENTHUB_API_KEY",
        "A2A_PUBLIC_URL",
        "DATABASE_URL",
    ] {
        let value = stack.template_value(key);
        let line = format!("{key}: {value}");
        assert!(
            rendered.contains(&line),
            "the rendered stack does not carry `{line}`:\n{rendered}"
        );
    }

    // `host.docker.internal` is how the container reaches agenthub on the host;
    // without the mapping the bridge is unreachable on a plain Linux engine.
    assert!(
        rendered.contains("host.docker.internal=host-gateway"),
        "the `cloud` service must map `host.docker.internal` to the host gateway:\n{rendered}"
    );

    // A rendered stack that still pointed at an uncommented `AGENTHUB_API_KEY_FILE`
    // would silently authenticate with a key file the template never ships.
    assert!(
        rendered.contains("AGENTHUB_BASE_URL: http://host.docker.internal:3500"),
        "the bridge target must be reachable from inside the container:\n{rendered}"
    );
}

/// The live deployment: the template boots, serves, owns a real schema and
/// advertises the origin it was told to advertise.
#[tokio::test]
async fn the_template_boots_a_standalone_stack() {
    if std::env::var("ARIA_E2E_COMPOSE").ok().as_deref() != Some("1") {
        eprintln!("skip: set ARIA_E2E_COMPOSE=1 to boot the standalone compose stack");
        return;
    }
    let Some(stack) = Stack::from_template("boot") else {
        return;
    };
    if Command::new("docker")
        .args(["info", "--format", "{{.ServerVersion}}"])
        .output()
        .map(|out| !out.status.success())
        .unwrap_or(true)
    {
        eprintln!("skip: the docker daemon is unreachable");
        return;
    }
    // The stack runs what is already built: E2E never builds or pulls.
    for image in [
        "ariacompute/agent-cloud",
        "pgvector/pgvector:pg16",
        "ariacompute/agent-dsh-sandbox:latest",
    ] {
        if !stack.has_image(image) {
            eprintln!("skip: `{image}` is not cached locally (build it or drop ARIA_E2E_COMPOSE)");
            return;
        }
    }

    let ports = free_ports(3);
    let (cloud_port, nginx_port, filter_port) = (ports[0], ports[1], ports[2]);
    // `DSH_THINKING_FILTER_URL` is what a sandbox container dials, so it has to
    // name the port the host actually publishes. Everything else comes from the
    // template unchanged.
    let envs = [
        ("CLOUD_PORT", cloud_port.to_string()),
        ("NGINX_PORT", nginx_port.to_string()),
        ("THINKING_FILTER_PORT", filter_port.to_string()),
        (
            "DSH_THINKING_FILTER_URL",
            format!("http://172.17.0.1:{filter_port}"),
        ),
    ];
    stack.output(&["up", "-d", "postgres", "cloud"], &envs);

    let base = format!("http://127.0.0.1:{cloud_port}");
    let client = reqwest::Client::new();
    let deadline = Instant::now() + Duration::from_secs(180);
    loop {
        if let Ok(response) = client.get(format!("{base}/healthz")).send().await {
            if response.status().is_success() {
                break;
            }
        }
        if Instant::now() >= deadline {
            let logs = stack.output(&["logs", "--tail=60", "cloud"], &envs);
            panic!("cloud never answered /healthz within 180s; last logs:\n{logs}");
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }

    // A real write proves the container ran its migrations against Postgres —
    // `/healthz` deliberately does not touch the database.
    // The committed template deliberately ships no bootstrap key: a value in
    // a public file would make every caller that repeats it an Admin. The
    // stack therefore runs open as the `default` tenant, which has read/write
    // scopes, and a real write still proves the container ran its migrations.
    assert_eq!(
        stack.template_value("AGENT_CLOUD_API_KEY"),
        "",
        "the template must not ship a usable bootstrap key"
    );
    let created = client
        .post(format!("{base}/v1/agents"))
        .json(&serde_json::json!({"name": "compose-e2e"}))
        .send()
        .await
        .expect("POST /v1/agents");
    assert_eq!(
        created.status(),
        reqwest::StatusCode::OK,
        "an open-mode write must create an agent; body: {}",
        created.text().await.unwrap_or_default()
    );

    // The card is built from `A2A_PUBLIC_URL`, so this proves the process read
    // the template rather than a fallback.
    let public_url = stack.template_value("A2A_PUBLIC_URL");
    let card: Value = client
        .get(format!("{base}/.well-known/agent-card.json"))
        .send()
        .await
        .expect("GET the agent card")
        .json()
        .await
        .expect("the card is JSON");
    assert_eq!(
        card["url"],
        serde_json::json!(format!("{public_url}/a2a")),
        "the card must advertise the template's A2A_PUBLIC_URL: {card}"
    );

    // What the container process actually received, independent of compose's
    // own view of the file.
    let container = stack
        .output(&["ps", "-q", "cloud"], &envs)
        .trim()
        .to_string();
    assert!(!container.is_empty(), "the cloud container is not running");
    let inspect = |format: &str| -> String {
        let out = Command::new("docker")
            .args(["inspect", "--format", format, &container])
            .output()
            .expect("docker inspect");
        assert!(out.status.success(), "docker inspect failed");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    let env_json = inspect("{{json .Config.Env}}");
    let env: Vec<String> = serde_json::from_str(&env_json).expect("Config.Env is JSON");
    for key in ["AGENTHUB_BASE_URL", "AGENTHUB_API_KEY", "A2A_PUBLIC_URL"] {
        let expected = format!("{key}={}", stack.template_value(key));
        assert!(
            env.iter().any(|entry| entry == &expected),
            "the container did not receive `{expected}`: {env:?}"
        );
    }
    let hosts = inspect("{{json .HostConfig.ExtraHosts}}");
    assert!(
        hosts.contains("host.docker.internal:host-gateway"),
        "the container has no host-gateway mapping: {hosts}"
    );
}
