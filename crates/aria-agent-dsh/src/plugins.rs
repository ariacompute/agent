//! External dsh plugin bundles deployed through a golden profile seed (ADR-0030).
//!
//! Upstream `dsh` manages external plugins inside a `dsh` profile:
//!
//! ```sh
//! dsh --profile sdk --dump-default-config
//! dsh plugin --profile sdk add file:/abs/path/to/bundle
//! ```
//!
//! `dsh plugin` forwards to `pnpm add` in `$DSH_HOME/profiles/sdk`, updating
//! `package.json`, `pnpm-lock.yaml` and `node_modules`. The resulting
//! `profiles/sdk` tree is self-contained: it can be copied into any session's
//! `DSH_HOME` on the host or uploaded as a tar into a sandbox volume.
//!
//! Preparing that tree **once** at boot (or at image build) and seeding every
//! session from it keeps package resolution/peer sharing with upstream `dsh`,
//! avoids running pnpm per session, and preserves per-session `DSH_HOME` and
//! `DSH_CA_CERT`-style isolation (AGENTS rules 7, 16, 18). Nothing here runs
//! inside a session container and no network access is required at turn time.

use agent_core::CoreError;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use crate::runtime::{DshConfig, SDK_PROFILE};

/// Where a pre-built seed lives relative to `DSH_HOME_ROOT` by default.
pub const DEFAULT_SEED_DIR: &str = "plugin-seed";
/// Profile subtree inside a `DSH_HOME` (and inside the seed tar).
pub const PROFILE_DIR: &str = "profiles/sdk";
/// Marker file proving a profile was initialized.
pub const PATCH_FILE: &str = "cordis.patch.yml";
/// Marker file in the seed directory recording the `DSH_PLUGINS` spec list that
/// built the published tree. A restart (or image-baked seed) with the same spec
/// list reuses the tree instead of re-running package resolution (v28 N28-3).
pub const SPECS_FILE: &str = "plugin-specs.txt";

/// Resolve the plugin seed directory from an optional explicit `DSH_PLUGIN_SEED`
/// value, returning the directory and whether the operator set it explicitly.
pub fn resolve_seed_dir(explicit: Option<&str>, dsh_root: &Path) -> (PathBuf, bool) {
    match explicit.map(str::trim).filter(|raw| !raw.is_empty()) {
        Some(raw) => (PathBuf::from(raw), true),
        None => (dsh_root.join(DEFAULT_SEED_DIR), false),
    }
}

/// Load a pre-baked seed that is already on disk (ADR-0030).
///
/// An explicitly configured `DSH_PLUGIN_SEED` that points at a missing
/// directory fails closed instead of silently booting without plugins; the
/// implicit default path stays silent so deployments without plugins are
/// unchanged (v28 N28-1).
pub fn load_existing_seed(
    seed_dir: &Path,
    explicit: bool,
) -> Result<Option<PluginSeed>, CoreError> {
    if seed_dir.is_dir() {
        return PluginSeed::load(seed_dir).map(Some);
    }
    if explicit {
        return Err(CoreError::Config(format!(
            "DSH_PLUGIN_SEED `{}` does not exist or is not a directory \
             (unset it or point it at a prepared seed)",
            seed_dir.display()
        )));
    }
    Ok(None)
}

/// Map filesystem/tar operation errors to a configuration error through one
/// shared helper (the same idiom as `agent_core::model_err`), so unreachable
/// OS-failure branches do not add uncovered closure lines.
fn config_err(e: impl std::fmt::Display) -> CoreError {
    CoreError::Config(e.to_string())
}

/// One external plugin spec accepted by `dsh plugin --profile sdk add <spec>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginSpec {
    /// An absolute local bundle path (`file:/abs/path`).
    File(PathBuf),
    /// A registry package spec (`@scope/name@version`, `name@version`).
    Registry(String),
}

impl PluginSpec {
    /// Parse one comma-separated entry, failing closed on malformed input.
    pub fn parse(raw: &str) -> Result<Self, CoreError> {
        let value = raw.trim();
        if value.is_empty() {
            return Err(CoreError::Config("empty dsh plugin spec".into()));
        }
        if let Some(path) = value.strip_prefix("file:") {
            let path = PathBuf::from(path);
            if !path.is_absolute() || path.components().any(|c| c.as_os_str() == "..") {
                return Err(CoreError::Config(format!(
                    "DSH_PLUGINS `file:` bundle must be an absolute path without `..`: `{value}`"
                )));
            }
            if !path.is_dir() && !path.is_file() {
                return Err(CoreError::Config(format!(
                    "DSH_PLUGINS `file:` bundle does not exist: `{}`",
                    path.display()
                )));
            }
            return Ok(Self::File(path));
        }
        if value.starts_with('-')
            || value.starts_with('/')
            || value.starts_with('.')
            || value.contains("..")
            || value.chars().any(|c| {
                c.is_whitespace()
                    || matches!(
                        c,
                        ';' | '&' | '|' | '$' | '`' | '<' | '>' | '\'' | '"' | '\\' | '*' | '?'
                    )
            })
        {
            return Err(CoreError::Config(format!(
                "invalid DSH_PLUGINS registry spec `{value}`"
            )));
        }
        Ok(Self::Registry(value.to_string()))
    }

