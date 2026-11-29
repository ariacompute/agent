//! Conventions that are documented in prose, enforced here.
//!
//! Three lists exist twice — once in code or manifests, once in a document —
//! and they drifted three review rounds in a row (v4, v5, v6): a new crate that
//! never reached `requirements.md §6`, a seam catalogue that listed 14 of 54
//! keys, a coverage exclusion that never reached `docs/coverage.md`. Prose
//! cannot fail a build, so these tests read the files and assert the two sides
//! agree.
//!
//! They are deliberately text-level. When one fails the fix is almost always the
//! **document** (`requirements.md`, `docs/coverage.md`), not the assertion;
//! changing the shape of those sections means updating the readers below.

use std::path::{Path, PathBuf};

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn read(relative: &str) -> String {
    std::fs::read_to_string(repo().join(relative))
        .unwrap_or_else(|e| panic!("{relative} is unreadable: {e}"))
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
