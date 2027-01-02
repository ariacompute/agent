//! Conventions that are documented in prose, enforced here.
//!
//! Five lists exist twice — once in code or manifests, once in a document — and
//! they drifted three review rounds in a row (v4, v5, v6) before becoming tests:
//! a new crate that never reached `requirements.md §6`, a seam catalogue that
//! listed 14 of 54 keys, a coverage exclusion that never reached
//! `docs/coverage.md` (the three below), an ADR index that fell five entries
//! behind `docs/adr/`, and a deployment knob (`A2A_PUSH_ALLOW_HOSTS`) missing
//! from `.env.example`. Prose cannot fail a build, so these tests read the files
//! and assert the two sides agree.
//!
//! They are deliberately text-level. When one fails the fix is almost always the
//! **document** (`requirements.md`, `docs/coverage.md`, either README,
//! `.env.example`), not the assertion; changing the shape of those sections
//! means updating the readers below.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

/// CRLF → LF. `windows-latest` checks the tree out with `core.autocrlf=true`,
/// while every reader below matches on `"\n"` (`section()`, `dockerfile_stage()`,
/// the `- repository: …\n` workflow rows). `.lines()` strips the `\r` on its own;
/// the `find`/`contains` readers do not, so normalise once at the boundary
/// instead of making each reader CRLF-tolerant.
fn normalize_newlines(text: &str) -> String {
    if text.contains('\r') {
        text.replace("\r\n", "\n")
    } else {
        text.to_string()
    }
}

fn read_in(root: &Path, relative: &str) -> String {
    let body = std::fs::read_to_string(root.join(relative))
        .unwrap_or_else(|e| panic!("{relative} is unreadable: {e}"));
    normalize_newlines(&body)
}

fn read(relative: &str) -> String {
    read_in(&repo(), relative)
}

/// The body of `## <heading>` up to the next `## ` heading.
fn section<'a>(doc: &'a str, heading: &str) -> &'a str {
    let start = doc
        .find(heading)
        .unwrap_or_else(|| panic!("requirements.md has no `{heading}` section"));
    let rest = &doc[start + heading.len()..];
    let end = rest
        .find("\n## ")
        .map(|offset| start + heading.len() + offset)
        .unwrap_or(doc.len());
    &doc[start..end]
}

/// `publish = false` is the manifest side of "this crate never reaches
/// crates.io"; §6 is the document side. Both must name it.
#[test]
fn every_unpublished_crate_is_listed_in_the_release_section() {
    let doc = read("requirements.md");
    let release = section(&doc, "## 6. Release & publishing");
    let mut unpublished = Vec::new();
    for entry in std::fs::read_dir(repo().join("crates")).expect("crates/ is unreadable") {
        let entry = entry.expect("crates/ entry");
        let Ok(manifest) = std::fs::read_to_string(entry.path().join("Cargo.toml")) else {
            continue;
        };
        if !manifest
            .lines()
            .any(|line| line.trim() == "publish = false")
        {
            continue;
        }
        unpublished.push(entry.file_name().to_string_lossy().to_string());
    }
    assert!(
        unpublished.len() > 1,
        "no `publish = false` crate was found; the reader is broken"
    );
    for name in &unpublished {
        assert!(
            release.contains(name.as_str()),
            "`{name}` carries `publish = false` but requirements.md §6 does not list it as \
             unpublished. Document the crate — do not delete this assertion."
        );
    }
}

/// `publish-cargo.yml` bumps the tag version into `workspace.package` plus the
/// `version` requirement of each published path workspace dep. v1.14.0 failed
/// because `aria-agent-a2a` is unpublished but still carried `version =
/// "0.1.0"`: the bumped path crate (1.14.0) could not satisfy `^0.1.0`, and
/// `cargo check` died during resolution. Versioned deps must be a subset of the
/// published closure (the workflow adds the version to the rest at release), and
/// the injection list must equal that closure.
#[test]
fn versioned_workspace_deps_are_the_published_closure() {
    let manifest = read("Cargo.toml");
    let body = bracket_section(&manifest, "[workspace.dependencies]");
    let mut versioned = BTreeSet::new();
    let mut published = BTreeSet::new();
    for (name, dep) in workspace_path_deps(body) {
        if is_published(&name) {
            published.insert(name.clone());
        }
        if dep.contains(r#"version = ""#) {
            versioned.insert(name);
        }
    }
    assert!(
        !published.is_empty(),
        "no published path workspace dep was found; the reader is broken"
    );
    assert!(
        versioned.is_subset(&published),
        "unpublished path deps must stay unversioned; found {versioned:?} outside {published:?}. \
         Drop the version or add the crate to the publish closure"
    );

    let workflow = read(".github/workflows/publish-cargo.yml");
    let injected = workflow
        .lines()
        .find_map(|line| {
            let inner = line.trim().strip_prefix("names = [")?.strip_suffix(']')?;
            Some(
                inner
                    .split(',')
                    .map(|name| name.trim().trim_matches('"').to_string())
                    .filter(|name| !name.is_empty())
                    .collect::<BTreeSet<_>>(),
            )
        })
        .expect("publish-cargo.yml has no `names = [...]` injection list");
    assert_eq!(
        injected, published,
        "publish-cargo.yml injects versions into a different set than the published path deps; \
         keep the injection list in lockstep with the manifests"
    );
}

/// The reader ignores registry-only deps and distinguishes an unversioned
/// unpublished path dep from a versioned published one.
#[test]
fn the_workspace_dep_reader_sees_path_and_version_separately() {
    let body = r#"
tokio = { version = "1", features = ["full"] }
aria-agent-a2a = { path = "crates/aria-agent-a2a" }
aria-agent-core = { path = "crates/aria-agent-core", version = "0.1.0" }
"#;
    let deps = workspace_path_deps(body);
    assert_eq!(
        deps.len(),
        2,
        "registry-only deps must be ignored: {deps:?}"
    );
    assert!(
        !deps[0].1.contains("version ="),
        "an unpublished path dep must stay unversioned: {:?}",
        deps[0]
    );
    assert!(
        deps[1].1.contains(r#"version = "0.1.0""#),
        "a published path dep needs its registry requirement: {:?}",
        deps[1]
    );
}

/// The body of `[workspace.dependencies]` up to the next TOML table.
fn bracket_section<'a>(doc: &'a str, heading: &str) -> &'a str {
    let start = doc
        .find(heading)
        .unwrap_or_else(|| panic!("Cargo.toml has no `{heading}` table"));
    let rest = &doc[start + heading.len()..];
    let end = rest
        .find("\n[")
        .map(|offset| start + heading.len() + offset)
        .unwrap_or(doc.len());
    &doc[start..end]
}

/// `(crate name, dependency table body)` for the workspace's own crates.
fn workspace_path_deps(body: &str) -> Vec<(String, &str)> {
    body.lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                return None;
            }
            let (name, value) = line.split_once('=')?;
            let value = value.trim();
            if !value.contains("path = \"crates/") {
                return None;
            }
            Some((name.trim().to_string(), value))
        })
        .collect()
}

/// A crate is publishable unless its manifest says `publish = false`.
fn is_published(name: &str) -> bool {
    let manifest = read(&format!("crates/{name}/Cargo.toml"));
    !manifest
        .lines()
        .any(|line| line.trim() == "publish = false")
}

/// `SeamKey::ALL` is the code side of the seam catalogue; §1 is the document
/// side, and it also states how many keys there are.
#[test]
fn every_declared_seam_appears_in_requirements() {
    use agent_core::plugin::manifest::{ALIASES, ALL};

    let doc = read("requirements.md");
    let seams = section(&doc, "## 1. Plugin registry & capability seams");
    for key in ALL {
        let aliased = ALIASES
            .iter()
            .any(|(name, seam)| seam == key && seams.contains(name));
        assert!(
            aliased || seams.contains(key.as_str()),
            "seam `{}` is in SeamKey::ALL but not in requirements.md §1. Document it there — \
             do not delete this assertion.",
            key.as_str()
        );
    }
    let stated = seams
        .split("keys")
        .next()
        .map(str::trim_end)
        .and_then(|head| head.rsplit(|c: char| !c.is_ascii_digit()).next())
        .and_then(|digits| digits.parse::<usize>().ok())
        .expect("§1 must state the size of SeamKey::ALL, e.g. \"(54 keys)\"");
    assert_eq!(
        stated,
        ALL.len(),
        "§1 says {stated} keys but SeamKey::ALL holds {}",
        ALL.len()
    );
}

/// Every `IGNORE=` entry in `scripts/coverage.sh` needs a row in
/// `docs/coverage.md`. The reverse is not asserted: a row may explain a path
/// that is excluded through a narrower regex.
#[test]
fn every_coverage_exclusion_is_documented() {
    let script = read("scripts/coverage.sh");
    let line = script
        .lines()
        .find(|line| line.starts_with("IGNORE="))
        .expect("scripts/coverage.sh has no `IGNORE=` line");
    let pattern = line
        .split_once('\'')
        .and_then(|(_, rest)| rest.rsplit_once('\''))
        .map(|(value, _)| value)
        .expect("`IGNORE=` must be single-quoted");
    let doc = read("docs/coverage.md");
    for raw in pattern.split('|') {
        let entry = raw.trim().replace("\\.", ".");
        assert!(
            !entry.is_empty(),
            "`IGNORE=` holds an empty alternative; that would exclude everything"
        );
        let path = entry.trim_end_matches('/');
        assert!(
            doc.contains(path),
            "`{path}` is excluded in scripts/coverage.sh but has no row in docs/coverage.md. \
             Add the row and its reason — do not delete this assertion."
        );
    }
}

