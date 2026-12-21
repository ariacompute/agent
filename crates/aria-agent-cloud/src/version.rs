//! Build and runtime version reporting.
//!
//! The release workflow exports `ARIA_AGENT_VERSION` before compiling the
//! binary; `option_env!` embeds it at compile time. A local build falls back to
//! the crate version, so every binary has an honest version string.

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

/// Version reported by the CLI, the A2A card and the admin version endpoint.
pub const AGENT_VERSION: &str = match option_env!("ARIA_AGENT_VERSION") {
    Some(v) if !v.is_empty() => v,
    _ => env!("CARGO_PKG_VERSION"),
};

/// Read the running harness version with `dsh --version`.
///
/// dsh refuses to start without an explicit `DSH_HOME`, so a private temporary
/// home is created and removed around the call. The child inherits no secrets:
/// only `PATH` and `DSH_HOME` are passed, matching the allow-list used by the
/// harness transport.
pub async fn dsh_version() -> Option<String> {
    let bin = std::env::var("DSH_BIN").unwrap_or_else(|_| "dsh".to_string());
    let home = temp_home();
    if std::fs::create_dir_all(&home).is_err() {
        return None;
    }
    let mut cmd = tokio::process::Command::new(&bin);
    cmd.arg("--version")
        .env_clear()
        .env("DSH_HOME", &home)
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .stdout(Stdio::piped());
    if let Ok(path) = std::env::var("PATH") {
        cmd.env("PATH", path);
    }
    let out = match tokio::time::timeout(Duration::from_secs(5), cmd.output()).await {
        Ok(Ok(out)) => out,
        _ => {
            let _ = std::fs::remove_dir_all(&home);
            return None;
        }
    };
    let _ = std::fs::remove_dir_all(&home);
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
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
    use super::parse_version;

    #[test]
    fn parse_version_accepts_plain_and_labelled_output() {
        assert_eq!(parse_version("0.2.2-rc.2\n"), Some("0.2.2-rc.2".into()));
        assert_eq!(parse_version("dsh v0.3.0rc2"), Some("0.3.0rc2".into()));
        assert_eq!(
            parse_version("DeepSeek Harness 1.2.3\n"),
            Some("1.2.3".into())
        );
    }

    #[test]
    fn parse_version_rejects_empty_output() {
        assert_eq!(parse_version(""), None);
        assert_eq!(parse_version("  \n"), None);
    }

    #[test]
    fn agent_version_is_never_empty() {
        assert!(!super::AGENT_VERSION.is_empty());
    }
}
