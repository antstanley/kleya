//! Deterministic four-slice namespace router and `.spaceignore` matcher.

use crate::{
    model::{SliceKind, WorkspaceName},
    shared::{classify_repo_path, RepoPath},
};

/// Built-in default `.spaceignore` patterns routing build churn and local secrets to Slice 4.
pub const DEFAULT_SPACEIGNORE_PATTERNS: [&str; 7] = [
    "**/target/",
    "**/node_modules/",
    "**/.venv/",
    "**/__pycache__/",
    "**/.pytest_cache/",
    "**/*.local",
    "**/.env.local",
];

/// Relative path of the virtual read-only OpenSSH `allowed_signers` file.
pub const VIRTUAL_ALLOWED_SIGNERS_PATH: &str = "repo/.git/kleya-space/allowed_signers";

/// Routing decision for a normalized relative path inside a mounted Space.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SliceRoute {
    /// Virtual top-level container directories (`""`, `repo`, `repo/.git`, `repo/.jj`, `ws`).
    RootVirtual,
    /// Artifacts of the workspaces of other hosts, which nobody can change here.
    ContributionReadOnly,
    /// Slice 1: files that are named by their content, and artifacts.
    UnionCas {
        /// `true` when under `artifacts/`.
        is_artifact: bool,
    },
    /// Slice 2: refs and other names that hosts merge, and `shared/`.
    Coord {
        /// `true` when path is under `shared/`, where the store decides who gets a name.
        is_shared: bool,
    },
    /// Slice 3: single-writer leased workspace checkout (`ws/<ws>/...` or `repo/.git/worktrees/<ws>/...`).
    LeasedWorkspace(WorkspaceName),
    /// Slice 4: host-local ignored scratch inside a leased workspace.
    LocalScratch(WorkspaceName),
    /// Everything in `repo/.git/` and `repo/.jj/` that no slice holds, such as hooks, locks and
    /// the index of `jj`. Every host has its own.
    HostLocal,
    /// The virtual `repo/.git/kleya-space/`, which nobody can change.
    VirtualReadOnly,
    /// Read-only fenced recovery tree under `ws/.quarantine/...`.
    QuarantineReadOnly,
    /// Direct working-tree file creation inside `repo/` outside `.git/` and `.jj/` (`NFS3ERR_ACCES`).
    ForbiddenRepoRoot,
}

impl SliceRoute {
    /// Return the corresponding [`SliceKind`] when routed to one of the four consistency slices.
    #[must_use]
    pub const fn slice_kind(&self) -> Option<SliceKind> {
        match self {
            Self::UnionCas { .. } => Some(SliceKind::UnionCas),
            Self::Coord { .. } => Some(SliceKind::Coord),
            Self::LeasedWorkspace(_) => Some(SliceKind::LeasedWorkspace),
            Self::LocalScratch(_) => Some(SliceKind::LocalScratch),
            Self::RootVirtual
            | Self::HostLocal
            | Self::VirtualReadOnly
            | Self::QuarantineReadOnly
            | Self::ContributionReadOnly
            | Self::ForbiddenRepoRoot => None,
        }
    }

    /// Whether one file may have a name in both places. The files of the repository count as one
    /// place, because Git gives a finished object its name with a link.
    #[must_use]
    pub fn allows_link_to(&self, other: &Self) -> bool {
        let is_repository = |route: &Self| {
            matches!(
                route,
                Self::HostLocal
                    | Self::UnionCas { is_artifact: false }
                    | Self::Coord { is_shared: false }
            )
        };
        self == other || is_repository(self) && is_repository(other)
    }
}

/// Compiled `.spaceignore` rule set for routing Slice 4 (`LocalScratch`) paths inside a workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpaceIgnore {
    patterns: Vec<String>,
}

impl Default for SpaceIgnore {
    fn default() -> Self {
        Self::with_defaults()
    }
}

impl SpaceIgnore {
    /// Create a rule set pre-seeded with [`DEFAULT_SPACEIGNORE_PATTERNS`].
    #[must_use]
    pub fn with_defaults() -> Self {
        Self {
            patterns: DEFAULT_SPACEIGNORE_PATTERNS
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
        }
    }

    /// Build a rule set from custom patterns (ignoring blank lines and `#` comments).
    #[must_use]
    pub fn from_patterns<I, S>(patterns: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut out = Vec::new();
        for raw in patterns {
            let trimmed = raw.as_ref().trim();
            if !trimmed.is_empty() && !trimmed.starts_with('#') {
                out.push(trimmed.to_owned());
            }
        }
        Self { patterns: out }
    }

    /// Return the configured pattern list.
    #[must_use]
    pub fn patterns(&self) -> &[String] {
        &self.patterns
    }

    /// Check whether `ws_rel_path` (relative to `ws/<ws>/`) matches any `.spaceignore` pattern.
    #[must_use]
    pub fn is_ignored(&self, ws_rel_path: &str) -> bool {
        let norm = ws_rel_path.trim_matches('/');
        if norm.is_empty() {
            return false;
        }
        let segments: Vec<&str> = norm.split('/').collect();
        for pat in &self.patterns {
            if matches_pattern(pat, norm, &segments) {
                return true;
            }
        }
        false
    }
}

