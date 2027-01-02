//! Build and runtime version reporting.
//!
//! The release workflow exports `ARIA_AGENT_VERSION` before compiling the
//! binary; `option_env!` embeds it at compile time. A local build falls back to
//! the crate version, so every binary has an honest version string.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

/// Version reported by the CLI, the A2A card and the admin version endpoint.
pub const AGENT_VERSION: &str = match option_env!("ARIA_AGENT_VERSION") {
    Some(v) if !v.is_empty() => v,
    _ => env!("CARGO_PKG_VERSION"),
};

const DSH_VERSION_TIMEOUT: Duration = Duration::from_secs(5);

/// Read the running harness version with `dsh --version`.
///
/// dsh refuses to start without an explicit `DSH_HOME`, so a private temporary
/// home is created and removed around the call. The child inherits no secrets:
/// only `PATH` and `DSH_HOME` are passed, matching the allow-list used by the
/// harness transport.
pub async fn dsh_version() -> Option<String> {
    let bin = std::env::var("DSH_BIN").unwrap_or_else(|_| "dsh".to_string());
    let path = std::env::var("PATH").ok();
    let home = temp_home();
    dsh_version_at(&bin, path.as_deref(), &home, DSH_VERSION_TIMEOUT).await
}

/// Run one `--version` probe against an explicit binary/home and clean the
/// temporary home on every outcome. The timeout bounds a hung child; dropping
/// the command kills it instead of leaking a harness process.
async fn dsh_version_at(
    bin: &str,
    path: Option<&str>,
    home: &Path,
    timeout: Duration,
) -> Option<String> {
    if std::fs::create_dir_all(home).is_err() {
        return None;
    }
    let mut cmd = tokio::process::Command::new(bin);
    cmd.arg("--version")
        .env_clear()
        .env("DSH_HOME", home)
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true);
    if let Some(path) = path {
        cmd.env("PATH", path);
    }
    let result = tokio::time::timeout(timeout, cmd.output()).await;
    let _ = std::fs::remove_dir_all(home);
    match result {
        Ok(Ok(out)) => parse_version_result(out.status.success(), &out.stdout, &out.stderr),
        _ => None,
    }
}

fn parse_version_result(success: bool, stdout: &[u8], stderr: &[u8]) -> Option<String> {
    if !success {
        return None;
    }
    let stdout = String::from_utf8_lossy(stdout);
    let stderr = String::from_utf8_lossy(stderr);
    parse_version(&stdout).or_else(|| parse_version(&stderr))
}

fn temp_home() -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!("aria-dsh-version-{}-{nanos}", std::process::id()))
}

/// First non-empty line, with a `dsh ` label and a leading `v` removed.
fn parse_version(text: &str) -> Option<String> {
    let line = text.lines().map(str::trim).find(|line| !line.is_empty())?;
    let line = line
        .strip_prefix("dsh ")
        .or_else(|| line.strip_prefix("DeepSeek Harness "))
        .unwrap_or(line)
        .trim();
    let version = line.strip_prefix('v').unwrap_or(line).trim();
    (!version.is_empty()).then(|| version.to_string())
}

#[cfg(test)]
mod tests {
    use super::{dsh_version_at, parse_version, parse_version_result, AGENT_VERSION};
    #[cfg(unix)]
    use std::path::Path;
    use std::time::Duration;

    #[test]
    fn parse_version_accepts_plain_and_labelled_output() {
        assert_eq!(parse_version("0.2.2-rc.2\n"), Some("0.2.2-rc.2".into()));
        assert_eq!(parse_version("dsh v0.3.0rc2"), Some("0.3.0rc2".into()));
        assert_eq!(
            parse_version("dsh 0.4.1-alpha.2"),
            Some("0.4.1-alpha.2".into())
        );
        assert_eq!(
            parse_version("DeepSeek Harness 1.2.3\n"),
            Some("1.2.3".into())
        );
        assert_eq!(
            parse_version("\n  dsh v1.2.0  \nsecond line\n"),
            Some("1.2.0".into())
        );
    }

    #[test]
    fn parse_version_rejects_empty_output() {
        assert_eq!(parse_version(""), None);
        assert_eq!(parse_version("  \n"), None);
        assert_eq!(parse_version("dsh v\n"), None);
    }

    #[test]
    fn parse_version_result_prefers_stdout_and_falls_back_to_stderr() {
        assert_eq!(
            parse_version_result(true, b"dsh 0.2.2-rc.2\n", b"dsh 9.9.9\n"),
            Some("0.2.2-rc.2".into())
        );
        assert_eq!(
            parse_version_result(true, b" \n", b"DeepSeek Harness v0.3.0\n"),
            Some("0.3.0".into())
        );
        assert_eq!(parse_version_result(true, b"", b""), None);
        assert_eq!(
            parse_version_result(false, b"dsh 0.2.2-rc.2\n", b"dsh 0.2.2-rc.2\n"),
            None
        );
    }

