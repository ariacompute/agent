//! `agent-sandbox` — pluggable execution sandbox for tool calls.
//!
//! Provides a provider abstraction so the same agent runtime can run under
//! **Docker**, **Kata**, or **Cube** sandboxes. The **Docker** provider talks to
//! the Docker **Engine API** through `bollard` — no `docker` CLI is required
//! inside the container; they connect to the daemon over the mounted host socket
//! (or whatever `DOCKER_HOST` points at). Kata is the same Engine API path but
//! runs containers under the `kata` runtime (`HostConfig.runtime`). The **Cube**
//! provider remains a thin CLI runner that shells out to the `cube` binary. The
//! [`Sandbox`] trait is the stable
//! seam the rest of the platform depends on
//! (see `docs/adr/0003-sandbox-providers.md`).
//!
//! Providers implement the `sandbox` capability seam (ADR-0014) so tool families
//! never depend on a concrete backend.

pub mod checkpoint;
pub mod egress_net;
pub mod lifecycle;

pub use egress_net::{proxy_env, EgressConfig, EgressNetwork, NetworkingSandbox, PeerIdentity};

pub use checkpoint::{checkpoint_repo, CheckpointRef};
pub use lifecycle::{SandboxCapabilities, SandboxLifecycle};

use async_trait::async_trait;
use bollard::container::ListContainersOptions;
use bollard::container::{
    Config, CreateContainerOptions, RemoveContainerOptions, StartContainerOptions,
    UploadToContainerOptions,
};
use bollard::exec::{CreateExecOptions, StartExecResults};
use bollard::image::CommitContainerOptions;
use bollard::service::{Mount, MountTypeEnum};
use bollard::volume::{CreateVolumeOptions, ListVolumesOptions, RemoveVolumeOptions};
use bollard::{Docker, API_DEFAULT_VERSION};
use checkpoint::checkpoint_image;
use futures::Stream;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::env;
use std::pin::Pin;
use thiserror::Error;
use tokio::io::AsyncWrite;
use tokio::sync::OnceCell;

/// Resource limits applied to every sandbox container/VM.
///
/// Parsed once from `.env` (`SANDBOX_*`) at construction; any parse error falls
/// back to conservative defaults instead of panicking — the sandbox must build
/// on hosts where these vars are unset. The Docker/Kata backends push these
/// straight into a bollard `HostConfig`; the Cube backend best-effort maps them
/// to `cube` CLI flags.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SandboxResourceLimits {
    /// Logical CPUs (e.g. `1.0`, `0.5`).
    pub cpus: f64,
    /// Memory cap in bytes (human-readable units are parsed by [`parse_size`]).
    pub memory_bytes: i64,
    /// Maximum number of processes (pids cgroup).
    pub pids_limit: i64,
}

impl Default for SandboxResourceLimits {
    /// The conservative defaults [`SandboxResourceLimits::from_env`] falls back
    /// to when a variable is unset or unparseable.
    fn default() -> Self {
        Self {
            cpus: 1.0,
            memory_bytes: 512 * 1024 * 1024,
            pids_limit: 256,
        }
    }
}

impl SandboxResourceLimits {
    /// Read the limits from the process environment, falling back to
    /// `cpus=1.0`, `memory=512m`, `pids_limit=256` on any parse error.
    pub fn from_env() -> Self {
        Self {
            cpus: parse_cpu(env::var("SANDBOX_CPUS").ok(), 1.0),
            memory_bytes: parse_memory(env::var("SANDBOX_MEMORY").ok(), 512 * 1024 * 1024),
            pids_limit: parse_pids(env::var("SANDBOX_PIDS_LIMIT").ok(), 256),
        }
    }
}

/// How a [`MountSpec`] resolves its `source`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MountKind {
    /// A host path. Under Docker-in-Docker ("DooD") the path is resolved on the
    /// **daemon's** host, not inside the control-plane container — use a volume
    /// when the two differ.
    Bind,
    /// A daemon-owned named volume. This is the only cross-host-safe way to give
    /// a sandbox a workspace that is also visible to the control plane.
    Volume,
}

/// One directory a sandbox session needs, mounted at `target` inside it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MountSpec {
    /// Host path (`Bind`) or volume name (`Volume`).
    pub source: String,
    /// Absolute path inside the sandbox.
    pub target: String,
    pub read_only: bool,
    pub kind: MountKind,
}

impl MountSpec {
    pub fn bind(source: impl Into<String>, target: impl Into<String>) -> Self {
        Self {
            source: source.into(),
            target: target.into(),
            read_only: false,
            kind: MountKind::Bind,
        }
    }

    pub fn volume(source: impl Into<String>, target: impl Into<String>) -> Self {
        Self {
            source: source.into(),
            target: target.into(),
            read_only: false,
            kind: MountKind::Volume,
        }
    }

    pub fn read_only(mut self) -> Self {
        self.read_only = true;
        self
    }
}

/// Optional isolation hardening. Everything is off by default so the historical
/// shell/jobs behaviour does not change; deployments that run untrusted code
/// (the dsh runtime) opt in explicitly.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxHardening {
    /// User (or `uid[:gid]`) the container's processes run as. `None` keeps the
    /// image default — `alpine` is root, which is not a boundary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// Capabilities to drop (`["ALL"]` for the dsh runtime).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cap_drop: Vec<String>,
    /// Mount the container root filesystem read-only. Off by default: a harness
    /// needs `/tmp` and its home volume.
    #[serde(default)]
    pub read_only_rootfs: bool,
    /// Set `no-new-privileges:true` so a setuid helper cannot escalate.
    #[serde(default)]
    pub no_new_privileges: bool,
}

impl SandboxHardening {
    /// Drop every capability and refuse privilege escalation.
    pub fn locked_down() -> Self {
        Self {
            user: None,
            cap_drop: vec!["ALL".to_string()],
            read_only_rootfs: false,
            no_new_privileges: true,
        }
    }

    pub fn with_user(mut self, user: impl Into<String>) -> Self {
        self.user = Some(user.into());
        self
    }
}

/// Build a bollard `HostConfig` carrying the resource limits, the mounts and the
/// optional hardening. `runtime` is only set for Kata (`"kata"`); `None` means
/// the default Docker runtime.
///
/// `memory_swap = -1` disables swap accounting so a memory cap does not trip the
/// cgroup "memory swap must be >= memory" constraint.
pub fn build_host_config(
    res: &SandboxResourceLimits,
    runtime: Option<&str>,
    spec: &ExecSpec,
) -> bollard::service::HostConfig {
    let hardening = &spec.hardening;
    bollard::service::HostConfig {
        nano_cpus: Some((res.cpus * 1e9).round() as i64),
        memory: Some(res.memory_bytes),
        memory_swap: Some(-1),
        pids_limit: Some(res.pids_limit),
        runtime: runtime.map(|s| s.to_string()),
        // `network_mode` replaces the default bridge: a container placed on an
        // `internal` network has no route out, which is what makes the egress
        // proxy the only way to reach the internet (ADR-0024).
        network_mode: spec.network.clone(),
        extra_hosts: if spec.extra_hosts.is_empty() {
            None
        } else {
            Some(spec.extra_hosts.clone())
        },
        mounts: mounts_to_docker(&spec.mounts),
        cap_drop: if hardening.cap_drop.is_empty() {
            None
        } else {
            Some(hardening.cap_drop.clone())
        },
        readonly_rootfs: hardening.read_only_rootfs.then_some(true),
        security_opt: hardening
            .no_new_privileges
            .then(|| vec!["no-new-privileges:true".to_string()]),
        ..Default::default()
    }
}

/// Map the seam's mounts onto Docker's `Mount` shape.
fn mounts_to_docker(mounts: &[MountSpec]) -> Option<Vec<Mount>> {
    if mounts.is_empty() {
        return None;
    }
    Some(
        mounts
            .iter()
            .map(|m| Mount {
                target: Some(m.target.clone()),
                source: Some(m.source.clone()),
                typ: Some(match m.kind {
                    MountKind::Bind => MountTypeEnum::BIND,
                    MountKind::Volume => MountTypeEnum::VOLUME,
                }),
                read_only: Some(m.read_only),
                ..Default::default()
            })
            .collect(),
    )
}

fn parse_cpu(raw: Option<String>, default: f64) -> f64 {
    match raw {
        Some(s) => match s.trim().parse::<f64>() {
            Ok(v) if v > 0.0 => v,
            _ => {
                tracing::warn!(value = %s.trim(), default, "invalid SANDBOX_CPUS; using default");
                default
            }
        },
        None => default,
    }
}

fn parse_memory(raw: Option<String>, default: i64) -> i64 {
    match raw {
        Some(s) => match parse_size(&s) {
            Some(v) => v,
            None => {
                tracing::warn!(value = %s.trim(), default, "invalid SANDBOX_MEMORY; using default");
                default
            }
        },
        None => default,
    }
}

fn parse_pids(raw: Option<String>, default: i64) -> i64 {
    match raw {
        Some(s) => match s.trim().parse::<i64>() {
            Ok(v) if v > 0 => v,
            _ => {
                tracing::warn!(value = %s.trim(), default, "invalid SANDBOX_PIDS_LIMIT; using default");
                default
            }
        },
        None => default,
    }
}

/// Parse a human-readable size (`512m`, `1g`, `1024`) into bytes. No unit or `b`
/// means bytes; `k/m/g/t` are powers of 1024. Returns `None` on any error or a
/// non-positive value.
pub fn parse_size(s: &str) -> Option<i64> {
    let s = s.trim();
    let split = s
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let value: f64 = num.trim().parse().ok()?;
    let mult: i64 = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "k" => 1024,
        "m" => 1024 * 1024,
        "g" => 1024 * 1024 * 1024,
        "t" => 1024 * 1024 * 1024 * 1024,
        _ => return None,
    };
    if value <= 0.0 {
        return None;
    }
    Some((value * mult as f64) as i64)
}

/// Specification of a command to execute inside a sandbox.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecSpec {
    /// Container/VM image to run (provider-specific default if `None`).
    pub image: Option<String>,
    /// The command and its arguments.
    pub command: Vec<String>,
    /// Working directory inside the sandbox.
    pub workdir: Option<String>,
    /// Environment variables.
    pub env: Vec<(String, String)>,
    /// Wall-clock timeout in milliseconds.
    pub timeout_ms: u64,
    /// Docker network to attach to. `Some(internal_network)` removes the default
    /// route, so the only reachable peer is the egress proxy (ADR-0024).
    pub network: Option<String>,
    /// Extra `/etc/hosts` entries (`host:ip`) for the container.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_hosts: Vec<String>,
    /// Container labels. `aria.tenant_id` / `aria.session_id` are how the proxy
    /// resolves a source IP to a tenant; they are written by the control plane
    /// and never by the sandbox user.
    pub labels: Vec<(String, String)>,
    /// Directories the session container must see (workspace, harness home,
    /// skill catalog). Empty keeps the historical "container-only" filesystem.
    #[serde(default)]
    pub mounts: Vec<MountSpec>,
    /// Optional isolation hardening (non-root user, dropped capabilities, …).
    #[serde(default)]
    pub hardening: SandboxHardening,
    /// Per-session resource limits. `None` uses the backend's `SANDBOX_*`
    /// defaults; a long-lived harness container needs its own budget.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resources: Option<SandboxResourceLimits>,
}

impl ExecSpec {
    pub fn command(command: Vec<String>) -> Self {
        Self {
            image: None,
            command,
            workdir: None,
            env: Vec::new(),
            timeout_ms: 60_000,
            network: None,
            extra_hosts: Vec::new(),
            labels: Vec::new(),
            mounts: Vec::new(),
            hardening: SandboxHardening::default(),
            resources: None,
        }
    }
}

/// A long-running process started **inside** an existing session container, with
/// its stdio attached in both directions.
///
/// This is what a supervised child process needs (dsh speaks newline-delimited
/// JSON-RPC): `exec`'s buffered `ExecOutput` cannot carry a conversation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttachedSpec {
    /// The command and its arguments, executed as argv (never a shell string).
    pub command: Vec<String>,
    /// Working directory inside the sandbox.
    pub workdir: Option<String>,
    /// Environment variables for this process only.
    pub env: Vec<(String, String)>,
}

impl AttachedSpec {
    pub fn command(command: Vec<String>) -> Self {
        Self {
            command,
            workdir: None,
            env: Vec::new(),
        }
    }
}

/// One chunk of a sandboxed process's output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogChunk {
    Stdout(String),
    Stderr(String),
}

/// Bytes written to an attached process's stdin.
pub type AttachedInput = Pin<Box<dyn AsyncWrite + Send>>;

/// Incremental output of an attached process.
pub type AttachedOutput = Pin<Box<dyn Stream<Item = Result<LogChunk, SandboxError>> + Send>>;

/// A live duplex handle on a process running inside the sandbox.
///
/// Dropping the streams does **not** terminate the process: the container is the
/// lifetime owner (`destroy` kills it). `exec_id` is kept so a caller can inspect
/// the exit code after the stream ends.
pub struct AttachedExec {
    pub exec_id: String,
    /// Bytes written here reach the process's stdin.
    pub stdin: AttachedInput,
    /// Incremental output; ends when the process closes its stdio.
    pub output: AttachedOutput,
}

impl std::fmt::Debug for AttachedExec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AttachedExec")
            .field("exec_id", &self.exec_id)
            .finish_non_exhaustive()
    }
}

/// Result of an execution.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Opaque handle to a spawned sandbox session.
#[derive(Debug, Clone)]
pub struct SandboxHandle {
    pub id: String,
}

/// A labelled container returned by backend maintenance queries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedContainer {
    pub id: String,
    pub labels: HashMap<String, String>,
}

/// A labelled named volume returned by backend maintenance queries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedVolume {
    pub name: String,
    pub labels: HashMap<String, String>,
}