fn matches_pattern(pattern: &str, path: &str, segments: &[&str]) -> bool {
    let dir_only = pattern.ends_with('/');
    let pat = pattern.trim_end_matches('/');
    if let Some(rest) = pat.strip_prefix("**/") {
        if dir_only {
            return segments.contains(&rest);
        }
        if let Some(ext) = rest.strip_prefix("*.") {
            return segments.last().is_some_and(|leaf| {
                leaf.ends_with(&format!(".{ext}")) && leaf.len() > ext.len() + 1
            });
        }
        return segments.contains(&rest);
    }
    if dir_only {
        return segments.first().is_some_and(|&first| first == pat);
    }
    if let Some(ext) = pat.strip_prefix("*.") {
        return segments
            .last()
            .is_some_and(|leaf| leaf.ends_with(&format!(".{ext}")) && leaf.len() > ext.len() + 1);
    }
    path == pat || path.starts_with(&format!("{pat}/"))
}

/// Normalize a Space-relative POSIX path by stripping leading/trailing slashes, `.` segments,
/// and resolving lexical `..` segments clamped at the mount root.
#[must_use]
pub fn normalize_rel_path(path: &str) -> String {
    let mut stack: Vec<&str> = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                let _ = stack.pop();
            }
            other => stack.push(other),
        }
    }
    stack.join("/")
}

/// Return `true` when `rel_path` is the virtual read-only `allowed_signers` file.
#[must_use]
pub fn is_virtual_allowed_signers(rel_path: &str) -> bool {
    normalize_rel_path(rel_path) == VIRTUAL_ALLOWED_SIGNERS_PATH
}

/// Directory with the artifacts that other workspaces contribute, each below its name.
pub const CONTRIBUTED_ARTIFACTS: &str = "artifacts/.ws";

/// Route a Space-relative path to its consistency slice according to `02-namespace-and-vcs.md`.
#[must_use]
pub fn route_path(rel_path: &str, ignore: &SpaceIgnore) -> SliceRoute {
    let norm = normalize_rel_path(rel_path);
    if norm.is_empty()
        || matches!(
            norm.as_str(),
            "repo" | "ws" | "repo/.git" | "repo/.jj" | "repo/.jj/repo"
        )
    {
        return SliceRoute::RootVirtual;
    }

    if norm == CONTRIBUTED_ARTIFACTS || norm.starts_with("artifacts/.ws/") {
        return SliceRoute::ContributionReadOnly;
    }

    // `artifacts/` -> Slice 1 UnionCas
    if norm == "artifacts" || norm.starts_with("artifacts/") {
        return SliceRoute::UnionCas { is_artifact: true };
    }

    // `shared/` -> Slice 2 Coord (fail-closed exclusive claims)
    if norm == "shared" || norm.starts_with("shared/") {
        return SliceRoute::Coord { is_shared: true };
    }

    // `ws/...`
    if let Some(rest) = norm.strip_prefix("ws/") {
        if rest == ".quarantine" || rest.starts_with(".quarantine/") {
            return SliceRoute::QuarantineReadOnly;
        }
        let (ws_seg, sub) = rest.split_once('/').unwrap_or((rest, ""));
        if let Ok(ws) = WorkspaceName::new(ws_seg) {
            if !sub.is_empty() && ignore.is_ignored(sub) {
                return SliceRoute::LocalScratch(ws);
            }
            return SliceRoute::LeasedWorkspace(ws);
        }
        return SliceRoute::RootVirtual;
    }

    norm.strip_prefix("repo/")
        .map_or(SliceRoute::RootVirtual, route_repo_path)
}