    #[test]
    fn agent_version_is_never_empty() {
        assert!(!AGENT_VERSION.is_empty());
    }

    #[tokio::test]
    async fn dsh_version_fails_when_the_binary_is_missing_and_removes_its_home() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let missing = tmp.path().join("no-such-dsh");
        let got = dsh_version_at(
            missing.to_str().unwrap(),
            None,
            &home,
            Duration::from_secs(1),
        )
        .await;
        assert_eq!(got, None);
        assert!(!home.exists(), "the temporary DSH_HOME must be cleaned up");
    }

    #[tokio::test]
    async fn dsh_version_fails_when_the_home_cannot_be_created() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home-is-a-file");
        std::fs::write(&home, b"not a directory").unwrap();
        let got = dsh_version_at("unused", None, &home, Duration::from_secs(1)).await;
        assert_eq!(got, None);
        assert!(home.is_file(), "an existing path must be left untouched");
    }

    #[cfg(unix)]
    static EXEC_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[cfg(unix)]
    fn script(dir: &Path, name: &str, body: &str) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).unwrap();
        path
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dsh_version_reads_the_npm_cli_version() {
        let _exec = EXEC_LOCK.lock().await;
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home-npm-cli");
        let bin = script(tmp.path(), "dsh-npm", r#"printf '0.4.1-alpha.2\n'"#);
        assert_eq!(
            dsh_version_at(bin.to_str().unwrap(), None, &home, Duration::from_secs(5)).await,
            Some("0.4.1-alpha.2".into()),
            "the npm CLI prints a bare version without a `dsh ` prefix"
        );
        assert!(!home.exists(), "the temporary DSH_HOME must be cleaned up");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dsh_version_passes_only_home_and_path_to_the_child() {
        // Hold the lock across write-then-spawn so a sibling fork cannot keep
        // the freshly written script open and make execve fail with ETXTBSY.
        let _exec = EXEC_LOCK.lock().await;
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let bin = script(
            tmp.path(),
            "dsh-env",
            r#"printf 'dsh %s|%s|%s\n' "$DSH_HOME" "$PATH" "${ARIA_DSH_VERSION_TEST_SECRET:-missing}""#,
        );
        std::env::set_var("ARIA_DSH_VERSION_TEST_SECRET", "must-not-leak");
        let got = dsh_version_at(
            bin.to_str().unwrap(),
            Some("/opt/test-bin"),
            &home,
            Duration::from_secs(5),
        )
        .await;
        std::env::remove_var("ARIA_DSH_VERSION_TEST_SECRET");
        assert_eq!(
            got,
            Some(format!("{}|/opt/test-bin|missing", home.display())),
            "the child sees the temporary DSH_HOME and PATH, never parent secrets"
        );
        assert!(!home.exists(), "the temporary DSH_HOME must be cleaned up");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dsh_version_falls_back_to_stderr_and_rejects_a_failed_exit() {
        let _exec = EXEC_LOCK.lock().await;
        let tmp = tempfile::tempdir().unwrap();

        let stderr_bin = script(
            tmp.path(),
            "dsh-stderr",
            r#"printf 'DeepSeek Harness 2.3.4\n' >&2"#,
        );
        let home = tmp.path().join("home-stderr");
        assert_eq!(
            dsh_version_at(
                stderr_bin.to_str().unwrap(),
                None,
                &home,
                Duration::from_secs(5)
            )
            .await,
            Some("2.3.4".into())
        );
        assert!(!home.exists());

        let failing_bin = script(tmp.path(), "dsh-fail", "printf 'dsh 9.9.9\\n'\nexit 7");
        let home = tmp.path().join("home-fail");
        assert_eq!(
            dsh_version_at(
                failing_bin.to_str().unwrap(),
                None,
                &home,
                Duration::from_secs(5)
            )
            .await,
            None,
            "a non-zero exit is never a version"
        );
        assert!(!home.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dsh_version_times_out_and_removes_its_home() {
        let _exec = EXEC_LOCK.lock().await;
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home-timeout");
        let bin = script(tmp.path(), "dsh-slow", "exec sleep 5");
        let started = std::time::Instant::now();
        let got = dsh_version_at(
            bin.to_str().unwrap(),
            None,
            &home,
            Duration::from_millis(50),
        )
        .await;
        assert_eq!(got, None);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the probe must return at the timeout, not wait for the child"
        );
        assert!(!home.exists());
    }
}
