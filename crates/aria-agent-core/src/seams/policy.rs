//! Deployment-wide sandbox policy: one mode, one root directory.
//!
//! dsh keeps `ctx.sandboxPolicy` as a **core** seam precisely so bash and fs can
//! never be restricted to different roots. [`SandboxPolicy`] is the single place
//! that answers two questions:
//!
//! 1. may this tool run at all under the current [`PermissionPreset`]?
//! 2. is this path inside the workspace root (after normalization + symlink
//!    resolution)?
//!
//! Both answers fail closed ([`PolicyError`]).

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

/// Three permission presets, mirroring dsh's `permissionPresets`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PermissionPreset {
    /// No mutations at all: reads, listing, search and memory lookups only.
    ReadOnly,
    /// Writes allowed, but only inside the configured root.
    #[default]
    WorkspaceWrite,
    /// No path restriction (still no implicit approval for destructive tools).
    FullAccess,
}

impl PermissionPreset {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().replace('-', "_").as_str() {
            "read_only" | "readonly" | "read" => Some(Self::ReadOnly),
            "workspace_write" | "workspace" | "write" => Some(Self::WorkspaceWrite),
            "danger_full_access" | "full_access" | "full" => Some(Self::FullAccess),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ReadOnly => "read_only",
            Self::WorkspaceWrite => "workspace_write",
            Self::FullAccess => "danger_full_access",
        }
    }

    /// Whether mutating tools are permitted at all.
    pub fn allows_mutation(&self) -> bool {
        !matches!(self, Self::ReadOnly)
    }

    /// Whether the preset skips the approval round-trip for mutating tools.
    ///
    /// `ReadOnly` never reaches this because mutation is refused earlier.
    pub fn auto_approves_mutation(&self) -> bool {
        matches!(self, Self::FullAccess)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PolicyError {
    #[error("path escapes the workspace root: {0}")]
    Escape(String),
    #[error("path is not valid UTF-8")]
    NotUtf8,
    #[error("workspace root is not configured")]
    NoRoot,
    #[error("permission preset `{preset}` forbids `{tool}`")]
    Denied { tool: String, preset: &'static str },
    #[error("invalid policy: {0}")]
    Invalid(String),
}

/// Tools that never mutate state and are allowed under every preset.
const READ_ONLY_PREFIXES: &[&str] = &[
    "fs_read",
    "fs_list",
    "fs_stat",
    "memo_",
    "skill_",
    "web_",
    "todo_read",
    "plan_get",
    "job_output",
    "job_list",
    // Only the read-only members of the orchestration families: creating a team,
    // claiming a task or scheduling a job are mutations and need the write preset.
    "team_status",
    "team_list",
    "subagent_list",
    "schedule_list",
    "ask_user",
];

/// Read-only agentmem tools that the agentskill manuals rely on, as advertised
/// through the agenthub MCP bridge. The shortlist is a set of `(agentmem
/// resource, tool)` pairs: a tool name alone never grants read-only status to a
/// non-agentmem resource, and never add `hub__` itself as a prefix (that would
/// auto-approve the mutating bridge tools under a write preset).
const READ_ONLY_HUB_MCP_TOOLS: &[&str] = &[
    "search_terms",
    "graph_retrieve",
    "read_knowledge",
    "query",
    "neighbors",
    "path",
    "check_answerable",
];

/// The canonical agentmem resource is always trusted for the shortlist;
/// namespaced agentmem ids have to be listed explicitly in
/// `AGENTHUB_MCP_RESOURCES`.
const CANONICAL_HUB_MCP_RESOURCE: &str = "agentmem";

/// dsh's MCP server name, occasionally prefixed onto tool names by the harness.
const HUB_MCP_SERVER_PREFIX: &str = "mcp__agenthub__";

/// The bridge escapes punctuation in resource ids when forming tool names
/// (`-` → `_d`, `_` → `_u`, `.` → `_p`); keep the shortlist in the same space.
fn escape_hub_mcp_resource(id: &str) -> String {
    id.replace('_', "_u").replace('-', "_d").replace('.', "_p")
}

/// Whether an escaped resource segment is the canonical `agentmem` id or a
/// namespace-prefixed agentmem id. Checking the escaped form makes the three
/// namespace separators (`_`, `_u`, `_d`, `_p`) distinguishable from a raw id
/// that merely ends in `_dagentmem`, which escapes to `..._udagentmem`.
fn is_agentmem_resource(escaped: &str) -> bool {
    escaped == CANONICAL_HUB_MCP_RESOURCE
        || escaped
            .strip_suffix(CANONICAL_HUB_MCP_RESOURCE)
            .is_some_and(|prefix| {
                !prefix.is_empty()
                    && ["_", "_u", "_d", "_p"]
                        .iter()
                        .any(|sep| prefix.ends_with(sep))
            })
}

/// The read-only hub MCP shortlist, defined as `(resource, tool)` pairs rather
/// than `trusted resource ids × tool names`. Listing a non-agentmem resource in
/// `AGENTHUB_MCP_RESOURCES` binds its tools but never grants its `query`/`path`
/// (or similarly named) tools an approval bypass (v26 N26-1).
#[derive(Debug, Clone, PartialEq, Eq)]
struct HubMcpReadOnly {
    pairs: BTreeMap<String, BTreeSet<&'static str>>,
    /// The dsh Python bridge advertises bare tool names only when exactly one
    /// resource is bound. Setting this flag requires that sole resource to be
    /// an explicitly pinned agentmem id, so a bare `query` cannot come from a
    /// non-agentmem resource (v26 N26-2).
    bare_agentmem: bool,
}

impl HubMcpReadOnly {
    fn canonical() -> Self {
        let mut pairs = BTreeMap::new();
        pairs.insert(
            CANONICAL_HUB_MCP_RESOURCE.to_string(),
            READ_ONLY_HUB_MCP_TOOLS.iter().copied().collect(),
        );
        Self {
            pairs,
            bare_agentmem: false,
        }
    }

    fn with_resources(mut self, resources: impl IntoIterator<Item = String>) -> Self {
        let ids: Vec<String> = resources
            .into_iter()
            .map(|id| id.trim().to_string())
            .filter(|id| !id.is_empty())
            .collect();
        for id in &ids {
            let escaped = escape_hub_mcp_resource(id);
            if is_agentmem_resource(&escaped) {
                self.pairs
                    .entry(escaped)
                    .or_default()
                    .extend(READ_ONLY_HUB_MCP_TOOLS.iter().copied());
            }
        }
        self.bare_agentmem =
            ids.len() == 1 && is_agentmem_resource(&escape_hub_mcp_resource(&ids[0]));
        self
    }

    fn is_read_only(&self, tool: &str) -> bool {
        let tool = tool.strip_prefix(HUB_MCP_SERVER_PREFIX).unwrap_or(tool);
        if let Some(rest) = tool.strip_prefix("hub__") {
            let mut parts = rest.split("__");
            if let (Some(resource), Some(name)) = (parts.next(), parts.next()) {
                if parts.next().is_none() {
                    return self
                        .pairs
                        .get(resource)
                        .is_some_and(|tools| tools.contains(name));
                }
            }
            return false;
        }
        self.bare_agentmem && READ_ONLY_HUB_MCP_TOOLS.contains(&tool)
    }
}

/// Read `AGENTHUB_MCP_RESOURCES` as the explicit bound-resource list.
fn hub_mcp_resources_from_env() -> Vec<String> {
    std::env::var("AGENTHUB_MCP_RESOURCES")
        .ok()
        .map(|raw| {
            raw.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// The single source of truth for mode + root + hub MCP read-only shortlist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxPolicy {
    root: PathBuf,
    preset: PermissionPreset,
    hub_mcp_read_only: HubMcpReadOnly,
}

impl Default for SandboxPolicy {
    fn default() -> Self {
        let root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        Self {
            root,
            preset: PermissionPreset::default(),
            hub_mcp_read_only: HubMcpReadOnly::canonical(),
        }
    }
}

impl SandboxPolicy {
    /// Build a policy, resolving the root once (so later symlink games cannot
    /// change what "the workspace" means).
    pub fn new(root: impl AsRef<Path>, preset: PermissionPreset) -> Result<Self, PolicyError> {
        let raw = root.as_ref();
        if raw.as_os_str().is_empty() {
            return Err(PolicyError::NoRoot);
        }
        let canonical = raw.canonicalize().unwrap_or_else(|_| raw.to_path_buf());
        if !canonical.is_absolute() {
            return Err(PolicyError::Invalid(format!(
                "root must be absolute: {}",
                canonical.display()
            )));
        }
        Ok(Self {
            root: canonical,
            preset,
            hub_mcp_read_only: HubMcpReadOnly::canonical(),
        })
    }

    /// Convenience: a workspace-write policy rooted at `root`.
    pub fn workspace(root: impl AsRef<Path>) -> Result<Self, PolicyError> {
        Self::new(root, PermissionPreset::WorkspaceWrite)
    }

    /// Add explicitly configured MCP resource ids to the read-only shortlist.
    /// Only the canonical `agentmem` id and explicitly listed
    /// agentmem-namespaced ids contribute `(resource, tool)` pairs; non-agentmem
    /// ids never inherit the shortlist, and bare names are admitted only when a
    /// single agentmem id is pinned. Resources learned from
    /// `/api/resources?kind=mcp` or A2A message metadata are **not** trusted:
    /// an empty allow-list widens the tool surface, never the approval bypass
    /// (v24 N24-3, v25 N25-4, v26 N26-1/N26-2).
    pub fn with_hub_mcp_resources(mut self, resources: impl IntoIterator<Item = String>) -> Self {
        self.hub_mcp_read_only = self.hub_mcp_read_only.with_resources(resources);
        self
    }

    /// Read `AGENTHUB_MCP_RESOURCES` as the explicit bound-resource list. An
    /// empty value means discovery is open, but does not extend read-only
    /// status to discovered resources.
    pub fn with_hub_mcp_resources_from_env(self) -> Self {
        self.with_hub_mcp_resources(hub_mcp_resources_from_env())
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn preset(&self) -> PermissionPreset {
        self.preset
    }

    /// Read-only classification with this policy's `(resource, tool)` shortlist.
    pub fn is_read_only_tool(&self, tool: &str) -> bool {
        is_read_only_prefix(tool) || self.hub_mcp_read_only.is_read_only(tool)
    }

    /// Whether `tool` may run under this preset (no approval involved).
    pub fn check_tool(&self, tool: &str) -> Result<(), PolicyError> {
        if self.preset.allows_mutation() || self.is_read_only_tool(tool) {
            return Ok(());
        }
        Err(PolicyError::Denied {
            tool: tool.to_string(),
            preset: self.preset.as_str(),
        })
    }

    /// Normalize `requested` against the root and reject any escape.
    ///
    /// Normalization is lexical (`..` is resolved without touching the
    /// filesystem), then the *existing* prefix is canonicalized so a symlink
    /// pointing outside the root is still rejected.
    pub fn resolve_path(&self, requested: &str) -> Result<PathBuf, PolicyError> {
        if requested.trim().is_empty() {
            return Err(PolicyError::Invalid("empty path".into()));
        }
        let candidate = Path::new(requested);
        let joined = if candidate.is_absolute() {
            candidate.to_path_buf()
        } else {
            self.root.join(candidate)
        };
        let normalized = normalize(&joined);
        if !normalized.starts_with(&self.root) {
            return Err(PolicyError::Escape(requested.to_string()));
        }
        // Symlink escape: canonicalize the deepest existing ancestor.
        let mut probe = normalized.as_path();
        let mut suffix: Vec<&std::ffi::OsStr> = Vec::new();
        loop {
            if let Ok(real) = probe.canonicalize() {
                let real = suffix.iter().rev().fold(real, |acc, part| acc.join(part));
                if !real.starts_with(&self.root) {
                    return Err(PolicyError::Escape(requested.to_string()));
                }
                return Ok(real);
            }
            // `normalized` starts with the canonicalized `self.root`, so the
            // walk always reaches it (with a file name) before `parent()` or
            // `file_name()` can be `None`.
            let parent = probe.parent().expect("root ancestor is canonicalizable");
            let name = probe.file_name().expect("non-root path has a file name");
            suffix.push(name);
            probe = parent;
        }
    }
}

/// Lexically resolve `.` / `..` without I/O.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::ParentDir => {
                out.pop();
            }
            // `.` carries no path information; see `resolve_path("./file")`.
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn is_read_only_prefix(tool: &str) -> bool {
    READ_ONLY_PREFIXES.iter().any(|p| {
        if let Some(stripped) = p.strip_suffix('_') {
            tool == stripped || tool.starts_with(p)
        } else {
            tool == *p
        }
    })
}

/// Tool-name based read-only classification (stable tool prefixes, ADR-0016),
/// trusting only the canonical `agentmem` resource and the explicit
/// `AGENTHUB_MCP_RESOURCES` binding. Callers with a deployment policy should use
/// [`SandboxPolicy::is_read_only_tool`] so the same shortlist is shared.
pub fn is_read_only_tool(tool: &str) -> bool {
    is_read_only_prefix(tool)
        || HubMcpReadOnly::canonical()
            .with_resources(hub_mcp_resources_from_env())
            .is_read_only(tool)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn policy() -> SandboxPolicy {
        SandboxPolicy::new(std::env::temp_dir(), PermissionPreset::WorkspaceWrite).unwrap()
    }

    #[test]
    fn presets_parse_and_roundtrip() {
        for (raw, want) in [
            ("read_only", PermissionPreset::ReadOnly),
            ("readonly", PermissionPreset::ReadOnly),
            ("workspace-write", PermissionPreset::WorkspaceWrite),
            ("danger-full-access", PermissionPreset::FullAccess),
        ] {
            assert_eq!(PermissionPreset::parse(raw), Some(want), "{raw}");
            assert_eq!(PermissionPreset::parse(want.as_str()), Some(want));
        }
        assert_eq!(PermissionPreset::parse(""), None);
        assert_eq!(PermissionPreset::parse("nope"), None);
        assert!(!PermissionPreset::ReadOnly.allows_mutation());
        assert!(PermissionPreset::WorkspaceWrite.allows_mutation());
        assert!(!PermissionPreset::WorkspaceWrite.auto_approves_mutation());
        assert!(PermissionPreset::FullAccess.auto_approves_mutation());
    }

    #[test]
    fn read_only_preset_denies_mutating_tools() {
        let p = SandboxPolicy::new(std::env::temp_dir(), PermissionPreset::ReadOnly).unwrap();
        assert!(p.check_tool("fs_read").is_ok());
        assert!(p.check_tool("memo_store").is_ok());
        assert!(matches!(
            p.check_tool("fs_write"),
            Err(PolicyError::Denied { .. })
        ));
        assert!(matches!(
            p.check_tool("shell"),
            Err(PolicyError::Denied { .. })
        ));
    }

    #[test]
    fn workspace_write_allows_mutation() {
        let p = policy();
        assert!(p.check_tool("fs_write").is_ok());
        assert!(p.check_tool("shell").is_ok());
    }

    #[test]
    fn relative_paths_resolve_under_root() {
        let p = policy();
        let got = p.resolve_path("nested/file.txt").unwrap();
        assert!(got.starts_with(p.root()));
        assert!(got.ends_with("nested/file.txt"));
    }

    #[test]
    fn parent_traversal_is_rejected() {
        let p = policy();
        assert!(matches!(
            p.resolve_path("../escape.txt"),
            Err(PolicyError::Escape(_))
        ));
        assert!(matches!(
            p.resolve_path("a/../../escape.txt"),
            Err(PolicyError::Escape(_))
        ));
    }

    #[test]
    fn absolute_path_outside_root_is_rejected() {
        let p = policy();
        #[cfg(windows)]
        let outside = "C:\\Windows\\win.ini";
        #[cfg(not(windows))]
        let outside = "/etc/passwd";
        assert!(matches!(
            p.resolve_path(outside),
            Err(PolicyError::Escape(_))
        ));
    }

    #[test]
    fn empty_and_relative_root_are_rejected() {
        assert_eq!(
            SandboxPolicy::new("", PermissionPreset::ReadOnly).unwrap_err(),
            PolicyError::NoRoot
        );
        assert!(matches!(
            SandboxPolicy::new("relative/missing/root", PermissionPreset::ReadOnly),
            Err(PolicyError::Invalid(_))
        ));
    }

    #[test]
    fn empty_request_and_dot_components_are_handled() {
        let p = policy();
        assert!(matches!(
            p.resolve_path("   "),
            Err(PolicyError::Invalid(_))
        ));
        assert_eq!(
            normalize(Path::new("./file.txt")),
            PathBuf::from("file.txt")
        );
        assert_eq!(
            normalize(&p.root().join("./file.txt")),
            p.root().join("file.txt")
        );
        assert_eq!(
            p.resolve_path("./file.txt").unwrap(),
            p.root().join("file.txt")
        );
    }

    #[test]
    fn read_only_classification() {
        assert!(is_read_only_tool("fs_read"));
        assert!(is_read_only_tool("fs_list"));
        assert!(is_read_only_tool("memo_search"));
        assert!(is_read_only_tool("web_fetch"));
        assert!(is_read_only_tool("todo_read"));
        assert!(is_read_only_tool("team_status"));
        assert!(is_read_only_tool("subagent_list"));
        assert!(is_read_only_tool("schedule_list"));
        assert!(!is_read_only_tool("fs_write"));
        assert!(!is_read_only_tool("shell"));
        assert!(!is_read_only_tool("job_start"));
        // Orchestration that mutates needs the write preset.
        assert!(!is_read_only_tool("team_create"));
        assert!(!is_read_only_tool("team_claim"));
        assert!(!is_read_only_tool("team_complete"));
        assert!(!is_read_only_tool("subagent_run"));
        assert!(!is_read_only_tool("schedule_add"));
        // agenthub MCP tools: only the seven agentskill read-only tools on the
        // canonical `agentmem` resource are admitted by name alone.
        for tool in [
            "search_terms",
            "graph_retrieve",
            "read_knowledge",
            "query",
            "neighbors",
            "path",
            "check_answerable",
        ] {
            assert!(
                is_read_only_tool(&format!("hub__agentmem__{tool}")),
                "{}",
                tool
            );
        }
        // A same-named tool on another resource must not inherit read-only
        // status (no approval bypass by short-name or suffix collision).
        for resource in [
            "other",
            "evilagentmem",
            "agentmemdb",
            "evil_dagentmem",
            "ns_d_mcp_d_agentmem",
        ] {
            for tool in ["query", "search_terms", "path"] {
                assert!(
                    !is_read_only_tool(&format!("hub__{resource}__{tool}")),
                    "{tool} on {resource} must need approval"
                );
            }
        }
        // Mutating bridge tools must stay non-read-only (no approval bypass).
        for tool in [
            "put_knowledge",
            "put_graph_node",
            "append_graph_edge",
            "run_computation",
            "rebuild_graph_index",
        ] {
            assert!(
                !is_read_only_tool(&format!("hub__agentmem__{tool}")),
                "{}",
                tool
            );
        }
        // A crafted name with an extra `__` must not be classified as read-only.
        assert!(!is_read_only_tool(
            "hub__agentmem__put_knowledge__search_terms"
        ));
        assert!(!is_read_only_tool("hub__agentmem__search_terms_extra"));
    }

    /// An empty `AGENTHUB_MCP_RESOURCES` discovers every MCP resource the
    /// credential can see, but only the canonical `agentmem` id and ids the
    /// operator listed explicitly may use the read-only shortlist. A suffix
    /// collision like `evil_dagentmem` (v24 N24-3) must stay denied even when a
    /// namespaced `agentmem` is explicitly trusted (v25 N25-4).
    #[test]
    fn read_only_hub_shortlist_requires_an_explicitly_trusted_resource() {
        let base = policy();
        assert!(base.is_read_only_tool("hub__agentmem__query"));
        assert!(
            !base.is_read_only_tool("hub__ns_d_mcp_d_agentmem__query"),
            "a discovered namespaced resource cannot self-grant the bypass"
        );
        let read_only =
            SandboxPolicy::new(std::env::temp_dir(), PermissionPreset::ReadOnly).unwrap();
        assert!(read_only.check_tool("hub__agentmem__query").is_ok());
        assert!(
            read_only.check_tool("hub__evil_dagentmem__query").is_err(),
            "suffix collision must be denied under read-only"
        );

        let trusted = base
            .clone()
            .with_hub_mcp_resources(["ns-mcp-agentmem".to_string()]);
        assert!(trusted.is_read_only_tool("hub__ns_dmcp_dagentmem__query"));
        assert!(
            !trusted.is_read_only_tool("hub__evil_dagentmem__query"),
            "suffix collision must not be admitted implicitly"
        );
        assert!(
            !trusted.is_read_only_tool("hub__ns_dmcp_dagentmem__put_knowledge"),
            "mutating tools never join the shortlist"
        );
        assert_eq!(escape_hub_mcp_resource("a.b_c-d"), "a_pb_uc_dd");
    }

    /// N26-1: an explicit resource id is a tool-surface binding, not a grant of
    /// the agentmem shortlist. Listing a non-agentmem resource must not make its
    /// `query` / `path` / `search_terms` tools read-only.
    #[test]
    fn listed_non_agentmem_resources_do_not_inherit_the_shortlist() {
        let p = SandboxPolicy::new(std::env::temp_dir(), PermissionPreset::ReadOnly)
            .unwrap()
            .with_hub_mcp_resources(["other".to_string(), "crm".to_string()]);
        for tool in ["query", "path", "search_terms", "graph_retrieve"] {
            assert!(
                !p.is_read_only_tool(&format!("hub__other__{tool}")),
                "{tool} on a non-agentmem resource must need approval"
            );
        }
        assert!(p.check_tool("hub__other__query").is_err());
        assert!(p.check_tool("hub__other__path").is_err());
        assert!(p.check_tool("hub__other__put_knowledge").is_err());
        assert!(p.is_read_only_tool("hub__agentmem__query"));
        // Two resources are bound, so the bridge uses namespaced names and bare
        // names are never admitted.
        assert!(!p.is_read_only_tool("query"));
    }

    /// N26-2: the dsh Python bridge emits bare tool names only when exactly one
    /// resource is bound. Those bare names are read-only only when that sole
    /// resource is an agentmem resource; a sole non-agentmem resource or an
    /// open discovery list must not inherit the bypass.
    #[test]
    fn bare_dsh_tool_names_need_a_sole_agentmem_resource() {
        let pinned = SandboxPolicy::new(std::env::temp_dir(), PermissionPreset::ReadOnly)
            .unwrap()
            .with_hub_mcp_resources(["agentmem".to_string()]);
        for tool in READ_ONLY_HUB_MCP_TOOLS {
            assert!(pinned.is_read_only_tool(tool), "{tool}");
            assert!(
                pinned.is_read_only_tool(&format!("{HUB_MCP_SERVER_PREFIX}{tool}")),
                "{HUB_MCP_SERVER_PREFIX}{tool}"
            );
            assert!(pinned.check_tool(tool).is_ok(), "{tool}");
        }
        assert!(!pinned.is_read_only_tool("put_knowledge"));
        assert!(!pinned.is_read_only_tool("hub__agentmem__put_knowledge__query"));

        let other = SandboxPolicy::new(std::env::temp_dir(), PermissionPreset::ReadOnly)
            .unwrap()
            .with_hub_mcp_resources(["other".to_string()]);
        assert!(!other.is_read_only_tool("query"));
        assert!(other.check_tool("query").is_err());

        let discovered = SandboxPolicy::new(std::env::temp_dir(), PermissionPreset::ReadOnly)
            .unwrap()
            .with_hub_mcp_resources(Vec::<String>::new());
        assert!(!discovered.is_read_only_tool("query"));
        assert!(discovered.check_tool("query").is_err());
    }

    /// The deployment policy reads the same `AGENTHUB_MCP_RESOURCES` allow-list
    /// as the bridge: agentmem ids gain the shortlist, discovered ones do not.
    #[test]
    fn env_hub_resources_extend_the_trust_set() {
        static ENV_LOCK: Mutex<()> = Mutex::new(());
        let _guard = ENV_LOCK.lock().unwrap();
        fn with_hub_env(value: &str, f: impl FnOnce()) {
            let saved = std::env::var("AGENTHUB_MCP_RESOURCES").ok();
            std::env::set_var("AGENTHUB_MCP_RESOURCES", value);
            f();
            match saved {
                Some(value) => std::env::set_var("AGENTHUB_MCP_RESOURCES", value),
                None => std::env::remove_var("AGENTHUB_MCP_RESOURCES"),
            }
        }
        // Nest two values so both the `Some` and `None` restore arms run
        // regardless of the ambient environment.
        std::env::remove_var("AGENTHUB_MCP_RESOURCES");
        with_hub_env("sentinel", || {
            let unrelated = SandboxPolicy::new(std::env::temp_dir(), PermissionPreset::ReadOnly)
                .unwrap()
                .with_hub_mcp_resources_from_env();
            assert!(!unrelated.is_read_only_tool("hub__ns_dmcp_dagentmem__query"));
            with_hub_env(" ns-mcp-agentmem , other ", || {
                let policy = SandboxPolicy::new(std::env::temp_dir(), PermissionPreset::ReadOnly)
                    .unwrap()
                    .with_hub_mcp_resources_from_env();
                assert!(policy.is_read_only_tool("hub__ns_dmcp_dagentmem__query"));
                assert!(!policy.is_read_only_tool("hub__evil_dagentmem__query"));
                assert!(!policy.is_read_only_tool("hub__other__query"));
                assert!(is_read_only_tool("hub__ns_dmcp_dagentmem__query"));
                assert!(!is_read_only_tool("hub__other__query"));
                assert!(!is_read_only_tool("query"));
            });
            with_hub_env("agentmem", || {
                let policy = SandboxPolicy::new(std::env::temp_dir(), PermissionPreset::ReadOnly)
                    .unwrap()
                    .with_hub_mcp_resources_from_env();
                assert!(policy.is_read_only_tool("query"));
                assert!(is_read_only_tool("query"));
                assert!(!is_read_only_tool("put_knowledge"));
            });
        });
    }
}