    /// Parse `DSH_PLUGINS` (comma-separated, blank entries ignored).
    pub fn parse_list(raw: Option<&str>) -> Result<Vec<Self>, CoreError> {
        raw.unwrap_or_default()
            .split(',')
            .filter(|entry| !entry.trim().is_empty())
            .map(Self::parse)
            .collect()
    }

    /// The argument forwarded to `dsh plugin --profile sdk add`.
    pub fn as_add_arg(&self) -> String {
        match self {
            Self::File(path) => format!("file:{}", path.display()),
            Self::Registry(spec) => spec.clone(),
        }
    }
}

/// A prepared golden profile tree shared by all sessions of a deployment.
#[derive(Clone)]
pub struct PluginSeed {
    /// Deployment-owned directory containing `profiles/sdk`.
    pub dir: PathBuf,
    /// Tar of `profiles/sdk` (entries prefixed with `profiles/sdk/`) for
    /// `Sandbox::copy_in` into a session's `DSH_HOME`.
    pub tar: Arc<Vec<u8>>,
}

impl fmt::Debug for PluginSeed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PluginSeed")
            .field("dir", &self.dir)
            .field("tar_bytes", &self.tar.len())
            .finish()
    }
}

impl PluginSeed {
    /// Load an already baked seed directory and build its session tar.
    pub fn load(dir: &Path) -> Result<Self, CoreError> {
        let profile = dir.join(PROFILE_DIR);
        if !profile.join("package.json").is_file() || !profile.join(PATCH_FILE).is_file() {
            return Err(CoreError::Config(format!(
                "dsh plugin seed `{}` is incomplete (expected {}/package.json and {})",
                dir.display(),
                PROFILE_DIR,
                PATCH_FILE
            )));
        }
        let mut builder = tar::Builder::new(Vec::new());
        builder
            .append_dir_all(PROFILE_DIR, &profile)
            .map_err(config_err)?;
        let bytes = builder.into_inner().map_err(config_err)?;
        Ok(Self {
            dir: dir.to_path_buf(),
            tar: Arc::new(bytes),
        })
    }
}

/// Staging directory used while preparing a new seed.
pub fn staging_dir(seed_dir: &Path) -> PathBuf {
    seed_dir.join(format!(".staging-{}", std::process::id()))
}

/// Allow-listed environment for the seed-preparation subprocesses.
///
/// `pnpm` is resolved from `PATH` (or from `DSH_PRIMARY_RUNTIME`, which the
/// packaged `dsh` launcher selects itself). An explicit absolute
/// `DSH_PLUGIN_PNPM_COMMAND` prepends its parent directory to `PATH`, so an
/// offline pnpm binary can be used without patching upstream's profile config.
pub fn seed_env_from_process(
    seed_dir: &Path,
    pnpm_command: Option<&str>,
) -> Result<Vec<(String, String)>, CoreError> {
    seed_env_from_lookup(seed_dir, pnpm_command, |key| std::env::var(key).ok())
}

fn seed_env_from_lookup<F>(
    seed_dir: &Path,
    pnpm_command: Option<&str>,
    lookup: F,
) -> Result<Vec<(String, String)>, CoreError>
where
    F: Fn(&str) -> Option<String>,
{
    let mut path = lookup("PATH").unwrap_or_default();
    if let Some(command) = pnpm_command.filter(|c| !c.trim().is_empty()) {
        let command = Path::new(command);
        if !command.is_absolute() || !command.is_file() {
            return Err(CoreError::Config(format!(
                "DSH_PLUGIN_PNPM_COMMAND must be an absolute path to an executable: `{}`",
                command.display()
            )));
        }
        let parent = command
            .parent()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        path = format!("{parent}:{path}");
    }
    let mut env = vec![
        (
            "DSH_HOME".to_string(),
            staging_dir(seed_dir).to_string_lossy().to_string(),
        ),
        ("PATH".to_string(), path),
    ];
    for key in [
        "HOME",
        "DSH_PRIMARY_RUNTIME",
        "NODE_EXTRA_CA_CERTS",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "NO_PROXY",
    ] {
        if let Some(value) = lookup(key) {
            env.push((key.to_string(), value));
        }
    }
    // The deployment's single trust knob (`DSH_CA_CERT`, AGENTS rule 20) also
    // covers a private npm registry used by `dsh plugin add`.
    if let Some(ca) = lookup("DSH_CA_CERT") {
        if !ca.trim().is_empty() && !env.iter().any(|(k, _)| k == "NODE_EXTRA_CA_CERTS") {
            env.push(("NODE_EXTRA_CA_CERTS".to_string(), ca));
        }
    }
    Ok(env)
}