/// The released `aria-agent` binary must **contain** the `web_*` family. In v8 it
/// sat behind a feature no artifact enabled, so `requirements.md` §12 documented
/// a path nothing could reach (N3). Three files have to agree, and the third one
/// (the image build) is the one a default feature cannot cover for.
#[test]
fn the_cloud_binary_ships_the_web_tool_family() {
    let manifest = read("crates/aria-agent-cloud/Cargo.toml");
    assert!(
        manifest.contains("default = [\"web\"]"),
        "aria-agent-cloud must enable `web` by default: the released binary has to \
         contain web_fetch / web_search (v8 N3)."
    );
    let app = read("crates/aria-agent-cloud/src/app.rs");
    assert!(
        app.contains("with_http_web("),
        "build_agent_inner must register the `web_*` family — otherwise the feature \
         compiles the provider and nothing ever installs it."
    );
    let dockerfile = read("Dockerfile");
    let cloud_build = dockerfile
        .lines()
        .find(|line| line.contains("-p aria-agent-cloud"))
        .expect("Dockerfile has no `-p aria-agent-cloud` build line");
    assert!(
        cloud_build.contains("--features web"),
        "the cloud image build must pass `--features web` explicitly: {cloud_build}"
    );
}

/// The literal of every `include_str!("…")` / `include_bytes!("…")`.
fn include_targets(source: &str) -> Vec<&str> {
    let mut targets = Vec::new();
    for marker in ["include_str!(\"", "include_bytes!(\""] {
        let mut rest = source;
        while let Some(offset) = rest.find(marker) {
            rest = &rest[offset + marker.len()..];
            let Some(end) = rest.find('"') else { break };
            targets.push(&rest[..end]);
            rest = &rest[end + 1..];
        }
    }
    targets
}

/// Collapse `.` / `..` so `a/b/../../c` and `c` compare equal.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// The cloud image copies a **partial** build context, but `include_str!` is
/// resolved by rustc at compile time: `store/pg.rs` embeds `migrations/*.sql`,
/// which were in git and absent from the image, so `Image agent-cloud` failed
/// with `couldn't read .../migrations/0006_scheduled_jobs.sql` while every local
/// build stayed green. Derive both sides — every compile-time read under
/// `crates/` must resolve to a real file, and its top-level directory must be
/// copied into the builder stage.
#[test]
fn the_cloud_image_copies_every_compile_time_file() {
    let root = repo();
    let dockerfile = read("Dockerfile");
    let sources = rust_sources(&root.join("crates"));

    let mut seen = 0;
    for source in &sources {
        let text = std::fs::read_to_string(source)
            .unwrap_or_else(|e| panic!("{} is unreadable: {e}", source.display()));
        let mut base = source
            .strip_prefix(&root)
            .unwrap_or_else(|_| panic!("{} is outside the repository", source.display()))
            .to_path_buf();
        base.pop();
        for target in include_targets(&text) {
            let resolved = normalize(&base.join(target));
            assert!(
                root.join(&resolved).is_file(),
                "{} reads `{target}` at compile time, but that path does not resolve \
                 to a file: `cargo build` would fail with `couldn't read`",
                source.display()
            );
            let top = resolved
                .components()
                .find_map(|component| match component {
                    Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
                    _ => None,
                })
                .expect("an include path with no first component");
            assert!(
                dockerfile.contains(&format!("COPY {top} ./{top}")),
                "{} embeds `{target}` at compile time, but the cloud image has no \
                 `COPY {top} ./{top}`: the release build fails with `couldn't read` \
                 while local builds pass. Add it to Dockerfile's builder stage.",
                source.display()
            );
            seen += 1;
        }
    }
    assert!(seen > 0, "the include_str reader is broken");
    assert_eq!(
        include_targets("include_str!(\"a\"); include_bytes!(\"b\")"),
        ["a", "b"],
        "the include reader takes both macros"
    );
    assert_eq!(
        normalize(Path::new(
            "crates/a/src/store/../../../../migrations/0006_scheduled_jobs.sql"
        )),
        PathBuf::from("migrations/0006_scheduled_jobs.sql"),
        "`..` is collapsed before the top-level directory is read"
    );
}

/// The egress-proxy image copies a hand-picked crate list so an unrelated
/// change does not bust its cache layer. Cargo still has to load **every**
/// workspace member manifest, and nothing outside a release builds this
/// Dockerfile, so a crate missing from that list breaks the published image
/// only at release time. Derive both sides instead of trusting the list.
#[test]
fn the_egress_image_copies_every_workspace_member() {
    let manifest = read("Cargo.toml");
    let members = manifest
        .split_once("members = [")
        .expect("Cargo.toml has no `members = [` list")
        .1
        .split_once(']')
        .expect("the `members` list is not closed")
        .0;
    let dockerfile = read("crates/aria-agent-egress-proxy/Dockerfile");

    let mut seen = 0;
    for member in members.split(',').map(str::trim).filter(|m| !m.is_empty()) {
        let member = member.trim_matches('"');
        assert!(
            dockerfile.contains(&format!("COPY {member} {member}")),
            "`{member}` is a workspace member but the egress image does not copy it: \
             `cargo build` fails before it reads the proxy's manifest. Add \
             `COPY {member} {member}` to crates/aria-agent-egress-proxy/Dockerfile."
        );
        seen += 1;
    }
    assert!(seen > 0, "the workspace member reader is broken");
}

/// The four images have exactly one name. A release publishes
/// `ariacompute/agent-*`; the local recipes, compose, `.env.example`, the cloud's
/// default and the offline bundle must use that same reference. When they drift,
/// a pulled image is invisible to compose (or `collect` saves an image nothing
/// runs) and the failure only shows up at boot on a fresh host.
#[test]
fn the_image_names_are_the_published_agent_names() {
    use aria_agent_cloud::dsh_sandbox::DEFAULT_IMAGE;

    let cloud = "ariacompute/agent-cloud";
    let sandbox = DEFAULT_IMAGE;
    let base = "ariacompute/agent-dsh-sandbox-base:latest";
    let egress = "ariacompute/agent-egress-proxy:local";

    assert_eq!(
        sandbox, "ariacompute/agent-dsh-sandbox:latest",
        "the cloud's `DSH_SANDBOX_IMAGE` default must be the published sandbox name"
    );

    let env = read(".env.example");
    let compose = read("docker-compose.yml");
    let justfile = read("justfile");
    let bundle = read("scripts/offline_bundle.py");

    let cases = [
        (".env.example", env.as_str(), vec![sandbox, egress]),
        (
            "docker-compose.yml",
            compose.as_str(),
            vec![cloud, sandbox, egress],
        ),
        ("justfile", justfile.as_str(), vec![sandbox, base, egress]),
        (
            "scripts/offline_bundle.py",
            bundle.as_str(),
            vec![cloud, sandbox, base, egress],
        ),
    ];
    for (file, body, references) in cases {
        for reference in references {
            assert!(
                reference.starts_with("ariacompute/agent-"),
                "`{reference}` in {file} is not under the published `ariacompute/agent-` prefix"
            );
            assert!(
                body.contains(reference),
                "`{reference}` is missing from {file}: the local and published image \
                 names must stay identical"
            );
        }
    }

    // The release workflow is the other side of the contract: one `images`
    // matrix row per image and the same four in the merge matrix.
    let release = read(".github/workflows/release.yml");
    let merge = workflow_rows(&workflow_job(&release, "images-merge"));
    for name in [
        "agent-cloud",
        "agent-dsh-sandbox",
        "agent-dsh-sandbox-base",
        "agent-egress-proxy",
    ] {
        assert!(
            release.contains(&format!("- repository: {name}\n")),
            "`{name}` has no `images` matrix row in release.yml"
        );
        assert!(
            merge
                .iter()
                .any(|row| row.get("repository").map(String::as_str) == Some(name)),
            "`{name}` has no `images-merge` row in release.yml"
        );
    }

    // A rename applied to only one side leaves the old reference behind.
    for stale in [
        "aria-dsh-sandbox:latest",
        "aria-dsh-sandbox-base:latest",
        "aria-egress-proxy:local",
        "image: aria-agent-cloud",
        "-t aria-agent-cloud",
    ] {
        for (file, body) in [
            (".env.example", env.as_str()),
            ("docker-compose.yml", compose.as_str()),
            ("justfile", justfile.as_str()),
            ("scripts/offline_bundle.py", bundle.as_str()),
        ] {
            assert!(
                !body.contains(stale),
                "`{stale}` still appears in {file}: use the `ariacompute/agent-*` name"
            );
        }
    }
}

/// The body of one workflow job (its header line excluded).
///
/// The body ends at the first non-empty line that is not indented by exactly the
/// job's own two spaces — i.e. at the next job.
fn workflow_job(workflow: &str, job: &str) -> String {
    let header = format!("  {job}:");
    let mut lines = workflow.lines();
    assert!(
        lines.find(|line| line.trim_end() == header).is_some(),
        "release.yml has no `{job}` job"
    );
    let mut body: Vec<&str> = Vec::new();
    for line in lines {
        if line.trim().is_empty() {
            body.push(line);
            continue;
        }
        // Two spaces is a job key (the next job); every body line is deeper.
        if line.len() - line.trim_start().len() <= 2 {
            break;
        }
        body.push(line);
    }
    body.join("\n")
}

/// The `- repository: …` rows of a job body, keyed by field.
///
/// Job matrices are the one place where "which image" and "which tag" have to be
/// read together: a text search cannot tell a row's `tag:` from its neighbour's.
fn workflow_rows(job: &str) -> Vec<BTreeMap<String, String>> {
    fn indent_of(line: &str) -> usize {
        line.len() - line.trim_start().len()
    }

    let mut rows: Vec<(usize, BTreeMap<String, String>)> = Vec::new();
    let mut lines = job.lines().peekable();
    while let Some(line) = lines.next() {
        let indent = indent_of(line);
        let trimmed = line.trim();
        if let Some(value) = trimmed.strip_prefix("- repository:") {
            let row = BTreeMap::from([("repository".to_string(), value.trim().to_string())]);
            rows.push((indent, row));
            continue;
        }
        let Some((row_indent, row)) = rows.last_mut() else {
            continue;
        };
        if indent <= *row_indent || trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((key, value)) = trimmed.split_once(':') else {
            continue;
        };
        let key = key.trim().to_string();
        let value = value.trim();
        if value == "|" || value == "|-" {
            let mut block: Vec<String> = Vec::new();
            while let Some(next) = lines.peek() {
                if next.trim().is_empty() || indent_of(next) <= indent {
                    break;
                }
                block.push(lines.next().expect("peeked line").trim().to_string());
            }
            row.insert(key, block.join("\n"));
        } else {
            row.insert(key, value.trim_matches('"').to_string());
        }
    }
    rows.into_iter().map(|(_, row)| row).collect()
}

