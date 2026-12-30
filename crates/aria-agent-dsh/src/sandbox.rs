//! Run a dsh session **inside a sandbox container** instead of on the host.
//!
//! Why: under `harness = dsh` the harness executes every tool call itself, so the
//! host process IS the tool boundary. Without a container the isolation is only
//! dsh's `workspace-write` preset — a policy check, not a filesystem boundary
//! (see `docs/adr/0027-dsh-sandbox-runtime.md`).
//!
//! Shape (documented in the ADR, decided against the alternatives):
//!
//! * **F2, a keep-alive container plus an attached `exec`.** `spawn` owns the
//!   container's lifetime; the harness runs as an attached process inside it.
//!   `start_exec`'s duplex stream is already the proven bollard path here, while
//!   `attach_container` decodes output with a newline decoder that is wrong for
//!   a non-tty `8`-byte framed stream.
//! * **A per-session named volume** mounted at [`DEFAULT_ROOT`]. Under DooD a
//!   bind mount is resolved on the daemon's host, so a control-plane path would
//!   silently point at nothing; the volume is the only cross-host-safe workspace.
//!   `DSH_HOME` and the agent cwd both live on it, so an evicted runtime resumes
//!   the same session.
//! * **The skill catalog is uploaded (tar), not symlinked.** The catalog lives on
//!   the control-plane filesystem, which the container cannot see.
//!
//! Everything fails closed: if the container, the workspace, the upload or the
//! handshake fails, the session fails and the container is destroyed. There is no
//! silent fallback to a host process — that would turn "sandboxed" into a claim.

use std::collections::hash_map::RandomState;
use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::hash::{BuildHasher, Hasher};
use std::path::Path;
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::Duration;

use agent_core::seams::WorkspaceFile;
use agent_core::CoreError;
use agent_sandbox::{
    AttachedExec, AttachedSpec, ExecSpec, LogChunk, MountKind, MountSpec, Sandbox, SandboxHandle,
    SandboxHardening, SandboxResourceLimits,
};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;
#[cfg(test)]
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::Mutex;

use crate::runtime::{session_dir_name, DshConfig, SDK_PROFILE};
use crate::transport::RpcTransport;

/// Where a session's files are mounted inside the container.
pub const DEFAULT_ROOT: &str = "/aria/session";
/// Container path `dsh` is installed at by the dedicated sandbox image.
pub const DEFAULT_BIN: &str = "/usr/local/bin/dsh";
/// `PATH` handed to the harness: the image's, never the host's.
pub const CONTAINER_PATH: &str = "/usr/local/bin:/usr/bin:/bin";

/// Management labels used to find dsh resources without guessing by name.
pub const MANAGED_LABEL: &str = "aria.dsh.managed";
pub const MANAGED_VALUE: &str = "dsh-session";
pub const VOLUME_LABEL: &str = "aria.dsh.volume";
pub const OWNER_LABEL: &str = "aria.dsh.owner";
pub const VOLUME_NAME_LABEL: &str = "aria.dsh.volume_name";
pub const CREATED_LABEL: &str = "aria.dsh.created_at";
pub const TENANT_LABEL: &str = "aria.tenant_id";
pub const SESSION_LABEL: &str = "aria.session_id";

/// How the session directory is backed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxMount {
    /// A daemon-owned named volume (the default; DooD-safe).
    Volume,
    /// A host directory — only correct when the control plane runs on the same
    /// filesystem as the daemon (local builds, `cargo run`).
    Bind,
}

impl SandboxMount {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "volume" => Some(SandboxMount::Volume),
            "bind" => Some(SandboxMount::Bind),
            _ => None,
        }
    }
}

/// Everything the sandboxed runtime needs that the host runtime does not.
#[derive(Clone)]
pub struct DshSandbox {
    /// Backend that owns the container.
    pub sandbox: Arc<dyn Sandbox>,
    /// Image with `dsh` installed (never pulled by this crate).
    pub image: String,
    /// Session-directory backing.
    pub mount: SandboxMount,
    /// Container path the session directory is mounted at.
    pub root: String,
    /// `dsh` executable **inside** the container.
    pub bin: String,
    /// Volume-name prefix (volumes are labelled so they can be pruned).
    pub volume_prefix: String,
    /// Resource budget for the harness container.
    pub resources: SandboxResourceLimits,
    /// Isolation hardening applied at container creation.
    pub hardening: SandboxHardening,
    /// Governed egress network (ADR-0024).
    pub network: Option<String>,
    /// Tenant/session identity labels read by the egress proxy.
    pub labels: Vec<(String, String)>,
}

impl fmt::Debug for DshSandbox {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DshSandbox")
            .field("image", &self.image)
            .field("mount", &self.mount)
            .field("root", &self.root)
            .field("bin", &self.bin)
            .field("network", &self.network)
            .finish_non_exhaustive()
    }
}

/// Join one segment onto a container path with `/`, never the host separator.
///
/// These paths are only ever interpreted **inside** the Linux container, so
/// `Path::join` is wrong: on a Windows control plane it yields
/// `/aria/session\dsh`, and the daemon then creates a directory literally named
/// `session\dsh` — the harness starts with a home it cannot find. Docker mount
/// targets are POSIX strings by definition, so the join has to be explicit.
pub fn container_path(base: &str, leaf: &str) -> String {
    let base = base.trim_end_matches('/');
    let leaf = leaf.trim_start_matches('/');
    match (base.is_empty(), leaf.is_empty()) {
        (_, true) => base.to_string(),
        (true, false) => format!("/{leaf}"),
        (false, false) => format!("{base}/{leaf}"),
    }
}

impl DshSandbox {
    /// Container paths a session uses on its volume.
    ///
    /// Returned as strings because these are container paths, not host paths;
    /// see [`container_path`] for why `Path::join` must not be used here.
    pub fn paths(&self) -> (String, String) {
        (
            container_path(&self.root, "dsh"),
            container_path(&self.root, "cwd"),
        )
    }

    /// Volume name (or bind source) for one session.
    ///
    /// Deterministic so a resumed session finds its own workspace again; the
    /// tenant is part of the name so two tenants can never collide.
    pub fn mount_for(&self, cfg: &DshConfig) -> Result<MountSpec, CoreError> {
        let leaf = session_dir_name(&cfg.session);
        let tenant = cfg
            .session_root
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "default".to_string());
        match self.mount {
            SandboxMount::Volume => {
                let name = volume_name(&self.volume_prefix, &tenant, &leaf);
                Ok(MountSpec::volume(name, self.root.clone()))
            }
            SandboxMount::Bind => {
                let source = cfg.session_root.join(".aria/dsh").join(&leaf);
                std::fs::create_dir_all(&source).map_err(|e| {
                    CoreError::Config(format!(
                        "cannot create the dsh session workspace {}: {e}",
                        source.display()
                    ))
                })?;
                Ok(MountSpec::bind(
                    source.to_string_lossy().to_string(),
                    self.root.clone(),
                ))
            }
        }
    }

    /// Pre-create the session's named volume with the labels the reaper uses.
    ///
    /// Docker would otherwise auto-create an unlabelled volume, which cannot be
    /// distinguished from a volume belonging to another deployment.
    pub async fn ensure_volumes(&self, cfg: &DshConfig) -> Result<(), CoreError> {
        let mount = self.mount_for(cfg)?;
        if mount.kind != MountKind::Volume {
            return Ok(());
        }
        let labels = volume_labels(cfg, self);
        self.sandbox
            .create_volume(&mount.source, &labels)
            .await
            .map_err(|e| {
                CoreError::Config(format!(
                    "cannot create dsh session volume {}: {e}",
                    mount.source
                ))
            })
    }
}

fn now_unix() -> String {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .to_string()
}

fn without_labels(labels: &[(String, String)], drop: &[&str]) -> Vec<(String, String)> {
    labels
        .iter()
        .filter(|(key, _)| !drop.iter().any(|d| d == key))
        .cloned()
        .collect()
}

fn session_labels(cfg: &DshConfig, sandbox: &DshSandbox) -> Vec<(String, String)> {
    let mut labels = without_labels(
        &sandbox.labels,
        &[
            SESSION_LABEL,
            MANAGED_LABEL,
            VOLUME_LABEL,
            VOLUME_NAME_LABEL,
            CREATED_LABEL,
        ],
    );
    labels.push((SESSION_LABEL.to_string(), cfg.session.clone()));
    labels.push((MANAGED_LABEL.to_string(), MANAGED_VALUE.to_string()));
    labels.push((CREATED_LABEL.to_string(), now_unix()));
    if let Ok(mount) = sandbox.mount_for(cfg) {
        if mount.kind == MountKind::Volume {
            labels.push((VOLUME_NAME_LABEL.to_string(), mount.source));
        }
    }
    labels
}

fn volume_labels(cfg: &DshConfig, sandbox: &DshSandbox) -> Vec<(String, String)> {
    let mut labels = without_labels(
        &sandbox.labels,
        &[
            OWNER_LABEL,
            SESSION_LABEL,
            MANAGED_LABEL,
            VOLUME_LABEL,
            VOLUME_NAME_LABEL,
            CREATED_LABEL,
        ],
    );
    labels.push((SESSION_LABEL.to_string(), cfg.session.clone()));
    labels.push((VOLUME_LABEL.to_string(), MANAGED_VALUE.to_string()));
    labels.push((CREATED_LABEL.to_string(), now_unix()));
    labels
}

/// Docker volume names accept `[a-zA-Z0-9][a-zA-Z0-9_.-]*`; everything else is
/// folded to `-` so a tenant id can never produce an invalid or ambiguous name.
fn volume_name(prefix: &str, tenant: &str, leaf: &str) -> String {
    format!("{prefix}-{tenant}-{leaf}")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '-'
            }
        })
        .collect()
}

/// Pack workspace files as a tar whose entries sit at the workspace root.
///
/// Names are sanitized by [`agent_core::seams::safe_workspace_file_name`], so
/// every entry is a single plain path segment and the in-memory writer cannot
/// fail.
pub fn workspace_files_tar(files: &[WorkspaceFile]) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    for file in files {
        let name = agent_core::seams::safe_workspace_file_name(&file.name);
        let mut header = tar::Header::new_gnu();
        header.set_path(&name).expect("sanitized attachment name");
        header.set_size(file.bytes.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append(&header, file.bytes.as_slice())
            .expect("in-memory tar");
    }
    builder.into_inner().expect("in-memory tar")
}

/// Pack the shared skill catalog as a tar whose top level is `.dsh/skills/`, so
/// it extracts into `<cwd>` and lands where dsh 0.3 discovers project skills.
pub fn skill_catalog_tar(catalog: &Path) -> Option<Vec<u8>> {
    if !catalog.is_dir() {
        return None;
    }
    let mut builder = tar::Builder::new(Vec::new());
    if builder.append_dir_all(".dsh/skills", catalog).is_err() {
        return None;
    }
    builder.into_inner().ok()
}

