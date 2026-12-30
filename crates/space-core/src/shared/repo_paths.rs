//! Which files of `repo/` are shared, and how.
//!
//! This is an allow-list. Git and `jj` run commands that they find in hooks and in most of their
//! config, so a file that is not known here stays on its host.

use super::{refs::is_lock, Oid, RefClass, RefName};
use crate::{
    limits::{GIT_OID_HEX_LEN, JJ_ID_HEX_LEN},
    model::WorkspaceName,
};

/// One file of a Git pack, in the order in which they are written: Git finds a pack by its index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PackPart {
    /// `.pack`
    Pack,
    /// `.rev`
    Reverse,
    /// `.idx`
    Index,
}

/// What `kleya-spaced` does with a file below `repo/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepoPath {
    /// A loose Git object. United by name.
    GitObject(Oid),
    /// Part of a Git pack. United pack by pack.
    GitPack {
        /// Hex digits in the name of the pack.
        id: String,
        /// Which of its files this is.
        part: PackPart,
    },
    /// `HEAD`, or a shared ref in a file of its own. Merged ref by ref.
    GitRef(RefName),
    /// `packed-refs`. Merged ref by ref.
    PackedRefs,
    /// The Git config, of which only some keys are shared. Merged key by key.
    GitConfig,
    /// State of a worktree, which moves with its workspace and has one writer.
    Worktree {
        /// The workspace.
        workspace: WorkspaceName,
        /// Path below `.git/worktrees/<ws>/`.
        file: String,
    },
    /// An operation, view or commit table of `jj`, or the type of one of its stores. United by
    /// name.
    JjObject,
    /// A head among the operations of `jj`, by its ID. Merged as a set.
    JjOperationHead(String),
    /// A head among the commit tables of `jj`, by its ID. Merged as a set.
    JjTableHead(String),
    /// A pointer between directories, which each host writes itself.
    Pointer,
    /// Everything else, which stays on this host.
    HostLocal,
}

/// Classify a normalized path relative to `repo/`.
#[must_use]
pub fn classify_repo_path(path: &str) -> RepoPath {
    let is_normal = |part: &str| !matches!(part, "" | "." | "..");
    if !path.split('/').all(is_normal) {
        return RepoPath::HostLocal;
    }
    if let Some(path) = path.strip_prefix(".git/") {
        return classify_git(path);
    }
    path.strip_prefix(".jj/repo/")
        .map_or(RepoPath::HostLocal, classify_jj)
}

fn classify_git(path: &str) -> RepoPath {
    match path {
        "packed-refs" => return RepoPath::PackedRefs,
        "config" => return RepoPath::GitConfig,
        "kleya-space/allowed_signers" => return RepoPath::Pointer,
        _ => {}
    }
    if let Some(object) = path.strip_prefix("objects/") {
        return classify_object(object).unwrap_or(RepoPath::HostLocal);
    }
    if let Some(path) = path.strip_prefix("worktrees/") {
        return classify_worktree(path).unwrap_or(RepoPath::HostLocal);
    }
    let name = RefName::new(path).ok();
    let shared = name.filter(|name| name.class() == RefClass::Shared);
    shared.map_or(RepoPath::HostLocal, RepoPath::GitRef)
}

