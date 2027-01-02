//! Machine contract for the external dsh runtime's semantic surface (v38 N38-2).
//!
//! `task.md` M62 argued that upgrading to `@deepseek-ai/dsh@0.4.1-alpha.2` was
//! safe because upstream's 29 upgrade-guide entries did not touch any event or
//! MCP surface aria consumes. That argument lived only in prose. This test
//! freezes the intersection so a future dsh upgrade cannot silently change an
//! event name, a seed profile contract, or an upstream semantic surface that
//! aria relies on.
//!
//! The contract is derived from the current single source of truth wherever
//! possible (v38 N38-4): the event names from `event_map.rs`, the Node pin from
//! the Dockerfiles, and the allowed prerelease version from the allowlist.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_path_buf()
}

/// CRLF → LF. `windows-latest` checks the tree out with `core.autocrlf=true`,
/// while `function_body` matches on `"\n}\n"`. Normalise once at the read
/// boundary, as `tests/conventions.rs::read` does.
fn normalize_newlines(text: &str) -> String {
    if text.contains('\r') {
        text.replace("\r\n", "\n")
    } else {
        text.to_string()
    }
}

fn read_in(root: &Path, relative: &str) -> String {
    let body = std::fs::read_to_string(root.join(relative))
        .unwrap_or_else(|e| panic!("cannot read {relative}: {e}"));
    normalize_newlines(&body)
}

fn read(relative: &str) -> String {
    read_in(&repo(), relative)
}

fn function_body(source: &str, name: &str) -> String {
    let start = source
        .find(&format!("fn {name}("))
        .unwrap_or_else(|| panic!("no function `{name}`"));
    let end = source[start..]
        .find("\n}\n")
        .unwrap_or_else(|| panic!("unterminated function `{name}`"));
    source[start..start + end].to_string()
}

/// Slash-separated event names quoted inside a function body.
fn event_literals(body: &str) -> BTreeSet<String> {
    body.split('"')
        .skip(1)
        .step_by(2)
        .filter(|token| {
            token.contains('/')
                && !token.is_empty()
                && token
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '/' || c == '-')
        })
        .map(str::to_string)
        .collect()
}

/// The event names aria actively maps (plus `error`, which has no slash).
fn mapped_event_names(body: &str) -> BTreeSet<String> {
    let mut names = event_literals(body);
    if body.contains("\"error\" |") {
        names.insert("error".to_string());
    }
    names
}

/// Every dsh event name aria's runtime depends on: the mapping arms plus the
/// tolerated upstream events exercised in `event_map.rs` tests.
const ARIA_CONSUMED_EVENTS: &[&str] = &[
    "turn/start",
    "step/start",
    "tool/call",
    "tool/result",
    "assistant/message",
    "assistant/message/committed",
    "turn/end",
    "error",
    "agent/error",
    "agent/request-error",
    "assistant/attempt",
    "agent/request-finish",
];

/// Upstream surfaces changed by `@deepseek-ai/dsh@0.4.1-alpha.1` / `.2` that
/// aria must NOT consume. Any hit means a dsh upgrade landed on a changed
/// semantic surface and the upgrade guide must be re-audited.
const FORBIDDEN_UPSTREAM_SURFACES: &[&str] = &[
    "api-session/",
    "MCP_INSTRUCTIONS_TOO_LARGE",
    "maxInstructionBytes",
    "agentPresets",
    "recompose",
    "preset-cordis",
    "preset-ptc",
    "fiber.inject",
    "setInject",
];

/// `windows-latest` checks `event_map.rs` out with CRLF, so `function_body`'s
/// `find("\n}\n")` panicked with `unterminated function \`map_event\`` there
/// while Linux stayed green. `read()` normalises at the boundary; pin it with a
/// real CRLF file so dropping `normalize_newlines` fails on every platform.
#[test]
fn dsh_contract_readers_survive_a_crlf_checkout() {
    let root = std::env::temp_dir().join(format!("dsh-contract-crlf-{}", std::process::id()));
    std::fs::create_dir_all(&root).expect("temp dir is creatable");
    let lf = read("crates/aria-agent-dsh/src/event_map.rs");
    std::fs::write(root.join("event_map.rs"), lf.replace('\n', "\r\n"))
        .expect("CRLF fixture is writable");

    // Read before cleanup so a failing assertion leaves no directory behind.
    let crlf = read_in(&root, "event_map.rs");
    std::fs::remove_dir_all(&root).expect("temp dir is removable");

    assert!(
        !crlf.contains('\r'),
        "read_in must hand the readers LF text"
    );
    assert_eq!(crlf, lf);
    assert_eq!(
        mapped_event_names(&function_body(&crlf, "map_event")),
        mapped_event_names(&function_body(&lf, "map_event")),
    );
}