#[test]
fn the_workflow_row_reader_keeps_block_scalars_and_stops_at_the_matrix() {
    let job = "\n  images:\n    strategy:\n      matrix:\n        image:\n          # a comment above a row\n          - repository: a\n            file: Dockerfile\n            not a pair\n            # an inner comment\n            build_args: |\n              ENGINE=x\n\n          - repository: b\n            build_args: \"\"\n        arch: [amd64, arm64]\n";
    let rows = workflow_rows(job);
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(rows[0].get("repository").map(String::as_str), Some("a"));
    assert_eq!(rows[0].get("file").map(String::as_str), Some("Dockerfile"));
    assert_eq!(
        rows[0].get("build_args").map(String::as_str),
        Some("ENGINE=x")
    );
    assert_eq!(rows[1].get("build_args").map(String::as_str), Some(""));
    assert!(
        !rows[1].contains_key("arch"),
        "the matrix key after the rows must not land in the last row: {rows:?}"
    );
}

/// v13 F1: the browser images were local-only (`ghcr.io/ariacompute/
/// browser-*`) tags that no workflow built, so a default deployment offered the
/// `browser_*` family and then failed to pull an image for it. Every default in
/// `BrowserCatalog::builtin()` must be a name `release.yml` actually publishes,
/// and each Playwright variant has to carry its `ENGINE=` build arg.
#[test]
fn the_browser_images_are_published_agent_names() {
    use agent_browser::{BrowserCatalog, BrowserKind};

    let catalog = BrowserCatalog::builtin();
    let release = read(".github/workflows/release.yml");
    let build = workflow_rows(&workflow_job(&release, "images"));
    let merge = workflow_rows(&workflow_job(&release, "images-merge"));

    let cases = [
        ("chromium", "Dockerfile.playwright", Some("chromium")),
        ("camoufox", "Dockerfile.playwright", Some("camoufox")),
        ("lightpanda", "Dockerfile.playwright", Some("lightpanda")),
        ("obscura", "Dockerfile.obscura", None),
    ];
    for (kind, dockerfile, engine) in cases {
        let parsed =
            BrowserKind::parse(kind).unwrap_or_else(|| panic!("unknown browser kind {kind}"));
        let repository = format!("agent-browser-{kind}");
        let expected = format!("ariacompute/{repository}:latest");
        assert_eq!(
            catalog.spec(parsed).image,
            expected,
            "`{kind}` must default to the published `ariacompute/agent-browser-*` name"
        );

        let row = build
            .iter()
            .find(|row| row.get("repository").map(String::as_str) == Some(repository.as_str()))
            .unwrap_or_else(|| panic!("release.yml has no `images` row for `{repository}`"));
        let file = format!("crates/aria-agent-browser/docker/{dockerfile}");
        assert_eq!(
            row.get("file").map(String::as_str),
            Some(file.as_str()),
            "{kind}"
        );
        assert!(
            repo().join(&file).is_file(),
            "`{file}` does not exist; the release row points at a missing Dockerfile"
        );
        assert_eq!(
            row.get("context").map(String::as_str),
            Some("crates/aria-agent-browser/docker"),
            "{kind}: the browser Dockerfiles COPY runner.mjs from their own directory"
        );
        let expected_args = engine
            .map(|engine| format!("ENGINE={engine}"))
            .unwrap_or_default();
        assert_eq!(
            row.get("build_args").cloned().unwrap_or_default(),
            expected_args,
            "{kind}: the three Playwright variants differ only by ENGINE"
        );

        assert!(
            merge.iter().any(|row| {
                row.get("repository").map(String::as_str) == Some(repository.as_str())
                    && row.get("tag").map(String::as_str).unwrap_or("").is_empty()
            }),
            "`{repository}` has no `images-merge` row publishing the release tag + `latest`"
        );
        assert!(
            workflow_job(&release, "images-smoke").contains(kind),
            "`release.yml` has no `images-smoke` matrix entry that spawns `{kind}`"
        );
    }

    let source = read("crates/aria-agent-browser/src/engine.rs");
    assert!(
        !source.contains("ghcr.io/ariacompute/browser-"),
        "engine.rs still points at the unpublished `ghcr.io/ariacompute/browser-*` names"
    );
}

/// The text of one Dockerfile stage: from `marker` up to the next `FROM`.
fn dockerfile_stage<'a>(dockerfile: &'a str, marker: &str) -> &'a str {
    let start = dockerfile
        .find(marker)
        .expect("the Dockerfile has no such stage")
        + marker.len();
    let rest = &dockerfile[start..];
    let end = rest
        .find("\nFROM ")
        .map(|offset| start + offset)
        .unwrap_or(dockerfile.len());
    &dockerfile[start..end]
}

/// Dockerfile instructions in order, dropping comments, blank lines and
/// continuations so stage/global-scope relationships can be checked directly.
fn dockerfile_instructions(body: &str) -> Vec<String> {
    body.lines()
        .filter(|line| {
            let trimmed = line.trim();
            !trimmed.is_empty()
                && !trimmed.starts_with('#')
                && !line.starts_with(char::is_whitespace)
        })
        .map(|line| line.trim().to_string())
        .collect()
}

/// A dpkg package name — which is also how the `&& rm -rf …` tail is rejected.
fn is_package_name(token: &str) -> bool {
    !token.is_empty()
        && token
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '.' | '+'))
}

/// The packages of the first `apt-get install -y --no-install-recommends` block
/// in `block`, in order.
fn apt_packages(block: &str) -> Vec<String> {
    const NEEDLE: &str = "apt-get install -y --no-install-recommends";
    let Some(start) = block.find(NEEDLE) else {
        return Vec::new();
    };
    let mut packages = Vec::new();
    let mut rest = &block[start + NEEDLE.len()..];
    while let Some(offset) = rest.find('\n') {
        let line = rest[..offset].trim();
        let continued = line.ends_with('\\');
        let token = line.trim_end_matches('\\').trim();
        if !token.is_empty() {
            // `&& rm -rf …` / `fi` end the list; only names are collected.
            if !is_package_name(token) {
                break;
            }
            packages.push(token.to_string());
        }
        if !continued {
            break;
        }
        rest = &rest[offset + 1..];
    }
    packages
}

#[test]
fn the_apt_reader_keeps_only_real_package_names() {
    let block = "\nRUN if [ \"${DSH_OFFLINE}\" != \"1\" ]; then \\\n        apt-get update \\\n        && apt-get install -y --no-install-recommends \\\n            ca-certificates \\\n            python3-venv \\\n        && rm -rf /var/lib/apt/lists/*; \\\n    fi\n";
    assert_eq!(
        apt_packages(block)
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["ca-certificates", "python3-venv"]
    );
    assert!(apt_packages("FROM debian:bookworm-slim\n").is_empty());
}

/// `windows-latest` checks the tree out with CRLF, so every `find("\n…")` /
/// `contains("…\n")` reader above panicked there (`the Dockerfile has no such
/// stage`, `` `agent-cloud` has no `images` matrix row ``) while Linux stayed
/// green. `read()` normalises at the boundary; this pins it with a real CRLF
/// file, so dropping `normalize_newlines` fails on every platform, not only on
/// the Windows job that found it.
#[test]
fn the_file_readers_survive_a_crlf_checkout() {
    let root = std::env::temp_dir().join(format!("conventions-crlf-{}", std::process::id()));
    std::fs::create_dir_all(&root).expect("temp dir is creatable");
    std::fs::write(
        root.join("Dockerfile"),
        "FROM base AS sandbox\r\n\
         RUN if [ \"${DSH_OFFLINE}\" != \"1\" ]; then \\\r\n\
                 apt-get install -y --no-install-recommends \\\r\n\
                 ca-certificates \\\r\n\
                 python3-venv \\\r\n\
             && rm -rf /var/lib/apt/lists/*; \\\r\n\
         fi\r\n",
    )
    .expect("CRLF Dockerfile fixture is writable");
    std::fs::write(
        root.join("release.yml"),
        "jobs:\r\n  images:\r\n    strategy:\r\n      matrix:\r\n        image:\r\n          - repository: agent-cloud\r\n            file: Dockerfile\r\n",
    )
    .expect("CRLF workflow fixture is writable");

    // Read both before cleaning up, so a failing assertion leaves no directory.
    let dockerfile = read_in(&root, "Dockerfile");
    let release = read_in(&root, "release.yml");
    std::fs::remove_dir_all(&root).expect("temp dir is removable");

    assert!(
        !dockerfile.contains('\r') && !release.contains('\r'),
        "read_in must hand the readers LF text; a CRLF checkout otherwise panics \
         on `find(\"\\n\")`"
    );
    assert_eq!(
        apt_packages(dockerfile_stage(&dockerfile, " AS sandbox\n"))
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["ca-certificates", "python3-venv"]
    );
    assert!(release.contains("- repository: agent-cloud\n"));
    assert_eq!(
        workflow_rows(&workflow_job(&release, "images"))
            .first()
            .and_then(|row| row.get("repository"))
            .map(String::as_str),
        Some("agent-cloud")
    );
}