#[derive(Debug, Error)]
pub enum SandboxError {
    #[error("sandbox spawn failed: {0}")]
    Spawn(String),
    #[error("sandbox exec failed: {0}")]
    Exec(String),
    #[error("sandbox not configured: {0}")]
    NotConfigured(String),
    /// The backend does not offer this lifecycle operation (never a silent no-op).
    #[error("unsupported: {0}")]
    Unsupported(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

/// Stable sandbox contract used by `agent-core` and `agent-cloud`.
#[async_trait]
pub trait Sandbox: Send + Sync {
    /// Spawn a persistent sandbox session and return a handle.
    async fn spawn(&self, spec: &ExecSpec) -> Result<SandboxHandle, SandboxError>;
    /// Execute `cmd` inside a previously spawned session.
    async fn exec(
        &self,
        handle: &SandboxHandle,
        cmd: &[String],
    ) -> Result<ExecOutput, SandboxError>;
    /// Tear down a sandbox session.
    async fn destroy(&self, handle: SandboxHandle) -> Result<(), SandboxError>;

    // ---- optional process attachment -----------------------------------
    // Defaults fail closed: a backend without a duplex channel says so instead
    // of pretending it started the process.

    /// Start `spec` inside `handle` with stdin/stdout/stderr attached.
    ///
    /// The process lifetime is bounded by the container's: callers stop it by
    /// destroying the session. Backends that cannot attach return
    /// [`SandboxError::Unsupported`].
    async fn exec_attached(
        &self,
        _handle: &SandboxHandle,
        _spec: &AttachedSpec,
    ) -> Result<AttachedExec, SandboxError> {
        Err(SandboxError::Unsupported(
            "this sandbox backend cannot attach a process's stdio".into(),
        ))
    }

    /// Unpack a tar archive into `target` **inside** the sandbox.
    ///
    /// Used to give a session files the control plane produced (a skill
    /// catalog, a seed workspace) without assuming a shared filesystem.
    async fn copy_in(
        &self,
        _handle: &SandboxHandle,
        _target: &str,
        _tar: Vec<u8>,
    ) -> Result<(), SandboxError> {
        Err(SandboxError::Unsupported(
            "this sandbox backend cannot copy files into a session".into(),
        ))
    }

    /// Whether `image` is already present in the backend.
    ///
    /// Boot-time preflight for backends that must not pull images (this repo has
    /// no registry client): a deployment that names an image the daemon does not
    /// have must fail at startup, not on the first turn.
    async fn has_image(&self, _image: &str) -> Result<bool, SandboxError> {
        Err(SandboxError::Unsupported(
            "this sandbox backend cannot report local images".into(),
        ))
    }

    // ---- managed resource maintenance ---------------------------------

    /// Create (or reuse) a named volume with management labels.
    async fn create_volume(
        &self,
        _name: &str,
        _labels: &[(String, String)],
    ) -> Result<(), SandboxError> {
        Err(SandboxError::Unsupported(
            "this sandbox backend cannot create labelled volumes".into(),
        ))
    }

    /// List containers carrying every `(key, value)` label.
    async fn list_containers(
        &self,
        _labels: &[(String, String)],
    ) -> Result<Vec<ManagedContainer>, SandboxError> {
        Err(SandboxError::Unsupported(
            "this sandbox backend cannot list labelled containers".into(),
        ))
    }

    /// List named volumes carrying every `(key, value)` label.
    async fn list_volumes(
        &self,
        _labels: &[(String, String)],
    ) -> Result<Vec<ManagedVolume>, SandboxError> {
        Err(SandboxError::Unsupported(
            "this sandbox backend cannot list labelled volumes".into(),
        ))
    }

    /// Remove a named volume. Missing volumes are not an error.
    async fn remove_volume(&self, _name: &str) -> Result<(), SandboxError> {
        Err(SandboxError::Unsupported(
            "this sandbox backend cannot remove named volumes".into(),
        ))
    }

    // ---- optional lifecycle (ADR-0022) ---------------------------------
    // Defaults fail closed: a backend that cannot pause says so, rather than
    // pretending the call worked.

    /// Which optional operations this backend really supports.
    fn capabilities(&self) -> SandboxCapabilities {
        SandboxCapabilities::none()
    }

    /// Current lifecycle state. Deliberately *not* the task state.
    async fn status(&self, _handle: &SandboxHandle) -> Result<SandboxLifecycle, SandboxError> {
        Err(SandboxError::Unsupported(
            "this sandbox backend cannot report lifecycle state".into(),
        ))
    }

    /// Freeze in place (memory retained, vCPU stops billing).
    async fn pause(&self, _handle: &SandboxHandle) -> Result<(), SandboxError> {
        Err(SandboxError::Unsupported(
            "this sandbox backend cannot pause".into(),
        ))
    }

    /// Resume from `paused` or `suspended`.
    async fn resume(&self, _handle: &SandboxHandle) -> Result<(), SandboxError> {
        Err(SandboxError::Unsupported(
            "this sandbox backend cannot resume".into(),
        ))
    }

    /// Stop with the filesystem retained (only disk keeps billing).
    async fn suspend(&self, _handle: &SandboxHandle) -> Result<(), SandboxError> {
        Err(SandboxError::Unsupported(
            "this sandbox backend cannot suspend".into(),
        ))
    }

    /// Capture filesystem + process state as an image.
    async fn checkpoint(&self, _handle: &SandboxHandle) -> Result<CheckpointRef, SandboxError> {
        Err(SandboxError::Unsupported(
            "this sandbox backend cannot create checkpoints".into(),
        ))
    }

    /// Derive a **new** sandbox from a checkpoint.
    ///
    /// Callers that enforce quotas must wrap the backend (see
    /// `agent_governance::sandbox::QuotaGuardSandbox`) so this path and `spawn`
    /// share one gate.
    async fn restore(
        &self,
        checkpoint: &CheckpointRef,
        _spec: &ExecSpec,
    ) -> Result<SandboxHandle, SandboxError> {
        checkpoint.validate()?;
        Err(SandboxError::Unsupported(
            "this sandbox backend cannot restore checkpoints".into(),
        ))
    }
}

/// Which sandbox backend to use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxProvider {
    Docker,
    Kata,
    Cube,
    /// Browser sandbox selector. The `BrowserSandbox` backend lives in the
    /// `aria-agent-browser` crate, so `from_provider` returns `NotConfigured`
    /// here. The browser tool family is injected for **every** provider by the
    /// cloud runtime (its container always comes from Docker), which keeps this
    /// value accepted for compatibility while no longer gating the family.
    Browser,
}

impl SandboxProvider {
    /// Parse a provider selector. `codex` was removed (ADR-0018) and deliberately
    /// returns `None` so a stale config fails loudly instead of silently falling
    /// back to docker.
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "docker" => Some(SandboxProvider::Docker),
            "kata" => Some(SandboxProvider::Kata),
            "cube" => Some(SandboxProvider::Cube),
            "browser" => Some(SandboxProvider::Browser),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            SandboxProvider::Docker => "docker",
            SandboxProvider::Kata => "kata",
            SandboxProvider::Cube => "cube",
            SandboxProvider::Browser => "browser",
        }
    }
}

/// Generic CLI-backed sandbox. `runner` is the binary (e.g. `docker`);
/// `run_args` are the args inserted before the image (e.g. `run --rm`, or
/// `run --runtime=kata --rm`).
struct CliSandbox {
    provider: SandboxProvider,
    runner: String,
    run_args: Vec<String>,
    default_image: String,
}

impl CliSandbox {
    fn new(
        provider: SandboxProvider,
        runner: &str,
        run_args: Vec<String>,
        default_image: &str,
    ) -> Self {
        Self {
            provider,
            runner: runner.to_string(),
            run_args,
            default_image: default_image.to_string(),
        }
    }

    fn image_of(&self, spec: &ExecSpec) -> String {
        spec.image
            .clone()
            .unwrap_or_else(|| self.default_image.clone())
    }

    /// Everything `cube run` is called with, in order.
    ///
    /// The environment goes in as `-e KEY=VALUE`: without it the sandbox would
    /// ignore the proxy wiring the control plane computed, and every tool inside
    /// would quietly bypass the egress proxy.
    fn run_arguments(&self, spec: &ExecSpec) -> Vec<String> {
        let mut args = self.run_args.clone();
        for (name, value) in &spec.env {
            args.push("-e".to_string());
            args.push(format!("{name}={value}"));
        }
        args.push(self.image_of(spec));
        args.extend(keep_alive_command());
        args
    }

    /// CLI args inserted before the image (introspection aid for tests).
    #[cfg(test)]
    fn run_args(&self) -> &[String] {
        &self.run_args
    }
}

#[async_trait]
impl Sandbox for CliSandbox {
    async fn spawn(&self, spec: &ExecSpec) -> Result<SandboxHandle, SandboxError> {
        // The Cube CLI has no network flag. Pretending to attach the sandbox to
        // the internal egress network would silently leave it with a default
        // route — a bypass. Refuse instead.
        if spec.network.is_some() {
            return Err(SandboxError::Unsupported(
                "the cube backend cannot enforce a custom network; \
                 use docker/kata for AGENT_EGRESS_ENFORCEMENT=network"
                    .into(),
            ));
        }
        // Same reasoning for identity: the CLI has no label flag, and dropping
        // them would make the proxy unable to map this container to a tenant.
        if !spec.labels.is_empty() {
            return Err(SandboxError::Unsupported(
                "the cube backend cannot apply sandbox identity labels".into(),
            ));
        }
        // No mount flag and no user/capability control in the CLI: a caller that
        // needs a workspace or a hardened container must not be told it got one.
        if !spec.mounts.is_empty() {
            return Err(SandboxError::Unsupported(
                "the cube backend cannot mount a workspace into the sandbox".into(),
            ));
        }
        if spec.hardening != SandboxHardening::default() {
            return Err(SandboxError::Unsupported(
                "the cube backend cannot apply isolation hardening".into(),
            ));
        }
        // Create a long-lived session container; real commands run via `exec`.
        let mut cmd = tokio::process::Command::new(&self.runner);
        cmd.args(self.run_arguments(spec));
        let out = cmd
            .output()
            .await
            .map_err(|e| SandboxError::Spawn(e.to_string()))?;
        if !out.status.success() {
            return Err(SandboxError::Spawn(
                String::from_utf8_lossy(&out.stderr).to_string(),
            ));
        }
        let id = String::from_utf8_lossy(&out.stdout).trim().to_string();
        Ok(SandboxHandle { id })
    }

    async fn exec(
        &self,
        handle: &SandboxHandle,
        cmd: &[String],
    ) -> Result<ExecOutput, SandboxError> {
        if cmd.is_empty() {
            return Err(SandboxError::Exec("empty command".into()));
        }
        let joined = shell_join(cmd);
        let mut command = tokio::process::Command::new(&self.runner);
        command
            .arg("exec")
            .arg(&handle.id)
            .args(["sh", "-c", &joined]);
        let out = command
            .output()
            .await
            .map_err(|e| SandboxError::Exec(e.to_string()))?;
        Ok(ExecOutput {
            exit_code: out.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&out.stdout).to_string(),
            stderr: String::from_utf8_lossy(&out.stderr).to_string(),
        })
    }

    async fn destroy(&self, handle: SandboxHandle) -> Result<(), SandboxError> {
        let mut command = tokio::process::Command::new(&self.runner);
        command.arg("rm").arg("-f").arg(&handle.id);
        let out = command
            .output()
            .await
            .map_err(|e| SandboxError::Exec(e.to_string()))?;
        if !out.status.success() {
            tracing::warn!(
                provider = self.provider.as_str(),
                stderr = %String::from_utf8_lossy(&out.stderr),
                "sandbox destroy reported a non-zero status"
            );
        }
        Ok(())
    }
}

/// Connect timeout (seconds) used when probing Docker sockets.
const DOCKER_TIMEOUT_SECS: u64 = 120;

/// Well-known Docker daemon socket locations, probed in order.
///
/// `/var/run/docker.sock` is the classic Linux location, but it is **not**
/// universal: Docker Desktop on macOS exposes the daemon at
/// `~/.docker/run/docker.sock` (and only symlinks `/var/run/docker.sock` when
/// the "default socket" option is enabled), Colima uses
/// `~/.colima/default/docker.sock`, and rootless setups (Docker Desktop on
/// Linux, Podman) live under `XDG_RUNTIME_DIR`. `ARIA_DOCKER_SOCKET` and
/// `DOCKER_HOST` (`unix://…`) always win when set.
fn candidate_sockets() -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push = |p: String| {
        let p = p.trim().to_string();
        if !p.is_empty() && !out.contains(&p) {
            out.push(p);
        }
    };

    if let Ok(p) = env::var("ARIA_DOCKER_SOCKET") {
        push(p);
    }
    if let Ok(host) = env::var("DOCKER_HOST") {
        // Non-unix schemes (e.g. `tcp://`) contribute no socket path; `push`
        // drops the empty string.
        push(host.strip_prefix("unix://").unwrap_or_default().to_string());
    }

    #[cfg(unix)]
    {
        push("/var/run/docker.sock".into());
        if let Ok(home) = env::var("HOME") {
            // Docker Desktop (macOS) and Colima.
            push(format!("{home}/.docker/run/docker.sock"));
            push(format!("{home}/.colima/default/docker.sock"));
        }
        if let Ok(xdg) = env::var("XDG_RUNTIME_DIR") {
            // Rootless Docker Desktop (Linux) and rootless Podman.
            push(format!("{xdg}/.docker/run/docker.sock"));
            push(format!("{xdg}/podman/podman.sock"));
        }
        push("/run/podman/podman.sock".into());
    }

    out
}

/// Try each candidate socket in order and return the first connection that
/// resolves. This only *constructs* a client (the socket file must exist); no
/// daemon round-trip is performed, so a stale socket still fails later at
/// `spawn`/`exec` with a normal [`SandboxError`].
fn connect_first(sockets: &[String]) -> Result<Docker, SandboxError> {
    let mut last: Option<String> = None;
    for path in sockets {
        match Docker::connect_with_socket(path, DOCKER_TIMEOUT_SECS, API_DEFAULT_VERSION) {
            Ok(docker) => {
                tracing::debug!(socket = %path, "connected to the Docker daemon");
                return Ok(docker);
            }
            Err(e) => {
                tracing::debug!(socket = %path, error = %e, "docker socket unavailable");
                last = Some(e.to_string());
            }
        }
    }
    Err(SandboxError::NotConfigured(format!(
        "no reachable Docker daemon: set DOCKER_HOST (or ARIA_DOCKER_SOCKET) to your daemon socket; probed: [{}]{}",
        sockets.join(", "),
        last.map(|e| format!(" (last error: {e})")).unwrap_or_default(),
    )))
}

