//! The CLI binary reports the same compiled version as the library constant.
//!
//! Process boundary: clap's `--version` action and the explicit `version`
//! subcommand must both print `AGENT_VERSION`, the value stamped from
//! `ARIA_AGENT_VERSION` at release build time.

use std::process::Command;

use aria_agent_cloud::version::AGENT_VERSION;

#[test]
fn cli_reports_the_shared_agent_version() {
    let bin = env!("CARGO_BIN_EXE_aria-agent");
    for args in [["--version"], ["version"]] {
        let out = Command::new(bin)
            .args(args)
            .output()
            .expect("run aria-agent");
        assert!(
            out.status.success(),
            "{args:?}: status={} stderr={}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(
            stdout.trim(),
            format!("aria-agent {AGENT_VERSION}"),
            "{args:?}"
        );
    }
}