/// v13 F4: `Dockerfile.sandbox-base` is built once on a connected host and then
/// reused with `--build-arg DSH_OFFLINE=1`, which skips apt entirely. A package
/// added to only one of the two lists therefore breaks an air-gapped build at
/// the target site (`pip`/`dsh` missing a dependency) while every CI job stays
/// green. Both sides are derived, and the base image the offline path reuses has
/// to be the stage's default.
#[test]
fn the_offline_base_and_the_sandbox_stage_install_the_same_packages() {
    let dockerfile = read("Dockerfile");
    let base = read("Dockerfile.sandbox-base");
    let stage = dockerfile_stage(&dockerfile, " AS sandbox\n");

    let from_stage = apt_packages(stage);
    let from_base = apt_packages(&base);
    assert!(
        !from_stage.is_empty(),
        "the apt reader found no packages in the sandbox stage; the reader is broken"
    );
    assert_eq!(
        from_stage, from_base,
        "Dockerfile.sandbox-base and Dockerfile's `sandbox` stage must install the same \
         packages — an air-gapped build sets DSH_OFFLINE=1 and never contacts apt, so a \
         package added to one side only fails at the target site"
    );

    let arg = dockerfile
        .lines()
        .find(|line| line.trim_start().starts_with("ARG DSH_BASE_IMAGE="))
        .expect("Dockerfile has no `ARG DSH_BASE_IMAGE=`");
    let image = arg
        .split_once('=')
        .map(|(_, value)| value.trim())
        .unwrap_or_default();
    let base_from = base
        .lines()
        .find(|line| line.trim_start().starts_with("FROM "))
        .expect("Dockerfile.sandbox-base has no FROM line")
        .trim();
    assert_eq!(
        base_from,
        format!("FROM {image}"),
        "the offline base image must be the one `DSH_BASE_IMAGE` defaults to"
    );
}

/// Prefixes that mark a string literal as a server-deployment knob. Test seams
/// (`ARIA_TEST_*`, `ARIA_MEMO_BIN`, `ARIA_E2E_DOCKER`, …), child-process
/// variables (`DSH_HOME`, `PATH`) and OS variables (`HOME`, `XDG_RUNTIME_DIR`)
/// deliberately carry none of them.
const ENV_PREFIXES: &[&str] = &[
    "A2A_",
    "AGENT_",
    // The agenthub MCP bridge is `AGENTHUB_`, not `AGENT_`: `AGENT_` requires an
    // underscore right after `AGENT`, so a prefix walk stopped there and the
    // whole bridge escaped this contract (the template and both README tables
    // shipped with none of its knobs).
    "AGENTHUB_",
    "ARIACOMPUTE_",
    "ARIA_WEB_",
    "ARIA_AGENT_",
    "ARIA_COMPUTE_",
    "ARIA_DOCKER_",
    "DSH_",
    "SANDBOX_",
    "EGRESS_",
    "CONTROL_PLANE_",
    "CLOUD_",
    "DATABASE_",
    "DOCKER_",
    "API_KEY_",
];

/// Is this literal a concrete deployment knob? Names built with `format!`
/// (`ARIACOMPUTE_BROWSER_IMAGE_{}`) are a per-engine family and stay out; so do
/// prose, defaults and test-only variables that happen to carry a prefix.
fn is_env_name(candidate: &str) -> bool {
    ENV_PREFIXES
        .iter()
        .any(|prefix| candidate.starts_with(prefix))
        && candidate
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

/// Names read through an env reader, plus names introduced by an `*_ENV`
/// constant. v9 F2 was a missing template row; v10 F4 was a reader that only
/// looked inside `env::var("…")` and `get("…")`, so `tools`'s
/// `const SEARCH_ENDPOINT_ENV = "ARIA_WEB_SEARCH_URL"` was invisible. Scanning
/// every literal would also pick up `env_u64` pricing knobs and test-only
/// `set_var` calls that were never part of this contract, so the reader stays
/// on its established shapes and adds the const declaration form.
///
/// `nonempty_env("…")` is `hub_mcp`'s own reader: it trims and drops blank
/// values, so the bridge's four credential/timeout knobs never appear inside an
/// `env::var("…")` call and were invisible until the shape was added here.
fn deployment_env_literals(source: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for candidate in literals_after(source, "env::var(\"") {
        if is_env_name(&candidate) && !names.contains(&candidate) {
            names.push(candidate);
        }
    }
    for candidate in literals_after(source, "nonempty_env(\"") {
        if is_env_name(&candidate) && !names.contains(&candidate) {
            names.push(candidate);
        }
    }
    // `get` is also the spelling of arbitrary map lookups (`env.get("DSH_HOME")`
    // in the dsh runtime). Only the governance config's `AGENT_*` reader is a
    // deployment knob; the caller says so and the old sentinel did too.
    for candidate in literals_after(source, "get(\"") {
        if candidate.starts_with("AGENT_") && is_env_name(&candidate) && !names.contains(&candidate)
        {
            names.push(candidate);
        }
    }
    for line in source.lines() {
        let line = line.trim();
        let Some(decl) = line
            .strip_prefix("const ")
            .or_else(|| line.strip_prefix("pub const "))
        else {
            continue;
        };
        let Some((name, value)) = decl.split_once('=') else {
            continue;
        };
        if !name.to_ascii_uppercase().contains("ENV") {
            continue;
        }
        let Some(candidate) = value
            .trim()
            .strip_prefix('"')
            .and_then(|rest| rest.split_once('"').map(|(value, _)| value))
        else {
            continue;
        };
        if is_env_name(candidate) && !names.iter().any(|n| n == candidate) {
            names.push(candidate.to_string());
        }
    }
    names
}

/// Every double-quoted name that directly follows `needle`.
fn literals_after(source: &str, needle: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut rest = source;
    while let Some(at) = rest.find(needle) {
        let after = &rest[at + needle.len()..];
        match after.find('"') {
            Some(end) => {
                names.push(after[..end].to_string());
                rest = &after[end..];
            }
            None => break,
        }
    }
    names
}

/// Every **server-deployment knob** read anywhere under `crates/` is in the
/// template and in both README environment tables. `A2A_PUSH_ALLOW_HOSTS` was
/// missing from all three for a whole round, which is what made the SSRF
/// allow-list impossible to configure from the shipped template; v9 F2 found the
/// same gap for `AGENT_EGRESS_MODE` / `_ALLOW` / `_DENY` (the only way to make
/// the shipped `web_*` family usable) and for `ARIACOMPUTE_BROWSER_ENGINE`.
#[test]
fn every_deployment_env_var_is_documented() {
    let env_example = read(".env.example");
    let readmes = [
        ("README.md", read("README.md")),
        ("README_cn.md", read("README_cn.md")),
    ];
    let mut names: Vec<String> = Vec::new();
    for path in rust_sources(&repo().join("crates")) {
        let source = std::fs::read_to_string(&path).expect("crate source is readable");
        for name in deployment_env_literals(&source) {
            if !names.contains(&name) {
                names.push(name);
            }
        }
    }
    names.sort();
    assert!(
        names.len() > 1,
        "no deployment environment variable was found under crates/; the reader is broken"
    );
    // The agenthub MCP bridge is why `AGENTHUB_` and `nonempty_env("…")` are in
    // the readers above. If either shape regresses its knobs vanish from `names`
    // and the loop below passes vacuously, so name them here.
    for knob in [
        "AGENTHUB_BASE_URL",
        "AGENTHUB_API_KEY",
        "AGENTHUB_API_KEY_FILE",
        "AGENTHUB_MCP_RESOURCES",
        "AGENTHUB_TIMEOUT_MS",
    ] {
        assert!(
            names.iter().any(|name| name == knob),
            "`{knob}` was not discovered under crates/; the env reader regressed ({names:?})"
        );
    }
    for name in &names {
        // An assignment, not merely a mention in a comment: the template's prose
        // already names every knob it explains.
        let assignment = format!("{name}=");
        assert!(
            env_example.lines().any(|line| {
                line.trim_start_matches('#')
                    .starts_with(assignment.as_str())
            }),
            "`{name}` is read from the environment but has no `{name}=` line in .env.example. \
             Add it — do not delete this assertion."
        );
        for (readme, doc) in &readmes {
            let row = format!("`{name}`");
            assert!(
                doc.contains(row.as_str()),
                "`{name}` is read from the environment but has no row in {readme}. \
                 Add it — do not delete this assertion."
            );
        }
    }
}

/// A container-side `host.docker.internal` target needs a compose mapping.
///
/// `.env.example` points `AGENTHUB_BASE_URL` at the host's agenthub. Docker
/// Desktop injects that name into every container; a plain Linux engine does
/// not, and the standalone stack then reports the bridge as unreachable and
/// registers no tools — with nothing failing at boot. The `cloud` service is the
/// process that dials it, so the mapping has to live there.
#[test]
fn a_container_host_alias_in_the_template_is_mapped_by_compose() {
    let env = read(".env.example");
    let compose = read("docker-compose.yml");
    let targeted: Vec<&str> = env
        .lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .filter(|line| line.contains("://host.docker.internal:"))
        .collect();
    if targeted.is_empty() {
        return;
    }
    let cloud = compose_service(&compose, "cloud");
    assert!(
        cloud.contains("host.docker.internal:host-gateway"),
        "`.env.example` targets the host via `{}`; inside a container that name \
         resolves only when the service maps it. Add\n\
         \x20   extra_hosts:\n\
         \x20     - \"host.docker.internal:host-gateway\"\n\
         to the `cloud` service in docker-compose.yml.",
        targeted[0]
    );
}

/// The shipped templates' `DSH_IDLE_TTL_SEC` must agree with the code default
/// and both README tables (v30 N30-1), including `docker-compose.yml` (v31
/// N31-2): a template with 120 against a 900-second default silently made every
/// `cp .env.example .env` deployment reap idle runtimes 7.5x more aggressively,
/// while `every_deployment_env_var_is_documented` only checks names, never
/// values. A bare `docker compose up` has no `.env` to fall back on, so its
/// `${DSH_IDLE_TTL_SEC:-...}` fallback is part of the same contract.
#[test]
fn template_idle_ttl_matches_the_code_default() {
    let main = read("crates/aria-agent-cloud/src/main.rs");
    let default = main
        .lines()
        .find_map(|line| {
            let call = line.split_once("env_u64(\"DSH_IDLE_TTL_SEC\", ")?.1;
            call.split_once(')').map(|(value, _)| value.trim())
        })
        .expect("main.rs has no env_u64(\"DSH_IDLE_TTL_SEC\", ...) default");
    let assignment = format!("DSH_IDLE_TTL_SEC={default}");
    assert!(
        read(".env.example")
            .lines()
            .map(str::trim)
            .any(|line| line == assignment),
        ".env.example must assign `{assignment}` to match the code default"
    );
    let compose_row = format!("DSH_IDLE_TTL_SEC: ${{DSH_IDLE_TTL_SEC:-{default}}}");
    assert!(
        compose_service(&read("docker-compose.yml"), "cloud")
            .lines()
            .map(str::trim)
            .any(|line| line == compose_row),
        "docker-compose.yml cloud service must default `{compose_row}` to match the code default"
    );
    for readme in ["README.md", "README_cn.md"] {
        let row = format!("`DSH_IDLE_TTL_SEC` | `{default}` |");
        assert!(
            read(readme).contains(&row),
            "{readme} must document `{row}` to match the code default"
        );
    }
}

/// Every `${NAME:-value}` fallback in `docker-compose.yml` must agree with the
/// matching `NAME=value` assignment in `.env.example`, so a bare
/// `docker compose up` and a `cp .env.example .env` deployment cannot silently
/// diverge (v31 N31-2). The two exceptions are intentional container-networking
/// overrides documented in compose: the filter binds loopback on a random port
/// inside the container while advertising the host-reachable address in `.env`.
#[test]
fn compose_fallbacks_match_the_env_template() {
    let env = read(".env.example");
    let env_values: Vec<(&str, &str)> = env
        .lines()
        .map(str::trim)
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| line.split_once('='))
        .collect();
    let compose = read("docker-compose.yml");
    let intentional_overrides = ["DSH_THINKING_FILTER_BIND", "DSH_THINKING_FILTER_URL"];
    let mut checked = 0;
    let mut rest = compose.as_str();
    while let Some(at) = rest.find("${") {
        let after = &rest[at + 2..];
        let Some(end) = after.find('}') else {
            break;
        };
        rest = &after[end..];
        let Some((name, fallback)) = after[..end].split_once(":-") else {
            continue;
        };
        let Some((_, env_value)) = env_values.iter().find(|(key, _)| *key == name).copied() else {
            continue;
        };
        if intentional_overrides.contains(&name) {
            continue;
        }
        checked += 1;
        assert_eq!(
            fallback, env_value,
            "docker-compose.yml defaults `{name}` to `{fallback}` while \
             .env.example assigns `{env_value}`; align the two templates \
             (or document the exception in this guard)"
        );
    }
    assert!(
        checked > 20,
        "only {checked} compose fallbacks were compared; the reader is broken"
    );
    for name in [
        "DSH_IDLE_TTL_SEC",
        "DSH_SANDBOX",
        "AGENT_EGRESS_ENFORCEMENT",
        "AGENT_ALLOW_UNENFORCED_EGRESS",
    ] {
        assert!(
            compose.contains(&format!("${{{name}:-")),
            "compose no longer defaults `{name}`; update this guard's sentinel list"
        );
    }
}