/// Captured outcome of one seed-preparation command.
#[derive(Debug, Clone)]
pub struct CommandOutcome {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Injectable command executor so seed preparation is testable offline.
pub trait SeedRunner: Send + Sync {
    fn run(
        &self,
        program: &str,
        args: &[String],
        env: &[(String, String)],
        cwd: &Path,
    ) -> std::io::Result<CommandOutcome>;
}

/// Production executor: `env_clear()` + explicit allow-list, argv arrays only.
pub struct ProcessSeedRunner;

impl SeedRunner for ProcessSeedRunner {
    fn run(
        &self,
        program: &str,
        args: &[String],
        env: &[(String, String)],
        cwd: &Path,
    ) -> std::io::Result<CommandOutcome> {
        let output = Command::new(program)
            .args(args)
            .current_dir(cwd)
            .env_clear()
            .envs(env.iter().cloned())
            .output()?;
        Ok(CommandOutcome {
            success: output.status.success(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}

fn run_seed_step<R: SeedRunner>(
    runner: &R,
    bin: &str,
    args: &[String],
    env: &[(String, String)],
    cwd: &Path,
    step: &str,
) -> Result<(), CoreError> {
    let outcome = runner
        .run(bin, args, env, cwd)
        .map_err(|e| CoreError::Config(format!("cannot run dsh {step}: {e}")))?;
    if !outcome.success {
        let detail = outcome.stderr.trim();
        return Err(CoreError::Config(format!(
            "dsh {step} failed: {}{}",
            if detail.is_empty() {
                "no stderr"
            } else {
                detail
            },
            if detail.is_empty() {
                String::new()
            } else {
                format!(" (stdout: {})", outcome.stdout.trim())
            }
        )));
    }
    Ok(())
}

/// Prepare a golden seed from `specs` and publish it to `seed_dir`.
///
/// An already published, complete seed built from the same spec list is reused
/// as-is (no `dsh`/pnpm invocation); a changed spec list rebuilds it. Any
/// failure removes the staging directory and restores an existing published
/// seed; a deployment that configured plugins never starts with silently
/// missing ones.
pub fn prepare_seed<R: SeedRunner>(
    specs: &[PluginSpec],
    seed_dir: &Path,
    bin: &str,
    env: &[(String, String)],
    runner: &R,
) -> Result<PluginSeed, CoreError> {
    let args: Vec<String> = specs.iter().map(PluginSpec::as_add_arg).collect();
    if published_specs(seed_dir).as_deref() == Some(args.as_slice()) {
        if let Ok(seed) = PluginSeed::load(seed_dir) {
            return Ok(seed);
        }
    }
    let staging = staging_dir(seed_dir);
    std::fs::create_dir_all(seed_dir).map_err(config_err)?;
    if staging.exists() {
        std::fs::remove_dir_all(&staging).map_err(config_err)?;
    }
    std::fs::create_dir_all(&staging).map_err(config_err)?;
    let result = build_seed(specs, bin, env, runner, &staging);
    match result {
        Ok(()) => {
            let published = publish_profiles(seed_dir, &staging)
                .and_then(|()| write_specs_file(seed_dir, &args))
                .and_then(|()| PluginSeed::load(seed_dir));
            let _ = std::fs::remove_dir_all(&staging);
            published
        }
        Err(e) => {
            let _ = std::fs::remove_dir_all(&staging);
            Err(e)
        }
    }
}

/// The spec list recorded alongside a published seed, if it is readable.
fn published_specs(seed_dir: &Path) -> Option<Vec<String>> {
    let raw = std::fs::read_to_string(seed_dir.join(SPECS_FILE)).ok()?;
    serde_json::from_str::<Vec<String>>(&raw).ok()
}

/// Record the spec list that built the published seed (v28 N28-3).
fn write_specs_file(seed_dir: &Path, args: &[String]) -> Result<(), CoreError> {
    let json = serde_json::to_string(args).map_err(config_err)?;
    std::fs::write(seed_dir.join(SPECS_FILE), json).map_err(config_err)
}

/// Replace `<seed_dir>/profiles` with the staging tree, moving any published
/// tree aside first and restoring it if the swap fails. Linux `rename()` cannot
/// overwrite a non-empty directory, so this is a two-step swap rather than a
/// single atomic rename (v28 N28-2).
fn publish_profiles(seed_dir: &Path, staging: &Path) -> Result<(), CoreError> {
    let target = seed_dir.join("profiles");
    let trash = seed_dir.join(format!(".trash-{}", std::process::id()));
    if trash.exists() {
        std::fs::remove_dir_all(&trash).map_err(config_err)?;
    }
    let had_previous = target.exists();
    if had_previous {
        std::fs::rename(&target, &trash).map_err(config_err)?;
    }
    if let Err(e) = std::fs::rename(staging.join("profiles"), &target) {
        if had_previous {
            let _ = std::fs::rename(&trash, &target);
        }
        return Err(config_err(e));
    }
    if had_previous {
        let _ = std::fs::remove_dir_all(&trash);
    }
    Ok(())
}

fn build_seed<R: SeedRunner>(
    specs: &[PluginSpec],
    bin: &str,
    env: &[(String, String)],
    runner: &R,
    staging: &Path,
) -> Result<(), CoreError> {
    let dump = [
        "--profile".to_string(),
        SDK_PROFILE.to_string(),
        "--dump-default-config".to_string(),
    ];
    run_seed_step(runner, bin, &dump, env, staging, "profile initialization")?;
    for spec in specs {
        let args = [
            "plugin".to_string(),
            "--profile".to_string(),
            SDK_PROFILE.to_string(),
            "add".to_string(),
            spec.as_add_arg(),
        ];
        run_seed_step(runner, bin, &args, env, staging, "plugin add")?;
    }
    if !staging.join(PROFILE_DIR).join(PATCH_FILE).is_file() {
        return Err(CoreError::Config(format!(
            "dsh profile initialization did not create {PROFILE_DIR}/{PATCH_FILE}"
        )));
    }
    Ok(())
}

/// Seed a host-mode session's `DSH_HOME` from the deployment's golden profile.
///
/// Idempotent: a resumed session keeps its own profile (and any runtime changes
/// it made), while a fresh session receives the exact pre-installed plugin tree.
pub fn seed_host_home(cfg: &DshConfig) -> Result<(), CoreError> {
    let Some(seed) = &cfg.plugin_seed else {
        return Ok(());
    };
    if cfg.home.join(PROFILE_DIR).join(PATCH_FILE).is_file() {
        return Ok(());
    }
    let mut archive = tar::Archive::new(seed.tar.as_slice());
    archive.unpack(&cfg.home).map_err(config_err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn temp_dir(label: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("aria-dsh-plugins-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir is creatable");
        dir
    }

    fn write_seed(dir: &Path, extra: &str) {
        let profile = dir.join(PROFILE_DIR);
        std::fs::create_dir_all(&profile).expect("profile dir is creatable");
        std::fs::write(profile.join("package.json"), r#"{"dependencies":{}}"#)
            .expect("package.json");
        std::fs::write(profile.join(PATCH_FILE), "[]\n").expect("patch");
        std::fs::write(profile.join("plugin.txt"), extra).expect("extra");
    }

    type RecordedCall = (String, Vec<String>, Vec<(String, String)>, PathBuf);

    struct RecordingRunner {
        calls: Mutex<Vec<RecordedCall>>,
        fail_on: Option<&'static str>,
        create_profile: bool,
    }

    impl RecordingRunner {
        fn new(fail_on: Option<&'static str>, create_profile: bool) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                fail_on,
                create_profile,
            }
        }

        fn calls(&self) -> Vec<RecordedCall> {
            self.calls.lock().expect("calls lock").clone()
        }
    }

    impl SeedRunner for RecordingRunner {
        fn run(
            &self,
            program: &str,
            args: &[String],
            env: &[(String, String)],
            cwd: &Path,
        ) -> std::io::Result<CommandOutcome> {
            self.calls.lock().expect("calls lock").push((
                program.to_string(),
                args.to_vec(),
                env.to_vec(),
                cwd.to_path_buf(),
            ));
            let step = args
                .iter()
                .find(|a| a.as_str() == "--dump-default-config" || a.as_str() == "add")
                .map(String::as_str)
                .unwrap_or_default();
            if self.fail_on == Some(step) {
                return Ok(CommandOutcome {
                    success: false,
                    stdout: "out detail".into(),
                    stderr: "err detail".into(),
                });
            }
            if self.fail_on == Some("empty-error") {
                return Ok(CommandOutcome {
                    success: false,
                    stdout: String::new(),
                    stderr: String::new(),
                });
            }
            if self.fail_on == Some("io-error") {
                return Err(std::io::Error::other("spawn failed"));
            }
            if args.iter().any(|a| a == "--dump-default-config") && self.create_profile {
                write_seed(cwd, "seeded");
            }
            Ok(CommandOutcome {
                success: true,
                stdout: String::new(),
                stderr: String::new(),
            })
        }
    }

    #[test]
    fn parse_accepts_absolute_file_bundles_and_registry_specs() {
        let dir = temp_dir("parse");
        let bundle = dir.join("bundle");
        std::fs::create_dir_all(&bundle).expect("bundle dir");
        let file = PluginSpec::parse(&format!("  file:{}  ", bundle.display())).expect("file spec");
        assert_eq!(file, PluginSpec::File(bundle.clone()));
        assert_eq!(file.as_add_arg(), format!("file:{}", bundle.display()));
        let registry = PluginSpec::parse("@scope/my-plugin@1.2.3").expect("registry spec");
        assert_eq!(registry.as_add_arg(), "@scope/my-plugin@1.2.3");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_rejects_unsafe_specs() {
        assert!(PluginSpec::parse("").is_err());
        assert!(PluginSpec::parse("file:relative/bundle").is_err());
        assert!(PluginSpec::parse("file:/tmp/../etc").is_err());
        assert!(PluginSpec::parse("file:/definitely/missing/bundle").is_err());
        assert!(PluginSpec::parse("--registry=http://evil").is_err());
        assert!(PluginSpec::parse("/etc/passwd").is_err());
        assert!(PluginSpec::parse("./local").is_err());
        assert!(PluginSpec::parse("../local").is_err());
        assert!(PluginSpec::parse("pkg; rm -rf /").is_err());
        assert!(PluginSpec::parse("pkg name").is_err());
        assert_eq!(
            PluginSpec::parse_list(Some(" , @scope/a@1 , , b@2 ")).expect("list"),
            vec![
                PluginSpec::Registry("@scope/a@1".into()),
                PluginSpec::Registry("b@2".into()),
            ]
        );
        assert!(PluginSpec::parse_list(None).expect("none").is_empty());
    }

    #[test]
    fn seed_env_is_allow_listed_and_can_prepend_pnpm() {
        let dir = temp_dir("env");
        let pnpm = dir.join("pnpm");
        std::fs::write(&pnpm, "#!/bin/sh\n").expect("pnpm stub");
        let env = seed_env_from_process(&dir, Some(pnpm.to_str().expect("utf8"))).expect("env");
        let dsh_home = env.iter().find(|(k, _)| k == "DSH_HOME").expect("DSH_HOME");
        assert_eq!(dsh_home.1, staging_dir(&dir).to_string_lossy());
        let path = env.iter().find(|(k, _)| k == "PATH").expect("PATH");
        assert!(path.1.starts_with(&format!("{}:", dir.display())));
        let plain = seed_env_from_process(&dir, None).expect("plain env");
        assert!(plain.iter().any(|(k, _)| k == "DSH_HOME"));
        assert!(seed_env_from_process(&dir, Some("pnpm")).is_err());
        assert!(
            seed_env_from_process(&dir, Some(dir.join("missing").to_str().expect("utf8"))).is_err()
        );
        // The allow-list assertion must not depend on the runner's environment
        // (CI has no proxy or CA variables), so inject a complete env view.
        let env = seed_env_from_lookup(&dir, None, |key| match key {
            "PATH" => Some("/usr/bin".into()),
            "HOME" => Some("/home/tester".into()),
            "DSH_PRIMARY_RUNTIME" => Some("/opt/dsh".into()),
            "NODE_EXTRA_CA_CERTS" => Some("/etc/aria/ca.pem".into()),
            "HTTP_PROXY" => Some("http://proxy:8080".into()),
            "HTTPS_PROXY" => Some("http://proxy:8443".into()),
            "NO_PROXY" => Some("localhost".into()),
            _ => None,
        })
        .expect("env");
        assert!(env.iter().all(|(k, _)| k.starts_with("DSH_")
            || k == "PATH"
            || k == "HOME"
            || k == "NODE_EXTRA_CA_CERTS"
            || k.ends_with("PROXY")));
        assert_eq!(env.len(), 8);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prepare_seed_runs_commands_in_order_and_publishes_tar() {
        let dir = temp_dir("prepare");
        let seed_dir = dir.join("seed");
        let runner = RecordingRunner::new(None, true);
        let specs = vec![
            PluginSpec::Registry("@scope/a@1".into()),
            PluginSpec::Registry("b@2".into()),
        ];
        let env = vec![("DSH_HOME".into(), "staging".into())];
        let seed = prepare_seed(&specs, &seed_dir, "dsh", &env, &runner).expect("seed");
        let calls = runner.calls();
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0].0, "dsh");
        assert_eq!(calls[0].1, ["--profile", "sdk", "--dump-default-config"]);
        assert_eq!(
            calls[1].1,
            ["plugin", "--profile", "sdk", "add", "@scope/a@1"]
        );
        assert_eq!(calls[2].1, ["plugin", "--profile", "sdk", "add", "b@2"]);
        assert_eq!(calls[0].2, env);
        assert_eq!(calls[0].3, staging_dir(&seed_dir));
        assert!(!staging_dir(&seed_dir).exists());
        assert!(seed_dir.join(PROFILE_DIR).join(PATCH_FILE).is_file());
        assert!(seed.tar.contains(&b'a'));
        let mut archive = tar::Archive::new(seed.tar.as_slice());
        let entries: Vec<String> = archive
            .entries()
            .expect("entries")
            .map(|e| {
                e.expect("entry")
                    .path()
                    .expect("path")
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert!(entries.iter().any(|p| p == "profiles/sdk/cordis.patch.yml"));
        assert!(entries.iter().any(|p| p == "profiles/sdk/plugin.txt"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prepare_seed_fails_closed_and_cleans_staging() {
        let dir = temp_dir("fail");
        let seed_dir = dir.join("seed");
        write_seed(&seed_dir, "previous");
        for (fail_on, needle) in [
            ("--dump-default-config", "dsh profile initialization failed"),
            ("add", "dsh plugin add failed"),
            ("empty-error", "no stderr"),
            ("io-error", "cannot run dsh"),
        ] {
            let runner = RecordingRunner::new(Some(fail_on), fail_on != "add");
            let err = prepare_seed(
                &[PluginSpec::Registry("pkg@1".into())],
                &seed_dir,
                "dsh",
                &[],
                &runner,
            )
            .expect_err("must fail");
            assert!(err.to_string().contains(needle), "{err}");
            assert!(!staging_dir(&seed_dir).exists());
            assert_eq!(
                std::fs::read_to_string(seed_dir.join(PROFILE_DIR).join("plugin.txt"))
                    .expect("kept"),
                "previous"
            );
        }
        let runner = RecordingRunner::new(None, false);
        let err = prepare_seed(&[], &seed_dir, "dsh", &[], &runner).expect_err("no profile");
        assert!(err.to_string().contains("did not create"));
        assert!(!staging_dir(&seed_dir).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prepare_seed_replaces_stale_staging_and_an_existing_profile() {
        let dir = temp_dir("replace");
        let seed_dir = dir.join("seed");
        write_seed(&seed_dir, "previous");
        let staging = staging_dir(&seed_dir);
        std::fs::create_dir_all(&staging).expect("stale staging");
        std::fs::write(staging.join("stale.txt"), "stale").expect("stale file");
        let runner = RecordingRunner::new(None, true);
        let seed = prepare_seed(&[], &seed_dir, "dsh", &[], &runner).expect("new seed");
        assert!(String::from_utf8_lossy(&seed.tar).contains("seeded"));
        assert!(!staging.exists());
        assert!(!seed_dir.join(PROFILE_DIR).join("stale.txt").exists());
        assert_eq!(
            std::fs::read_to_string(seed_dir.join(PROFILE_DIR).join("plugin.txt")).expect("new"),
            "seeded"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_seed_validates_profile() {
        let dir = temp_dir("load");
        let seed = PluginSeed::load(&dir).expect_err("empty dir");
        assert!(seed.to_string().contains("incomplete"));
        write_seed(&dir, "ok");
        let seed = PluginSeed::load(&dir).expect("valid seed");
        assert_eq!(seed.dir, dir);
        assert!(!seed.tar.is_empty());
        assert!(format!("{seed:?}").contains("tar_bytes"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn seed_host_home_seeds_once_and_is_idempotent() {
        let dir = temp_dir("host");
        let seed_dir = dir.join("seed");
        let home = dir.join("home");
        write_seed(&seed_dir, "plugin-v1");
        let seed = PluginSeed::load(&seed_dir).expect("seed");
        let mut cfg = DshConfig::for_session(&dir, "s1", "m").with_plugin_seed(seed);
        cfg.validate().expect("config valid");
        cfg.home = home.clone();
        seed_host_home(&cfg).expect("first seed");
        assert_eq!(
            std::fs::read_to_string(home.join(PROFILE_DIR).join("plugin.txt")).expect("seeded"),
            "plugin-v1"
        );
        // A second call leaves session-owned profile state alone.
        std::fs::write(home.join(PROFILE_DIR).join("plugin.txt"), "session-edit").expect("edit");
        seed_host_home(&cfg).expect("second seed");
        assert_eq!(
            std::fs::read_to_string(home.join(PROFILE_DIR).join("plugin.txt")).expect("kept"),
            "session-edit"
        );
        cfg.plugin_seed = None;
        seed_host_home(&cfg).expect("no seed");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_corrupt_plugin_seed_tar_fails_the_host_session() {
        let dir = temp_dir("corrupt");
        let mut cfg = DshConfig::for_session(&dir, "s1", "m");
        cfg.home = dir.join("home");
        cfg.plugin_seed = Some(PluginSeed {
            dir: dir.join("seed"),
            tar: Arc::new(b"not a tar archive".to_vec()),
        });
        let err = seed_host_home(&cfg).expect_err("corrupt tar");
        assert!(err.to_string().contains("archive"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn seed_env_maps_the_deployment_ca_only_once() {
        let dir = temp_dir("ca");
        let env = seed_env_from_lookup(&dir, None, |key| match key {
            "PATH" => Some("/usr/bin".into()),
            "DSH_CA_CERT" => Some("/etc/aria/ca.pem".into()),
            _ => None,
        })
        .expect("env");
        assert!(env.contains(&("NODE_EXTRA_CA_CERTS".into(), "/etc/aria/ca.pem".into())));
        let env = seed_env_from_lookup(&dir, None, |key| match key {
            "DSH_CA_CERT" => Some("/etc/aria/ca.pem".into()),
            "NODE_EXTRA_CA_CERTS" => Some("/etc/aria/explicit.pem".into()),
            _ => None,
        })
        .expect("env");
        assert!(env.contains(&(
            "NODE_EXTRA_CA_CERTS".into(),
            "/etc/aria/explicit.pem".into()
        )));
        assert_eq!(
            env.iter()
                .filter(|(key, _)| key == "NODE_EXTRA_CA_CERTS")
                .count(),
            1
        );
        let env = seed_env_from_lookup(&dir, None, |key| (key == "DSH_CA_CERT").then(String::new))
            .expect("env");
        assert!(!env.iter().any(|(key, _)| key == "NODE_EXTRA_CA_CERTS"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_seed_dir_uses_an_explicit_value_only_when_non_blank() {
        let root = Path::new("/app/.aria/dsh");
        assert_eq!(
            resolve_seed_dir(Some("  /srv/seed  "), root),
            (PathBuf::from("/srv/seed"), true)
        );
        for blank in [None, Some(""), Some("   ")] {
            assert_eq!(
                resolve_seed_dir(blank, root),
                (root.join(DEFAULT_SEED_DIR), false)
            );
        }
    }

    #[test]
    fn load_existing_seed_fails_closed_for_an_explicit_missing_dir() {
        let dir = temp_dir("existing");
        let missing = dir.join("missing");
        let err = load_existing_seed(&missing, true).expect_err("explicit missing");
        assert!(err.to_string().contains("DSH_PLUGIN_SEED"), "{err}");
        assert!(load_existing_seed(&missing, false)
            .expect("default")
            .is_none());
        write_seed(&missing, "ok");
        let loaded = load_existing_seed(&missing, true)
            .expect("explicit existing")
            .expect("some seed");
        assert_eq!(loaded.dir, missing);
        let incomplete = dir.join("incomplete");
        std::fs::create_dir_all(&incomplete).expect("incomplete dir");
        let err = load_existing_seed(&incomplete, true).expect_err("incomplete");
        assert!(err.to_string().contains("incomplete"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prepare_seed_reuses_a_published_seed_for_the_same_specs() {
        let dir = temp_dir("reuse");
        let seed_dir = dir.join("seed");
        let specs = vec![
            PluginSpec::Registry("@scope/a@1".into()),
            PluginSpec::Registry("b@2".into()),
        ];
        let first = RecordingRunner::new(None, true);
        prepare_seed(&specs, &seed_dir, "dsh", &[], &first).expect("first seed");
        assert_eq!(first.calls().len(), 3);
        let marker = std::fs::read_to_string(seed_dir.join(SPECS_FILE)).expect("specs marker");
        assert_eq!(marker, r#"["@scope/a@1","b@2"]"#);
        let second = RecordingRunner::new(None, true);
        let reused = prepare_seed(&specs, &seed_dir, "dsh", &[], &second).expect("reused seed");
        assert!(second.calls().is_empty());
        assert!(String::from_utf8_lossy(&reused.tar).contains("seeded"));
        let changed = vec![PluginSpec::Registry("b@2".into())];
        let third = RecordingRunner::new(None, true);
        prepare_seed(&changed, &seed_dir, "dsh", &[], &third).expect("changed specs");
        assert_eq!(third.calls().len(), 2);
        // A marker that matches but no longer has a loadable profile rebuilds.
        std::fs::remove_dir_all(seed_dir.join("profiles")).expect("remove profile");
        let fourth = RecordingRunner::new(None, true);
        prepare_seed(&changed, &seed_dir, "dsh", &[], &fourth).expect("rebuilt seed");
        assert_eq!(fourth.calls().len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unreadable_specs_marker_triggers_a_rebuild() {
        let dir = temp_dir("bad-marker");
        let seed_dir = dir.join("seed");
        write_seed(&seed_dir, "previous");
        std::fs::write(seed_dir.join(SPECS_FILE), "not json").expect("bad marker");
        let runner = RecordingRunner::new(None, true);
        prepare_seed(
            &[PluginSpec::Registry("pkg@1".into())],
            &seed_dir,
            "dsh",
            &[],
            &runner,
        )
        .expect("rebuilt");
        assert_eq!(runner.calls().len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn publish_profiles_cleans_stale_trash_and_restores_on_failure() {
        let dir = temp_dir("publish");
        let seed_dir = dir.join("seed");
        write_seed(&seed_dir, "previous");
        let staging = staging_dir(&seed_dir);
        std::fs::create_dir_all(&staging).expect("staging without profiles");
        let err = publish_profiles(&seed_dir, &staging).expect_err("missing staging profiles");
        assert!(!err.to_string().is_empty());
        assert_eq!(
            std::fs::read_to_string(seed_dir.join(PROFILE_DIR).join("plugin.txt"))
                .expect("previous kept"),
            "previous"
        );
        let trash = seed_dir.join(format!(".trash-{}", std::process::id()));
        std::fs::create_dir_all(&trash).expect("stale trash");
        std::fs::write(trash.join("stale.txt"), "stale").expect("stale file");
        std::fs::create_dir_all(staging.join("profiles/sdk")).expect("staging profiles");
        std::fs::write(staging.join("profiles/sdk/plugin.txt"), "new").expect("new plugin");
        publish_profiles(&seed_dir, &staging).expect("published");
        assert!(!trash.exists());
        assert_eq!(
            std::fs::read_to_string(seed_dir.join(PROFILE_DIR).join("plugin.txt"))
                .expect("new plugin"),
            "new"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_process_runner_captures_stdout_stderr_and_exit_status() {
        let runner = ProcessSeedRunner;
        let dir = temp_dir("process");
        #[cfg(unix)]
        let env = vec![("DSH_HOME".to_string(), dir.to_string_lossy().into_owned())];
        #[cfg(windows)]
        let env = vec![
            ("DSH_HOME".to_string(), dir.to_string_lossy().into_owned()),
            (
                "SystemRoot".to_string(),
                std::env::var("SystemRoot").unwrap_or_default(),
            ),
        ];
        #[cfg(windows)]
        let shell = std::env::var("SystemRoot")
            .map(|root| format!("{root}\\System32\\cmd.exe"))
            .unwrap_or_else(|_| "cmd.exe".to_string());
        #[cfg(unix)]
        let (program, args, fail_program, fail_args) = (
            "/bin/sh",
            vec!["-c".into(), "printf out; printf err >&2".into()],
            "/bin/sh",
            vec!["-c".into(), "exit 1".into()],
        );
        #[cfg(windows)]
        let (program, args, fail_program, fail_args) = (
            shell.as_str(),
            vec!["/C".into(), "echo out& echo err 1>&2".into()],
            shell.as_str(),
            vec!["/C".into(), "exit /b 1".into()],
        );
        let ok = runner.run(program, &args, &env, &dir).expect("spawn");
        assert!(ok.success);
        assert_eq!(ok.stdout.trim(), "out");
        assert_eq!(ok.stderr.trim(), "err");
        let failed = runner
            .run(fail_program, &fail_args, &env, &dir)
            .expect("spawn");
        assert!(!failed.success);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