/// Docker sandbox — the **default** provider.
///
/// Talks to the Docker **Engine API** through `bollard` — no `docker` CLI is
/// required inside the container. This matches the playground's deployment model:
/// the Compose `cloud` service mounts the host `/var/run/docker.sock` (DooD) and
/// the API is reached directly over that socket (or whatever `DOCKER_HOST`
/// points at). `DOCKER_HOST` is honored (e.g. `unix:///var/run/docker.sock` or a
/// remote `tcp://…`); when unset the well-known socket locations are probed.
///
/// The daemon connection is **lazy**: constructing a sandbox never panics and
/// never fails, so the agent runtime (and the whole test suite) works on
/// machines without a reachable daemon — including macOS, where Docker Desktop
/// does not expose `/var/run/docker.sock` by default. The connection is
/// established on the first `spawn`/`exec`/`destroy`, which then returns
/// [`SandboxError::NotConfigured`] if no daemon could be reached.
pub struct DockerSandbox {
    docker: OnceCell<Docker>,
    /// Explicit socket override; when set, discovery is skipped entirely.
    sockets: Option<Vec<String>>,
    /// Resource limits applied to every spawned sandbox container.
    resources: SandboxResourceLimits,
    /// Optional container runtime (e.g. `"kata"`). `None` = default runtime.
    runtime: Option<String>,
}

impl DockerSandbox {
    pub fn new() -> Self {
        Self {
            docker: OnceCell::new(),
            sockets: None,
            resources: SandboxResourceLimits::from_env(),
            runtime: None,
        }
    }

    /// Return the pinned container runtime, if any (e.g. `"kata"`). `None`
    /// means the daemon's default runtime.
    pub fn runtime(&self) -> Option<&str> {
        self.runtime.as_deref()
    }

    /// Build a sandbox around an explicit daemon client. Used by tests (and by
    /// embedders that already own a `bollard::Docker`), so the Docker I/O paths
    /// can be exercised against a stub Engine API instead of a live daemon.
    pub fn with_client(docker: Docker) -> Self {
        Self {
            docker: OnceCell::from(docker),
            sockets: None,
            resources: SandboxResourceLimits::from_env(),
            runtime: None,
        }
    }

    /// Pin the sandbox to one socket path (no `DOCKER_HOST`/auto-discovery).
    pub fn with_socket(path: impl Into<String>) -> Self {
        Self {
            docker: OnceCell::new(),
            sockets: Some(vec![path.into()]),
            resources: SandboxResourceLimits::from_env(),
            runtime: None,
        }
    }

    /// Build a sandbox that runs containers under a specific Docker runtime
    /// (e.g. `"kata"`). Used by [`KataSandbox`]; reuses the same bollard client
    /// and the same [`SandboxResourceLimits`] as the default Docker provider.
    pub fn with_runtime(runtime: impl Into<String>) -> Self {
        Self {
            docker: OnceCell::new(),
            sockets: None,
            resources: SandboxResourceLimits::from_env(),
            runtime: Some(runtime.into()),
        }
    }

    /// Resolve (and memoize) the daemon client.
    pub async fn client(&self) -> Result<&Docker, SandboxError> {
        self.docker
            .get_or_try_init(|| async {
                match &self.sockets {
                    Some(sockets) => connect_first(sockets),
                    // `connect_with_local_defaults` honors `DOCKER_HOST` (including
                    // `tcp://…` and the Windows named pipe) and TLS settings.
                    None => match Docker::connect_with_local_defaults() {
                        Ok(docker) => Ok(docker),
                        Err(_) => connect_first(&candidate_sockets()),
                    },
                }
            })
            .await
    }
}

#[async_trait]
impl Sandbox for DockerSandbox {
    async fn spawn(&self, spec: &ExecSpec) -> Result<SandboxHandle, SandboxError> {
        let docker = self.client().await?;
        let image = spec
            .image
            .clone()
            .unwrap_or_else(|| "alpine:latest".to_string());
        let name = format!("aria-sandbox-{}", uuid::Uuid::new_v4());
        let resources = spec.resources.unwrap_or(self.resources);
        docker
            .create_container(
                Some(CreateContainerOptions {
                    name: &name,
                    platform: None,
                }),
                Config {
                    image: Some(image),
                    // A session container outlives any single command, so it
                    // needs a keep-alive loop — `sleep 3600` would silently kill
                    // the session after an hour.
                    cmd: Some(keep_alive_command()),
                    tty: Some(false),
                    // `exec_attached` attaches to its own exec, but a backend may
                    // refuse stdin attachment unless the container keeps stdin
                    // open.
                    open_stdin: Some(true),
                    stdin_once: Some(false),
                    user: spec.hardening.user.clone(),
                    env: Some(env_to_docker(&spec.env)),
                    working_dir: spec.workdir.clone(),
                    labels: labels_to_docker(&spec.labels),
                    host_config: Some(build_host_config(&resources, self.runtime.as_deref(), spec)),
                    ..Default::default()
                },
            )
            .await
            .map_err(|e| SandboxError::Spawn(e.to_string()))?;
        docker
            .start_container(&name, None::<StartContainerOptions<String>>)
            .await
            .map_err(|e| SandboxError::Spawn(e.to_string()))?;
        Ok(SandboxHandle { id: name })
    }

    async fn exec(
        &self,
        handle: &SandboxHandle,
        cmd: &[String],
    ) -> Result<ExecOutput, SandboxError> {
        if cmd.is_empty() {
            return Err(SandboxError::Exec("empty command".into()));
        }
        let joined = shell_join(cmd);
        let docker = self.client().await?;
        let exec = docker
            .create_exec(
                &handle.id,
                CreateExecOptions {
                    cmd: Some(vec!["sh".to_string(), "-c".to_string(), joined]),
                    attach_stdout: Some(true),
                    attach_stderr: Some(true),
                    ..Default::default()
                },
            )
            .await
            .map_err(|e| SandboxError::Exec(e.to_string()))?;

        let id = exec.id.clone();
        let (mut output, _input) = split_started(
            docker
                .start_exec(&id, None)
                .await
                .map_err(|e| SandboxError::Exec(e.to_string()))?,
        )?;
        let mut stdout = String::new();
        let mut stderr = String::new();
        use futures::StreamExt;
        while let Some(frame) = output.next().await {
            match frame.map_err(|e| SandboxError::Exec(e.to_string()))? {
                bollard::container::LogOutput::StdOut { message } => {
                    stdout.push_str(&String::from_utf8_lossy(&message));
                }
                bollard::container::LogOutput::StdErr { message } => {
                    stderr.push_str(&String::from_utf8_lossy(&message));
                }
                _ => {}
            }
        }
        let exit_code = docker
            .inspect_exec(&id)
            .await
            .map(|r| r.exit_code.unwrap_or(-1) as i32)
            .unwrap_or(-1);
        Ok(ExecOutput {
            exit_code,
            stdout,
            stderr,
        })
    }

    async fn destroy(&self, handle: SandboxHandle) -> Result<(), SandboxError> {
        let docker = self.client().await?;
        match docker
            .remove_container(
                &handle.id,
                Some(RemoveContainerOptions {
                    force: true,
                    ..Default::default()
                }),
            )
            .await
        {
            Ok(()) => Ok(()),
            Err(e) if is_not_found(&e) => Ok(()),
            Err(e) => Err(SandboxError::Exec(e.to_string())),
        }
    }

    async fn exec_attached(
        &self,
        handle: &SandboxHandle,
        spec: &AttachedSpec,
    ) -> Result<AttachedExec, SandboxError> {
        if spec.command.is_empty() {
            return Err(SandboxError::Exec("empty command".into()));
        }
        let docker = self.client().await?;
        let exec = docker
            .create_exec(
                &handle.id,
                CreateExecOptions {
                    // argv, never a shell string: the caller owns the command.
                    cmd: Some(spec.command.clone()),
                    attach_stdin: Some(true),
                    attach_stdout: Some(true),
                    attach_stderr: Some(true),
                    working_dir: spec.workdir.clone(),
                    env: if spec.env.is_empty() {
                        None
                    } else {
                        Some(env_to_docker(&spec.env))
                    },
                    ..Default::default()
                },
            )
            .await
            .map_err(|e| SandboxError::Exec(e.to_string()))?;
        let exec_id = exec.id.clone();
        let (output, input) = split_started(
            docker
                .start_exec(&exec_id, None)
                .await
                .map_err(|e| SandboxError::Exec(e.to_string()))?,
        )?;
        use futures::StreamExt;
        let chunks = output.filter_map(|frame| async move {
            match frame {
                Ok(bollard::container::LogOutput::StdOut { message }) => Some(Ok(
                    LogChunk::Stdout(String::from_utf8_lossy(&message).to_string()),
                )),
                Ok(bollard::container::LogOutput::StdErr { message }) => Some(Ok(
                    LogChunk::Stderr(String::from_utf8_lossy(&message).to_string()),
                )),
                // Console/stdin frames carry nothing a caller can use.
                Ok(_) => None,
                Err(e) => Some(Err(SandboxError::Exec(e.to_string()))),
            }
        });
        Ok(AttachedExec {
            exec_id,
            stdin: input,
            output: Box::pin(chunks),
        })
    }

    async fn copy_in(
        &self,
        handle: &SandboxHandle,
        target: &str,
        tar: Vec<u8>,
    ) -> Result<(), SandboxError> {
        let docker = self.client().await?;
        docker
            .upload_to_container(
                &handle.id,
                Some(UploadToContainerOptions {
                    path: target.to_string(),
                    // Refuse a type conflict instead of silently replacing a
                    // directory with a file (or the reverse).
                    no_overwrite_dir_non_dir: "1".to_string(),
                }),
                tar.into(),
            )
            .await
            .map_err(|e| SandboxError::Exec(format!("copy_in {target}: {e}")))
    }

    async fn has_image(&self, image: &str) -> Result<bool, SandboxError> {
        let docker = self.client().await?;
        image_available(docker.inspect_image(image).await)
            .map_err(|message| SandboxError::Exec(format!("{message}: {image}")))
    }

    async fn create_volume(
        &self,
        name: &str,
        labels: &[(String, String)],
    ) -> Result<(), SandboxError> {
        let docker = self.client().await?;
        let labels = labels.iter().cloned().collect::<HashMap<_, _>>();
        docker
            .create_volume(CreateVolumeOptions {
                name: name.to_string(),
                labels,
                ..Default::default()
            })
            .await
            .map_err(|e| SandboxError::Exec(format!("create volume {name}: {e}")))?;
        Ok(())
    }

    async fn list_containers(
        &self,
        labels: &[(String, String)],
    ) -> Result<Vec<ManagedContainer>, SandboxError> {
        let docker = self.client().await?;
        let mut filters = HashMap::new();
        filters.insert(
            "label".to_string(),
            labels
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>(),
        );
        let list = docker
            .list_containers(Some(ListContainersOptions {
                all: true,
                filters,
                ..Default::default()
            }))
            .await
            .map_err(|e| SandboxError::Exec(format!("list sandbox containers: {e}")))?;
        Ok(list
            .into_iter()
            .filter_map(|c| {
                let id = c.id?;
                Some(ManagedContainer {
                    id,
                    labels: c.labels.unwrap_or_default(),
                })
            })
            .collect())
    }

    async fn list_volumes(
        &self,
        labels: &[(String, String)],
    ) -> Result<Vec<ManagedVolume>, SandboxError> {
        let docker = self.client().await?;
        let mut filters = HashMap::new();
        filters.insert(
            "label".to_string(),
            labels
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>(),
        );
        let response = docker
            .list_volumes(Some(ListVolumesOptions { filters }))
            .await
            .map_err(|e| SandboxError::Exec(format!("list sandbox volumes: {e}")))?;
        Ok(response
            .volumes
            .unwrap_or_default()
            .into_iter()
            .map(|v| ManagedVolume {
                name: v.name,
                labels: v.labels,
            })
            .collect())
    }

    async fn remove_volume(&self, name: &str) -> Result<(), SandboxError> {
        let docker = self.client().await?;
        match docker
            .remove_volume(name, None::<RemoveVolumeOptions>)
            .await
        {
            Ok(()) => Ok(()),
            Err(e) if is_not_found(&e) => Ok(()),
            Err(e) => Err(SandboxError::Exec(format!("remove volume {name}: {e}"))),
        }
    }

    fn capabilities(&self) -> SandboxCapabilities {
        SandboxCapabilities::docker()
    }

    async fn status(&self, handle: &SandboxHandle) -> Result<SandboxLifecycle, SandboxError> {
        let docker = self.client().await?;
        let info = docker
            .inspect_container(&handle.id, None)
            .await
            .map_err(|e| SandboxError::Exec(format!("inspect {}: {e}", handle.id)))?;
        let state = info.state.unwrap_or_default();
        let running = state.running.unwrap_or(false);
        let paused = state.paused.unwrap_or(false);
        let status = state
            .status
            .as_ref()
            .map(|s| s.to_string().to_ascii_lowercase())
            .unwrap_or_default();
        Ok(if paused {
            SandboxLifecycle::Paused
        } else if running {
            SandboxLifecycle::Running
        } else {
            match status.as_str() {
                "created" => SandboxLifecycle::Creating,
                "exited" | "stopped" => SandboxLifecycle::Suspended,
                "removing" | "dead" => SandboxLifecycle::Destroyed,
                "" => SandboxLifecycle::Failed,
                _ => SandboxLifecycle::Suspended,
            }
        })
    }

    async fn pause(&self, handle: &SandboxHandle) -> Result<(), SandboxError> {
        let docker = self.client().await?;
        let current = self.status(handle).await?;
        current.transition_to(SandboxLifecycle::Paused)?;
        docker
            .pause_container(&handle.id)
            .await
            .map_err(|e| SandboxError::Exec(format!("pause {}: {e}", handle.id)))
    }

    async fn resume(&self, handle: &SandboxHandle) -> Result<(), SandboxError> {
        let docker = self.client().await?;
        let current = self.status(handle).await?;
        if current == SandboxLifecycle::Running {
            return Ok(());
        }
        current.transition_to(SandboxLifecycle::Running)?;
        match current {
            SandboxLifecycle::Paused => docker
                .unpause_container(&handle.id)
                .await
                .map_err(|e| SandboxError::Exec(format!("unpause {}: {e}", handle.id))),
            // A suspended container keeps its filesystem but not its processes:
            // starting it again is the documented resume path.
            _ => docker
                .start_container(&handle.id, None::<StartContainerOptions<String>>)
                .await
                .map_err(|e| SandboxError::Exec(format!("start {}: {e}", handle.id))),
        }
    }