/// The thinking-filter request-rewrite knobs are operator-facing contract, so
/// they belong in `AGENTS.md` and the intranet guide too, not only in the
/// template and README tables (v30 N30-4).
#[test]
fn thinking_filter_rewrite_knobs_are_documented_in_operator_guides() {
    for knob in [
        "DSH_THINKING_FILTER_MAX_TOKENS",
        "DSH_THINKING_FILTER_REASONING_EFFORT",
        "DSH_THINKING_FILTER_STREAM_RETRIES",
    ] {
        for doc in ["AGENTS.md", "docs/intranet-deployment.md"] {
            assert!(
                read(doc).contains(knob),
                "`{knob}` is missing from {doc}; document the thinking-filter rewrite contract there"
            );
        }
    }
}

/// Both shipped templates must give the same default egress posture: copying
/// `.env.example` and running `docker compose up` cannot land on different
/// enforcement modes (v23 N23-3).
#[test]
fn the_shipped_templates_share_the_default_egress_mode() {
    let env = read(".env.example");
    let compose = read("docker-compose.yml");
    let env_value = env
        .lines()
        .map(str::trim)
        .filter(|line| !line.starts_with('#'))
        .find_map(|line| line.strip_prefix("AGENT_EGRESS_ENFORCEMENT="))
        .map(|value| value.trim().to_string())
        .expect(".env.example has no AGENT_EGRESS_ENFORCEMENT= assignment");
    let cloud = compose_service(&compose, "cloud");
    let line = cloud
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("AGENT_EGRESS_ENFORCEMENT:"))
        .expect("docker-compose.yml cloud service has no AGENT_EGRESS_ENFORCEMENT");
    let compose_default = line
        .split_once(":-")
        .and_then(|(_, rest)| rest.strip_suffix('}'))
        .expect("compose must default AGENT_EGRESS_ENFORCEMENT with ${VAR:-value}");
    assert_eq!(
        compose_default, env_value,
        "the .env template and the compose template must ship the same default egress mode"
    );
    if env_value == "off" {
        assert!(
            env.lines()
                .any(|line| line.trim() == "AGENT_ALLOW_UNENFORCED_EGRESS=1"),
            ".env.example defaults to off but does not acknowledge it"
        );
        assert!(
            cloud.lines().map(str::trim).any(|line| {
                line.starts_with("AGENT_ALLOW_UNENFORCED_EGRESS:") && line.contains(":-1}")
            }),
            "docker-compose.yml defaults to off but does not default AGENT_ALLOW_UNENFORCED_EGRESS to 1"
        );
    }
}

/// The body of one compose service (its `  <name>:` header excluded), stopping
/// at the next top-level key or sibling service.
fn compose_service(compose: &str, service: &str) -> String {
    let header = format!("  {service}:");
    let mut lines = compose.lines();
    assert!(
        lines.any(|line| line.trim_end() == header),
        "docker-compose.yml has no `{service}` service"
    );
    let mut body: Vec<&str> = Vec::new();
    for line in lines {
        if line.trim().is_empty() {
            continue;
        }
        // Service keys and top-level keys sit at two spaces or less.
        if line.len() - line.trim_start().len() <= 2 {
            break;
        }
        body.push(line);
    }
    body.join("\n")
}

/// The badge and the ADR index are the only two places that count ADRs. Both had
/// drifted (22 vs 25, and five missing rows) without any test noticing.
#[test]
fn readme_badge_matches_the_adr_directory() {
    let files = adr_files();
    assert!(
        files.len() > 20,
        "only {} ADRs were found in docs/adr; the reader is broken",
        files.len()
    );
    for readme in ["README.md", "README_cn.md"] {
        let doc = read(readme);
        let stated = badge_count(&doc, readme);
        assert_eq!(
            stated,
            files.len(),
            "{readme} badge says `docs-{stated}_ADRs` but docs/adr holds {} files. \
             Update the badge — do not delete this assertion.",
            files.len()
        );
    }
}

/// Every ADR file appears in both indexes, and no index link is dead.
#[test]
fn every_adr_is_indexed_and_no_link_is_dead() {
    let files = adr_files();
    for readme in ["README.md", "README_cn.md"] {
        let doc = read(readme);
        for file in &files {
            let link = format!("./docs/adr/{file}");
            assert!(
                doc.contains(&link),
                "{readme} does not index `{file}` (expected `{link}`). \
                 Add the row — do not delete this assertion."
            );
        }
        let mut rest = doc.as_str();
        while let Some(at) = rest.find("./docs/adr/") {
            rest = &rest[at + "./docs/adr/".len()..];
            let end = rest
                .find([')', '`', '"', ' ', '|', '>'])
                .unwrap_or(rest.len());
            let target = &rest[..end];
            if !target.ends_with(".md") {
                continue;
            }
            assert!(
                repo().join("docs/adr").join(target).is_file(),
                "{readme} links to `docs/adr/{target}`, which does not exist"
            );
        }
    }
}

/// Every `.rs` file under `dir`, recursively.
fn rust_sources(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).expect("crates/ is unreadable") {
        let path = entry.expect("crate entry").path();
        if path.is_dir() {
            out.extend(rust_sources(&path));
        } else if path.extension().map(|ext| ext == "rs").unwrap_or(false) {
            out.push(path);
        }
    }
    out
}

#[test]
fn the_env_literal_reader_sees_consts_but_not_templates() {
    let source = r#"
        pub const SEARCH_ENDPOINT_ENV: &str = "ARIA_WEB_SEARCH_URL";
        std::env::var(SEARCH_ENDPOINT_ENV);
        std::env::var("AGENT_EGRESS_MODE");
        nonempty_env("AGENTHUB_API_KEY_FILE");
        let key = format!("ARIACOMPUTE_BROWSER_IMAGE_{}", kind);
        std::env::var(&key);
        let note = "a prose string mentioning AGENT_EGRESS_ALLOW";
    "#;
    let names = deployment_env_literals(source);
    assert!(
        names.contains(&"ARIA_WEB_SEARCH_URL".to_string()),
        "{names:?}"
    );
    assert!(
        names.contains(&"AGENT_EGRESS_MODE".to_string()),
        "{names:?}"
    );
    assert!(
        names.contains(&"AGENTHUB_API_KEY_FILE".to_string()),
        "the bridge's `nonempty_env` reader must be visible: {names:?}"
    );
    assert!(
        !names
            .iter()
            .any(|n| n.starts_with("ARIACOMPUTE_BROWSER_IMAGE_")),
        "a format! template is a family, not a knob: {names:?}"
    );
    assert_eq!(names.len(), 3, "one mention per concrete knob: {names:?}");
}

/// v10 F6: the FFI crate became a thin HTTP client. ADR-0013 and `task.md`
/// still described `make_agent` / `sdk_tools` injecting an embedded runtime
/// long after that code was deleted. Text-level guard: both docs must stop
/// naming those functions and the manifest must not link the runtime crates.
#[test]
fn ffi_docs_describe_the_http_client_not_an_embedded_runtime() {
    for (doc, body) in [
        (
            "docs/adr/0013-agent-memo-integration.md",
            read("docs/adr/0013-agent-memo-integration.md"),
        ),
        ("task.md", read("task.md")),
    ] {
        for stale in ["sdk_tools", "make_agent"] {
            assert!(
                !body.contains(stale),
                "{doc} still names `{stale}` in the FFI/SDK section; the crate is a thin HTTP client"
            );
        }
    }
    let manifest = read("crates/ariacompute-agent/Cargo.toml");
    for dep in ["aria-agent-core", "aria-agent-browser", "aria-agent-memo"] {
        assert!(
            !manifest.contains(dep),
            "ariacompute-agent must not link `{dep}` (no embedded runtime)"
        );
    }
}