/// Route a path below `repo/`. Only what is known to be safe and useful on every host is in a
/// slice.
fn route_repo_path(path: &str) -> SliceRoute {
    if path == ".git/kleya-space" || path.starts_with(".git/kleya-space/") {
        return SliceRoute::VirtualReadOnly;
    }
    if path == ".git/worktrees" {
        return SliceRoute::RootVirtual;
    }
    if let Some(worktree) = path.strip_prefix(".git/worktrees/") {
        // Its locks and pointers are not stored either, but follow the same lease.
        let workspace = worktree.split('/').next().unwrap_or_default();
        let workspace = WorkspaceName::new(workspace);
        return workspace.map_or(SliceRoute::RootVirtual, SliceRoute::LeasedWorkspace);
    }
    if !path.starts_with(".git/") && !path.starts_with(".jj/") {
        return SliceRoute::ForbiddenRepoRoot;
    }
    match classify_repo_path(path) {
        RepoPath::GitObject(_) | RepoPath::GitPack { .. } | RepoPath::JjObject => {
            SliceRoute::UnionCas { is_artifact: false }
        }
        RepoPath::GitRef(_)
        | RepoPath::PackedRefs
        | RepoPath::GitConfig
        | RepoPath::JjOperationHead(_)
        | RepoPath::JjTableHead(_) => SliceRoute::Coord { is_shared: false },
        RepoPath::Worktree { .. } | RepoPath::Pointer | RepoPath::HostLocal => {
            SliceRoute::HostLocal
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes_all_four_slices_and_guardrails() {
        let ignore = SpaceIgnore::with_defaults();
        let ws = WorkspaceName::new("agent-1").unwrap();

        assert_eq!(
            route_path(&format!("repo/.git/objects/ab/{}", "c".repeat(38)), &ignore),
            SliceRoute::UnionCas { is_artifact: false }
        );
        assert_eq!(
            route_path("repo/.jj/repo/store/type", &ignore),
            SliceRoute::UnionCas { is_artifact: false }
        );
        assert_eq!(
            route_path("artifacts/.ws/agent-1/report.md", &ignore),
            SliceRoute::ContributionReadOnly
        );
        assert_eq!(
            route_path("artifacts/.ws", &ignore),
            SliceRoute::ContributionReadOnly
        );
        assert_eq!(
            route_path("artifacts/.wsx", &ignore),
            SliceRoute::UnionCas { is_artifact: true }
        );
        assert_eq!(
            route_path("artifacts/v1/kleya.tar.xz", &ignore),
            SliceRoute::UnionCas { is_artifact: true }
        );
        assert_eq!(
            route_path("repo/.git/refs/heads/main", &ignore),
            SliceRoute::Coord { is_shared: false }
        );
        assert_eq!(
            route_path("repo/.git/kleya-space/allowed_signers", &ignore),
            SliceRoute::VirtualReadOnly
        );
        assert_eq!(
            route_path("shared/tasks/claim-1", &ignore),
            SliceRoute::Coord { is_shared: true }
        );
        assert_eq!(
            route_path("ws/agent-1/src/lib.rs", &ignore),
            SliceRoute::LeasedWorkspace(ws.clone())
        );
        assert_eq!(
            route_path("repo/.git/worktrees/agent-1/index", &ignore),
            SliceRoute::LeasedWorkspace(ws.clone())
        );
        assert_eq!(
            route_path("ws/agent-1/target/debug/kleya", &ignore),
            SliceRoute::LocalScratch(ws.clone())
        );
        assert_eq!(
            route_path("ws/agent-1/web/node_modules/pkg/index.js", &ignore),
            SliceRoute::LocalScratch(ws.clone())
        );
        assert_eq!(
            route_path("ws/agent-1/.env.local", &ignore),
            SliceRoute::LocalScratch(ws)
        );
        assert_eq!(
            route_path("ws/.quarantine/agent-1@epoch-2/src/lib.rs", &ignore),
            SliceRoute::QuarantineReadOnly
        );
        assert_eq!(
            route_path("repo/README.md", &ignore),
            SliceRoute::ForbiddenRepoRoot
        );
    }

    #[test]
    fn what_no_slice_holds_stays_on_the_host() {
        let ignore = SpaceIgnore::with_defaults();
        for local in [
            "repo/.git/hooks/pre-commit",
            "repo/.git/info/exclude",
            "repo/.git/config.lock",
            "repo/.git/refs/stash",
            "repo/.git/refs/heads/main.lock",
            "repo/.git/refs/space/agent-1/main",
            "repo/.git/refs/remotes/space/agent-1/main",
            "repo/.git/logs/HEAD",
            "repo/.git/objects/info/alternates",
            "repo/.git/objects/ab/tmp_obj_x",
            "repo/.git/objects/pack/multi-pack-index",
            "repo/.jj/repo/store/git_target",
            "repo/.jj/repo/index/segments/0",
            "repo/.jj/repo/op_heads/heads/lock",
            "repo/.git/anything-new",
        ] {
            assert_eq!(route_path(local, &ignore), SliceRoute::HostLocal, "{local}");
        }
        for (shared, route) in [
            ("repo/.git/HEAD", SliceRoute::Coord { is_shared: false }),
            ("repo/.git/config", SliceRoute::Coord { is_shared: false }),
            (
                "repo/.git/packed-refs",
                SliceRoute::Coord { is_shared: false },
            ),
            (
                "repo/.jj/repo/index/type",
                SliceRoute::UnionCas { is_artifact: false },
            ),
        ] {
            assert_eq!(route_path(shared, &ignore), route, "{shared}");
        }
    }

    #[test]
    fn a_file_keeps_to_one_place() {
        let ignore = SpaceIgnore::with_defaults();
        let route = |path: &str| route_path(path, &ignore);
        let object = route(&format!("repo/.git/objects/ab/{}", "c".repeat(38)));
        assert!(route("repo/.git/objects/ab/tmp_obj_x").allows_link_to(&object));
        assert!(route("shared/a").allows_link_to(&route("shared/b")));
        for (from, to) in [
            ("shared/a", "artifacts/a"),
            ("shared/a", "repo/.git/config"),
            ("ws/a/x", "ws/b/x"),
            ("ws/a/x", "ws/a/target/x"),
            ("artifacts/a", "repo/.git/objects/x"),
        ] {
            assert!(!route(from).allows_link_to(&route(to)), "{from} {to}");
        }
    }
}