    async fn suspend(&self, handle: &SandboxHandle) -> Result<(), SandboxError> {
        let docker = self.client().await?;
        let current = self.status(handle).await?;
        if current == SandboxLifecycle::Suspended {
            return Ok(());
        }
        current.transition_to(SandboxLifecycle::Suspended)?;
        docker
            .stop_container(&handle.id, None)
            .await
            .map_err(|e| SandboxError::Exec(format!("stop {}: {e}", handle.id)))
    }

    async fn checkpoint(&self, handle: &SandboxHandle) -> Result<CheckpointRef, SandboxError> {
        let docker = self.client().await?;
        let repo = checkpoint_repo(&handle.id);
        let response = docker
            .commit_container(
                CommitContainerOptions {
                    container: handle.id.clone(),
                    repo: repo.clone(),
                    tag: "latest".to_string(),
                    comment: "aria-agent checkpoint".to_string(),
                    author: "aria-agent".to_string(),
                    // Pause while committing so the filesystem is consistent.
                    pause: true,
                    changes: None,
                },
                Config::<String>::default(),
            )
            .await
            .map_err(|e| SandboxError::Exec(format!("commit {}: {e}", handle.id)))?;
        let image = checkpoint_image(response.id.as_deref(), &repo);
        Ok(CheckpointRef::new(
            image,
            handle.id.clone(),
            lifecycle::now_ms(),
        ))
    }

    async fn restore(
        &self,
        checkpoint: &CheckpointRef,
        spec: &ExecSpec,
    ) -> Result<SandboxHandle, SandboxError> {
        checkpoint.validate()?;
        let docker = self.client().await?;
        let name = format!("aria-sandbox-{}", uuid::Uuid::new_v4());
        docker
            .create_container(
                Some(CreateContainerOptions {
                    name: &name,
                    platform: None,
                }),
                Config {
                    image: Some(checkpoint.image.clone()),
                    cmd: Some(keep_alive_command()),
                    tty: Some(false),
                    open_stdin: Some(true),
                    stdin_once: Some(false),
                    user: spec.hardening.user.clone(),
                    env: Some(env_to_docker(&spec.env)),
                    working_dir: spec.workdir.clone(),
                    labels: labels_to_docker(&spec.labels),
                    host_config: Some(build_host_config(
                        &spec.resources.unwrap_or(self.resources),
                        self.runtime.as_deref(),
                        spec,
                    )),
                    ..Default::default()
                },
            )
            .await
            .map_err(|e| SandboxError::Exec(format!("restore {}: {e}", checkpoint.id)))?;
        docker
            .start_container(&name, None::<StartContainerOptions<String>>)
            .await
            .map_err(|e| SandboxError::Exec(format!("start restored {name}: {e}")))?;
        Ok(SandboxHandle { id: name })
    }
}

/// Convert `(KEY, VALUE)` pairs into Docker's `KEY=VALUE` env strings.
fn env_to_docker(env: &[(String, String)]) -> Vec<String> {
    env.iter().map(|(k, v)| format!("{k}={v}")).collect()
}

/// Whether an `inspect_image` result means "present".
///
/// A `404` is an **answer** ("the image is not there"), not an infrastructure
/// failure: preflight must report `false` so the operator gets the build command
/// instead of a generic daemon error.
fn image_available(
    result: Result<bollard::models::ImageInspect, bollard::errors::Error>,
) -> Result<bool, String> {
    match result {
        Ok(_) => Ok(true),
        Err(e) if is_not_found(&e) => Ok(false),
        Err(e) => Err(format!("inspect image failed: {e}")),
    }
}

fn is_not_found(error: &bollard::errors::Error) -> bool {
    matches!(
        error,
        bollard::errors::Error::DockerResponseServerError {
            status_code: 404,
            ..
        }
    )
}

/// The command a session container idles on.
///
/// A session must stay alive for as long as its caller keeps the handle, so the
/// old `sleep 3600` was a latent one-hour cap. A loop re-arms the sleep and
/// `trap`-free `sh` stays a valid pid 1 for every image we ship (busybox and
/// coreutils alike).
fn keep_alive_command() -> Vec<String> {
    vec![
        "sh".to_string(),
        "-c".to_string(),
        "while true; do sleep 3600; done".to_string(),
    ]
}

/// Boxed output stream of one attached exec.
pub type ExecFrames = Pin<
    Box<dyn Stream<Item = Result<bollard::container::LogOutput, bollard::errors::Error>> + Send>,
>;

/// Boxed writer to one attached exec's stdin.
pub type ExecSink = Pin<Box<dyn AsyncWrite + Send>>;

/// Split `start_exec`'s result into (frames, stdin).
///
/// `Detached` is a protocol violation here: every caller attaches because it
/// needs the conversation. Keeping the branch in one place means it is covered
/// by a unit test instead of being an unreachable arm inside two async fns.
fn split_started(started: StartExecResults) -> Result<(ExecFrames, ExecSink), SandboxError> {
    match started {
        StartExecResults::Attached { input, output } => Ok((output, input)),
        StartExecResults::Detached => Err(SandboxError::Exec(
            "docker exec returned a detached stream".into(),
        )),
    }
}

/// Container labels tell the egress proxy which tenant a source IP belongs to.
fn labels_to_docker(
    labels: &[(String, String)],
) -> Option<std::collections::HashMap<String, String>> {
    if labels.is_empty() {
        None
    } else {
        Some(labels.iter().cloned().collect())
    }
}

/// Kata sandbox — Docker Engine API with the `kata` runtime.
///
/// Kata containers are started exactly like Docker containers but with
/// `HostConfig.runtime = "kata"`, so they reuse the same bollard client and the
/// same [`SandboxResourceLimits`] as the default Docker provider. No `docker`
/// CLI is involved.
pub struct KataSandbox {
    inner: DockerSandbox,
}

impl KataSandbox {
    pub fn new() -> Self {
        Self {
            inner: DockerSandbox::with_runtime("kata"),
        }
    }

    /// Runtime this Kata sandbox pins (`"kata"`).
    pub fn runtime(&self) -> Option<&str> {
        self.inner.runtime()
    }

    /// Point the wrapper at a scripted client (tests only): the forwarders must
    /// be provable without a real daemon.
    #[cfg(test)]
    fn with_client(client: Docker) -> Self {
        let mut inner = DockerSandbox::with_client(client);
        inner.runtime = Some("kata".into());
        Self { inner }
    }
}

#[async_trait]
impl Sandbox for KataSandbox {
    async fn spawn(&self, spec: &ExecSpec) -> Result<SandboxHandle, SandboxError> {
        self.inner.spawn(spec).await
    }
    async fn exec(
        &self,
        handle: &SandboxHandle,
        cmd: &[String],
    ) -> Result<ExecOutput, SandboxError> {
        self.inner.exec(handle, cmd).await
    }
    async fn destroy(&self, handle: SandboxHandle) -> Result<(), SandboxError> {
        self.inner.destroy(handle).await
    }
    async fn exec_attached(
        &self,
        handle: &SandboxHandle,
        spec: &AttachedSpec,
    ) -> Result<AttachedExec, SandboxError> {
        self.inner.exec_attached(handle, spec).await
    }
    async fn copy_in(
        &self,
        handle: &SandboxHandle,
        target: &str,
        tar: Vec<u8>,
    ) -> Result<(), SandboxError> {
        self.inner.copy_in(handle, target, tar).await
    }
    async fn has_image(&self, image: &str) -> Result<bool, SandboxError> {
        self.inner.has_image(image).await
    }
    fn capabilities(&self) -> SandboxCapabilities {
        self.inner.capabilities()
    }
    async fn status(&self, handle: &SandboxHandle) -> Result<SandboxLifecycle, SandboxError> {
        self.inner.status(handle).await
    }
    async fn pause(&self, handle: &SandboxHandle) -> Result<(), SandboxError> {
        self.inner.pause(handle).await
    }
    async fn resume(&self, handle: &SandboxHandle) -> Result<(), SandboxError> {
        self.inner.resume(handle).await
    }
    async fn suspend(&self, handle: &SandboxHandle) -> Result<(), SandboxError> {
        self.inner.suspend(handle).await
    }
    async fn checkpoint(&self, handle: &SandboxHandle) -> Result<CheckpointRef, SandboxError> {
        self.inner.checkpoint(handle).await
    }
    async fn restore(
        &self,
        checkpoint: &CheckpointRef,
        spec: &ExecSpec,
    ) -> Result<SandboxHandle, SandboxError> {
        self.inner.restore(checkpoint, spec).await
    }
}

/// Cube sandbox — shells out to the `cube` CLI. The exact flags depend on the
/// deployed Cube runtime; adjust `run_args` per environment.
pub struct CubeSandbox {
    inner: CliSandbox,
}

impl CubeSandbox {
    pub fn new() -> Self {
        let res = SandboxResourceLimits::from_env();
        // `cube` is a standalone microVM runtime with its own CLI; it does **not**
        // speak the Docker Engine API, so resource limits are best-effort here.
        // These flags mirror docker-style options and may need adjustment for
        // your deployed Cube runtime.
        let run_args = vec![
            "sandbox".into(),
            "run".into(),
            "--rm".into(),
            "--cpus".into(),
            res.cpus.to_string(),
            "--memory".into(),
            res.memory_bytes.to_string(),
        ];
        Self {
            inner: CliSandbox::new(SandboxProvider::Cube, "cube", run_args, "cube-image:latest"),
        }
    }

    /// Resource flags this Cube sandbox passes to the `cube` CLI. Introspection
    /// aid for tests; the Cube runtime may require different flags per
    /// deployment, so this is not part of the public contract.
    #[cfg(test)]
    pub(crate) fn run_args(&self) -> &[String] {
        self.inner.run_args()
    }
}

#[async_trait]
impl Sandbox for CubeSandbox {
    async fn spawn(&self, spec: &ExecSpec) -> Result<SandboxHandle, SandboxError> {
        self.inner.spawn(spec).await
    }
    async fn exec(
        &self,
        handle: &SandboxHandle,
        cmd: &[String],
    ) -> Result<ExecOutput, SandboxError> {
        self.inner.exec(handle, cmd).await
    }
    async fn destroy(&self, handle: SandboxHandle) -> Result<(), SandboxError> {
        self.inner.destroy(handle).await
    }
}

impl Default for DockerSandbox {
    fn default() -> Self {
        Self::new()
    }
}

impl Default for KataSandbox {
    fn default() -> Self {
        Self::new()
    }
}

impl Default for CubeSandbox {
    fn default() -> Self {
        Self::new()
    }
}

/// The platform default sandbox: Docker.
pub fn default_sandbox() -> Box<dyn Sandbox> {
    Box::new(DockerSandbox::new())
}

/// Build a sandbox from a provider selector (config-driven).
///
/// The browser backend lives in the `aria-agent-browser` crate; the cloud/FFI
/// runtimes construct `BrowserSandbox` and inject it as a `ToolHandler` (via
/// `Agent::with_handlers`) alongside the regular shell sandbox, so this function
/// returns [`SandboxError::NotConfigured`] for it.
pub fn from_provider(provider: SandboxProvider) -> Result<Box<dyn Sandbox>, SandboxError> {
    match provider {
        SandboxProvider::Docker => Ok(Box::new(DockerSandbox::new())),
        SandboxProvider::Kata => Ok(Box::new(KataSandbox::new())),
        SandboxProvider::Cube => Ok(Box::new(CubeSandbox::new())),
        SandboxProvider::Browser => Err(SandboxError::NotConfigured(
            "browser sandbox backend is provided by the aria-agent-browser crate; \
             construct it and inject via Agent::with_handlers"
                .into(),
        )),
    }
}

