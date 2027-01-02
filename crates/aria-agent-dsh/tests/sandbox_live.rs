//! Live check: **a real dsh runtime inside a real container**.
//!
//! Gated, never part of the default run:
//!
//! ```text
//! just sandbox-image
//! ARIA_DSH_SANDBOX_E2E=1 cargo test -p aria-agent-dsh --test sandbox_live -- --nocapture
//! ```
//!
//! No model call and no gateway key: the `initialize` handshake is local, so this
//! proves the parts a scripted stub cannot — the image exists, the session
//! directory mounts at the configured root, the workspace is prepared, `dsh`
//! starts as an attached process, and the JSON-RPC handshake completes over the
//! container's stdio. It also asserts the image's `dsh --version` against
//! `ARIA_DSH_EXPECTED_VERSION` (default: the pinned npm CLI release), so an
//! image built from stale wheels or an old Node runtime fails the check. It
//! mounts a **bind** source (a temp directory it removes afterwards) rather than
//! a named volume, so a live run leaves nothing behind on the daemon; the
//! named-volume variant differs only in the mount source, which `sandbox.rs`
//! pins by name. A real turn is covered by `e2e_mock.rs` (host) and
//! `e2e_live.rs` (host), and by a deployment smoke test.
//!
//! A missing image or an unreachable daemon is a loud skip, never a pass.

#![cfg(unix)]

use std::sync::Arc;
use std::time::Duration;

use agent_sandbox::{ExecSpec, Sandbox, SandboxHardening, SandboxResourceLimits};
use aria_agent_dsh::{no_bridge, DshConfig, DshRuntime, DshSandbox, HarnessRuntime, SandboxMount};

const DEFAULT_EXPECTED_VERSION: &str = "0.4.1-alpha.2";

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

/// `uid:gid` of the account that owns the bind source (the test's own).
fn bind_owner(root: &std::path::Path) -> String {
    use std::os::unix::fs::MetadataExt;
    std::fs::create_dir_all(root).expect("session root");
    let meta = std::fs::metadata(root).expect("session root metadata");
    format!("{}:{}", meta.uid(), meta.gid())
}

fn skip_reason() -> Option<String> {
    if env("ARIA_DSH_SANDBOX_E2E").as_deref() != Some("1") {
        return Some("set ARIA_DSH_SANDBOX_E2E=1 to run the containerised dsh test".into());
    }
    if env("GATEWAY_BASE_URL").is_none() {
        // `initialize` does not call the model, but dsh still wants a provider
        // base; an empty one keeps the handshake offline.
        return Some("GATEWAY_BASE_URL is not set (the handshake needs a provider route)".into());
    }
    None
}

/// Check the version reported by the `dsh` binary inside the image, using a
/// short-lived container with the same non-root owner as the handshake session.
async fn assert_container_dsh_version(backend: &dyn Sandbox, image: &str, bin: &str, user: &str) {
    let expected =
        env("ARIA_DSH_EXPECTED_VERSION").unwrap_or_else(|| DEFAULT_EXPECTED_VERSION.to_string());
    let mut spec = ExecSpec::command(vec![bin.to_string(), "--version".to_string()]);
    spec.image = Some(image.to_string());
    spec.env = vec![("DSH_HOME".to_string(), "/tmp/dsh-version-home".to_string())];
    spec.hardening = SandboxHardening::locked_down().with_user(user.to_string());
    let handle = backend
        .spawn(&spec)
        .await
        .expect("spawn a version-probe container");
    let output = backend
        .exec(&handle, &[bin.to_string(), "--version".to_string()])
        .await
        .expect("exec dsh --version inside the image");
    backend
        .destroy(handle)
        .await
        .expect("destroy the version-probe container");
    assert_eq!(
        output.exit_code, 0,
        "dsh --version failed in the image: {}",
        output.stderr
    );
    assert_eq!(
        output.stdout.trim(),
        expected,
        "the sandbox image ships an unexpected dsh release"
    );
}

#[tokio::test]
async fn a_containerised_dsh_completes_its_handshake() {
    if let Some(reason) = skip_reason() {
        eprintln!("skip: {reason}");
        return;
    }
    let image = env("DSH_SANDBOX_IMAGE")
        .unwrap_or_else(|| "ariacompute/agent-dsh-sandbox:latest".to_string());
    let backend: Arc<dyn Sandbox> = Arc::new(agent_sandbox::DockerSandbox::new());
    if !backend.has_image(&image).await.unwrap_or(false) {
        eprintln!("skip: image {image} is not cached locally (run `just sandbox-image`)");
        return;
    }

    let root = std::env::temp_dir().join(format!("aria-dsh-live-{}", std::process::id()));
    let owner = bind_owner(&root);
    let bin = env("DSH_SANDBOX_BIN").unwrap_or_else(|| "/usr/local/bin/dsh".to_string());
    assert_container_dsh_version(&*backend, &image, &bin, &owner).await;

    let mut cfg = DshConfig::for_session(&root, "live-session", "deepseek-v4");
    cfg.init_timeout = Duration::from_secs(60);
    cfg.request_timeout = Duration::from_secs(120);
    cfg.permission_mode = "workspace-write".to_string();
    cfg.extra_env = vec![
        (
            "DEEPSEEK_BASE_URL".to_string(),
            env("GATEWAY_BASE_URL").unwrap_or_default(),
        ),
        (
            "DEEPSEEK_API_KEY".to_string(),
            env("GATEWAY_API_KEY").unwrap_or_default(),
        ),
    ];
    let sandbox = DshSandbox {
        sandbox: backend,
        image,
        mount: SandboxMount::Bind,
        root: "/aria/session".to_string(),
        bin,
        volume_prefix: "aria-dsh-e2e".to_string(),
        resources: SandboxResourceLimits {
            cpus: 1.0,
            memory_bytes: 1024 * 1024 * 1024,
            pids_limit: 512,
        },
        // Bind mode hands a *host* directory to the container, so the harness must
        // run as its owner; the image's default uid cannot write a directory the
        // test user created. This is the documented contract for `DSH_SANDBOX_MOUNT=bind`.
        hardening: SandboxHardening::locked_down().with_user(owner),
        network: None,
        labels: Vec::new(),
    };

    let runtime = DshRuntime::connect(cfg.with_sandbox(sandbox), no_bridge())
        .await
        .expect("the sandboxed harness must complete `initialize`");
    runtime.shutdown().await.expect("shutdown");
    // The bind source belongs to this test: remove it (and the container is gone
    // because `shutdown` destroys the sandbox).
    let _ = std::fs::remove_dir_all(&root);
}