/// The ADR files that exist, sorted by name.
fn adr_files() -> Vec<String> {
    let mut files: Vec<String> = std::fs::read_dir(repo().join("docs/adr"))
        .expect("docs/adr is unreadable")
        .filter_map(|entry| {
            let path = entry.ok()?.path();
            let name = path.file_name()?.to_str()?.to_string();
            let markdown = path.extension().map(|ext| ext == "md").unwrap_or(false);
            markdown.then_some(name)
        })
        .collect();
    files.sort();
    files
}

/// The number the docs shield claims: `docs-<n>_ADRs`.
fn badge_count(doc: &str, readme: &str) -> usize {
    const MARKER: &str = "[docs-shield]";
    let shield = doc
        .find(MARKER)
        .unwrap_or_else(|| panic!("{readme} has no `{MARKER}` badge"));
    let rest = &doc[shield + MARKER.len()..];
    let start = rest
        .find("docs-")
        .unwrap_or_else(|| panic!("{readme} badge is not `docs-<n>_ADRs`"));
    let after = &rest[start + "docs-".len()..];
    let end = after
        .find("_ADRs")
        .unwrap_or_else(|| panic!("{readme} badge is not `docs-<n>_ADRs`"));
    after[..end]
        .parse()
        .unwrap_or_else(|_| panic!("{readme} badge count is not a number: `{}`", &after[..end]))
}

/// The path literal of every `.route("…")` call, including the multi-line form
/// used by most handlers (`.route(\n    "/v1/governance/egress-policy", …)`).
fn route_paths(source: &str) -> Vec<&str> {
    let mut paths = Vec::new();
    let mut rest = source;
    while let Some(offset) = rest.find(".route(") {
        let body = rest[offset + ".route(".len()..].trim_start_matches(char::is_whitespace);
        let Some(quoted) = body.strip_prefix('"') else {
            rest = body;
            continue;
        };
        let Some(end) = quoted.find('"') else { break };
        paths.push(&quoted[..end]);
        rest = &quoted[end + 1..];
    }
    paths
}

/// Every markdown document in the repository, except build output, the
/// plan files of other assessments kept under `.codebuddy/`, and gitignored
/// local runtime installs (their bundled npm/Node docs are not agent docs).
fn markdown_docs(root: &Path) -> Vec<PathBuf> {
    const SKIP: [&str; 7] = [
        ".git",
        "target",
        "dist",
        ".codebuddy",
        ".dsh-node",
        ".venv-dsh",
        "node_modules",
    ];
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir)
            .unwrap_or_else(|e| panic!("{} is unreadable: {e}", dir.display()))
        {
            let path = entry.expect("directory entry").path();
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if path.is_dir() {
                if !SKIP.contains(&name) {
                    stack.push(path);
                }
            } else if path.extension().and_then(|e| e.to_str()) == Some("md") {
                out.push(path);
            }
        }
    }
    out.sort();
    out
}

#[test]
fn markdown_docs_skips_gitignored_local_runtime_installs() {
    let root = tempfile::tempdir().unwrap();
    for dir in [
        "docs",
        ".dsh-node/lib/node_modules/npm/docs",
        ".venv-dsh/lib/node_modules/pkg",
        "node_modules/pkg",
    ] {
        let path = root.path().join(dir);
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("npm-audit.md"), "`/v1/keys`").unwrap();
    }
    assert_eq!(
        markdown_docs(root.path()),
        vec![root.path().join("docs/npm-audit.md")]
    );
}

fn is_path_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '/' | ':' | '{' | '}' | '.' | '?' | '*' | '-' | '_')
}

/// `/v1/…` literals mentioned on one line. Backticks, commas and sentence
/// punctuation end a literal; a query string stays attached and is removed by
/// `path_segments()` before matching.
fn documented_v1_paths(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = line;
    while let Some(offset) = rest.find("/v1/") {
        let body = &rest[offset..];
        let end = body.find(|c: char| !is_path_char(c)).unwrap_or(body.len());
        let literal = body[..end]
            .trim_end_matches(['.', ',', ';', ')', ']', '>', '`'])
            .to_string();
        if !literal.is_empty() {
            out.push(literal);
        }
        rest = &body[end..];
    }
    out
}

fn path_segments(path: &str) -> Vec<&str> {
    path.split('?')
        .next()
        .unwrap_or(path)
        .trim_matches('/')
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect()
}

/// Both router spellings (`:id`) and prose spellings (`{id}`) are placeholders;
/// a concrete id in a doc example is allowed to stand in for one as well.
fn is_parameter(segment: &str) -> bool {
    segment.starts_with(':') || (segment.starts_with('{') && segment.ends_with('}'))
}

fn matches_route(route: &str, literal: &str) -> bool {
    let expected = path_segments(route);
    let actual = path_segments(literal);
    expected.len() == actual.len()
        && expected
            .iter()
            .zip(&actual)
            .all(|(route, doc)| *route == *doc || is_parameter(route))
}

/// Explicit, reasoned exceptions — a path is skipped only when it was never
/// meant to be a cloud route.
fn is_non_route_reference(path: &str) -> bool {
    let head = path.split('?').next().unwrap_or(path);
    head.contains('*') // family shorthands: `/v1/agents/**`, `/v1/sessions*`
        || head.ends_with('/') // prefix shorthands: `/v1/agents/`
        || head == "/v1/chat/completions" // external model gateway
        || head == "/v1/messages" // external model gateway
        || head.starts_with("/v1/messages/") // external model gateway endpoints (e.g. count_tokens)
        || head == "/v1/sessions" // ADR-0009: superseded OpenAI Beta contract
        || head.starts_with("/v1/sessions/")
        || head == "/v1/publisher/status" // Sonatype Central Portal external API
}

fn check_reference_lines(label: &str, body: &str, comments_only: bool, routes: &[String]) -> usize {
    let mut checked = 0;
    for (line_no, line) in body.lines().enumerate() {
        if comments_only && !line.trim_start().starts_with("//") {
            continue;
        }
        for literal in documented_v1_paths(line) {
            if is_non_route_reference(&literal) {
                continue;
            }
            assert!(
                routes.iter().any(|route| matches_route(route, &literal)),
                "{label}:{} documents `{literal}`, which is not a registered cloud route; \
                 fix the document or add the route under crates/aria-agent-cloud/src",
                line_no + 1
            );
            checked += 1;
        }
    }
    checked
}

/// v12/v15 F4: thirteen places named `/v1/governance/policy`, which never
/// existed — the real route is `GET|PUT|PATCH /v1/governance/egress-policy`.
/// Derive the routes from their registrations instead of hard-coding them, so
/// a ghost endpoint in any document or source comment fails the build.
#[test]
fn documented_v1_paths_are_registered_routes() {
    let root = repo();
    let mut routes: Vec<String> = Vec::new();
    for source in rust_sources(&root.join("crates/aria-agent-cloud/src")) {
        let body = std::fs::read_to_string(&source)
            .unwrap_or_else(|e| panic!("{} is unreadable: {e}", source.display()));
        routes.extend(route_paths(&body).into_iter().map(str::to_string));
    }
    assert!(
        routes.len() > 60,
        "the `.route(` reader is broken: only {} routes found",
        routes.len()
    );
    assert!(
        routes
            .iter()
            .any(|route| route == "/v1/governance/egress-policy"),
        "the governance egress-policy route is no longer registered"
    );

    let mut checked = 0;
    for path in markdown_docs(&root) {
        let body = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("{} is unreadable: {e}", path.display()));
        let label = path
            .strip_prefix(&root)
            .expect("a document inside the repository")
            .display()
            .to_string();
        checked += check_reference_lines(&label, &body, false, &routes);
    }
    for path in rust_sources(&root.join("crates")) {
        let body = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("{} is unreadable: {e}", path.display()));
        let label = path
            .strip_prefix(&root)
            .expect("a source inside the repository")
            .display()
            .to_string();
        checked += check_reference_lines(&label, &body, true, &routes);
    }
    assert!(
        checked > 20,
        "the `/v1/` reader is broken: {checked} paths checked"
    );
}

#[test]
fn documented_v1_path_reader_handles_placeholders_queries_and_families() {
    let line = "`/v1/agents/{id}/a2a`, `/v1/chat/completions`, `/v1/agents/**`, \
                `/v1/agents/sessions/{id}/memory?text=x`.";
    let found = documented_v1_paths(line);
    let found: Vec<&str> = found.iter().map(String::as_str).collect();
    assert_eq!(
        found,
        [
            "/v1/agents/{id}/a2a",
            "/v1/chat/completions",
            "/v1/agents/**",
            "/v1/agents/sessions/{id}/memory?text",
        ]
    );
    assert!(matches_route(
        "/v1/agents/:agent_id/a2a",
        "/v1/agents/{id}/a2a"
    ));
    assert!(matches_route(
        "/v1/agents/sessions/:session_id/memory",
        "/v1/agents/sessions/{id}/memory?text=x"
    ));
    assert!(!matches_route(
        "/v1/governance/egress-policy",
        "/v1/governance/policy"
    ));
    assert!(!matches_route("/v1/agents/:agent_id", "/v1/agents/a/b"));
    assert!(is_non_route_reference("/v1/chat/completions"));
    assert!(is_non_route_reference("/v1/sessions/:id/runs"));
    assert!(is_non_route_reference("/v1/agents/**"));
    assert!(is_non_route_reference("/v1/publisher/status?id=dep-1"));
    assert!(!is_non_route_reference("/v1/governance/policy"));
}