#[test]
fn aria_consumed_dsh_events_match_the_frozen_contract() {
    let source = read("crates/aria-agent-dsh/src/event_map.rs");
    let mapped = mapped_event_names(&function_body(&source, "map_event"));
    let expected_active: BTreeSet<String> = [
        "turn/start",
        "step/start",
        "tool/call",
        "tool/result",
        "assistant/message",
        "assistant/message/committed",
        "turn/end",
        "error",
        "agent/error",
        "agent/request-error",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    assert_eq!(
        mapped, expected_active,
        "the dsh event_map.rs match arms changed; re-audit the upstream upgrade guide"
    );
    for event in ARIA_CONSUMED_EVENTS {
        assert!(
            source.contains(&format!("\"{event}\"")),
            "aria's consumed event `{event}` disappeared from event_map.rs"
        );
    }
    // Failure-detail extraction must stay on the two event kinds it knows.
    let failure = event_literals(&function_body(&source, "failure_detail"));
    assert_eq!(
        failure,
        ["assistant/attempt", "turn/end"]
            .into_iter()
            .map(str::to_string)
            .collect::<BTreeSet<_>>()
    );
}

fn collect_rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            collect_rust_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn aria_does_not_consume_upstream_changed_semantic_surfaces() {
    let mut files = Vec::new();
    collect_rust_files(&repo().join("crates"), &mut files);
    let mut hits = Vec::new();
    for path in files {
        let body = std::fs::read_to_string(&path).unwrap();
        for surface in FORBIDDEN_UPSTREAM_SURFACES {
            if body.contains(surface) {
                hits.push(format!("{}: {surface}", path.display()));
            }
        }
    }
    assert!(
        hits.is_empty(),
        "aria now touches upstream-changed dsh surfaces: {}",
        hits.join(", ")
    );
}

#[test]
fn dsh_seed_profile_contract_tracks_the_pinned_runtime() {
    let plugins = read("crates/aria-agent-dsh/src/plugins.rs");
    let runtime = read("crates/aria-agent-dsh/src/runtime.rs");
    assert!(plugins.contains("pub const PROFILE_DIR: &str = \"profiles/sdk\";"));
    assert!(plugins.contains("pub const PATCH_FILE: &str = \"cordis.patch.yml\";"));
    assert!(plugins.contains("\"--dump-default-config\""));
    assert!(
        plugins.contains("dsh profile initialization did not create {PROFILE_DIR}/{PATCH_FILE}"),
        "the seed gate that depends on upstream profile generation must stay"
    );
    assert!(plugins.contains("\"package.json\""));
    assert!(
        runtime.contains("SDK_PROFILE") && runtime.contains("\"sdk\""),
        "the sdk profile name must stay pinned"
    );
    // Upstream 0.4.1-alpha.1 removed `preset-cordis` and switched the default
    // to `ptc`; aria relies on the sdk profile still generating an empty
    // cordis.patch.yml and keeping the discrete tool registry. The reviewed
    // expectation lives in the allowlist as a machine-readable contract.
    let allowlist = read(".github/dsh-prerelease-allowlist.json");
    for expected in [
        "0.4.1-alpha.2",
        "profiles/sdk/cordis.patch.yml",
        "profiles/sdk/cordis.yml",
        "profiles/sdk/package.json",
        "tool-registry-native",
        "tool-registry-ptc",
        "agent-preset-registry",
    ] {
        assert!(
            allowlist.contains(expected),
            "the dsh channel allowlist must record the reviewed `{expected}` contract"
        );
    }
}

#[test]
fn node_pin_satisfies_the_upstream_dsh_engines_floor() {
    let floor = (24, 22, 3);
    let node_versions: Vec<(u32, u32, u32)> = ["Dockerfile", "Dockerfile.sandbox-base"]
        .into_iter()
        .flat_map(|file| {
            read(file)
                .lines()
                .filter_map(|line| line.trim().strip_prefix("ARG NODE_VERSION="))
                .map(|version| {
                    let parts: Vec<u32> = version.split('.').map(|p| p.parse().unwrap()).collect();
                    assert_eq!(parts.len(), 3, "invalid NODE_VERSION `{version}`");
                    (parts[0], parts[1], parts[2])
                })
                .collect::<Vec<_>>()
        })
        .collect();
    assert!(!node_versions.is_empty());
    for version in node_versions {
        assert!(
            version >= floor,
            "pinned Node {version:?} is below upstream dsh engines floor {floor:?}"
        );
    }
}