/// Stdio MCP bridge loaded by the dsh profile overlay.
pub const HUB_MCP_BRIDGE_SCRIPT: &str = include_str!("agenthub_mcp_bridge.py");

/// dsh profile overlay that mounts the agenthub MCP bridge as one server row.
/// Values are read by `!!js` from the child environment, so no credential is
/// ever written into the patch file itself.
pub fn hub_mcp_patch(script_path: &str) -> String {
    format!(
        "- insert:\n    - id: mcp-server-agenthub\n      name: '@deepseek-ai/dsh-mcp-manager/server'\n      config:\n        serverName: agenthub\n        transport: stdio\n        command: python3\n        args: ['{script}']\n        env:\n          AGENTHUB_MCP_BASE_URL: !!js process.env.AGENTHUB_MCP_BASE_URL\n          AGENTHUB_MCP_API_KEY: !!js process.env.AGENTHUB_MCP_API_KEY\n          AGENTHUB_MCP_RESOURCES: !!js process.env.AGENTHUB_MCP_RESOURCES\n",
        script = script_path
    )
}

/// Pack the bridge script and its patch as a tar extracted into `<cwd>/.aria`.
///
/// Both entry paths are compile-time constants and the writer is a `Vec`, so a
/// failure here would mean a broken standard library rather than a deployment
/// condition. Keeping the panic local removes error branches no test can reach.
pub fn hub_mcp_bridge_tar(script_path: &str) -> Vec<u8> {
    let patch = hub_mcp_patch(script_path);
    let mut builder = tar::Builder::new(Vec::new());
    for (path, bytes) in [
        (
            "dsh/agenthub_mcp_bridge.py",
            HUB_MCP_BRIDGE_SCRIPT.as_bytes(),
        ),
        ("dsh/mcp.patch.yml", patch.as_bytes()),
    ] {
        let mut header = tar::Header::new_gnu();
        header.set_path(path).expect("fixed tar entry path");
        header.set_size(bytes.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append(&header, bytes).expect("in-memory tar");
    }
    builder.into_inner().expect("in-memory tar")
}

/// Pack a PEM bundle as a tar whose single entry is `ca.pem`.
///
/// The container cannot see the control plane's filesystem, so an intranet CA
/// is uploaded exactly like the skill catalog. The tar extracts at the session
/// root, which is the path `container_env()` advertises through
/// `NODE_EXTRA_CA_CERTS`.
pub fn ca_bundle_tar(path: &Path) -> Result<Vec<u8>, CoreError> {
    let pem = std::fs::read(path).map_err(|e| {
        CoreError::Config(format!("cannot read DSH_CA_CERT `{}`: {e}", path.display()))
    })?;
    if pem.is_empty() {
        return Err(CoreError::Config(format!(
            "DSH_CA_CERT `{}` is empty (expected a PEM bundle)",
            path.display()
        )));
    }
    let mut builder = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_size(pem.len() as u64);
    header.set_mode(0o644);
    header.set_cksum();
    builder
        .append_data(&mut header, "ca.pem", pem.as_slice())
        // Writing into a `Vec<u8>` cannot fail; an error here would be a bug.
        .expect("archiving DSH_CA_CERT into memory cannot fail");
    Ok(builder
        .into_inner()
        .expect("finalising the DSH_CA_CERT tar cannot fail"))
}

/// One live duplex channel to the containerised harness.
///
/// `close` destroys the session container: the process is not the lifetime
/// owner of the sandbox, so killing the process alone could leave a container
/// (and its volume) billing behind.
pub struct SandboxTransport {
    stdin: Mutex<agent_sandbox::AttachedInput>,
    output: Mutex<agent_sandbox::AttachedOutput>,
    buffer: Mutex<String>,
    max_frame: usize,
    idle: Duration,
    teardown: Mutex<Option<Teardown>>,
    /// Set by [`sandbox_transport`]: where attachments are uploaded.
    workspace: Option<SandboxWorkspace>,
}

/// The session volume an attachment upload targets.
struct SandboxWorkspace {
    sandbox: DshSandbox,
    cwd: String,
}

/// What `close` has to tear down.
pub struct Teardown {
    sandbox: Arc<dyn Sandbox>,
    handle: SandboxHandle,
}

impl SandboxTransport {
    pub fn new(
        attached: AttachedExec,
        teardown: Option<Teardown>,
        max_frame: usize,
        idle: Duration,
    ) -> Self {
        Self {
            stdin: Mutex::new(attached.stdin),
            output: Mutex::new(attached.output),
            buffer: Mutex::new(String::new()),
            max_frame,
            idle,
            teardown: Mutex::new(teardown),
            workspace: None,
        }
    }

    /// Point attachment uploads at the session workspace (`cwd` on the volume).
    pub fn with_workspace(mut self, sandbox: DshSandbox, cwd: impl Into<String>) -> Self {
        self.workspace = Some(SandboxWorkspace {
            sandbox,
            cwd: cwd.into(),
        });
        self
    }

    /// Next stdout bytes, logging stderr (never model content) at debug level.
    async fn next_chunk(&self) -> Result<Option<String>, CoreError> {
        let mut output = self.output.lock().await;
        loop {
            match output.next().await {
                Some(Ok(LogChunk::Stdout(chunk))) => return Ok(Some(chunk)),
                Some(Ok(LogChunk::Stderr(chunk))) => {
                    tracing::debug!(stderr = %chunk, "dsh sandbox stderr");
                }
                Some(Err(e)) => {
                    return Err(CoreError::Model(format!(
                        "dsh sandbox transport read failed: {e}"
                    )))
                }
                None => return Ok(None),
            }
        }
    }
}

#[async_trait::async_trait]
impl RpcTransport for SandboxTransport {
    async fn send_line(&self, line: &str) -> Result<(), CoreError> {
        let mut stdin = self.stdin.lock().await;
        let failure = |what: &str, e: std::io::Error| {
            CoreError::Model(format!("dsh transport {what} failed: {e}"))
        };
        stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|e| failure("write", e))?;
        stdin
            .write_all(b"\n")
            .await
            .map_err(|e| failure("write", e))?;
        stdin.flush().await.map_err(|e| failure("flush", e))
    }

    async fn recv_line(&self) -> Result<Option<String>, CoreError> {
        let mut buffer = self.buffer.lock().await;
        loop {
            if let Some(index) = buffer.find('\n') {
                let line: String = buffer.drain(..=index).collect();
                return Ok(Some(line.trim_end_matches(['\n', '\r']).to_string()));
            }
            if buffer.len() > self.max_frame {
                return Err(CoreError::Model(format!(
                    "dsh frame exceeds {} bytes (protocol error)",
                    self.max_frame
                )));
            }
            let next = tokio::time::timeout(self.idle, self.next_chunk()).await;
            match next {
                Err(_) => {
                    return Err(CoreError::Model(format!(
                        "dsh sandbox produced no output for {:?}",
                        self.idle
                    )))
                }
                Ok(Err(e)) => return Err(e),
                Ok(Ok(Some(chunk))) => buffer.push_str(&chunk),
                Ok(Ok(None)) => return Ok(None),
            }
        }
    }

    async fn close(&self) -> Result<(), CoreError> {
        let teardown = self.teardown.lock().await.take();
        if let Some(teardown) = teardown {
            // A container that is already gone is not an error: close is
            // idempotent by contract.
            if let Err(e) = teardown.sandbox.destroy(teardown.handle).await {
                tracing::debug!(error = %e, "dsh sandbox was already gone");
            }
        }
        Ok(())
    }

    /// Upload attachments as a tar into the session workspace.
    ///
    /// The container cannot see the control plane's filesystem, so files are
    /// staged exactly like the skill catalog: one `copy_in` into `<cwd>` with
    /// ownership rewritten to the harness user.
    async fn stage_files(&self, files: &[WorkspaceFile]) -> Result<(), CoreError> {
        if files.is_empty() {
            return Ok(());
        }
        let Some(workspace) = &self.workspace else {
            return Err(CoreError::Config(
                "this dsh sandbox transport has no workspace".into(),
            ));
        };
        let teardown = self.teardown.lock().await;
        let Some(teardown) = teardown.as_ref() else {
            return Err(CoreError::Model("dsh sandbox transport is closed".into()));
        };
        let mut owner = ArchiveOwner::new(&workspace.sandbox, &teardown.handle);
        let tar = owner.own(&workspace_files_tar(files)).await?;
        workspace
            .sandbox
            .sandbox
            .copy_in(&teardown.handle, &workspace.cwd, tar.as_ref().clone())
            .await
            .map_err(|e| CoreError::Config(format!("dsh sandbox attachments: {e}")))
    }
}

/// The session container's spawn spec.
///
/// `command` is unused by the Docker backend (the session idles on its own
/// keep-alive) but the seam requires one.
pub fn session_spec(cfg: &DshConfig, sandbox: &DshSandbox) -> Result<ExecSpec, CoreError> {
    let mut spec = ExecSpec::command(vec!["true".into()]);
    spec.image = Some(sandbox.image.clone());
    spec.env = cfg.container_env();
    spec.network = sandbox.network.clone();
    // A dsh sandbox that runs the agenthub MCP bridge must resolve the same
    // host alias the agent-cloud container uses; Compose already maps it there.
    if cfg.hub_mcp_enabled
        && cfg.extra_env.iter().any(|(key, value)| {
            key == "AGENTHUB_MCP_BASE_URL" && value.contains("host.docker.internal")
        })
    {
        spec.extra_hosts
            .push("host.docker.internal:host-gateway".to_string());
    }
    spec.labels = session_labels(cfg, sandbox);
    spec.mounts = vec![sandbox.mount_for(cfg)?];
    spec.hardening = sandbox.hardening.clone();
    spec.resources = Some(sandbox.resources);
    Ok(spec)
}

/// Spawn the session container, prepare its workspace, and attach the harness.
///
/// Any failure after `spawn` destroys the container — a half-prepared session
/// must not keep billing.
pub async fn sandbox_transport(
    cfg: &DshConfig,
    sandbox: &DshSandbox,
) -> Result<SandboxTransport, CoreError> {
    let spec = session_spec(cfg, sandbox)?;
    sandbox.ensure_volumes(cfg).await?;
    let handle = sandbox
        .sandbox
        .spawn(&spec)
        .await
        .map_err(|e| CoreError::Config(format!("dsh sandbox spawn failed: {e}")))?;
    match prepare(cfg, sandbox, &handle).await {
        Ok(attached) => {
            let cwd = sandbox.paths().1;
            Ok(SandboxTransport::new(
                attached,
                Some(Teardown {
                    sandbox: sandbox.sandbox.clone(),
                    handle,
                }),
                cfg.max_frame_bytes,
                cfg.request_timeout,
            )
            .with_workspace(sandbox.clone(), cwd))
        }
        Err(e) => {
            if let Err(cleanup) = sandbox.sandbox.destroy(handle).await {
                tracing::warn!(error = %cleanup, "cannot destroy a failed dsh sandbox");
            }
            Err(e)
        }
    }
}