/// Extract the quoted identifiers inside a single `NAME = ...` initializer.
fn quoted_strings(block: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for quote in ['"', '\''] {
        let mut rest = block;
        while let Some(start) = rest.find(quote) {
            let after = &rest[start + 1..];
            let Some(end) = after.find(quote) else {
                break;
            };
            let item = &after[..end];
            if !item.is_empty() {
                out.insert(item.to_string());
            }
            rest = &after[end + 1..];
        }
    }
    out
}

fn initializer_body(source: &str, start_marker: &str, end_marker: &str) -> String {
    let start = source
        .find(start_marker)
        .unwrap_or_else(|| panic!("no `{start_marker}` in source"));
    let after = &source[start + start_marker.len()..];
    let end = after
        .find(end_marker)
        .unwrap_or_else(|| panic!("no `{end_marker}` after `{start_marker}`"));
    after[..end].to_string()
}

/// The native bridge and the dsh Python bridge each carry a `MUTATING_TOOLS`
/// blacklist. The dsh path has no approval broker, so a tool missing from the
/// Python list would bypass approval entirely; compare the two sets directly
/// instead of relying on the "keep in sync" comment (v25 N25-3).
#[test]
fn the_two_bridge_mutating_tool_lists_stay_in_sync() {
    let rust = read("crates/aria-agent-cloud/src/hub_mcp.rs");
    let rust_body = initializer_body(&rust, "const MUTATING_TOOLS: &[&str] = &[", "];");
    let rust_tools = quoted_strings(&rust_body);
    let python = read("crates/aria-agent-dsh/src/agenthub_mcp_bridge.py");
    let python_body = initializer_body(&python, "MUTATING_TOOLS = {", "}");
    let python_tools = quoted_strings(&python_body);
    assert!(
        !rust_tools.is_empty(),
        "the Rust MUTATING_TOOLS reader found no tools"
    );
    assert_eq!(
        rust_tools, python_tools,
        "hub_mcp.rs::MUTATING_TOOLS and agenthub_mcp_bridge.py::MUTATING_TOOLS drifted; \
         update both bridges together (the dsh path has no approval broker)"
    );
}

/// v33 N33-1 / v34 N34-1: the `--network=none` recipe in
/// `docs/intranet-deployment.md` starts from `Dockerfile.sandbox-base`. That
/// base must bake Node, and both the `sandbox` and cloud runtime stages must
/// gate their Node download behind the online branch and accept
/// `DSH_BASE_IMAGE`, so an offline build makes no network request and can
/// actually be given a Node-baked base (instead of hitting a dead-end guard).
#[test]
fn the_air_gap_base_bakes_node_and_offline_skips_the_download() {
    let base = read("Dockerfile.sandbox-base");
    let dockerfile = read("Dockerfile");
    // Counting `\nARG DSH_BASE_IMAGE=` / `\nFROM ${DSH_BASE_IMAGE}` is not
    // enough (v35 N35-3): an ARG declared inside a stage is stage-local and
    // cannot be supplied by a global `--build-arg`. Each declaration must sit
    // in global scope, immediately before the FROM that consumes it, so a
    // single `--build-arg DSH_BASE_IMAGE=...` reaches both stages.
    let instructions = dockerfile_instructions(&dockerfile);
    let base_arg_positions: Vec<usize> = instructions
        .iter()
        .enumerate()
        .filter(|(_, line)| line.starts_with("ARG DSH_BASE_IMAGE="))
        .map(|(index, _)| index)
        .collect();
    assert_eq!(
        base_arg_positions.len(),
        2,
        "both the sandbox and cloud runtime stages must declare DSH_BASE_IMAGE"
    );
    for index in base_arg_positions {
        assert!(
            instructions
                .get(index + 1)
                .is_some_and(|line| line.starts_with("FROM ${DSH_BASE_IMAGE}")),
            "ARG DSH_BASE_IMAGE= must be in global scope immediately before its FROM"
        );
    }
    assert_eq!(
        instructions
            .iter()
            .filter(|line| line.starts_with("FROM ${DSH_BASE_IMAGE}"))
            .count(),
        2,
        "both the sandbox and cloud runtime stages must build from DSH_BASE_IMAGE"
    );

    let runtime_start = dockerfile
        .find("\n# ---- Runtime stage ----\n")
        .expect("Dockerfile has no runtime stage");
    let stages = [
        ("sandbox", dockerfile_stage(&dockerfile, " AS sandbox\n")),
        ("cloud runtime", &dockerfile[runtime_start..]),
    ];
    for (label, stage) in stages {
        let offline = stage
            .find("if [ \"${DSH_OFFLINE}\" = \"1\" ]; then")
            .unwrap_or_else(|| panic!("{label} stage has no DSH_OFFLINE branch"));
        let download = stage
            .find("curl -fsSL --retry 3 \"${NODE_MIRROR")
            .unwrap_or_else(|| panic!("{label} stage has no Node download"));
        assert!(
            download > offline,
            "the Node download in the {label} stage must sit inside the online branch of DSH_OFFLINE"
        );
        assert!(
            stage.contains("requires Node >= ") && stage.contains("DSH_BASE_IMAGE"),
            "DSH_OFFLINE=1 in the {label} stage must explain how to supply Node via DSH_BASE_IMAGE"
        );
        assert!(
            stage.contains("\nARG DSH_OFFLINE=0\n"),
            "the {label} stage must re-declare DSH_OFFLINE so a global --build-arg is visible"
        );
    }
    assert!(
        base.contains("/opt/dsh/bin") && base.contains("node-v${NODE_VERSION}"),
        "Dockerfile.sandbox-base must bake Node into /opt/dsh/bin"
    );
}

/// v35 N35-2: the ARG quick-reference block claimed `DSH_BASE_IMAGE` can be
/// used "to skip apt too", but only the sandbox stage gates apt behind
/// `DSH_OFFLINE`; the cloud runtime stage runs `apt-get update` unconditionally.
#[test]
fn the_dockerfile_arg_quick_ref_matches_the_cloud_apt_behavior() {
    let dockerfile = read("Dockerfile");
    assert!(
        !dockerfile.contains("to skip apt too"),
        "the ARG quick-ref must not claim the cloud runtime stage skips apt"
    );
    let runtime_start = dockerfile
        .find("\n# ---- Runtime stage ----\n")
        .expect("Dockerfile has no runtime stage");
    let cloud = &dockerfile[runtime_start..];
    assert!(
        cloud
            .lines()
            .any(|line| line.trim().starts_with("RUN apt-get update")),
        "the cloud runtime stage must run apt unconditionally"
    );
    assert!(
        dockerfile.contains("cloud runtime stage runs apt"),
        "the ARG quick-ref must state that the cloud runtime stage still runs apt"
    );
}

/// v33 N33-3 / v34 N34-2: a release must not ship a stale `docs/coverage.md`
/// snapshot. The release workflow's own gate runs the same check as CI, and
/// every publishing job (including the binary uploads in `build`) depends on
/// it.
#[test]
fn the_release_gate_checks_the_coverage_snapshot() {
    let release = read(".github/workflows/release.yml");
    assert!(
        workflow_job(&release, "coverage-snapshot")
            .contains("./scripts/coverage.sh --check-snapshot"),
        "the release coverage job must run the snapshot contract check"
    );
    for job in ["build", "images", "publish-packages"] {
        assert!(
            workflow_job(&release, job).contains("coverage-snapshot"),
            "`{job}` must wait for the coverage snapshot contract"
        );
    }
}

/// v35 N35-4: a floating compiler / `cargo-llvm-cov` pair shifts the measured
/// lines and used to block three release surfaces even with 100% coverage.
/// Pin both in CI, in the release gate and in `rust-toolchain.toml`, and keep
/// the snapshot check tolerant of minor toolchain drift.
#[test]
fn the_coverage_gate_pins_its_toolchain_pair() {
    let pin = "1.100.1";
    assert!(
        read("rust-toolchain.toml").contains(&format!("channel = \"{pin}\"")),
        "rust-toolchain.toml must pin the verified compiler version"
    );
    for file in [
        ".github/workflows/ci.yml",
        ".github/workflows/release.yml",
        ".github/workflows/publish-cargo.yml",
    ] {
        let body = read(file);
        assert!(
            !body.contains("dtolnay/rust-toolchain@stable"),
            "{file} must not use the floating stable toolchain"
        );
        assert!(
            body.contains(&format!("dtolnay/rust-toolchain@{pin}")),
            "{file} must pin the verified compiler version"
        );
    }
    let coverage = workflow_job(&read(".github/workflows/release.yml"), "coverage-snapshot");
    assert!(
        coverage.contains("tool: cargo-llvm-cov@0.9.4"),
        "the release coverage gate must pin cargo-llvm-cov"
    );
    assert!(
        read("scripts/cov_snapshot.py").contains("TOTAL_TOLERANCE_RATIO"),
        "cov_snapshot.py must tolerate small toolchain-driven line-count drift"
    );
    // v38 N38-5: the line-count tolerance must not swallow real source edits.
    assert!(
        read("scripts/cov_snapshot.py").contains("def source_fingerprint("),
        "cov_snapshot.py must pin a source fingerprint"
    );
    assert!(
        read("scripts/coverage.sh").contains("scripts/cov_snapshot.py fingerprint"),
        "coverage.sh must include the source fingerprint in the generated snapshot"
    );
}

/// v36 N36-3: registry 1.25.0 was published from main's HEAD (`7d49d8e`) before
/// tag `v1.25.0` (`e402735`) existed, so the published packages did not match
/// the release. Every publish workflow must check out an existing release tag
/// and assert HEAD == tag before touching a registry.
#[test]
fn publish_workflows_only_publish_the_verified_release_tag() {
    for name in [
        "publish-cargo.yml",
        "publish-npm.yml",
        "publish-pypi.yml",
        "publish-maven.yml",
    ] {
        let path = format!(".github/workflows/{name}");
        let body = read(&path);
        assert!(
            body.contains("ref: ${{ github.event.release.tag_name || inputs.ref }}"),
            "{path} must check out the release tag (or inputs.ref on dispatch)"
        );
        assert!(
            body.contains("git rev-parse --verify \"refs/tags/${TAG}^{commit}\""),
            "{path} must verify the tag exists before publishing"
        );
        assert!(
            body.contains("[ \"${HEAD_SHA}\" != \"${TAG_SHA}\" ]"),
            "{path} must assert checkout HEAD equals the tag commit"
        );
        assert!(
            body.contains("VERSION=\"${RELEASE_TAG#v}\""),
            "{path} must derive the published version from the verified tag"
        );
        assert!(
            !body.contains("inputs.version") && !body.contains("git describe --tags --abbrev=0"),
            "{path} must not fall back to a floating or caller-supplied version"
        );
    }
}