fn is_hex(text: &str, len: usize) -> bool {
    text.len() == len && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn classify_object(path: &str) -> Option<RepoPath> {
    let (dir, file) = path.split_once('/')?;
    if is_hex(dir, 2) && is_hex(file, GIT_OID_HEX_LEN - 2) {
        let name = Oid::new(&format!("{dir}{file}")).ok();
        return name.map(RepoPath::GitObject);
    }
    let (id, ending) = file.strip_prefix("pack-")?.split_once('.')?;
    let part = match ending {
        "pack" => PackPart::Pack,
        "rev" => PackPart::Reverse,
        "idx" => PackPart::Index,
        _ => return None,
    };
    let is_pack = dir == "pack" && is_hex(id, GIT_OID_HEX_LEN);
    is_pack.then(|| RepoPath::GitPack {
        id: id.to_owned(),
        part,
    })
}

fn classify_worktree(path: &str) -> Option<RepoPath> {
    let (workspace, file) = path.split_once('/')?;
    let workspace = WorkspaceName::new(workspace).ok()?;
    // Submodules are whole repositories with hooks and config of their own.
    let stays = is_lock(file) || file == "config.worktree" || file.starts_with("modules/");
    if stays {
        return None;
    }
    if matches!(file, "gitdir" | "commondir") {
        return Some(RepoPath::Pointer);
    }
    Some(RepoPath::Worktree {
        workspace,
        file: file.to_owned(),
    })
}

fn classify_jj(path: &str) -> RepoPath {
    if path == "store/git_target" {
        return RepoPath::Pointer;
    }
    let Some((dir, file)) = path.rsplit_once('/') else {
        return RepoPath::HostLocal;
    };
    let stores = [
        "store",
        "op_store",
        "op_heads",
        "index",
        "submodule_store",
        "workspace_store",
    ];
    if file == "type" && stores.contains(&dir) {
        return RepoPath::JjObject;
    }
    // Locks and temporary files have other names.
    if !is_hex(file, JJ_ID_HEX_LEN) {
        return RepoPath::HostLocal;
    }
    match dir {
        "op_heads/heads" => RepoPath::JjOperationHead(file.to_owned()),
        "store/extra/heads" => RepoPath::JjTableHead(file.to_owned()),
        _ if dir.starts_with("store/") || dir.starts_with("op_store/") => RepoPath::JjObject,
        _ => RepoPath::HostLocal,
    }
}

/// Why a Git repository cannot be shared, if it cannot.
///
/// `files` are the paths of its files below `repo/`, and `config` the entries of its config with
/// keys as `git config --list` prints them.
pub fn repository_blocker<'a>(
    files: impl IntoIterator<Item = &'a str>,
    config: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Option<&'static str> {
    let by_file = files.into_iter().find_map(|path| {
        let path = path.strip_prefix(".git/")?;
        match path {
            "shallow" => Some("it is a shallow clone"),
            "objects/info/alternates" | "objects/info/http-alternates" => {
                Some("it borrows objects from another repository")
            }
            _ if path.starts_with("reftable/") => Some("it keeps its refs in a reftable"),
            _ if path.starts_with("objects/pack/") && path.ends_with(".promisor") => {
                Some("it is a partial clone")
            }
            _ => None,
        }
    });
    by_file.or_else(|| {
        config.into_iter().find_map(|(key, value)| {
            let key = key.to_ascii_lowercase();
            let is = |other: &str| value.eq_ignore_ascii_case(other);
            match key.as_str() {
                "extensions.refstorage" if !is("files") => Some("it keeps its refs in a reftable"),
                "extensions.objectformat" if !is("sha1") => Some("its objects do not use SHA-1"),
                "extensions.partialclone" => Some("it is a partial clone"),
                _ if key.starts_with("remote.") && key.ends_with(".promisor") && !is("false") => {
                    Some("it is a partial clone")
                }
                _ => None,
            }
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOCAL: RepoPath = RepoPath::HostLocal;

    #[test]
    fn git_objects_and_packs_are_shared_and_what_git_leaves_beside_them_is_not() {
        let (id, object) = ("a1".repeat(20), format!("0f/{}", "c".repeat(38)));
        let classify = |path: &str| classify_repo_path(&format!(".git/objects/{path}"));
        let name = Oid::new(&object.replace('/', "")).unwrap();
        assert_eq!(classify(&object), RepoPath::GitObject(name));
        for (ending, part) in [
            ("pack", PackPart::Pack),
            ("rev", PackPart::Reverse),
            ("idx", PackPart::Index),
        ] {
            let expected = RepoPath::GitPack {
                id: id.clone(),
                part,
            };
            assert_eq!(classify(&format!("pack/pack-{id}.{ending}")), expected);
        }
        for ending in [
            "keep", "promisor", "mtimes", "bitmap", "idx.lock", "pack.tmp",
        ] {
            assert_eq!(
                classify(&format!("pack/pack-{id}.{ending}")),
                LOCAL,
                "{ending}"
            );
        }
        for path in [
            "info/alternates",
            "info/commit-graph",
            "info/packs",
            "0f/tmp_obj_AbCdEf",
            "pack/tmp_pack_AbCdEf",
            "pack/multi-pack-index",
            "0f",
            "pack/pack-12.pack",
            "0F/aa",
        ] {
            assert_eq!(classify(path), LOCAL, "{path}");
        }
        assert_eq!(classify(&format!("0f/{}", "c".repeat(39))), LOCAL);
        assert_eq!(classify(&format!("0f/{}", "c".repeat(37))), LOCAL);
        assert_eq!(classify(&format!("other/pack-{id}.pack")), LOCAL);
    }

    #[test]
    fn nothing_that_can_run_a_command_is_shared() {
        for path in [
            ".git/hooks/post-checkout",
            ".git/hooks",
            ".git/info/attributes",
            ".git/info/exclude",
            ".git/config.lock",
            ".git/config.worktree",
            ".git/description",
            ".git/worktrees/main/config.worktree",
            ".git/worktrees/main/modules/a/hooks/x",
            ".git/worktrees/main/modules/a/config",
            ".git/modules/a/config",
            ".jj/repo/config.toml",
            ".jj/repo/config-id",
            ".jj/repo/store/config.toml",
            "README.md",
            ".git",
            "",
            ".git/refs/heads/../../hooks/x",
            ".git//config",
            "../.git/config",
            ".git/./config",
        ] {
            assert_eq!(classify_repo_path(path), LOCAL, "{path}");
        }
    }

    #[test]
    fn refs_and_worktrees_have_their_own_rules() {
        let head = |name: &str| RepoPath::GitRef(RefName::new(name).unwrap());
        assert_eq!(classify_repo_path(".git/HEAD"), head("HEAD"));
        assert_eq!(
            classify_repo_path(".git/refs/tags/v1"),
            head("refs/tags/v1")
        );
        assert_eq!(classify_repo_path(".git/packed-refs"), RepoPath::PackedRefs);
        assert_eq!(classify_repo_path(".git/config"), RepoPath::GitConfig);
        let signers = ".git/kleya-space/allowed_signers";
        assert_eq!(classify_repo_path(signers), RepoPath::Pointer);
        for path in [
            "refs/stash",
            "logs/refs/heads/main",
            "refs/heads/a.lock",
            "packed-refs.lock",
            "refs/space/ws/main",
            "refs/remotes/space/ws/main",
            "FETCH_HEAD",
            "ORIG_HEAD",
            "logs/HEAD",
            "refs",
        ] {
            assert_eq!(classify_repo_path(&format!(".git/{path}")), LOCAL, "{path}");
        }
        for file in [
            "HEAD",
            "index",
            "logs/HEAD",
            "refs/bisect/bad",
            "rebase-merge/head-name",
        ] {
            let expected = RepoPath::Worktree {
                workspace: WorkspaceName::new("dev-1").unwrap(),
                file: file.to_owned(),
            };
            assert_eq!(
                classify_repo_path(&format!(".git/worktrees/dev-1/{file}")),
                expected
            );
        }
        for (path, expected) in [
            ("dev-1/index.lock", LOCAL),
            ("dev-1/gitdir", RepoPath::Pointer),
            ("dev-1/commondir", RepoPath::Pointer),
            ("Dev 1/index", LOCAL),
            ("dev-1", LOCAL),
        ] {
            assert_eq!(
                classify_repo_path(&format!(".git/worktrees/{path}")),
                expected,
                "{path}"
            );
        }
    }

    #[test]
    fn jj_shares_what_it_names_by_content_and_its_heads() {
        let id = "0e".repeat(64);
        let classify = |path: &str| classify_repo_path(&format!(".jj/repo/{path}"));
        for path in ["store/extra", "op_store/operations", "op_store/views"] {
            assert_eq!(
                classify(&format!("{path}/{id}")),
                RepoPath::JjObject,
                "{path}"
            );
            assert_eq!(classify(&format!("{path}/.tmpAbC123")), LOCAL, "{path}");
            assert_eq!(classify(&format!("{path}/{id}0")), LOCAL, "{path}");
        }
        assert_eq!(
            classify(&format!("op_heads/heads/{id}")),
            RepoPath::JjOperationHead(id.clone())
        );
        assert_eq!(
            classify(&format!("store/extra/heads/{id}")),
            RepoPath::JjTableHead(id.clone())
        );
        for path in [
            "store/type",
            "op_store/type",
            "op_heads/type",
            "index/type",
            "submodule_store/type",
            "workspace_store/type",
        ] {
            assert_eq!(classify(path), RepoPath::JjObject, "{path}");
        }
        for path in ["index/segments", "index/op_links"] {
            assert_eq!(classify(&format!("{path}/{id}")), LOCAL, "{path}");
        }
        for path in [
            "workspace_store/index",
            "op_heads/heads/lock",
            "store/extra/heads/lock",
            "type",
        ] {
            assert_eq!(classify(path), LOCAL, "{path}");
        }
        assert_eq!(classify("store/git_target"), RepoPath::Pointer);
    }

    #[test]
    fn repositories_that_other_hosts_could_not_read_are_recognized() {
        let none: [(&str, &str); 0] = [];
        for file in [
            ".git/shallow",
            ".git/objects/info/alternates",
            ".git/reftable/tables.list",
            ".git/objects/pack/pack-1.promisor",
        ] {
            assert!(
                repository_blocker([".git/HEAD", file], none).is_some(),
                "{file}"
            );
        }
        let usual = [".git/objects/pack/pack-1.pack", ".git/x.promisor"];
        let config = [("remote.origin.url", "x"), ("x.promisor", "true")];
        assert_eq!(repository_blocker(usual, config), None);
        for (key, value, is_blocked) in [
            ("extensions.refStorage", "reftable", true),
            ("extensions.refstorage", "files", false),
            ("extensions.objectformat", "sha256", true),
            ("extensions.objectformat", "SHA1", false),
            ("extensions.relativeworktrees", "true", false),
            ("extensions.partialclone", "origin", true),
            ("remote.origin.promisor", "true", true),
            ("remote.origin.promisor", "false", false),
        ] {
            let found = repository_blocker([".git/HEAD"], [("core.bare", "true"), (key, value)]);
            assert_eq!(found.is_some(), is_blocked, "{key}={value}");
        }
    }
}