/// Numeric `uid:gid` when the configured sandbox user is decimal.
fn numeric_owner(user: &str) -> Option<(u64, u64)> {
    let (uid, gid) = user.trim().split_once(':')?;
    Some((uid.trim().parse().ok()?, gid.trim().parse().ok()?))
}

/// Resolve the numeric owner inside the container, falling back to `id` when
/// the configured user is a name or unset (the image's own user).
async fn harness_owner(
    sandbox: &DshSandbox,
    handle: &SandboxHandle,
) -> Result<(u64, u64), CoreError> {
    if let Some(user) = sandbox.hardening.user.as_deref() {
        if let Some(owner) = numeric_owner(user) {
            return Ok(owner);
        }
    }
    let uid = container_id(sandbox, handle, "-u").await?;
    let gid = container_id(sandbox, handle, "-g").await?;
    Ok((uid, gid))
}

async fn container_id(
    sandbox: &DshSandbox,
    handle: &SandboxHandle,
    flag: &str,
) -> Result<u64, CoreError> {
    let parsed = sandbox
        .sandbox
        .exec(handle, &["id".to_string(), flag.to_string()])
        .await
        .ok()
        .filter(|out| out.exit_code == 0)
        .and_then(|out| out.stdout.trim().parse::<u64>().ok());
    parsed.ok_or_else(|| {
        CoreError::Config(format!(
            "dsh sandbox cannot resolve the harness user (`id {flag}` inside the container)"
        ))
    })
}

/// Rewrite every tar entry's owner to the container harness user.
///
/// Docker's archive upload preserves the tar headers' uid/gid, so host-owned
/// files would land owned by the control-plane uid and be read-only to the
/// harness — dsh writes its own profile at startup (`profiles/sdk/cordis.yml`).
fn own_tar(tar: &[u8], uid: u64, gid: u64) -> Result<Vec<u8>, CoreError> {
    let rewrite = || -> std::io::Result<Vec<u8>> {
        let mut archive = tar::Archive::new(tar);
        let mut builder = tar::Builder::new(Vec::with_capacity(tar.len()));
        for entry in archive.entries()? {
            let mut entry = entry?;
            let mut header = entry.header().clone();
            header.set_uid(uid);
            header.set_gid(gid);
            let path = entry.path()?.into_owned();
            builder.append_data(&mut header, &path, &mut entry)?;
        }
        builder.into_inner()
    };
    rewrite().map_err(|e| CoreError::Config(format!("dsh sandbox archive ownership: {e}")))
}

/// Upper bound on cached ownership-rewritten archives, so a long-lived control
/// plane cannot grow without bound.
const OWNED_TAR_CACHE_BYTES: usize = 1024 * 1024 * 1024;

/// Two independent SipHash keys give a 128-bit content fingerprint without
/// adding a hashing dependency to this crate. The keys are fixed per process,
/// which matches the lifetime of the in-process cache.
static FINGERPRINT_KEYS: OnceLock<(RandomState, RandomState)> = OnceLock::new();

fn tar_fingerprint(tar: &[u8]) -> (u64, u64) {
    let (first, second) = FINGERPRINT_KEYS.get_or_init(|| (RandomState::new(), RandomState::new()));
    let mut first = first.build_hasher();
    let mut second = second.build_hasher();
    first.write_u64(1);
    second.write_u64(2);
    first.write(tar);
    second.write(tar);
    (first.finish(), second.finish())
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct OwnedTarKey {
    uid: u64,
    gid: u64,
    len: usize,
    hash_lo: u64,
    hash_hi: u64,
}

impl OwnedTarKey {
    fn new(tar: &[u8], uid: u64, gid: u64) -> Self {
        let (hash_lo, hash_hi) = tar_fingerprint(tar);
        Self {
            uid,
            gid,
            len: tar.len(),
            hash_lo,
            hash_hi,
        }
    }
}

#[derive(Default)]
struct OwnedTarCache {
    entries: HashMap<OwnedTarKey, Arc<Vec<u8>>>,
    order: VecDeque<OwnedTarKey>,
    bytes: usize,
    capacity: usize,
}

impl OwnedTarCache {
    fn new(capacity: usize) -> Self {
        Self {
            capacity,
            ..Self::default()
        }
    }

    fn insert(&mut self, key: OwnedTarKey, value: Arc<Vec<u8>>) {
        let size = value.len();
        self.entries.insert(key, value);
        self.order.push_back(key);
        self.bytes += size;
        while self.bytes > self.capacity {
            let oldest = self.order.pop_front().expect("cache order tracks entries");
            let evicted = self
                .entries
                .remove(&oldest)
                .expect("cache order tracks entries");
            self.bytes -= evicted.len();
        }
    }
}

static OWNED_TARS: OnceLock<StdMutex<OwnedTarCache>> = OnceLock::new();

/// Return the ownership-rewritten archive, reusing a cached copy when the
/// source bytes and target owner are unchanged (v29 N29-2).
fn owned_tar(tar: &[u8], uid: u64, gid: u64) -> Result<Arc<Vec<u8>>, CoreError> {
    let key = OwnedTarKey::new(tar, uid, gid);
    let mut cache = OWNED_TARS
        .get_or_init(|| StdMutex::new(OwnedTarCache::new(OWNED_TAR_CACHE_BYTES)))
        .lock()
        .unwrap();
    if let Some(cached) = cache.entries.get(&key) {
        return Ok(Arc::clone(cached));
    }
    let owned = Arc::new(own_tar(tar, uid, gid)?);
    if owned.len() <= cache.capacity {
        cache.insert(key, Arc::clone(&owned));
    }
    Ok(owned)
}

/// Resolve the harness user's numeric id at most once per session, and only
/// when an upload actually needs its ownership rewritten (v29 N29-1).
struct ArchiveOwner<'a> {
    sandbox: &'a DshSandbox,
    handle: &'a SandboxHandle,
    resolved: Option<(u64, u64)>,
}

impl<'a> ArchiveOwner<'a> {
    fn new(sandbox: &'a DshSandbox, handle: &'a SandboxHandle) -> Self {
        Self {
            sandbox,
            handle,
            resolved: None,
        }
    }

    async fn own(&mut self, tar: &[u8]) -> Result<Arc<Vec<u8>>, CoreError> {
        let owner = match self.resolved {
            Some(owner) => owner,
            None => {
                let owner = harness_owner(self.sandbox, self.handle).await?;
                self.resolved = Some(owner);
                owner
            }
        };
        owned_tar(tar, owner.0, owner.1)
    }
}

async fn prepare(
    cfg: &DshConfig,
    sandbox: &DshSandbox,
    handle: &SandboxHandle,
) -> Result<AttachedExec, CoreError> {
    let (home, cwd) = sandbox.paths();
    let aria_dir = container_path(&cwd, ".aria");
    // The volume is mounted at `root`; its subdirectories are not created by
    // Docker, and dsh refuses to invent its own home.
    let mkdir = vec![
        "mkdir".to_string(),
        "-p".to_string(),
        home.clone(),
        container_path(&home, "profiles"),
        cwd.clone(),
        container_path(&cwd, ".dsh"),
        aria_dir.clone(),
        container_path(&aria_dir, "dsh"),
    ];
    let prepared = sandbox
        .sandbox
        .exec(handle, &mkdir)
        .await
        .map_err(|e| CoreError::Config(format!("dsh sandbox workspace: {e}")))?;
    if prepared.exit_code != 0 {
        return Err(CoreError::Config(format!(
            "dsh sandbox cannot prepare {}: exit={} stderr={}",
            sandbox.root, prepared.exit_code, prepared.stderr
        )));
    }
    let mut owner = ArchiveOwner::new(sandbox, handle);
    // External dsh plugins are pre-installed once by the control plane and
    // uploaded as a tar into this session's own DSH_HOME on the volume.
    if let Some(seed) = &cfg.plugin_seed {
        let tar = owner.own(seed.tar.as_ref()).await?;
        sandbox
            .sandbox
            .copy_in(handle, &home, tar.as_ref().clone())
            .await
            .map_err(|e| CoreError::Config(format!("dsh sandbox plugin seed: {e}")))?;
    }
    if let Some(ca) = &cfg.ca_cert {
        let tar = owner.own(&ca_bundle_tar(ca)?).await?;
        sandbox
            .sandbox
            .copy_in(handle, &sandbox.root, tar.as_ref().clone())
            .await
            .map_err(|e| CoreError::Config(format!("dsh sandbox CA bundle: {e}")))?;
    }
    if let Some(tar) = skill_catalog_tar(&cfg.skill_catalog()) {
        let tar = owner.own(&tar).await?;
        sandbox
            .sandbox
            .copy_in(handle, &cwd, tar.as_ref().clone())
            .await
            .map_err(|e| CoreError::Config(format!("dsh sandbox skill catalog: {e}")))?;
    }
    let mut args = vec![
        sandbox.bin.clone(),
        "--profile".to_string(),
        SDK_PROFILE.to_string(),
    ];
    if cfg.hub_mcp_enabled {
        let script = container_path(&cwd, ".aria/dsh/agenthub_mcp_bridge.py");
        let patch = container_path(&cwd, ".aria/dsh/mcp.patch.yml");
        let tar = owner.own(&hub_mcp_bridge_tar(&script)).await?;
        sandbox
            .sandbox
            .copy_in(handle, &aria_dir, tar.as_ref().clone())
            .await
            .map_err(|e| CoreError::Config(format!("dsh sandbox agenthub MCP bridge: {e}")))?;
        args.push("--patch".to_string());
        args.push(patch);
    }
    let mut attached = AttachedSpec::command(args);
    attached.workdir = Some(cwd);
    sandbox
        .sandbox
        .exec_attached(handle, &attached)
        .await
        .map_err(|e| CoreError::Config(format!("dsh sandbox cannot start the harness: {e}")))
}

/// Read every line of a duplex stream into `LogChunk::Stdout` frames.
///
/// Only used by tests, which need a scripted stand-in for a container.
#[cfg(test)]
fn line_stream<R>(reader: R) -> agent_sandbox::AttachedOutput
where
    R: tokio::io::AsyncRead + Send + Unpin + 'static,
{
    let stream = async_stream::stream! {
        let mut lines = BufReader::new(reader).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            yield Ok(LogChunk::Stdout(format!("{line}\n")));
        }
    };
    Box::pin(stream)
}