fn shell_join(cmd: &[String]) -> String {
    cmd.iter()
        .map(|a| {
            if a.contains(char::is_whitespace) || a.contains('"') || a.contains('\'') {
                format!("'{}'", a.replace('\'', "'\\''"))
            } else {
                a.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_docker() {
        let s = default_sandbox();
        // type-erased; just ensure construction does not panic
        let _ = s;
    }

    #[test]
    fn docker_sandbox_construction_never_panics() {
        // Regression: on macOS the daemon socket is not `/var/run/docker.sock`,
        // and construction used to `expect()` on that path.
        let _ = DockerSandbox::new();
        let _ = DockerSandbox::with_socket("/definitely/not/a/docker.sock");
        let _ = default_sandbox();
    }

    #[cfg(unix)]
    #[test]
    fn candidate_sockets_include_desktop_and_colima() {
        let _lock = SOCKET_ENV_LOCK.lock().unwrap();
        let cands = candidate_sockets();
        assert!(cands.contains(&"/var/run/docker.sock".to_string()));
        // Docker Desktop (macOS) and Colima keep the daemon under `$HOME`.
        let home = env::var("HOME").ok();
        for home in home.iter() {
            assert!(cands.contains(&format!("{home}/.docker/run/docker.sock")));
            assert!(cands.contains(&format!("{home}/.colima/default/docker.sock")));
        }
        // No duplicates.
        let mut seen = std::collections::HashSet::new();
        for c in &cands {
            assert!(seen.insert(c.clone()), "duplicate candidate: {c}");
        }
    }

    #[tokio::test]
    async fn resolve_docker_returns_error_instead_of_panicking() {
        // Whether or not a daemon exists locally, resolution must not panic;
        // when it fails it must be a `NotConfigured` naming the env override.
        match DockerSandbox::new().client().await {
            Ok(_) => {}
            Err(SandboxError::NotConfigured(msg)) => assert!(msg.contains("DOCKER_HOST")),
            Err(other) => panic!("unexpected error: {other}"),
        }
    }

    #[tokio::test]
    async fn unreachable_daemon_surfaces_error_not_panic() {
        let sandbox = DockerSandbox::with_socket("/definitely/not/a/docker.sock");
        let spec = ExecSpec::command(vec!["true".into()]);
        let res = sandbox.spawn(&spec).await;
        assert!(res.is_err(), "spawn must fail when no daemon is reachable");
        let err = sandbox
            .exec(&SandboxHandle { id: "nope".into() }, &["true".into()])
            .await;
        assert!(err.is_err());
        let destroyed = sandbox.destroy(SandboxHandle { id: "nope".into() }).await;
        assert!(destroyed.is_err());
    }

    #[test]
    fn provider_parsing() {
        assert_eq!(
            SandboxProvider::parse("docker"),
            Some(SandboxProvider::Docker)
        );
        assert_eq!(SandboxProvider::parse("KATA"), Some(SandboxProvider::Kata));
        assert_eq!(SandboxProvider::parse("cube"), Some(SandboxProvider::Cube));
        assert_eq!(SandboxProvider::parse("podman"), None);
        let _ = uuid::Uuid::new_v4();
    }

    #[test]
    fn shell_join_quotes() {
        assert_eq!(
            shell_join(&["echo".into(), "hello world".into()]),
            "echo 'hello world'"
        );
    }

    #[test]
    fn exec_spec_command_defaults() {
        let s = ExecSpec::command(vec!["echo".into(), "hi".into()]);
        assert_eq!(s.command, vec!["echo", "hi"]);
        assert_eq!(s.timeout_ms, 60_000);
        assert!(s.image.is_none());
        assert!(s.workdir.is_none());
        assert!(s.env.is_empty());
    }

    #[test]
    fn shell_join_empty_and_escapes() {
        assert_eq!(shell_join(&[]), "");
        // A token containing a double-quote is single-quoted (no inner escaping needed).
        assert_eq!(shell_join(&["a\"b".into()]), "'a\"b'");
        // A token containing a single-quote is escaped as '\''.
        assert_eq!(shell_join(&["it's".into()]), "'it'\\''s'");
    }

    #[test]
    fn provider_as_str_roundtrip() {
        for p in [
            SandboxProvider::Docker,
            SandboxProvider::Kata,
            SandboxProvider::Cube,
        ] {
            let s = p.as_str();
            assert_eq!(SandboxProvider::parse(s), Some(p));
        }
    }

    #[test]
    fn provider_parse_is_case_insensitive_and_rejects_unknown() {
        assert_eq!(
            SandboxProvider::parse("DOCKER"),
            Some(SandboxProvider::Docker)
        );
        assert_eq!(SandboxProvider::parse("Kata"), Some(SandboxProvider::Kata));
        // `codex` was removed (ADR-0018): it must not resolve to a provider.
        assert_eq!(SandboxProvider::parse("codex"), None);
        assert_eq!(SandboxProvider::parse("podman"), None);
        assert_eq!(SandboxProvider::parse(""), None);
    }

    #[test]
    fn from_provider_builds_all_published_variants() {
        for p in [
            SandboxProvider::Docker,
            SandboxProvider::Kata,
            SandboxProvider::Cube,
        ] {
            let _ = from_provider(p).expect("published provider must build");
        }
        let _ = CubeSandbox::new();
        let _ = KataSandbox::new();
    }

    #[test]
    fn resource_limit_parsers_default_and_reject_bad_input() {
        // cpus
        assert_eq!(parse_cpu(Some("1.5".into()), 1.0), 1.5);
        assert_eq!(parse_cpu(Some("0".into()), 1.0), 1.0);
        assert_eq!(parse_cpu(Some("nope".into()), 2.0), 2.0);
        assert_eq!(parse_cpu(None, 1.0), 1.0);
        // memory
        assert_eq!(parse_memory(Some("512k".into()), 0), 512 * 1024);
        assert_eq!(parse_memory(Some("512m".into()), 0), 512 * 1024 * 1024);
        assert_eq!(parse_memory(Some("1g".into()), 0), 1024 * 1024 * 1024);
        assert_eq!(
            parse_memory(Some("4t".into()), 0),
            4 * 1024 * 1024 * 1024 * 1024
        );
        assert_eq!(parse_memory(Some("1024".into()), 0), 1024);
        assert_eq!(parse_memory(Some("bad".into()), 999), 999);
        assert_eq!(parse_memory(None, 123), 123);
        // pids
        assert_eq!(parse_pids(Some("100".into()), 256), 100);
        assert_eq!(parse_pids(Some("-1".into()), 256), 256);
        assert_eq!(parse_pids(None, 256), 256);
    }

    #[test]
    fn kata_sandbox_wraps_docker_with_kata_runtime() {
        // Kata must build without a daemon and wrap a Docker-backed sandbox.
        let _ = KataSandbox::new();
    }

    #[test]
    fn kata_runtime_is_kata() {
        // Kata must pin the Docker runtime to "kata" and build without a daemon.
        let kata = KataSandbox::new();
        assert_eq!(kata.runtime(), Some("kata"));
        let _ = kata;
    }

    #[test]
    fn cube_and_kata_construction_never_panics() {
        let _ = KataSandbox::new();
        let _ = CubeSandbox::new();
    }

    #[test]
    fn cube_sandbox_maps_resource_limits_to_cli_flags() {
        // The Cube CLI must carry the parsed SANDBOX_* values into its run args.
        // Computed against `from_env()` so the expectation stays in sync with the
        // actual parsing (deterministic when the vars are unset).
        let cube = CubeSandbox::new();
        let res = SandboxResourceLimits::from_env();
        let expected = [
            "sandbox".to_string(),
            "run".to_string(),
            "--rm".to_string(),
            "--cpus".to_string(),
            res.cpus.to_string(),
            "--memory".to_string(),
            res.memory_bytes.to_string(),
        ];
        assert_eq!(cube.run_args(), &expected[..]);
    }

    #[test]
    fn cube_run_forwards_the_proxy_environment() {
        // The CLI has no network flag, but it does take `-e`: dropping the env
        // would leave every tool inside the sandbox bypassing the proxy.
        let cube = CubeSandbox::new();
        let mut spec = ExecSpec::command(vec!["true".into()]);
        spec.env = vec![(
            "HTTP_PROXY".to_string(),
            "http://aria-egress-proxy:8080".to_string(),
        )];
        let args = cube.inner.run_arguments(&spec);
        assert!(
            args.windows(2).any(
                |pair| pair[0] == "-e" && pair[1] == "HTTP_PROXY=http://aria-egress-proxy:8080"
            ),
            "{args:?}"
        );
        assert_eq!(
            args.last().map(String::as_str),
            Some("while true; do sleep 3600; done")
        );
    }

    #[tokio::test]
    async fn kata_forwards_attach_copy_and_image_probes() {
        // Kata reuses the Docker transport, so the three optional methods must
        // reach the daemon instead of degrading to `Unsupported`.
        let stub = EngineStub::start();
        let kata = KataSandbox::with_client(stub.client());
        assert_eq!(kata.runtime(), Some("kata"));
        assert!(kata
            .has_image("ariacompute/agent-dsh-sandbox:latest")
            .await
            .unwrap());
        let handle = SandboxHandle { id: "c".into() };
        kata.copy_in(&handle, "/aria/session", Vec::new())
            .await
            .unwrap();
        let attached = kata
            .exec_attached(&handle, &AttachedSpec::command(vec!["dsh".into()]))
            .await
            .unwrap();
        assert_eq!(attached.exec_id, "exec-1");
    }

    #[tokio::test]
    async fn kata_spawn_surfaces_error_without_daemon() {
        // Kata shares the bollard path with Docker: spawn/exec/destroy must
        // surface an error (not panic) when no daemon is reachable. Pin the
        // socket so a host with a running daemon cannot satisfy the call.
        let mut inner = DockerSandbox::with_socket("/definitely/not/a/docker.sock");
        inner.runtime = Some("kata".into());
        let kata = KataSandbox { inner };
        assert_eq!(kata.runtime(), Some("kata"));
        let spec = ExecSpec::command(vec!["true".into()]);
        let res = kata.spawn(&spec).await;
        assert!(
            res.is_err(),
            "kata spawn must fail when no daemon is reachable"
        );
    }

    #[tokio::test]
    async fn cube_missing_binary_surfaces_error_not_panic() {
        // Model the `cube` CLI being absent: route the same CliSandbox path that
        // `CubeSandbox` uses through a non-existent runner. spawn/exec must fail
        // with an error (not panic); destroy must never panic.
        let sandbox = CliSandbox::new(
            SandboxProvider::Cube,
            "definitely-no-such-binary-xyz",
            vec!["sandbox".into(), "run".into(), "--rm".into()],
            "cube-image:latest",
        );
        let spec = ExecSpec::command(vec!["true".into()]);
        let res = sandbox.spawn(&spec).await;
        assert!(
            res.is_err(),
            "spawn must error when the cube binary is missing"
        );
        let err = sandbox
            .exec(&SandboxHandle { id: "nope".into() }, &["true".into()])
            .await;
        assert!(
            err.is_err(),
            "exec must error when the cube binary is missing"
        );
        // destroy logs-and-continues on failure; it must not panic.
        let _ = sandbox.destroy(SandboxHandle { id: "nope".into() }).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cube_invalid_invocation_surfaces_error_not_panic() {
        // Model the `cube` CLI being present but rejecting our flags (or failing
        // for any reason): `false` is a real binary that always exits non-zero,
        // exercising the non-success -> Spawn error path through the same
        // CliSandbox that `CubeSandbox` uses. spawn/exec must surface an error,
        // never panic.
        let sandbox = CliSandbox::new(
            SandboxProvider::Cube,
            "false",
            vec!["sandbox".into(), "run".into(), "--rm".into()],
            "cube-image:latest",
        );
        let spec = ExecSpec::command(vec!["true".into()]);
        let res = sandbox.spawn(&spec).await;
        assert!(
            res.is_err(),
            "spawn must error when the cube invocation fails"
        );
        // exec spawns the present binary fine (no panic); the failed invocation
        // is reflected in the exit code, not as a spawn error. Only `spawn`
        // guards on success.
        let out = sandbox
            .exec(&SandboxHandle { id: "nope".into() }, &["true".into()])
            .await;
        assert!(
            out.is_ok(),
            "exec must not panic when the cube binary is present"
        );
        assert_eq!(out.unwrap().exit_code, 1);
        // destroy logs-and-continues on failure; it must not panic.
        let _ = sandbox.destroy(SandboxHandle { id: "nope".into() }).await;
    }

    // --- Stub Docker Engine API (raw TCP, so `exec` upgrade works) ---

    #[cfg(unix)]
    #[test]
    fn parser_accepts_terabytes_and_rejects_zero_or_bad_units() {
        assert_eq!(parse_memory(Some("1t".into()), 0), 1024i64.pow(4));
        assert_eq!(parse_memory(Some(" 1.5G ".into()), 0), 1536 * 1024 * 1024);
        // Unknown unit and non-positive values fall back to the default.
        assert_eq!(parse_memory(Some("1x".into()), 7), 7);
        assert_eq!(parse_memory(Some("0m".into()), 7), 7);
    }

    #[test]
    fn every_provider_roundtrips_including_browser() {
        for p in [
            SandboxProvider::Docker,
            SandboxProvider::Kata,
            SandboxProvider::Cube,
            SandboxProvider::Browser,
        ] {
            assert_eq!(SandboxProvider::parse(p.as_str()), Some(p));
        }
        // Browser is an out-of-crate backend: selectable, not buildable.
        assert!(matches!(
            from_provider(SandboxProvider::Browser),
            Err(SandboxError::NotConfigured(msg)) if msg.contains("browser")
        ));
    }

    #[test]
    fn default_impls_build_every_provider() {
        let _ = DockerSandbox::default();
        let _ = KataSandbox::default();
        let _ = CubeSandbox::default();
    }

    #[tokio::test]
    async fn kata_and_cube_delegate_to_their_inner_sandboxes() {
        // The forwarding impls are the ones under test (not a panic). Pin an
        // unreachable daemon socket and a missing CLI: the host may have a
        // reachable Docker daemon, where destroy of a missing container is
        // idempotent success and spawn could even create a real container.
        let mut inner = DockerSandbox::with_socket("/definitely/not/a/docker.sock");
        inner.runtime = Some("kata".into());
        let kata = KataSandbox { inner };
        let spec = ExecSpec::command(vec!["true".into()]);
        assert!(kata.spawn(&spec).await.is_err());
        assert!(kata
            .exec(&SandboxHandle { id: "x".into() }, &["true".into()])
            .await
            .is_err());
        assert!(kata
            .destroy(SandboxHandle { id: "x".into() })
            .await
            .is_err());

        let cube = CubeSandbox {
            inner: CliSandbox::new(
                SandboxProvider::Cube,
                "definitely-no-such-binary-xyz",
                vec!["sandbox".into(), "run".into(), "--rm".into()],
                "cube-image:latest",
            ),
        };
        assert!(cube.spawn(&spec).await.is_err());
        assert!(cube
            .exec(&SandboxHandle { id: "x".into() }, &["true".into()])
            .await
            .is_err());
        assert!(cube
            .destroy(SandboxHandle { id: "x".into() })
            .await
            .is_err());

        // Lifecycle calls are delegated too; without a daemon/-cli they fail,
        // which is exactly what proves the forwarding ran.
        let lifecycle_spec = ExecSpec::command(vec!["true".into()]);
        for sandbox in [&kata as &dyn Sandbox, &cube as &dyn Sandbox] {
            let handle = SandboxHandle { id: "x".into() };
            assert!(sandbox.status(&handle).await.is_err());
            let _ = sandbox.pause(&handle).await;
            let _ = sandbox.resume(&handle).await;
            let _ = sandbox.suspend(&handle).await;
            let _ = sandbox.checkpoint(&handle).await;
            let _ = sandbox
                .restore(&CheckpointRef::new("img", "s", 1), &lifecycle_spec)
                .await;
            let _ = sandbox.capabilities();
        }
    }

    static SOCKET_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[cfg(unix)]
    #[test]
    fn candidate_sockets_honour_the_environment_overrides() {
        let _lock = SOCKET_ENV_LOCK.lock().unwrap();
        // Pre-seed one variable so both restore arms are exercised: a value to
        // put back, and a variable that must end up removed.
        env::set_var("ARIA_DOCKER_SOCKET", "/tmp/aria-before.sock");
        env::remove_var("DOCKER_HOST");
        let saved_socket = env::var("ARIA_DOCKER_SOCKET").ok();
        let saved_host = env::var("DOCKER_HOST").ok();
        env::set_var("ARIA_DOCKER_SOCKET", "/tmp/aria-explicit.sock");
        env::set_var("DOCKER_HOST", "unix:///tmp/aria-docker-host.sock");
        let cands = candidate_sockets();
        env::set_var("DOCKER_HOST", "tcp://127.0.0.1:2375");
        let tcp_cands = candidate_sockets();
        for (key, value) in [
            ("ARIA_DOCKER_SOCKET", saved_socket),
            ("DOCKER_HOST", saved_host),
        ] {
            match value {
                Some(v) => env::set_var(key, v),
                None => env::remove_var(key),
            }
        }
        assert!(cands.contains(&"/tmp/aria-explicit.sock".to_string()));
        assert!(cands.contains(&"/tmp/aria-docker-host.sock".to_string()));
        // A `tcp://` DOCKER_HOST contributes no unix socket.
        assert!(!tcp_cands.contains(&"/tmp/aria-docker-host.sock".to_string()));
    }

    #[cfg(unix)]
    #[test]
    fn candidate_sockets_skip_unset_home_and_xdg() {
        let _lock = SOCKET_ENV_LOCK.lock().unwrap();
        let saved_home = env::var("HOME").ok();
        let saved_xdg = env::var("XDG_RUNTIME_DIR").ok();
        env::remove_var("HOME");
        env::remove_var("XDG_RUNTIME_DIR");
        env::remove_var("ARIA_DOCKER_SOCKET");
        env::remove_var("DOCKER_HOST");
        let cands = candidate_sockets();
        // The sentinel guarantees the `None` restore arm is exercised even when
        // HOME / XDG_RUNTIME_DIR are set in the ambient environment.
        for (key, value) in [
            ("HOME", saved_home),
            ("XDG_RUNTIME_DIR", saved_xdg),
            ("ARIA_SOCKET_TEST_SENTINEL", None),
        ] {
            match value {
                Some(v) => env::set_var(key, v),
                None => env::remove_var(key),
            }
        }
        // The unconditional defaults are always present; no home-derived ones.
        assert!(cands.contains(&"/var/run/docker.sock".to_string()));
        assert!(cands
            .iter()
            .all(|p| !p.contains("/.docker/run/") || p.starts_with("/var")));
    }

    #[tokio::test]
    async fn client_accepts_an_existing_socket_file() {
        // `connect_with_socket` only needs the socket *file* to exist.
        let path = std::env::temp_dir().join(format!("aria-sock-{}", uuid::Uuid::new_v4()));
        std::fs::write(&path, b"").unwrap();
        let sandbox = DockerSandbox::with_socket(path.to_string_lossy().to_string());
        assert!(sandbox.client().await.is_ok());
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    // The guard is intentionally held across the await: it serializes the
    // `DOCKER_HOST` mutation for the whole resolution, and nothing inside the
    // awaited future tries to take it again.
    #[allow(clippy::await_holding_lock)]
    async fn client_falls_back_to_probing_when_local_defaults_fail() {
        let _lock = SOCKET_ENV_LOCK.lock().unwrap();
        let saved = env::var("DOCKER_HOST").ok();
        // Pointing at a socket that does not exist makes the local defaults fail.
        env::set_var("DOCKER_HOST", "unix:///tmp/aria-no-such-docker.sock");
        let sandbox = DockerSandbox::new();
        let result = sandbox.client().await.map(|_| ());
        match saved {
            Some(v) => env::set_var("DOCKER_HOST", v),
            None => env::remove_var("DOCKER_HOST"),
        }
        // The probe may still find a real daemon socket (e.g. a mounted
        // `/var/run/docker.sock`); what matters is that the fallback runs and
        // never panics.
        assert!(
            matches!(result, Ok(()) | Err(SandboxError::NotConfigured(_))),
            "unexpected fallback outcome: {result:?}"
        );
    }

    /// One request the stub daemon saw, in `METHOD path` form.
    fn request_line(head: &str) -> String {
        head.lines()
            .next()
            .unwrap_or_default()
            .split_whitespace()
            .take(2)
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum Route {
        CreateContainer,
        StartContainer,
        CreateExec,
        StartExec,
        InspectExec,
        InspectContainer,
        PauseContainer,
        UnpauseContainer,
        StopContainer,
        CommitContainer,
        RemoveContainer,
        /// `PUT /containers/{id}/archive` (the `copy_in` path).
        UploadArchive,
        /// `GET /images/{name}/json` (the `has_image` preflight).
        InspectImage,
        /// `POST /volumes/create`.
        CreateVolume,
        /// `GET /containers/json`.
        ListContainers,
        /// `GET /volumes`.
        ListVolumes,
        /// `DELETE /volumes/{name}`.
        RemoveVolume,
        Other,
    }

    fn route_of(method: &str, path: &str) -> Route {
        let path = path.split('?').next().unwrap_or(path);
        if method == "DELETE" && path.contains("/containers/") {
            return Route::RemoveContainer;
        }
        if method == "PUT" && path.contains("/containers/") && path.ends_with("/archive") {
            return Route::UploadArchive;
        }
        if method == "GET" && path.contains("/images/") && path.ends_with("/json") {
            return Route::InspectImage;
        }
        if method == "POST" && path.ends_with("/volumes/create") {
            return Route::CreateVolume;
        }
        if method == "GET" && path.ends_with("/containers/json") {
            return Route::ListContainers;
        }
        if method == "GET" && path.ends_with("/volumes") {
            return Route::ListVolumes;
        }
        if method == "DELETE" && path.contains("/volumes/") {
            return Route::RemoveVolume;
        }
        if path.ends_with("/containers/create") {
            return Route::CreateContainer;
        }
        if path.ends_with("/exec") {
            return Route::CreateExec;
        }
        if path.contains("/exec/") && path.ends_with("/start") {
            return Route::StartExec;
        }
        if path.contains("/exec/") && path.ends_with("/json") {
            return Route::InspectExec;
        }
        if path.contains("/containers/") && path.ends_with("/json") {
            return Route::InspectContainer;
        }
        if path.contains("/containers/") && path.ends_with("/pause") {
            return Route::PauseContainer;
        }
        if path.contains("/containers/") && path.ends_with("/unpause") {
            return Route::UnpauseContainer;
        }
        if path.contains("/containers/") && path.ends_with("/stop") {
            return Route::StopContainer;
        }
        if path.ends_with("/commit") {
            return Route::CommitContainer;
        }
        if path.contains("/containers/") && path.ends_with("/start") {
            return Route::StartContainer;
        }
        Route::Other
    }

    /// A hand-rolled Docker Engine API stub.
    ///
    /// `bollard` starts `exec` with a raw-stream **upgrade**, which JSON mock
    /// servers cannot emulate, so this speaks HTTP over a plain TCP socket and
    /// writes multiplexed frames after the `101` response.
    struct EngineStub {
        endpoint: String,
        requests: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl EngineStub {
        fn start() -> Self {
            Self::start_with(Route::Other, false)
        }

        /// Serve normally except for `fail`, which answers `500`.
        fn start_failing(fail: Route) -> Self {
            Self::start_with(fail, false)
        }

        /// Answer `exec` with an upgraded stream that is cut off mid-frame.
        fn start_truncating() -> Self {
            Self::start_with(Route::Other, true)
        }

        /// Serve normally, answering each `inspect` with the next state.
        fn start_with_states(states: &[&'static str]) -> Self {
            let queue = std::sync::Arc::new(std::sync::Mutex::new(
                states.iter().map(|s| s.to_string()).collect(),
            ));
            Self::spawn(Route::Other, false, queue)
        }

        /// Answer `inspect` from `states`, and `fail` with `500`.
        fn start_failing_with_states(fail: Route, states: &[&'static str]) -> Self {
            let queue = std::sync::Arc::new(std::sync::Mutex::new(
                states.iter().map(|s| s.to_string()).collect(),
            ));
            Self::spawn(fail, false, queue)
        }

        fn start_with(fail: Route, truncate: bool) -> Self {
            Self::spawn(
                fail,
                truncate,
                std::sync::Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new())),
            )
        }

        fn spawn(
            fail: Route,
            truncate: bool,
            states: std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<String>>>,
        ) -> Self {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let endpoint = format!("http://{}", listener.local_addr().unwrap());
            let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let seen = std::sync::Arc::clone(&requests);
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { continue };
                    serve(&mut stream, &seen, fail, truncate, &states);
                }
            });
            Self { endpoint, requests }
        }

        fn client(&self) -> Docker {
            Docker::connect_with_http(&self.endpoint, 5, API_DEFAULT_VERSION).unwrap()
        }

        fn sandbox(&self) -> DockerSandbox {
            DockerSandbox::with_client(self.client())
        }

        fn requests(&self) -> Vec<String> {
            self.requests.lock().unwrap().clone()
        }
    }

    fn serve(
        stream: &mut std::net::TcpStream,
        seen: &std::sync::Mutex<Vec<String>>,
        fail: Route,
        truncate: bool,
        states: &std::sync::Mutex<std::collections::VecDeque<String>>,
    ) {
        use std::io::{Read, Write};
        let mut buf = Vec::new();
        let mut chunk = [0u8; 128];
        let head_end = loop {
            match stream.read(&mut chunk) {
                Ok(0) | Err(_) => return,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
        let line = request_line(&head);
        seen.lock().unwrap().push(line.clone());
        let mut parts = line.split_whitespace();
        let method = parts.next().unwrap_or_default().to_string();
        let path = parts.next().unwrap_or_default().to_string();
        let route = route_of(&method, &path);

        // Drain any declared body so the client is not left writing into a
        // closed socket.
        let declared = head
            .lines()
            .find_map(|l| {
                let l = l.to_ascii_lowercase();
                l.strip_prefix("content-length:")
                    .map(|v| v.trim().to_string())
            })
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(0);
        while buf.len() < head_end + declared {
            match stream.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        }

        // `Route::Other` doubles as "never fail", so the 404 branch stays reachable.
        if route == fail && fail != Route::Other {
            let _ = stream.write_all(
                b"HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
            );
            let _ = stream.flush();
            return;
        }

        match route {
            Route::CreateContainer => {
                json(stream, "201 Created", r#"{"Id":"cid-1","Warnings":[]}"#)
            }
            Route::StartContainer
            | Route::RemoveContainer
            | Route::PauseContainer
            | Route::UnpauseContainer
            | Route::StopContainer => no_content(stream),
            Route::UploadArchive => no_content(stream),
            Route::CreateVolume => json(
                stream,
                "201 Created",
                r#"{"Name":"volume-1","Driver":"local","Mountpoint":"/var/lib/docker/volumes/volume-1","Labels":{},"Scope":"local","Options":{}}"#,
            ),
            Route::ListContainers => json(
                stream,
                "200 OK",
                r#"[{"Id":"cid-1","Labels":{"aria.tenant_id":"t"}},{"Labels":{}}]"#,
            ),
            Route::ListVolumes => json(
                stream,
                "200 OK",
                r#"{"Volumes":[{"Name":"volume-1","Driver":"local","Mountpoint":"/var/lib/docker/volumes/volume-1","Labels":{"aria.managed":"1"},"Scope":"local","Options":{}}],"Warnings":[]}"#,
            ),
            Route::RemoveVolume => no_content(stream),
            Route::InspectImage => json(stream, "200 OK", r#"{"Id":"sha256:present"}"#),
            Route::InspectContainer => {
                let state = states
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or_else(|| "{}".to_string());
                json(
                    stream,
                    "200 OK",
                    &format!(r#"{{"Id":"cid-1","State":{state}}}"#),
                );
            }
            // bollard models the commit response as `{"ID": ...}`; without it the
            // backend falls back to the `repo:tag` it just asked Docker for.
            Route::CommitContainer => json(stream, "201 Created", r#"{"ID":"sha256:committed"}"#),
            Route::CreateExec => json(stream, "201 Created", r#"{"Id":"exec-1"}"#),
            Route::InspectExec => json(stream, "200 OK", r#"{"ID":"exec-1","ExitCode":0}"#),
            Route::StartExec => {
                let _ = stream.write_all(
                    b"HTTP/1.1 101 UPGRADED\r\nContent-Type: application/vnd.docker.raw-stream\r\nConnection: Upgrade\r\nUpgrade: tcp\r\n\r\n",
                );
                let _ = stream.flush();
                if truncate {
                    // Half a frame header, then EOF: the client's decoder errors.
                    use std::io::Write;
                    let _ = stream.write_all(&[1, 0]);
                    let _ = stream.flush();
                    let _ = stream.shutdown(std::net::Shutdown::Both);
                    return;
                }
                frame(stream, 1, b"hello\n");
                frame(stream, 2, b"oops\n");
                // stdin frames are ignored by the sandbox.
                frame(stream, 0, b"ignored\n");
                let _ = stream.flush();
                // A real daemon keeps reading stdin; the stub must too. Closing
                // a socket that still has unread inbound bytes makes Windows
                // answer with `RST`, which the client surfaces as
                // `WSAECONNRESET (10054)` in the middle of the output stream
                // instead of the EOF that ends it.
                drain_stdin(stream);
                // Half-close only: the frames are already written, so the FIN is
                // the clean end of stream the caller's decoder waits for.
                let _ = stream.shutdown(std::net::Shutdown::Write);
            }
            Route::Other => {
                let _ = stream.write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                let _ = stream.flush();
            }
        }
    }

    /// Absorb the caller's stdin before the exec stream is closed.
    ///
    /// The `101` upgrade makes the exec socket duplex, so the client writes
    /// stdin on the very connection the frames go out on. A stub that closes
    /// without reading leaves those bytes in its receive queue, and Windows
    /// answers that close with `RST` — the client then reports
    /// `WSAECONNRESET (10054)` part-way through the frames instead of seeing a
    /// clean EOF. Draining until the caller goes quiet keeps the close graceful
    /// on every platform; the timeout only bounds the wait when nothing is
    /// written.
    fn drain_stdin(stream: &mut std::net::TcpStream) {
        use std::io::Read;
        let _ = stream.set_read_timeout(Some(std::time::Duration::from_millis(500)));
        let mut sink = [0u8; 256];
        while matches!(stream.read(&mut sink), Ok(n) if n > 0) {}
    }

    fn no_content(stream: &mut std::net::TcpStream) {
        use std::io::Write;
        let _ = stream.write_all(
            b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
        let _ = stream.flush();
    }

    fn json(stream: &mut std::net::TcpStream, status: &str, body: &str) {
        use std::io::Write;
        let out = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(out.as_bytes());
        let _ = stream.flush();
    }

    fn frame(stream: &mut std::net::TcpStream, kind: u8, payload: &[u8]) {
        use std::io::Write;
        let mut buf = Vec::with_capacity(8 + payload.len());
        buf.push(kind);
        buf.extend_from_slice(&[0, 0, 0]);
        buf.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        buf.extend_from_slice(payload);
        let _ = stream.write_all(&buf);
    }

    fn stub_spec() -> ExecSpec {
        let mut spec = ExecSpec::command(vec!["true".into()]);
        spec.env = vec![("ARIA".into(), "1".into())];
        spec.workdir = Some("/work".into());
        spec
    }

    #[test]
    fn host_config_carries_the_egress_network() {
        let res = SandboxResourceLimits {
            cpus: 1.0,
            memory_bytes: 512 * 1024 * 1024,
            pids_limit: 128,
        };
        let plain = ExecSpec::command(vec!["true".into()]);
        assert_eq!(build_host_config(&res, None, &plain).network_mode, None);
        let mut governed = ExecSpec::command(vec!["true".into()]);
        governed.network = Some("aria-egress".into());
        assert_eq!(
            build_host_config(&res, None, &governed).network_mode,
            Some("aria-egress".to_string())
        );

        let mut aliased = ExecSpec::command(vec!["true".into()]);
        aliased.extra_hosts = vec!["host.docker.internal:host-gateway".into()];
        assert_eq!(
            build_host_config(&res, None, &aliased).extra_hosts,
            Some(vec!["host.docker.internal:host-gateway".to_string()])
        );
    }

    #[test]
    fn host_config_carries_mounts_and_hardening() {
        let res = SandboxResourceLimits::default();
        let mut spec = ExecSpec::command(vec!["true".into()]);
        spec.mounts = vec![
            MountSpec::volume("aria-dsh-s1", "/aria/session"),
            MountSpec::bind("/srv/skills", "/aria/session/cwd/.aria/skills").read_only(),
        ];
        spec.hardening = SandboxHardening::locked_down().with_user("10001:10001");
        let host = build_host_config(&res, Some("kata"), &spec);
        assert_eq!(host.runtime.as_deref(), Some("kata"));
        assert_eq!(host.cap_drop, Some(vec!["ALL".to_string()]));
        assert_eq!(host.readonly_rootfs, None);
        assert_eq!(
            host.security_opt,
            Some(vec!["no-new-privileges:true".to_string()])
        );
        let mounts = host.mounts.expect("mounts");
        assert_eq!(mounts.len(), 2);
        assert_eq!(mounts[0].typ, Some(MountTypeEnum::VOLUME));
        assert_eq!(mounts[0].source.as_deref(), Some("aria-dsh-s1"));
        assert_eq!(mounts[0].target.as_deref(), Some("/aria/session"));
        assert_eq!(mounts[0].read_only, Some(false));
        assert_eq!(mounts[1].typ, Some(MountTypeEnum::BIND));
        assert_eq!(mounts[1].read_only, Some(true));
    }

    #[test]
    fn host_config_leaves_hardening_off_by_default() {
        let host = build_host_config(
            &SandboxResourceLimits::default(),
            None,
            &ExecSpec::command(vec!["true".into()]),
        );
        assert!(host.mounts.is_none());
        assert!(host.cap_drop.is_none());
        assert!(host.security_opt.is_none());
        assert!(host.readonly_rootfs.is_none());
        assert_eq!(host.memory, Some(512 * 1024 * 1024));
    }

    #[test]
    fn read_only_rootfs_is_expressible() {
        let mut spec = ExecSpec::command(vec!["true".into()]);
        spec.hardening.read_only_rootfs = true;
        let host = build_host_config(&SandboxResourceLimits::default(), None, &spec);
        assert_eq!(host.readonly_rootfs, Some(true));
    }

    #[test]
    fn the_keep_alive_command_outlives_one_sleep() {
        let cmd = keep_alive_command();
        assert_eq!(cmd[0], "sh");
        assert_eq!(cmd[1], "-c");
        assert!(cmd[2].contains("while true"));
    }

    #[tokio::test]
    async fn attach_and_copy_are_unsupported_by_default() {
        // A backend without a duplex channel must say so, never pretend.
        struct Minimal;
        #[async_trait]
        impl Sandbox for Minimal {
            async fn spawn(&self, _spec: &ExecSpec) -> Result<SandboxHandle, SandboxError> {
                Ok(SandboxHandle { id: "m".into() })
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
        let minimal = Minimal;
        let handle = SandboxHandle { id: "m".into() };
        // The double is a live backend, so every arm it implements is exercised.
        assert_eq!(minimal.spawn(&stub_spec()).await.unwrap().id, "m");
        assert_eq!(
            minimal
                .exec(&handle, &["true".into()])
                .await
                .unwrap()
                .exit_code,
            0
        );
        minimal.destroy(handle.clone()).await.unwrap();
        assert!(matches!(
            minimal
                .exec_attached(&handle, &AttachedSpec::command(vec!["dsh".into()]))
                .await,
            Err(SandboxError::Unsupported(_))
        ));
        assert!(matches!(
            minimal.copy_in(&handle, "/aria/session", Vec::new()).await,
            Err(SandboxError::Unsupported(_))
        ));
        assert!(matches!(
            minimal
                .has_image("ariacompute/agent-dsh-sandbox:latest")
                .await,
            Err(SandboxError::Unsupported(_))
        ));
        assert!(matches!(
            minimal
                .create_volume("v", &[("aria.managed".into(), "1".into())])
                .await,
            Err(SandboxError::Unsupported(_))
        ));
        assert!(matches!(
            minimal.list_containers(&[]).await,
            Err(SandboxError::Unsupported(_))
        ));
        assert!(matches!(
            minimal.list_volumes(&[]).await,
            Err(SandboxError::Unsupported(_))
        ));
        assert!(matches!(
            minimal.remove_volume("v").await,
            Err(SandboxError::Unsupported(_))
        ));
    }

    #[test]
    fn attached_exec_debug_names_the_process_not_the_streams() {
        let attached = AttachedExec {
            exec_id: "exec-7".into(),
            stdin: Box::pin(tokio::io::sink()),
            output: Box::pin(futures::stream::empty()),
        };
        let shown = format!("{attached:?}");
        assert!(
            shown.contains("AttachedExec") && shown.contains("exec-7"),
            "{shown}"
        );
    }

    #[test]
    fn split_started_refuses_a_detached_stream() {
        let err = split_started(StartExecResults::Detached)
            .err()
            .expect("expected a detached-stream error");
        assert!(matches!(err, SandboxError::Exec(_)), "{err:?}");
        assert!(err.to_string().contains("detached"), "{err}");
    }

    #[tokio::test]
    async fn docker_exec_attached_forwards_stdin_and_frames() {
        use futures::StreamExt;
        use tokio::io::AsyncWriteExt;
        let stub = EngineStub::start();
        let sandbox = stub.sandbox();
        let handle = sandbox.spawn(&stub_spec()).await.unwrap();
        let mut spec = AttachedSpec::command(vec!["dsh".into(), "--profile".into(), "sdk".into()]);
        spec.workdir = Some("/aria/session/cwd".into());
        spec.env = vec![("DSH_HOME".into(), "/aria/session/dsh".into())];
        let mut attached = sandbox.exec_attached(&handle, &spec).await.unwrap();
        assert_eq!(attached.exec_id, "exec-1");
        attached
            .stdin
            .write_all(b"{\"jsonrpc\":\"2.0\"}\n")
            .await
            .unwrap();
        attached.stdin.flush().await.unwrap();
        let mut chunks = Vec::new();
        while let Some(chunk) = attached.output.next().await {
            chunks.push(chunk.unwrap());
        }
        // The stub's third frame is a stdin frame and must not surface.
        assert_eq!(
            chunks,
            vec![
                LogChunk::Stdout("hello\n".into()),
                LogChunk::Stderr("oops\n".into()),
            ]
        );
        assert!(stub
            .requests()
            .iter()
            .any(|r| r.starts_with("POST") && r.ends_with("/exec")));
    }

    #[tokio::test]
    async fn docker_exec_attached_rejects_an_empty_command() {
        let stub = EngineStub::start();
        let sandbox = stub.sandbox();
        let handle = SandboxHandle {
            id: "aria-sandbox-x".into(),
        };
        let err = sandbox
            .exec_attached(&handle, &AttachedSpec::command(Vec::new()))
            .await
            .unwrap_err();
        assert!(matches!(err, SandboxError::Exec(_)), "{err:?}");
        assert!(stub.requests().is_empty());
    }

    #[tokio::test]
    async fn docker_exec_attached_surfaces_engine_errors() {
        let stub = EngineStub::start_failing(Route::CreateExec);
        let sandbox = stub.sandbox();
        let handle = SandboxHandle {
            id: "aria-sandbox-x".into(),
        };
        assert!(matches!(
            sandbox
                .exec_attached(&handle, &AttachedSpec::command(vec!["dsh".into()]))
                .await,
            Err(SandboxError::Exec(_))
        ));
    }

    #[tokio::test]
    async fn docker_exec_attached_surfaces_start_errors() {
        let stub = EngineStub::start_failing(Route::StartExec);
        let sandbox = stub.sandbox();
        let handle = SandboxHandle {
            id: "aria-sandbox-x".into(),
        };
        assert!(matches!(
            sandbox
                .exec_attached(&handle, &AttachedSpec::command(vec!["dsh".into()]))
                .await,
            Err(SandboxError::Exec(_))
        ));
    }

    #[tokio::test]
    async fn docker_exec_attached_reports_a_frame_decode_error() {
        use futures::StreamExt;
        let stub = EngineStub::start_truncating();
        let sandbox = stub.sandbox();
        let handle = SandboxHandle { id: "c".into() };
        let mut attached = sandbox
            .exec_attached(&handle, &AttachedSpec::command(vec!["dsh".into()]))
            .await
            .unwrap();
        let mut error = None;
        while let Some(frame) = attached.output.next().await {
            if let Err(e) = frame {
                error = Some(e);
                break;
            }
        }
        assert!(matches!(error, Some(SandboxError::Exec(_))), "{error:?}");
    }

    #[tokio::test]
    async fn docker_has_image_surfaces_a_daemon_error() {
        let stub = EngineStub::start_failing(Route::InspectImage);
        let err = stub
            .sandbox()
            .has_image("ariacompute/agent-dsh-sandbox:latest")
            .await
            .expect_err("expected an error");
        assert!(matches!(err, SandboxError::Exec(_)), "{err:?}");
        assert!(
            err.to_string()
                .contains("ariacompute/agent-dsh-sandbox:latest"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn docker_copy_in_uploads_an_archive() {
        let stub = EngineStub::start();
        let sandbox = stub.sandbox();
        let handle = SandboxHandle {
            id: "aria-sandbox-x".into(),
        };
        sandbox
            .copy_in(&handle, "/aria/session/cwd", b"tarbytes".to_vec())
            .await
            .unwrap();
        assert!(stub
            .requests()
            .iter()
            .any(|r| r.starts_with("PUT") && r.contains("/archive")));
    }

    #[tokio::test]
    async fn docker_has_image_asks_the_engine() {
        let stub = EngineStub::start();
        let sandbox = stub.sandbox();
        assert!(sandbox
            .has_image("ariacompute/agent-dsh-sandbox:latest")
            .await
            .unwrap());
        assert!(stub
            .requests()
            .iter()
            .any(|r| r.starts_with("GET") && r.contains("/images/")));
    }

    #[test]
    fn a_missing_image_is_an_answer_and_other_errors_are_not() {
        assert!(image_available(Ok(Default::default())).unwrap());
        assert!(
            !image_available(Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404,
                message: "no such image".into(),
            }))
            .unwrap()
        );
        let err = image_available(Err(bollard::errors::Error::DockerResponseServerError {
            status_code: 500,
            message: "boom".into(),
        }))
        .unwrap_err();
        assert!(err.contains("inspect image failed"), "{err}");
    }

    #[tokio::test]
    async fn docker_copy_in_surfaces_engine_errors() {
        let stub = EngineStub::start_failing(Route::UploadArchive);
        let sandbox = stub.sandbox();
        let handle = SandboxHandle {
            id: "aria-sandbox-x".into(),
        };
        let err = sandbox
            .copy_in(&handle, "/aria/session/cwd", Vec::new())
            .await
            .unwrap_err();
        assert!(matches!(err, SandboxError::Exec(_)), "{err:?}");
    }

    #[tokio::test]
    async fn the_cube_backend_refuses_mounts_and_hardening() {
        let cube = CliSandbox::new(SandboxProvider::Cube, "docker", Vec::new(), "alpine:latest");
        let mut with_mount = ExecSpec::command(vec!["true".into()]);
        with_mount.mounts = vec![MountSpec::volume("v", "/aria/session")];
        assert!(matches!(
            cube.spawn(&with_mount).await,
            Err(SandboxError::Unsupported(_))
        ));

        let mut hardened = ExecSpec::command(vec!["true".into()]);
        hardened.hardening = SandboxHardening::locked_down();
        assert!(matches!(
            cube.spawn(&hardened).await,
            Err(SandboxError::Unsupported(_))
        ));
    }

    #[test]
    fn labels_are_only_sent_when_present() {
        assert!(labels_to_docker(&[]).is_none());
        let labels = labels_to_docker(&[("aria.tenant_id".into(), "tenant-a".into())]).unwrap();
        assert_eq!(
            labels.get("aria.tenant_id").map(String::as_str),
            Some("tenant-a")
        );
    }

    #[tokio::test]
    async fn the_cube_backend_refuses_a_custom_network() {
        let cube = CliSandbox::new(SandboxProvider::Cube, "docker", Vec::new(), "alpine:latest");
        let mut spec = ExecSpec::command(vec!["true".into()]);
        spec.network = Some("aria-egress".into());
        assert!(matches!(
            cube.spawn(&spec).await,
            Err(SandboxError::Unsupported(_))
        ));
    }

    #[tokio::test]
    async fn the_cube_backend_refuses_identity_labels() {
        let cube = CliSandbox::new(SandboxProvider::Cube, "docker", Vec::new(), "alpine:latest");
        let mut spec = ExecSpec::command(vec!["true".into()]);
        spec.labels = vec![("aria.tenant_id".into(), "tenant-a".into())];
        assert!(matches!(
            cube.spawn(&spec).await,
            Err(SandboxError::Unsupported(_))
        ));
    }

    #[tokio::test]
    async fn docker_spawn_exec_and_destroy_against_a_stub_engine() {
        let stub = EngineStub::start();
        let sandbox = stub.sandbox();

        let handle = sandbox.spawn(&stub_spec()).await.unwrap();
        assert!(handle.id.starts_with("aria-sandbox-"), "{}", handle.id);

        let out = sandbox
            .exec(&handle, &["echo".into(), "hello".into()])
            .await
            .unwrap();
        assert_eq!(out.exit_code, 0);
        assert_eq!(out.stdout, "hello\n");
        assert_eq!(out.stderr, "oops\n");

        sandbox.destroy(handle).await.unwrap();

        let seen = stub.requests();
        assert!(
            seen.iter().any(|l| l.contains("/containers/create")),
            "create: {seen:?}"
        );
        assert!(
            seen.iter()
                .any(|l| l.contains("/containers/") && l.contains("/start")),
            "start: {seen:?}"
        );
        assert!(
            seen.iter()
                .any(|l| l.contains("/containers/") && l.contains("/exec")),
            "exec: {seen:?}"
        );
        assert!(
            seen.iter().any(|l| l.ends_with("/json")),
            "inspect: {seen:?}"
        );
        assert!(
            seen.iter()
                .any(|l| l.starts_with("DELETE ") && l.contains("/containers/")),
            "remove: {seen:?}"
        );
    }

    #[tokio::test]
    async fn docker_lifecycle_maps_state_and_drives_transitions() {
        let stub = EngineStub::start_with_states(&[
            // status: one per branch
            r#"{"Running":false,"Paused":false}"#,
            r#"{"Running":false,"Paused":false,"Status":"created"}"#,
            r#"{"Running":true,"Paused":false}"#,
            r#"{"Running":false,"Paused":true}"#,
            r#"{"Running":false,"Paused":false,"Status":"exited"}"#,
            r#"{"Running":false,"Paused":false,"Status":"dead"}"#,
            r#"{"Running":false,"Paused":false,"Status":"restarting"}"#,
            // transitions
            r#"{"Running":true}"#,
            r#"{"Running":false,"Paused":true}"#,
            r#"{"Running":false,"Paused":false,"Status":"exited"}"#,
            r#"{"Running":true}"#,
        ]);
        let sandbox = stub.sandbox();
        let handle = SandboxHandle { id: "cid-1".into() };
        for expected in [
            SandboxLifecycle::Failed,
            SandboxLifecycle::Creating,
            SandboxLifecycle::Running,
            SandboxLifecycle::Paused,
            SandboxLifecycle::Suspended,
            SandboxLifecycle::Destroyed,
            SandboxLifecycle::Suspended,
        ] {
            assert_eq!(sandbox.status(&handle).await.unwrap(), expected);
        }
        let capabilities = sandbox.capabilities();
        assert!(capabilities.pause && capabilities.suspend);
        assert!(capabilities.checkpoint && capabilities.restore);

        sandbox.pause(&handle).await.unwrap();
        sandbox.resume(&handle).await.unwrap();
        sandbox.resume(&handle).await.unwrap();
        sandbox.suspend(&handle).await.unwrap();

        // The queue is empty now, so inspect answers `{}` — an unknown state is
        // Failed, and Failed cannot be paused/resumed/stopped.
        assert!(sandbox.pause(&handle).await.is_err());
        assert!(sandbox.resume(&handle).await.is_err());
        assert!(sandbox.suspend(&handle).await.is_err());

        let checkpoint = sandbox.checkpoint(&handle).await.unwrap();
        assert_eq!(checkpoint.image, "sha256:committed");
        assert_eq!(checkpoint.source, "cid-1");
        assert!(checkpoint.validate().is_ok());

        let restored = sandbox.restore(&checkpoint, &stub_spec()).await.unwrap();
        assert!(restored.id.starts_with("aria-sandbox-"));
        assert!(sandbox
            .restore(&CheckpointRef::new("  ", "s", 1), &stub_spec())
            .await
            .is_err());

        let seen = stub.requests();
        for needle in ["/pause", "/unpause", "/stop", "/commit", "/json"] {
            assert!(
                seen.iter().any(|l| l.contains(needle)),
                "missing {needle}: {seen:?}"
            );
        }
    }

    fn connect_stub(endpoint: &str) -> std::net::TcpStream {
        std::net::TcpStream::connect(endpoint.trim_start_matches("http://")).unwrap()
    }

    #[test]
    fn engine_stub_answers_unknown_routes_with_404() {
        use std::io::{Read, Write};
        let stub = EngineStub::start();
        let mut sock = connect_stub(&stub.endpoint);
        sock.write_all(b"GET /v1.0/nope HTTP/1.1\r\nHost: stub\r\n\r\n")
            .unwrap();
        let mut out = String::new();
        sock.read_to_string(&mut out).unwrap();
        assert!(out.starts_with("HTTP/1.1 404"), "{out}");
        assert_eq!(stub.requests(), vec!["GET /v1.0/nope".to_string()]);
    }

    #[test]
    fn engine_stub_survives_a_client_that_hangs_up_early() {
        use std::io::{Read, Write};
        let stub = EngineStub::start();
        // Connected and closed without a request: nothing is recorded.
        drop(connect_stub(&stub.endpoint));
        // A body shorter than its declared length ends the drain loop.
        let mut sock = connect_stub(&stub.endpoint);
        sock.write_all(
            b"POST /v1.0/containers/create HTTP/1.1\r\nHost: stub\r\nContent-Length: 100\r\n\r\nonly-ten!!",
        )
        .unwrap();
        sock.flush().unwrap();
        sock.shutdown(std::net::Shutdown::Write).unwrap();
        let mut out = String::new();
        sock.read_to_string(&mut out).unwrap();
        assert!(out.starts_with("HTTP/1.1 201"), "{out}");
        assert_eq!(stub.requests().len(), 1);

        // A body larger than one read chunk needs a second read.
        let mut sock = connect_stub(&stub.endpoint);
        let body = "x".repeat(6000);
        let req = format!(
            "POST /v1.0/containers/create HTTP/1.1\r\nHost: stub\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        sock.write_all(req.as_bytes()).unwrap();
        sock.shutdown(std::net::Shutdown::Write).unwrap();
        let mut out = String::new();
        sock.read_to_string(&mut out).unwrap();
        assert!(out.starts_with("HTTP/1.1 201"), "{out}");
        assert_eq!(stub.requests().len(), 2);
    }

    #[tokio::test]
    async fn docker_lifecycle_operations_surface_engine_errors() {
        let handle = SandboxHandle { id: "cid-1".into() };
        let pause =
            EngineStub::start_failing_with_states(Route::PauseContainer, &[r#"{"Running":true}"#]);
        let err = pause.sandbox().pause(&handle).await.unwrap_err();
        assert!(err.to_string().contains("pause"), "{err}");

        let unpause = EngineStub::start_failing_with_states(
            Route::UnpauseContainer,
            &[r#"{"Running":false,"Paused":true}"#],
        );
        let err = unpause.sandbox().resume(&handle).await.unwrap_err();
        assert!(err.to_string().contains("unpause"), "{err}");

        let start = EngineStub::start_failing_with_states(
            Route::StartContainer,
            &[r#"{"Running":false,"Paused":false,"Status":"exited"}"#],
        );
        let err = start.sandbox().resume(&handle).await.unwrap_err();
        assert!(err.to_string().contains("start"), "{err}");

        let stop =
            EngineStub::start_failing_with_states(Route::StopContainer, &[r#"{"Running":true}"#]);
        let err = stop.sandbox().suspend(&handle).await.unwrap_err();
        assert!(err.to_string().contains("stop"), "{err}");

        // Restore: the container is created but cannot be started.
        let restore = EngineStub::start_failing(Route::StartContainer);
        let checkpoint = CheckpointRef::new("aria-ckpt-cid-1:latest", "cid-1", 1);
        let err = restore
            .sandbox()
            .restore(&checkpoint, &stub_spec())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("start restored"), "{err}");
    }

    /// The checkpoint surface (ADR-0022) must report engine failures from the
    /// stub, not from whatever daemon happens to exist on the runner: `cov-check`
    /// has to be hermetic (see `docs/coverage.md`).
    #[tokio::test]
    async fn docker_status_checkpoint_and_restore_surface_engine_errors() {
        let handle = SandboxHandle { id: "cid-1".into() };

        let inspect = EngineStub::start_failing(Route::InspectContainer);
        let err = inspect.sandbox().status(&handle).await.unwrap_err();
        assert!(matches!(err, SandboxError::Exec(_)), "{err}");
        assert!(err.to_string().contains("inspect cid-1"), "{err}");

        let commit = EngineStub::start_failing(Route::CommitContainer);
        let err = commit.sandbox().checkpoint(&handle).await.unwrap_err();
        assert!(matches!(err, SandboxError::Exec(_)), "{err}");
        assert!(err.to_string().contains("commit cid-1"), "{err}");

        // Restore: the checkpoint image cannot even be created, so there is
        // nothing to start.
        let checkpoint = CheckpointRef::new("aria-ckpt-cid-1:latest", "cid-1", 1);
        let create = EngineStub::start_failing(Route::CreateContainer);
        let err = create
            .sandbox()
            .restore(&checkpoint, &stub_spec())
            .await
            .unwrap_err();
        assert!(matches!(err, SandboxError::Exec(_)), "{err}");
        // The message names the checkpoint id (a fresh uuid), not the source.
        assert!(err.to_string().contains("restore "), "{err}");
        assert_eq!(checkpoint.source, "cid-1");
    }

    #[tokio::test]
    async fn docker_spawn_surfaces_create_and_start_errors() {
        let create = EngineStub::start_failing(Route::CreateContainer);
        let err = create
            .sandbox()
            .spawn(&ExecSpec::command(vec!["true".into()]))
            .await
            .unwrap_err();
        assert!(matches!(err, SandboxError::Spawn(_)), "{err}");

        let start = EngineStub::start_failing(Route::StartContainer);
        let err = start
            .sandbox()
            .spawn(&ExecSpec::command(vec!["true".into()]))
            .await
            .unwrap_err();
        assert!(matches!(err, SandboxError::Spawn(_)), "{err}");
    }

    #[tokio::test]
    async fn docker_exec_surfaces_create_and_start_errors() {
        let handle = SandboxHandle { id: "c".into() };
        let create = EngineStub::start_failing(Route::CreateExec);
        let err = create
            .sandbox()
            .exec(&handle, &["true".into()])
            .await
            .unwrap_err();
        assert!(matches!(err, SandboxError::Exec(_)), "{err}");

        let start = EngineStub::start_failing(Route::StartExec);
        let err = start
            .sandbox()
            .exec(&handle, &["true".into()])
            .await
            .unwrap_err();
        assert!(matches!(err, SandboxError::Exec(_)), "{err}");
    }

    #[tokio::test]
    async fn docker_exec_tolerates_an_uninspectable_exec() {
        let stub = EngineStub::start_failing(Route::InspectExec);
        let out = stub
            .sandbox()
            .exec(&SandboxHandle { id: "c".into() }, &["true".into()])
            .await
            .unwrap();
        assert_eq!(out.exit_code, -1, "unknown exit code must degrade to -1");
    }

    #[tokio::test]
    async fn docker_exec_surfaces_stream_errors() {
        let stub = EngineStub::start_truncating();
        let err = stub
            .sandbox()
            .exec(&SandboxHandle { id: "c".into() }, &["true".into()])
            .await
            .unwrap_err();
        assert!(matches!(err, SandboxError::Exec(_)), "{err}");
    }

    #[tokio::test]
    async fn docker_destroy_surfaces_errors() {
        let stub = EngineStub::start_failing(Route::RemoveContainer);
        let err = stub
            .sandbox()
            .destroy(SandboxHandle { id: "c".into() })
            .await
            .unwrap_err();
        assert!(matches!(err, SandboxError::Exec(_)), "{err}");
    }

    #[tokio::test]
    async fn docker_manages_labelled_containers_and_volumes() {
        let stub = EngineStub::start();
        let sandbox = stub.sandbox();
        sandbox
            .create_volume("volume-1", &[("aria.managed".into(), "1".into())])
            .await
            .expect("create volume");
        let containers = sandbox
            .list_containers(&[("aria.tenant_id".into(), "t".into())])
            .await
            .expect("list containers");
        assert_eq!(containers.len(), 1);
        assert_eq!(containers[0].id, "cid-1");
        assert_eq!(
            containers[0]
                .labels
                .get("aria.tenant_id")
                .map(String::as_str),
            Some("t")
        );
        let volumes = sandbox
            .list_volumes(&[("aria.managed".into(), "1".into())])
            .await
            .expect("list volumes");
        assert_eq!(volumes.len(), 1);
        assert_eq!(volumes[0].name, "volume-1");
        assert_eq!(
            volumes[0].labels.get("aria.managed").map(String::as_str),
            Some("1")
        );
        sandbox
            .remove_volume("volume-1")
            .await
            .expect("remove volume");
    }

    #[tokio::test]
    async fn docker_volume_api_errors_are_surfaced() {
        for route in [
            Route::CreateVolume,
            Route::ListContainers,
            Route::ListVolumes,
            Route::RemoveVolume,
        ] {
            let stub = EngineStub::start_failing(route);
            let sandbox = stub.sandbox();
            let result = match route {
                Route::CreateVolume => sandbox.create_volume("v", &[]).await,
                Route::ListContainers => sandbox.list_containers(&[]).await.map(|_| ()),
                Route::ListVolumes => sandbox.list_volumes(&[]).await.map(|_| ()),
                Route::RemoveVolume => sandbox.remove_volume("v").await,
                _ => unreachable!(),
            };
            assert!(
                matches!(result, Err(SandboxError::Exec(_))),
                "{route:?}: {result:?}"
            );
        }
    }
}