/// BuildKit ignores its automatic `TARGETARCH` when the Dockerfile declares
/// `ARG TARGETARCH=<default>`. Pinning `=amd64` made the arm64 release job
/// download the x64 Node tarball, so `/bin/sh` tried to run the foreign ELF as
/// a shell script (`Syntax error: ")" unexpected`). Leave the ARG undefaulted
/// and fall back to amd64 only in the shell (`${TARGETARCH:-amd64}`).
#[test]
fn target_arch_has_no_default_in_the_node_dockerfiles() {
    for file in ["Dockerfile", "Dockerfile.sandbox-base"] {
        let body = read(file);
        for line in body.lines() {
            assert!(
                !line.trim().starts_with("ARG TARGETARCH="),
                "{file} must not pin a default on TARGETARCH (breaks arm64 builds)"
            );
        }
        assert!(
            body.contains("\nARG TARGETARCH\n"),
            "{file} must declare ARG TARGETARCH so BuildKit supplies the target arch"
        );
    }
    assert_eq!(
        read("Dockerfile").matches("\nARG TARGETARCH\n").count(),
        2,
        "both the sandbox and cloud runtime stages must declare ARG TARGETARCH"
    );
}

/// v35 N35-1 / v36 N36-1: `docs/sandbox-dsh-feasibility.md` cites hand-written
/// `Dockerfile:<line>` evidence; two consecutive rounds of Dockerfile edits
/// left every citation stale (offset +8..+17). Recompute each anchor from the
/// current Dockerfile and assert the documented numbers still match. When the
/// Dockerfile moves, update the document — not this guard (v35 recommendation).
#[test]
fn feasibility_doc_dockerfile_evidence_tracks_the_current_anchors() {
    let dockerfile = read("Dockerfile");
    let doc = read("docs/sandbox-dsh-feasibility.md");
    let lines: Vec<&str> = dockerfile.lines().collect();
    let anchor = |needle: &str, last: bool| -> usize {
        let hits: Vec<usize> = lines
            .iter()
            .enumerate()
            .filter(|(_, line)| line.contains(needle))
            .map(|(index, _)| index + 1)
            .collect();
        assert!(!hits.is_empty(), "Dockerfile has no anchor `{needle}`");
        if last {
            *hits.last().unwrap()
        } else {
            hits[0]
        }
    };
    let citations = [
        (
            anchor("ARG DSH_BASE_IMAGE=debian:bookworm-slim", true),
            anchor("FROM ${DSH_BASE_IMAGE}", true),
        ),
        (
            anchor("ENV DSH_BIN=/opt/dsh/bin/dsh", false),
            anchor("DSH_HOME_ROOT=/app/.aria/dsh", false),
        ),
        (
            anchor("RUN groupadd -g ${DOCKER_GID} docker", false),
            anchor("--uid 10001 --groups docker aria", false),
        ),
        (anchor("USER aria", true), anchor("USER aria", true)),
        (
            anchor("# `dsh` is the npm CLI", false),
            anchor("&& ln -sf /opt/dsh/bin/dsh /usr/local/bin/dsh", false),
        ),
        (
            anchor("ARG DSH_OFFLINE=0", true),
            anchor("&& ln -sf /opt/dsh/bin/node /usr/local/bin/node", true),
        ),
        (
            anchor("WORKDIR /aria", false),
            anchor("WORKDIR /aria", false),
        ),
        (
            anchor("# Build-time args (all optional", false),
            anchor("#                 `DSH_OFFLINE=1` in either stage.", false),
        ),
    ];
    for (start, end) in citations {
        let expected = if start == end {
            format!("Dockerfile:{start}")
        } else {
            format!("Dockerfile:{start}-{end}")
        };
        assert!(
            doc.contains(&expected),
            "docs/sandbox-dsh-feasibility.md must cite `{expected}` (recomputed from Dockerfile)"
        );
    }
}

/// v36 N36-6: both READMEs piped `tar -xJ -C .dsh-node` without ever creating
/// `.dsh-node`, so the local dsh install snippet failed on a clean checkout.
#[test]
fn both_readmes_create_the_dsh_node_directory_before_extracting() {
    for file in ["README.md", "README_cn.md"] {
        let body = read(file);
        let needle = "mkdir -p .dsh-node\n";
        let pos = body
            .find(needle)
            .unwrap_or_else(|| panic!("{file} must create .dsh-node before extracting Node"));
        assert!(
            body[pos + needle.len()..].starts_with("curl -fsSL https://nodejs.org/dist/"),
            "{file}: mkdir -p .dsh-node must immediately precede the Node tarball download"
        );
    }
}

/// Every pinned `@deepseek-ai/dsh@<version>` spec in the shipped tree is
/// derived from the Dockerfile's `ARG DSH_NPM_SPEC` — no historical "previous
/// version" literal is written into this guard, so it cannot silently go stale
/// as upstream releases new versions (v38 N38-4 / §8.4).
#[test]
fn every_dsh_pin_is_derived_from_the_dockerfile_without_stale_literals() {
    const PREFIX: &str = "ARG DSH_NPM_SPEC=@deepseek-ai/dsh@";
    let dockerfile = read("Dockerfile");
    let pins: Vec<&str> = dockerfile
        .lines()
        .filter_map(|line| line.trim().strip_prefix(PREFIX))
        .collect();
    assert_eq!(
        pins.len(),
        2,
        "both Dockerfile dsh stages must pin DSH_NPM_SPEC"
    );
    assert_eq!(
        pins[0], pins[1],
        "both Dockerfile dsh stages must pin the same version"
    );
    let current = pins[0];
    assert!(
        current.starts_with(|c: char| c.is_ascii_digit()),
        "Dockerfile must pin a concrete dsh version, got `{current}`"
    );
    assert!(
        dockerfile.contains(&format!("default @deepseek-ai/dsh@{current}")),
        "the Dockerfile ARG quick-ref must track the current dsh pin"
    );
    assert!(
        read("scripts/offline_bundle.py").contains(&format!(
            "DEFAULT_DSH_SPEC = \"@deepseek-ai/dsh@{current}\""
        )),
        "the air-gap offline bundle must pin the same dsh version as the Dockerfile"
    );

    // Scan every shipped file that can pin a dsh version. The placeholder
    // `X.Y` in Dockerfile comments documents how to override the ARG and is
    // not a pin. `task.md` is the historical assessment log and is excluded.
    let mut files = vec![
        repo().join("Dockerfile"),
        repo().join("Dockerfile.sandbox-base"),
        repo().join(".env.example"),
        repo().join("scripts/offline_bundle.py"),
        repo().join(".github/dsh-prerelease-allowlist.json"),
    ];
    files.extend(rust_sources(&repo().join("crates")));
    files.extend(
        markdown_docs(&repo())
            .into_iter()
            .filter(|path| path.file_name().and_then(|n| n.to_str()) != Some("task.md")),
    );
    for path in files {
        let body = read_in(
            &repo(),
            path.strip_prefix(repo()).unwrap().to_str().unwrap(),
        );
        let mut cursor = body.as_str();
        while let Some(pos) = cursor.find("@deepseek-ai/dsh@") {
            let tail = &cursor[pos + "@deepseek-ai/dsh@".len()..];
            let version: String = tail
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '-' || *c == '+')
                .collect();
            assert!(
                version == current || version == "X.Y",
                "{} pins a stale dsh spec `@deepseek-ai/dsh@{version}` (current: {current})",
                path.display()
            );
            cursor = tail;
        }
    }
    for doc in [
        "README.md",
        "README_cn.md",
        "docs/sandbox-dsh-feasibility.md",
        "docs/adr/0019-dsh-runtime.md",
        "docs/adr/0030-dsh-plugin-deployment.md",
    ] {
        assert!(
            read(doc).contains(current),
            "{doc} must cite the current dsh version `{current}` derived from Dockerfile"
        );
    }
}

/// v37 N37-4: keep the A2A attachment decoder publicly callable from external
/// crates so third-party integration tests can drive the chain end-to-end.
#[test]
fn a2a_inbound_files_is_public() {
    let body = read("crates/aria-agent-cloud/src/a2a/executor.rs");
    assert!(
        body.contains("pub fn inbound_files("),
        "inbound_files must stay public for external A2A attachment callers"
    );
    assert!(
        body.contains("pub const MAX_ATTACHMENT_BYTES"),
        "the attachment size limit must be public so callers can test the boundary"
    );
}

/// v38 N38-1: the release workflow must gate the pinned dsh runtime against
/// npm dist-tags, allowing a prerelease channel only via an explicit allowlist.
#[test]
fn the_release_gate_checks_the_dsh_npm_channel() {
    let release = read(".github/workflows/release.yml");
    let dsh_channel = workflow_job(&release, "dsh-channel");
    assert!(
        dsh_channel.contains("python3 scripts/check_dsh_channel.py"),
        "dsh-channel must run the dsh release-channel check"
    );
    assert!(
        dsh_channel.contains("npm view @deepseek-ai/dsh dist-tags --json"),
        "dsh-channel must read npm dist-tags rather than hardcoding a version"
    );
    for job in ["build", "images", "publish-packages"] {
        assert!(
            workflow_job(&release, job).contains("dsh-channel"),
            "`{job}` must wait for the dsh channel gate"
        );
    }
    let allowlist = read(".github/dsh-prerelease-allowlist.json");
    assert!(
        allowlist.contains("allowed_prereleases"),
        "the prerelease allowlist must exist and document approved versions"
    );
}