/// Yield raw byte chunks as they arrive (what Docker's raw stream really does,
/// including a frame that is only half a line).
#[cfg(test)]
fn byte_stream<R>(mut reader: R) -> agent_sandbox::AttachedOutput
where
    R: tokio::io::AsyncRead + Send + Unpin + 'static,
{
    let stream = async_stream::stream! {
        let mut buffer = vec![0u8; 64];
        loop {
            match tokio::io::AsyncReadExt::read(&mut reader, &mut buffer).await {
                Ok(0) | Err(_) => break,
                Ok(n) => yield Ok(LogChunk::Stdout(
                    String::from_utf8_lossy(&buffer[..n]).to_string(),
                )),
            }
        }
    };
    Box::pin(stream)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{DshConfig, DshPool, HarnessRuntime};
    use crate::transport::RpcTransport;
    use agent_sandbox::{ExecOutput, MountKind, SandboxError};
    use serde_json::json;
    use std::path::PathBuf;
    use std::sync::Mutex as StdMutex;

    #[derive(Clone, Default)]
    struct Record {
        specs: Vec<ExecSpec>,
        execs: Vec<Vec<String>>,
        attaches: Vec<AttachedSpec>,
        copies: Vec<(String, Vec<u8>)>,
        volumes: Vec<(String, Vec<(String, String)>)>,
        destroys: usize,
    }

    /// A scripted stand-in for a container: records everything, answers
    /// `initialize` when asked, and never touches a daemon.
    #[derive(Default)]
    struct StubSandbox {
        record: StdMutex<Record>,
        spawn_fail: bool,
        exec_fail: bool,
        mkdir_exit: i32,
        copy_fail: bool,
        attach_fail: bool,
        destroy_fail: bool,
        volume_fail: bool,
        answer_initialize: bool,
        bad_id: bool,
    }

    impl StubSandbox {
        fn recording(&self) -> std::sync::MutexGuard<'_, Record> {
            self.record.lock().unwrap()
        }

        /// Owned copy of the log, for assertions that happen before an await.
        fn snapshot(&self) -> Record {
            self.recording().clone()
        }

        fn with_answer() -> Self {
            Self {
                answer_initialize: true,
                ..Default::default()
            }
        }
    }

    #[async_trait::async_trait]
    impl Sandbox for StubSandbox {
        async fn spawn(&self, spec: &ExecSpec) -> Result<SandboxHandle, SandboxError> {
            if self.spawn_fail {
                return Err(SandboxError::Spawn("no daemon".into()));
            }
            self.recording().specs.push(spec.clone());
            Ok(SandboxHandle { id: "sbx-1".into() })
        }

        async fn exec(
            &self,
            _handle: &SandboxHandle,
            cmd: &[String],
        ) -> Result<ExecOutput, SandboxError> {
            self.recording().execs.push(cmd.to_vec());
            if self.exec_fail {
                return Err(SandboxError::Exec("daemon went away".into()));
            }
            let stdout = match (
                cmd.first().map(String::as_str),
                cmd.get(1).map(String::as_str),
            ) {
                (Some("id"), Some("-u")) if !self.bad_id => "10001\n".to_string(),
                (Some("id"), Some("-g")) if !self.bad_id => "10002\n".to_string(),
                (Some("id"), _) => "not-a-number\n".to_string(),
                _ => String::new(),
            };
            Ok(ExecOutput {
                exit_code: self.mkdir_exit,
                stdout,
                stderr: if self.mkdir_exit == 0 {
                    String::new()
                } else {
                    "permission denied".into()
                },
            })
        }

        async fn destroy(&self, _handle: SandboxHandle) -> Result<(), SandboxError> {
            self.recording().destroys += 1;
            if self.destroy_fail {
                return Err(SandboxError::Exec("container already gone".into()));
            }
            Ok(())
        }

        async fn create_volume(
            &self,
            name: &str,
            labels: &[(String, String)],
        ) -> Result<(), SandboxError> {
            if self.volume_fail {
                return Err(SandboxError::Exec("cannot create volume".into()));
            }
            self.recording()
                .volumes
                .push((name.to_string(), labels.to_vec()));
            Ok(())
        }

        async fn copy_in(
            &self,
            _handle: &SandboxHandle,
            target: &str,
            tar: Vec<u8>,
        ) -> Result<(), SandboxError> {
            if self.copy_fail {
                return Err(SandboxError::Exec("upload refused".into()));
            }
            self.recording().copies.push((target.to_string(), tar));
            Ok(())
        }

        async fn exec_attached(
            &self,
            _handle: &SandboxHandle,
            spec: &AttachedSpec,
        ) -> Result<AttachedExec, SandboxError> {
            if self.attach_fail {
                return Err(SandboxError::Exec("cannot attach".into()));
            }
            self.recording().attaches.push(spec.clone());
            let (client, server) = tokio::io::duplex(4096);
            let answer = self.answer_initialize;
            tokio::spawn(async move {
                let (reader, mut writer) = tokio::io::split(server);
                let mut lines = BufReader::new(reader).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let Some(reply) = stub_reply(&line, answer) else {
                        continue;
                    };
                    let _ = writer.write_all(reply.as_bytes()).await;
                    let _ = writer.write_all(b"\n").await;
                    let _ = writer.flush().await;
                }
            });
            let (reader, writer) = tokio::io::split(client);
            Ok(AttachedExec {
                exec_id: "exec-1".into(),
                stdin: Box::pin(writer),
                output: line_stream(reader),
            })
        }
    }

    /// The stub's scripted answer.
    ///
    /// Pulled out of the spawned task so every branch (silent, malformed,
    /// unrelated method, `initialize`) is a synchronous, deterministic test
    /// instead of a race with the handshake timeout.
    fn stub_reply(line: &str, answer: bool) -> Option<String> {
        if !answer {
            return None;
        }
        let frame: serde_json::Value = serde_json::from_str(line).ok()?;
        if frame["method"] != crate::rpc::METHOD_INITIALIZE {
            return None;
        }
        Some(format!(
            r#"{{"jsonrpc":"2.0","id":{},"result":{{"ok":true}}}}"#,
            frame["id"]
        ))
    }

    fn sandbox_cfg(stub: Arc<StubSandbox>, root: &Path) -> DshConfig {
        let mut cfg = DshConfig::for_session(root, "sess-1", "deepseek-v4");
        let sandbox = DshSandbox {
            sandbox: stub,
            image: "ariacompute/agent-dsh-sandbox:latest".into(),
            mount: SandboxMount::Volume,
            root: DEFAULT_ROOT.into(),
            bin: DEFAULT_BIN.into(),
            volume_prefix: "aria-dsh".into(),
            resources: SandboxResourceLimits {
                cpus: 1.0,
                memory_bytes: 1024 * 1024 * 1024,
                pids_limit: 512,
            },
            hardening: SandboxHardening::locked_down().with_user("10001:10001"),
            network: Some("aria-egress".into()),
            labels: vec![("aria.tenant_id".into(), "tenant-a".into())],
        };
        cfg = cfg.with_sandbox(sandbox);
        cfg
    }

    #[test]
    fn mount_mode_parses_case_insensitively_and_rejects_typos() {
        assert_eq!(SandboxMount::parse("Volume"), Some(SandboxMount::Volume));
        assert_eq!(SandboxMount::parse(" bind "), Some(SandboxMount::Bind));
        assert_eq!(SandboxMount::parse("tmpfs"), None);
    }

    #[test]
    fn the_stub_only_answers_initialize_when_asked() {
        let initialize = json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": crate::rpc::METHOD_INITIALIZE,
        })
        .to_string();
        let reply = stub_reply(&initialize, true).expect("answered");
        assert!(reply.contains("\"id\":7"), "{reply}");
        // Silent, malformed, and unrelated-method frames are all "keep reading".
        assert!(stub_reply(&initialize, false).is_none());
        assert!(stub_reply("not json", true).is_none());
        assert!(stub_reply(r#"{"id":1,"method":"session/prompt"}"#, true).is_none());
    }

    #[test]
    fn the_debug_view_names_the_image_and_network_only() {
        let temp = tempfile::tempdir().unwrap();
        let sandbox = sandbox_cfg(Arc::new(StubSandbox::default()), temp.path())
            .sandbox
            .clone()
            .unwrap();
        let shown = format!("{sandbox:?}");
        assert!(
            shown.contains("ariacompute/agent-dsh-sandbox:latest"),
            "{shown}"
        );
        assert!(shown.contains("aria-egress"), "{shown}");
    }

    #[test]
    fn a_session_root_without_a_leaf_falls_back_to_the_default_tenant() {
        let temp = tempfile::tempdir().unwrap();
        let mut cfg = sandbox_cfg(Arc::new(StubSandbox::default()), temp.path());
        // `/` has no `file_name`, so the tenant component cannot be derived.
        cfg.session_root = PathBuf::from("/");
        let sandbox = cfg.sandbox.clone().unwrap();
        let mount = sandbox.mount_for(&cfg).unwrap();
        assert!(
            mount.source.starts_with("aria-dsh-default-"),
            "{}",
            mount.source
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_catalog_produces_no_archive() {
        let temp = tempfile::tempdir().unwrap();
        let catalog = temp.path().join("catalog");
        std::fs::create_dir_all(&catalog).unwrap();
        // A dangling symlink makes `append_dir_all` fail instead of packing.
        std::os::unix::fs::symlink("/definitely/missing", catalog.join("broken")).unwrap();
        assert!(skill_catalog_tar(&catalog).is_none());
    }

    #[test]
    fn volume_names_are_sanitised_and_tenant_scoped() {
        assert_eq!(
            volume_name("aria-dsh", "tenant-a", "sess_1"),
            "aria-dsh-tenant-a-sess_1"
        );
        assert_eq!(
            volume_name("aria-dsh", "tenant/a:b", "s"),
            "aria-dsh-tenant-a-b-s"
        );
    }

    #[tokio::test]
    async fn session_resources_carry_reclaim_labels() {
        let temp = tempfile::tempdir().unwrap();
        let stub = Arc::new(StubSandbox::default());
        let mut cfg = sandbox_cfg(stub.clone(), temp.path());
        cfg.sandbox
            .as_mut()
            .unwrap()
            .labels
            .push((OWNER_LABEL.into(), "owner-1".into()));
        let sandbox = cfg.sandbox.clone().unwrap();
        let spec = session_spec(&cfg, &sandbox).unwrap();
        let label = |key: &str| {
            spec.labels
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(label(MANAGED_LABEL), Some(MANAGED_VALUE));
        assert_eq!(label(OWNER_LABEL), Some("owner-1"));
        assert_eq!(label(SESSION_LABEL), Some("sess-1"));
        let mount = sandbox.mount_for(&cfg).unwrap();
        assert_eq!(label(VOLUME_NAME_LABEL), Some(mount.source.as_str()));
        assert!(label(CREATED_LABEL)
            .and_then(|v| v.parse::<i64>().ok())
            .is_some());

        sandbox.ensure_volumes(&cfg).await.expect("volume created");
        let recorded = stub.snapshot();
        assert_eq!(recorded.volumes.len(), 1);
        let (name, volume_labels) = &recorded.volumes[0];
        assert!(name.starts_with("aria-dsh-"), "{name}");
        let volume_label = |key: &str| {
            volume_labels
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(volume_label(VOLUME_LABEL), Some(MANAGED_VALUE));
        assert_eq!(volume_label(SESSION_LABEL), Some("sess-1"));
        assert!(volume_label(OWNER_LABEL).is_none());
        assert_eq!(volume_label(TENANT_LABEL), Some("tenant-a"));
    }

    #[test]
    fn session_spec_maps_host_alias_for_the_hub_bridge() {
        let temp = tempfile::tempdir().unwrap();
        let plain = sandbox_cfg(Arc::new(StubSandbox::default()), temp.path());
        let plain_sandbox = plain.sandbox.clone().unwrap();
        assert!(session_spec(&plain, &plain_sandbox)
            .unwrap()
            .extra_hosts
            .is_empty());

        let mut cfg = sandbox_cfg(Arc::new(StubSandbox::default()), temp.path());
        cfg = cfg
            .with_hub_mcp_resources(vec!["agenticops-demo-mcp-agentmem".into()])
            .with_env("AGENTHUB_MCP_BASE_URL", "http://host.docker.internal:3500");
        let sandbox = cfg.sandbox.clone().unwrap();
        let spec = session_spec(&cfg, &sandbox).unwrap();
        assert!(spec
            .extra_hosts
            .contains(&"host.docker.internal:host-gateway".to_string()));
    }

    #[test]
    fn the_hub_mcp_patch_uses_env_seams_and_embeds_no_credential() {
        let patch = hub_mcp_patch("/aria/session/cwd/.aria/dsh/agenthub_mcp_bridge.py");
        assert!(patch.contains("'@deepseek-ai/dsh-mcp-manager/server'"));
        assert!(patch.contains("args: ['/aria/session/cwd/.aria/dsh/agenthub_mcp_bridge.py']"));
        for key in [
            "AGENTHUB_MCP_BASE_URL",
            "AGENTHUB_MCP_API_KEY",
            "AGENTHUB_MCP_RESOURCES",
        ] {
            assert!(
                patch.contains(&format!("{key}: !!js process.env.{key}")),
                "missing env seam for {key}: {patch}"
            );
        }
        assert!(
            !patch.contains("sk-"),
            "a key must not be written to the patch"
        );
    }

    #[test]
    fn the_hub_mcp_bridge_tar_carries_the_script_and_patch() {
        let bytes = hub_mcp_bridge_tar("/aria/session/cwd/.aria/dsh/agenthub_mcp_bridge.py");
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("dsh/agenthub_mcp_bridge.py"));
        assert!(text.contains("dsh/mcp.patch.yml"));
        assert!(text.contains("AGENTHUB_MCP_BASE_URL"));
        assert!(text.contains("tools/list"));
    }

    #[test]
    fn container_paths_never_take_the_host_separator() {
        assert_eq!(container_path("/aria/session", "dsh"), "/aria/session/dsh");
        assert_eq!(
            container_path("/aria/session/", "/dsh"),
            "/aria/session/dsh"
        );
        assert_eq!(container_path("/", "dsh"), "/dsh");
        assert_eq!(container_path("/aria/session", ""), "/aria/session");

        let temp = tempfile::tempdir().unwrap();
        let cfg = sandbox_cfg(Arc::new(StubSandbox::default()), temp.path());
        let (home, cwd) = cfg.sandbox.clone().unwrap().paths();
        assert_eq!(home, "/aria/session/dsh");
        assert_eq!(cwd, "/aria/session/cwd");
        // The regression this pins: `Path::join` on a Windows control plane
        // produced `/aria/session\dsh`, a directory the container never made.
        assert!(!home.contains('\\') && !cwd.contains('\\'));
    }

    #[test]
    fn the_session_mount_is_deterministic_and_container_rooted() {
        let temp = tempfile::tempdir().unwrap();
        let stub = Arc::new(StubSandbox::default());
        let cfg = sandbox_cfg(stub, temp.path());
        let sandbox = cfg.sandbox.clone().unwrap();
        let mount = sandbox.mount_for(&cfg).unwrap();
        assert_eq!(mount.kind, MountKind::Volume);
        assert_eq!(mount.target, DEFAULT_ROOT);
        assert!(mount.source.starts_with("aria-dsh-"), "{}", mount.source);
        // Same session, same volume: a resumed runtime finds its state.
        assert_eq!(mount.source, sandbox.mount_for(&cfg).unwrap().source);
    }

    #[tokio::test]
    async fn bind_mode_does_not_create_a_named_volume() {
        let temp = tempfile::tempdir().unwrap();
        let stub = Arc::new(StubSandbox::default());
        let mut cfg = sandbox_cfg(stub.clone(), temp.path());
        cfg.sandbox.as_mut().unwrap().mount = SandboxMount::Bind;
        let sandbox = cfg.sandbox.clone().unwrap();
        sandbox
            .ensure_volumes(&cfg)
            .await
            .expect("bind mode is a no-op");
        assert!(stub.snapshot().volumes.is_empty());
    }

    #[tokio::test]
    async fn a_failed_volume_creation_is_reported() {
        let temp = tempfile::tempdir().unwrap();
        let stub = Arc::new(StubSandbox {
            volume_fail: true,
            ..Default::default()
        });
        let cfg = sandbox_cfg(stub, temp.path());
        let sandbox = cfg.sandbox.clone().unwrap();
        let err = sandbox
            .ensure_volumes(&cfg)
            .await
            .expect_err("volume creation refused");
        assert!(
            err.to_string().contains("cannot create dsh session volume"),
            "{err}"
        );
    }

    #[test]
    fn bind_mode_creates_the_host_directory() {
        let temp = tempfile::tempdir().unwrap();
        let stub = Arc::new(StubSandbox::default());
        let mut cfg = sandbox_cfg(stub, temp.path());
        cfg.sandbox.as_mut().unwrap().mount = SandboxMount::Bind;
        let sandbox = cfg.sandbox.clone().unwrap();
        let mount = sandbox.mount_for(&cfg).unwrap();
        assert_eq!(mount.kind, MountKind::Bind);
        assert!(Path::new(&mount.source).is_dir(), "{}", mount.source);
        assert!(mount.source.contains("sess-1"));
    }

    #[test]
    fn bind_mode_reports_an_unusable_host_directory() {
        let temp = tempfile::tempdir().unwrap();
        // A file where the session root should be: every path under it fails to
        // become a directory, exactly like an unwritable host.
        let blocker = temp.path().join("blocker");
        std::fs::write(&blocker, b"not a directory").unwrap();
        let stub = Arc::new(StubSandbox::default());
        let mut cfg = sandbox_cfg(stub, &blocker);
        cfg.sandbox.as_mut().unwrap().mount = SandboxMount::Bind;
        let sandbox = cfg.sandbox.clone().unwrap();
        let err = sandbox.mount_for(&cfg).expect_err("expected an error");
        assert!(err.to_string().contains("cannot create"), "{err}");
    }

    #[tokio::test]
    async fn connect_runs_the_harness_in_a_hardened_container() {
        let temp = tempfile::tempdir().unwrap();
        let stub = Arc::new(StubSandbox::with_answer());
        let cfg = sandbox_cfg(stub.clone(), temp.path());
        let runtime = crate::runtime::DshRuntime::connect(cfg, crate::runtime::no_bridge())
            .await
            .unwrap();

        let record = stub.snapshot();
        let spec = record.specs.first().expect("spawned");
        assert_eq!(
            spec.image.as_deref(),
            Some("ariacompute/agent-dsh-sandbox:latest")
        );
        assert_eq!(spec.network.as_deref(), Some("aria-egress"));
        assert_eq!(spec.mounts.len(), 1);
        assert_eq!(spec.mounts[0].target, DEFAULT_ROOT);
        assert_eq!(spec.hardening.user.as_deref(), Some("10001:10001"));
        assert_eq!(spec.hardening.cap_drop, vec!["ALL".to_string()]);
        assert_eq!(
            spec.resources.map(|r| r.memory_bytes),
            Some(1024 * 1024 * 1024)
        );
        // The child env is the container's: DSH_HOME points at the volume and
        // PATH is the image's, never the host's.
        let env: std::collections::HashMap<_, _> = spec.env.iter().cloned().collect();
        assert_eq!(
            env.get("DSH_HOME").map(String::as_str),
            Some("/aria/session/dsh")
        );
        assert_eq!(env.get("PATH").map(String::as_str), Some(CONTAINER_PATH));
        // Workspace prepared inside the container, then the harness attached.
        assert!(record
            .execs
            .iter()
            .any(|cmd| cmd[0] == "mkdir" && cmd.contains(&"/aria/session/cwd".to_string())));
        assert!(record.execs.iter().any(|cmd| {
            cmd[0] == "mkdir"
                && cmd.contains(&"/aria/session/dsh/profiles".to_string())
                && cmd.contains(&"/aria/session/cwd/.dsh".to_string())
                && cmd.contains(&"/aria/session/cwd/.aria/dsh".to_string())
        }));
        let attach = record.attaches.first().expect("attached");
        assert_eq!(attach.command, vec![DEFAULT_BIN, "--profile", "sdk"]);
        assert_eq!(attach.workdir.as_deref(), Some("/aria/session/cwd"));
        drop(record);

        // Shutdown tears the container down.
        runtime.shutdown().await.unwrap();
        assert_eq!(stub.recording().destroys, 1);
    }

    #[tokio::test]
    async fn a_failed_spawn_is_reported_without_a_container_to_clean() {
        let temp = tempfile::tempdir().unwrap();
        let stub = Arc::new(StubSandbox {
            spawn_fail: true,
            ..Default::default()
        });
        let cfg = sandbox_cfg(stub.clone(), temp.path());
        let err = crate::runtime::DshRuntime::connect(cfg, crate::runtime::no_bridge())
            .await
            .err()
            .expect("expected an error");
        assert!(err.to_string().contains("spawn"), "{err}");
        assert_eq!(stub.recording().destroys, 0);
    }

    #[tokio::test]
    async fn an_unprepared_workspace_destroys_the_container() {
        let temp = tempfile::tempdir().unwrap();
        let stub = Arc::new(StubSandbox {
            mkdir_exit: 1,
            ..Default::default()
        });
        let cfg = sandbox_cfg(stub.clone(), temp.path());
        let err = crate::runtime::DshRuntime::connect(cfg, crate::runtime::no_bridge())
            .await
            .err()
            .expect("expected an error");
        assert!(err.to_string().contains("cannot prepare"), "{err}");
        assert_eq!(stub.recording().destroys, 1);
    }

    #[tokio::test]
    async fn a_refused_skill_upload_destroys_the_container() {
        let temp = tempfile::tempdir().unwrap();
        let catalog = temp.path().join("skills");
        std::fs::create_dir_all(catalog.join("pdf")).unwrap();
        std::fs::write(catalog.join("pdf/SKILL.md"), b"# pdf").unwrap();
        let stub = Arc::new(StubSandbox {
            copy_fail: true,
            ..Default::default()
        });
        let mut cfg = sandbox_cfg(stub.clone(), temp.path());
        cfg.skills = Some(catalog);
        let err = crate::runtime::DshRuntime::connect(cfg, crate::runtime::no_bridge())
            .await
            .err()
            .expect("expected an error");
        assert!(err.to_string().contains("skill catalog"), "{err}");
        assert_eq!(stub.recording().destroys, 1);
    }

    #[tokio::test]
    async fn an_unattachable_harness_destroys_the_container() {
        let temp = tempfile::tempdir().unwrap();
        let stub = Arc::new(StubSandbox {
            attach_fail: true,
            ..Default::default()
        });
        let cfg = sandbox_cfg(stub.clone(), temp.path());
        let err = crate::runtime::DshRuntime::connect(cfg, crate::runtime::no_bridge())
            .await
            .err()
            .expect("expected an error");
        assert!(
            err.to_string().contains("cannot start the harness"),
            "{err}"
        );
        assert_eq!(stub.recording().destroys, 1);
    }

    #[tokio::test]
    async fn a_silent_harness_times_out_and_cleans_up() {
        let temp = tempfile::tempdir().unwrap();
        let stub = Arc::new(StubSandbox::default());
        let mut cfg = sandbox_cfg(stub.clone(), temp.path());
        cfg.init_timeout = Duration::from_millis(20);
        cfg.request_timeout = Duration::from_millis(20);
        let err = crate::runtime::DshRuntime::connect(cfg, crate::runtime::no_bridge())
            .await
            .err()
            .expect("expected an error");
        assert!(err.to_string().contains("initialize"), "{err}");
        assert_eq!(stub.recording().destroys, 1);
    }

    #[tokio::test]
    async fn the_skill_catalog_is_uploaded_as_a_tar() {
        let temp = tempfile::tempdir().unwrap();
        let catalog = temp.path().join("catalog");
        std::fs::create_dir_all(catalog.join("pdf")).unwrap();
        std::fs::write(catalog.join("pdf/SKILL.md"), b"# pdf").unwrap();
        let stub = Arc::new(StubSandbox::with_answer());
        let mut cfg = sandbox_cfg(stub.clone(), temp.path());
        cfg.skills = Some(catalog);
        let runtime = crate::runtime::DshRuntime::connect(cfg, crate::runtime::no_bridge())
            .await
            .unwrap();
        let record = stub.snapshot();
        let (target, tar) = record.copies.first().expect("uploaded");
        assert_eq!(target, "/aria/session/cwd");
        assert!(
            tar.windows(12).any(|w| w == b".dsh/skills/"),
            "tar has no .dsh/skills/"
        );
        drop(record);
        runtime.shutdown().await.unwrap();
    }

    #[test]
    fn a_missing_catalog_produces_no_archive() {
        let temp = tempfile::tempdir().unwrap();
        assert!(skill_catalog_tar(&temp.path().join("absent")).is_none());
    }

    #[tokio::test]
    async fn the_plugin_seed_is_uploaded_to_the_session_home() {
        let temp = tempfile::tempdir().unwrap();
        let seed_dir = temp.path().join("seed");
        let profile = seed_dir.join(crate::plugins::PROFILE_DIR);
        std::fs::create_dir_all(&profile).unwrap();
        std::fs::write(profile.join("package.json"), r#"{"dependencies":{}}"#).unwrap();
        std::fs::write(profile.join(crate::plugins::PATCH_FILE), "[]\n").unwrap();
        let seed = crate::plugins::PluginSeed::load(&seed_dir).unwrap();
        let stub = Arc::new(StubSandbox::with_answer());
        let cfg = sandbox_cfg(stub.clone(), temp.path()).with_plugin_seed(seed);
        let runtime = crate::runtime::DshRuntime::connect(cfg, crate::runtime::no_bridge())
            .await
            .unwrap();
        let record = stub.snapshot();
        let (target, tar) = record
            .copies
            .iter()
            .find(|(target, _)| target == "/aria/session/dsh")
            .expect("the plugin seed tar is uploaded to DSH_HOME");
        assert_eq!(target, "/aria/session/dsh");
        assert!(String::from_utf8_lossy(tar).contains("profiles/sdk/cordis.patch.yml"));
        let mut archive = tar::Archive::new(tar.as_slice());
        let mut entries = 0;
        for entry in archive.entries().unwrap() {
            let entry = entry.unwrap();
            assert_eq!(entry.header().uid().unwrap(), 10001);
            assert_eq!(entry.header().gid().unwrap(), 10001);
            entries += 1;
        }
        assert!(entries > 0, "the seed archive must not be empty");
        drop(record);
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_named_harness_user_is_resolved_and_uploads_are_reowned() {
        let temp = tempfile::tempdir().unwrap();
        let catalog = temp.path().join("skills");
        std::fs::create_dir_all(catalog.join("ops")).unwrap();
        std::fs::write(catalog.join("ops/SKILL.md"), b"# ops").unwrap();
        let stub = Arc::new(StubSandbox::with_answer());
        let mut cfg = sandbox_cfg(stub.clone(), temp.path());
        cfg.sandbox.as_mut().unwrap().hardening = SandboxHardening::locked_down().with_user("aria");
        cfg.skills = Some(catalog);
        let runtime = crate::runtime::DshRuntime::connect(cfg, crate::runtime::no_bridge())
            .await
            .unwrap();
        let record = stub.snapshot();
        assert!(record
            .execs
            .iter()
            .any(|cmd| cmd == &["id".to_string(), "-u".to_string()]));
        assert!(record
            .execs
            .iter()
            .any(|cmd| cmd == &["id".to_string(), "-g".to_string()]));
        let (_, tar) = record.copies.first().expect("skills uploaded");
        let mut archive = tar::Archive::new(tar.as_slice());
        let mut entries = 0;
        for entry in archive.entries().unwrap() {
            let entry = entry.unwrap();
            assert_eq!(entry.header().uid().unwrap(), 10001);
            assert_eq!(entry.header().gid().unwrap(), 10002);
            entries += 1;
        }
        assert!(entries > 0, "the skill archive must not be empty");
        drop(record);
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn an_unresolvable_harness_user_fails_the_session() {
        let temp = tempfile::tempdir().unwrap();
        let catalog = temp.path().join("skills");
        std::fs::create_dir_all(catalog.join("ops")).unwrap();
        std::fs::write(catalog.join("ops/SKILL.md"), b"# ops").unwrap();
        let stub = Arc::new(StubSandbox {
            bad_id: true,
            ..StubSandbox::with_answer()
        });
        let mut cfg = sandbox_cfg(stub.clone(), temp.path());
        cfg.sandbox.as_mut().unwrap().hardening = SandboxHardening::locked_down().with_user("aria");
        cfg.skills = Some(catalog);
        let err = crate::runtime::DshRuntime::connect(cfg, crate::runtime::no_bridge())
            .await
            .err()
            .expect("an unresolvable harness user must fail closed");
        assert!(
            err.to_string().contains("cannot resolve the harness user"),
            "{err}"
        );
        assert_eq!(stub.snapshot().destroys, 1);
    }

    #[tokio::test]
    async fn a_named_harness_user_without_uploads_does_not_need_id() {
        let temp = tempfile::tempdir().unwrap();
        let stub = Arc::new(StubSandbox {
            bad_id: true,
            ..StubSandbox::with_answer()
        });
        let mut cfg = sandbox_cfg(stub.clone(), temp.path());
        cfg.sandbox.as_mut().unwrap().hardening = SandboxHardening::locked_down().with_user("aria");
        cfg.skills = Some(temp.path().join("no-such-catalog"));
        let runtime = crate::runtime::DshRuntime::connect(cfg, crate::runtime::no_bridge())
            .await
            .expect("a session with no uploads must not resolve the harness user");
        assert!(stub
            .snapshot()
            .execs
            .iter()
            .all(|cmd| cmd.first().map(String::as_str) != Some("id")));
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn owner_is_resolved_once_for_multiple_uploads() {
        let temp = tempfile::tempdir().unwrap();
        let catalog = temp.path().join("skills");
        std::fs::create_dir_all(catalog.join("ops")).unwrap();
        std::fs::write(catalog.join("ops/SKILL.md"), b"# ops").unwrap();
        let stub = Arc::new(StubSandbox::with_answer());
        let mut cfg = sandbox_cfg(stub.clone(), temp.path());
        cfg.sandbox.as_mut().unwrap().hardening = SandboxHardening::locked_down().with_user("aria");
        cfg.skills = Some(catalog);
        cfg = cfg.with_hub_mcp_resources(vec!["agenticops-demo-mcp-agentmem".into()]);
        let runtime = crate::runtime::DshRuntime::connect(cfg, crate::runtime::no_bridge())
            .await
            .unwrap();
        let record = stub.snapshot();
        assert_eq!(
            record
                .execs
                .iter()
                .filter(|cmd| *cmd == &["id".to_string(), "-u".to_string()])
                .count(),
            1
        );
        assert_eq!(
            record
                .execs
                .iter()
                .filter(|cmd| *cmd == &["id".to_string(), "-g".to_string()])
                .count(),
            1
        );
        assert_eq!(record.copies.len(), 2);
        drop(record);
        runtime.shutdown().await.unwrap();
    }

    #[test]
    fn own_tar_rejects_a_malformed_archive() {
        assert!(own_tar(b"not a tar archive", 10001, 10001).is_err());
        let tar = hub_mcp_bridge_tar("/aria/session/cwd/.aria/dsh/agenthub_mcp_bridge.py");
        let owned = own_tar(&tar, 41, 42).unwrap();
        let mut archive = tar::Archive::new(owned.as_slice());
        for entry in archive.entries().unwrap() {
            let entry = entry.unwrap();
            assert_eq!(entry.header().uid().unwrap(), 41);
            assert_eq!(entry.header().gid().unwrap(), 42);
        }
    }

    #[test]
    fn owned_tar_reuses_the_rewritten_archive_for_the_same_owner_and_content() {
        let tar = hub_mcp_bridge_tar("/aria/session/cwd/.aria/dsh/agenthub_mcp_bridge.py");
        let first = owned_tar(&tar, 10001, 10002).unwrap();
        let second = owned_tar(&tar, 10001, 10002).unwrap();
        assert!(
            Arc::ptr_eq(&first, &second),
            "same owner and tar must hit cache"
        );
        let other_owner = owned_tar(&tar, 10001, 10003).unwrap();
        assert!(!Arc::ptr_eq(&first, &other_owner));
        let other_tar = hub_mcp_bridge_tar("/aria/other/.aria/dsh/agenthub_mcp_bridge.py");
        let other_content = owned_tar(&other_tar, 10001, 10002).unwrap();
        assert!(!Arc::ptr_eq(&first, &other_content));
    }

    #[test]
    fn owned_tar_cache_evicts_the_oldest_entries_when_full() {
        let mut cache = OwnedTarCache::new(4);
        let key = |tag: u8| OwnedTarKey::new(&[tag; 3], 10001, 10001);
        let first = Arc::new(vec![1; 3]);
        let second = Arc::new(vec![2; 3]);
        cache.insert(key(1), first);
        cache.insert(key(2), second);
        assert!(!cache.entries.contains_key(&key(1)));
        assert!(cache.entries.contains_key(&key(2)));
        assert_eq!(cache.bytes, 3);
    }

    #[tokio::test]
    async fn a_failed_plugin_seed_upload_fails_the_session_closed() {
        let temp = tempfile::tempdir().unwrap();
        let seed_dir = temp.path().join("seed");
        let profile = seed_dir.join(crate::plugins::PROFILE_DIR);
        std::fs::create_dir_all(&profile).unwrap();
        std::fs::write(profile.join("package.json"), r#"{"dependencies":{}}"#).unwrap();
        std::fs::write(profile.join(crate::plugins::PATCH_FILE), "[]\n").unwrap();
        let seed = crate::plugins::PluginSeed::load(&seed_dir).unwrap();
        let stub = Arc::new(StubSandbox {
            copy_fail: true,
            ..StubSandbox::with_answer()
        });
        let cfg = sandbox_cfg(stub.clone(), temp.path())
            .with_skills_catalog(temp.path().join("no-such-catalog"))
            .with_plugin_seed(seed);
        let err = crate::runtime::DshRuntime::connect(cfg, crate::runtime::no_bridge())
            .await
            .err()
            .expect("the seed upload must fail the session");
        assert!(err.to_string().contains("dsh sandbox plugin seed"), "{err}");
        assert_eq!(stub.snapshot().destroys, 1);
    }

    #[tokio::test]
    async fn the_agenthub_mcp_bridge_is_uploaded_and_patched_in_sandbox() {
        let temp = tempfile::tempdir().unwrap();
        let stub = Arc::new(StubSandbox::with_answer());
        let cfg = sandbox_cfg(stub.clone(), temp.path())
            .with_hub_mcp_resources(vec!["agenticops-demo-mcp-agentmem".into()]);
        let runtime = crate::runtime::DshRuntime::connect(cfg, crate::runtime::no_bridge())
            .await
            .unwrap();
        let record = stub.snapshot();
        let (target, tar) = record
            .copies
            .iter()
            .find(|(target, _)| target.ends_with("/.aria"))
            .expect("the bridge tar is uploaded to the aria directory");
        assert!(target.ends_with("/.aria"), "{target}");
        let text = String::from_utf8_lossy(tar);
        assert!(text.contains("dsh/mcp.patch.yml"), "patch is in the tar");
        let spec = record.attaches.first().expect("attached harness");
        assert!(
            spec.command.iter().any(|arg| arg == "--patch"),
            "{:?}",
            spec.command
        );
        assert!(
            spec.command
                .iter()
                .any(|arg| arg.ends_with(".aria/dsh/mcp.patch.yml")),
            "{:?}",
            spec.command
        );
        drop(record);
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_failed_bridge_upload_fails_the_session_closed() {
        let temp = tempfile::tempdir().unwrap();
        let stub = Arc::new(StubSandbox {
            copy_fail: true,
            ..StubSandbox::with_answer()
        });
        let cfg = sandbox_cfg(stub, temp.path())
            .with_skills_catalog(temp.path().join("no-such-catalog"))
            .with_hub_mcp_resources(vec!["agenticops-demo-mcp-agentmem".into()]);
        let err = crate::runtime::DshRuntime::connect(cfg, crate::runtime::no_bridge())
            .await
            .err()
            .expect("the bridge upload must fail the session");
        assert!(
            err.to_string().contains("agenthub MCP bridge"),
            "the upload error must name the bridge: {err}"
        );
    }

    #[tokio::test]
    async fn the_ca_bundle_is_uploaded_to_the_session_root() {
        let temp = tempfile::tempdir().unwrap();
        let ca = temp.path().join("intranet-ca.pem");
        std::fs::write(
            &ca,
            b"-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n",
        )
        .unwrap();
        let stub = Arc::new(StubSandbox::with_answer());
        let cfg = sandbox_cfg(stub.clone(), temp.path()).with_ca_cert(ca);
        let runtime = crate::runtime::DshRuntime::connect(cfg, crate::runtime::no_bridge())
            .await
            .unwrap();
        let record = stub.snapshot();
        let spec = record.specs.first().expect("container spec");
        assert!(
            spec.env
                .iter()
                .any(|(key, value)| key == "NODE_EXTRA_CA_CERTS"
                    && value == "/aria/session/ca.pem"),
            "{:?}",
            spec.env
        );
        let (target, tar) = record.copies.first().expect("uploaded");
        assert_eq!(target, "/aria/session");
        assert!(tar.windows(6).any(|w| w == b"ca.pem"), "tar has no ca.pem");
        drop(record);
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_refused_ca_upload_destroys_the_container() {
        let temp = tempfile::tempdir().unwrap();
        let ca = temp.path().join("intranet-ca.pem");
        std::fs::write(
            &ca,
            b"-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n",
        )
        .unwrap();
        let stub = Arc::new(StubSandbox {
            copy_fail: true,
            ..Default::default()
        });
        let cfg = sandbox_cfg(stub.clone(), temp.path()).with_ca_cert(ca);
        let err = crate::runtime::DshRuntime::connect(cfg, crate::runtime::no_bridge())
            .await
            .err()
            .expect("expected an error");
        assert!(err.to_string().contains("CA bundle"), "{err}");
        assert_eq!(stub.recording().destroys, 1);
    }

    #[test]
    fn a_missing_or_empty_ca_bundle_is_a_config_error() {
        let temp = tempfile::tempdir().unwrap();
        let err = ca_bundle_tar(&temp.path().join("absent.pem")).unwrap_err();
        assert!(err.to_string().contains("DSH_CA_CERT"), "{err}");

        let empty = temp.path().join("empty.pem");
        std::fs::write(&empty, b"").unwrap();
        let err = ca_bundle_tar(&empty).unwrap_err();
        assert!(err.to_string().contains("empty"), "{err}");
    }

    #[tokio::test]
    async fn the_transport_speaks_newline_delimited_frames() {
        let (client, server) = tokio::io::duplex(1024);
        let (client_reader, client_writer) = tokio::io::split(client);
        let (server_reader, _server_writer) = tokio::io::split(server);
        let transport = SandboxTransport::new(
            AttachedExec {
                exec_id: "e".into(),
                stdin: Box::pin(client_writer),
                output: byte_stream(client_reader),
            },
            None,
            1024,
            Duration::from_millis(200),
        );
        transport.send_line("hello").await.unwrap();
        let mut lines = BufReader::new(server_reader).lines();
        assert_eq!(lines.next_line().await.unwrap().as_deref(), Some("hello"));
    }

    #[tokio::test]
    async fn partial_chunks_are_reassembled_into_lines() {
        let (client, server) = tokio::io::duplex(1024);
        let (client_reader, client_writer) = tokio::io::split(client);
        let (_server_reader, mut server_writer) = tokio::io::split(server);
        let transport = SandboxTransport::new(
            AttachedExec {
                exec_id: "e".into(),
                stdin: Box::pin(client_writer),
                output: byte_stream(client_reader),
            },
            None,
            1024,
            Duration::from_millis(200),
        );
        // A frame split across two writes must be joined by the decoder.
        server_writer.write_all(b"par").await.unwrap();
        server_writer.flush().await.unwrap();
        server_writer.write_all(b"tial\n").await.unwrap();
        server_writer.flush().await.unwrap();
        assert_eq!(
            transport.recv_line().await.unwrap().as_deref(),
            Some("partial")
        );
    }

    #[tokio::test]
    async fn an_idle_transport_times_out_instead_of_hanging() {
        let (client, server) = tokio::io::duplex(64);
        let (client_reader, client_writer) = tokio::io::split(client);
        let (_server_reader, _server_writer) = tokio::io::split(server);
        let transport = SandboxTransport::new(
            AttachedExec {
                exec_id: "e".into(),
                stdin: Box::pin(client_writer),
                output: byte_stream(client_reader),
            },
            None,
            1024,
            Duration::from_millis(10),
        );
        let err = transport.recv_line().await.unwrap_err();
        assert!(err.to_string().contains("no output"), "{err}");
    }

    #[tokio::test]
    async fn an_oversized_frame_is_a_protocol_error() {
        let (client, server) = tokio::io::duplex(1024);
        let (client_reader, client_writer) = tokio::io::split(client);
        let (_server_reader, mut server_writer) = tokio::io::split(server);
        let transport = SandboxTransport::new(
            AttachedExec {
                exec_id: "e".into(),
                stdin: Box::pin(client_writer),
                output: byte_stream(client_reader),
            },
            None,
            8,
            Duration::from_millis(500),
        );
        server_writer.write_all(b"0123456789").await.unwrap();
        server_writer.flush().await.unwrap();
        let err = transport.recv_line().await.unwrap_err();
        assert!(err.to_string().contains("exceeds 8 bytes"), "{err}");
    }

    #[tokio::test]
    async fn a_closed_pipe_ends_the_stream() {
        let (client, server) = tokio::io::duplex(64);
        let (client_reader, client_writer) = tokio::io::split(client);
        // Both halves must go: `split` keeps the duplex open until the last one.
        drop(tokio::io::split::<tokio::io::DuplexStream>(server));
        let transport = SandboxTransport::new(
            AttachedExec {
                exec_id: "e".into(),
                stdin: Box::pin(client_writer),
                output: byte_stream(client_reader),
            },
            None,
            1024,
            Duration::from_millis(200),
        );
        assert!(transport.recv_line().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn closing_is_idempotent_and_destroys_once() {
        let (client, server) = tokio::io::duplex(64);
        let (client_reader, client_writer) = tokio::io::split(client);
        let _server = tokio::io::split(server);
        let stub = Arc::new(StubSandbox::default());
        let transport = SandboxTransport::new(
            AttachedExec {
                exec_id: "e".into(),
                stdin: Box::pin(client_writer),
                output: byte_stream(client_reader),
            },
            Some(Teardown {
                sandbox: stub.clone(),
                handle: SandboxHandle { id: "sbx".into() },
            }),
            1024,
            Duration::from_millis(50),
        );
        transport.close().await.unwrap();
        transport.close().await.unwrap();
        assert_eq!(stub.recording().destroys, 1);
    }

    /// A stream of frames a scripted container produced (test only).
    fn feed(chunks: Vec<Result<LogChunk, SandboxError>>) -> agent_sandbox::AttachedOutput {
        Box::pin(async_stream::stream! {
            for chunk in chunks {
                yield chunk;
            }
        })
    }

    /// A writer that fails on the Nth write or on flush.
    struct BadWriter {
        /// Writes that succeed before the failure (`usize::MAX` = never).
        writes_ok: usize,
        written: usize,
        fail_flush: bool,
    }

    impl BadWriter {
        fn failing_on_write(n: usize) -> Self {
            Self {
                writes_ok: n,
                written: 0,
                fail_flush: false,
            }
        }

        fn failing_on_flush() -> Self {
            Self {
                writes_ok: usize::MAX,
                written: 0,
                fail_flush: true,
            }
        }

        fn healthy() -> Self {
            Self {
                writes_ok: usize::MAX,
                written: 0,
                fail_flush: false,
            }
        }
    }

    impl tokio::io::AsyncWrite for BadWriter {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            if self.written >= self.writes_ok {
                return std::task::Poll::Ready(Err(std::io::Error::other("write refused")));
            }
            self.written += 1;
            std::task::Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            if self.fail_flush {
                return std::task::Poll::Ready(Err(std::io::Error::other("flush refused")));
            }
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    fn transport_with(output: agent_sandbox::AttachedOutput) -> SandboxTransport {
        SandboxTransport::new(
            AttachedExec {
                exec_id: "e".into(),
                stdin: Box::pin(tokio::io::sink()),
                output,
            },
            None,
            1024,
            Duration::from_millis(50),
        )
    }

    #[tokio::test]
    async fn stderr_is_skipped_and_a_read_error_is_not() {
        let transport = transport_with(feed(vec![
            Ok(LogChunk::Stderr("warning\n".into())),
            Ok(LogChunk::Stdout("answer\n".into())),
        ]));
        assert_eq!(
            transport.recv_line().await.unwrap().as_deref(),
            Some("answer")
        );

        let failing = transport_with(feed(vec![Err(SandboxError::Exec("pipe closed".into()))]));
        let err = failing.recv_line().await.expect_err("expected an error");
        assert!(err.to_string().contains("transport read failed"), "{err}");
    }

    fn transport_with_writer(writer: BadWriter) -> SandboxTransport {
        SandboxTransport::new(
            AttachedExec {
                exec_id: "e".into(),
                stdin: Box::pin(writer),
                output: Box::pin(futures::stream::empty()),
            },
            None,
            1024,
            Duration::from_millis(50),
        )
    }

    #[tokio::test]
    async fn a_write_or_flush_failure_is_reported() {
        // `send_line` writes the payload, writes the newline, then flushes: each
        // of the three steps reports its own failure.
        let first = transport_with_writer(BadWriter::failing_on_write(0))
            .send_line("{}")
            .await
            .expect_err("expected an error");
        assert!(first.to_string().contains("write failed"), "{first}");

        let newline = transport_with_writer(BadWriter::failing_on_write(1))
            .send_line("{}")
            .await
            .expect_err("expected an error");
        assert!(newline.to_string().contains("write failed"), "{newline}");

        let flush = transport_with_writer(BadWriter::failing_on_flush())
            .send_line("{}")
            .await
            .expect_err("expected an error");
        assert!(flush.to_string().contains("flush failed"), "{flush}");

        transport_with_writer(BadWriter::healthy())
            .send_line("{}")
            .await
            .unwrap();

        // Closing the write half must not fail either.
        let mut writer = BadWriter::healthy();
        writer.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_failed_cleanup_is_logged_but_the_prepare_error_surfaces() {
        let temp = tempfile::tempdir().unwrap();
        let stub = Arc::new(StubSandbox {
            mkdir_exit: 1,
            destroy_fail: true,
            ..Default::default()
        });
        let cfg = sandbox_cfg(stub.clone(), temp.path());
        let err = crate::runtime::DshRuntime::connect(cfg, crate::runtime::no_bridge())
            .await
            .err()
            .expect("expected an error");
        assert!(err.to_string().contains("cannot prepare"), "{err}");
        assert_eq!(stub.recording().destroys, 1);
    }

    #[tokio::test]
    async fn a_workspace_exec_error_destroys_the_container() {
        let temp = tempfile::tempdir().unwrap();
        let stub = Arc::new(StubSandbox {
            exec_fail: true,
            ..Default::default()
        });
        let cfg = sandbox_cfg(stub.clone(), temp.path());
        let err = crate::runtime::DshRuntime::connect(cfg, crate::runtime::no_bridge())
            .await
            .err()
            .expect("expected an error");
        assert!(err.to_string().contains("workspace"), "{err}");
        assert_eq!(stub.recording().destroys, 1);
    }

    #[tokio::test]
    async fn a_container_that_is_already_gone_does_not_fail_close() {
        let (client, server) = tokio::io::duplex(64);
        let (client_reader, client_writer) = tokio::io::split(client);
        let _server = tokio::io::split(server);
        let stub = Arc::new(StubSandbox {
            destroy_fail: true,
            ..Default::default()
        });
        let transport = SandboxTransport::new(
            AttachedExec {
                exec_id: "e".into(),
                stdin: Box::pin(client_writer),
                output: byte_stream(client_reader),
            },
            Some(Teardown {
                sandbox: stub.clone(),
                handle: SandboxHandle { id: "sbx".into() },
            }),
            1024,
            Duration::from_millis(50),
        );
        // Close is idempotent by contract: a teardown that is already gone is
        // logged, not surfaced, and the teardown is still consumed.
        transport.close().await.unwrap();
        transport.close().await.unwrap();
        assert_eq!(stub.recording().destroys, 1);
    }

    #[tokio::test]
    async fn the_pool_reuses_one_session_config_without_extra_nesting() {
        let temp = tempfile::tempdir().unwrap();
        let stub = Arc::new(StubSandbox::with_answer());
        let cfg = sandbox_cfg(stub.clone(), temp.path());
        let pool = DshPool::new(cfg, 4, Duration::from_secs(60), crate::runtime::no_bridge());
        let runtime = pool.acquire("sess-1").await.unwrap();
        let _ = runtime;
        // The container path is stable: the session root is not re-appended.
        let record = stub.recording();
        assert!(record
            .execs
            .iter()
            .any(|cmd| cmd.iter().any(|part| part == "/aria/session/cwd")));
        assert!(record
            .execs
            .iter()
            .all(|cmd| !cmd.iter().any(|part| part.contains(".aria/dsh/.aria/dsh"))));
    }

    #[tokio::test]
    async fn attachments_are_uploaded_as_a_tar_into_the_session_cwd() {
        let temp = tempfile::tempdir().unwrap();
        let stub = Arc::new(StubSandbox::with_answer());
        let cfg = sandbox_cfg(stub.clone(), temp.path());
        let runtime = crate::runtime::DshRuntime::connect(cfg, crate::runtime::no_bridge())
            .await
            .unwrap();
        let files = vec![WorkspaceFile {
            name: "../test.md".into(),
            bytes: b"# note".to_vec(),
        }];
        let before = stub.snapshot().copies.len();
        runtime.stage_files(&files).await.unwrap();
        let after_upload = stub.snapshot().copies.len();
        assert_eq!(after_upload, before + 1);
        runtime.stage_files(&[]).await.unwrap();
        assert_eq!(stub.snapshot().copies.len(), after_upload);
        let record = stub.snapshot();
        let (target, tar) = record.copies.last().unwrap();
        assert_eq!(target, "/aria/session/cwd");
        let mut archive = tar::Archive::new(tar.as_slice());
        let mut entries = archive.entries().unwrap();
        let mut entry = entries.next().unwrap().unwrap();
        assert_eq!(entry.path().unwrap().to_string_lossy(), "test.md");
        assert_eq!(entry.header().uid().unwrap(), 10001);
        assert_eq!(entry.header().gid().unwrap(), 10001);
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut entry, &mut bytes).unwrap();
        assert_eq!(bytes, b"# note");
        drop(record);
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_failed_attachment_upload_is_a_config_error() {
        let temp = tempfile::tempdir().unwrap();
        let failing = Arc::new(StubSandbox {
            copy_fail: true,
            ..Default::default()
        });
        let cfg = sandbox_cfg(failing.clone(), temp.path());
        let sandbox = cfg.sandbox.clone().unwrap();
        let transport = SandboxTransport::new(
            AttachedExec {
                exec_id: "e".into(),
                stdin: Box::pin(tokio::io::sink()),
                output: line_stream(tokio::io::empty()),
            },
            Some(Teardown {
                sandbox: failing.clone(),
                handle: SandboxHandle { id: "sbx-1".into() },
            }),
            1024,
            Duration::from_millis(50),
        )
        .with_workspace(sandbox, "/aria/session/cwd");
        let err = transport
            .stage_files(&[WorkspaceFile {
                name: "test.md".into(),
                bytes: b"x".to_vec(),
            }])
            .await
            .unwrap_err();
        assert!(err.to_string().contains("dsh sandbox attachments"), "{err}");
    }

    #[tokio::test]
    async fn staging_without_a_workspace_or_after_close_fails_closed() {
        let temp = tempfile::tempdir().unwrap();
        let stub = Arc::new(StubSandbox::with_answer());
        let cfg = sandbox_cfg(stub.clone(), temp.path());
        let attached = || AttachedExec {
            exec_id: "e".into(),
            stdin: Box::pin(tokio::io::sink()),
            output: line_stream(tokio::io::empty()),
        };
        let no_workspace = SandboxTransport::new(
            attached(),
            Some(Teardown {
                sandbox: stub.clone(),
                handle: SandboxHandle { id: "sbx-1".into() },
            }),
            1024,
            Duration::from_millis(50),
        );
        let err = no_workspace
            .stage_files(&[WorkspaceFile {
                name: "test.md".into(),
                bytes: b"x".to_vec(),
            }])
            .await
            .unwrap_err();
        assert!(err.to_string().contains("no workspace"), "{err}");

        let closed = SandboxTransport::new(attached(), None, 1024, Duration::from_millis(50))
            .with_workspace(cfg.sandbox.clone().unwrap(), "/aria/session/cwd");
        let err = closed
            .stage_files(&[WorkspaceFile {
                name: "test.md".into(),
                bytes: b"x".to_vec(),
            }])
            .await
            .unwrap_err();
        assert!(err.to_string().contains("closed"), "{err}");
    }
}
