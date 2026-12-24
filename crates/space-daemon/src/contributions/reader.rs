//! Asks Git and `jj` about the repository as a snapshot has captured it, and remembers the answers
//! for the next one.

use super::tools::{check_jj, JjState, RepoTools};
use space_core::{model::WorkspaceName, shared::Oid, Result, SpaceError};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Mutex, MutexGuard, PoisonError},
};

/// What somebody on this host uses of the repository.
#[derive(Debug, Clone, Default)]
pub struct Tips {
    /// Objects that refs name. They lead to others.
    pub refs: BTreeSet<Oid>,
    /// Objects in the index of a worktree: one for each file of a commit.
    pub staged: BTreeSet<Oid>,
}

impl Tips {
    /// Whether `oid` is one of them.
    #[must_use]
    pub fn contains(&self, oid: &Oid) -> bool {
        self.refs.contains(oid) || self.staged.contains(oid)
    }
}

#[derive(Default)]
struct Answers {
    /// Every object that these lead to is known to be this host's own, or is marked as needed.
    tips: Tips,
    /// What each workspace was at an operation. Operations never change.
    states: BTreeMap<WorkspaceName, BTreeMap<String, JjState>>,
}

/// What Git and `jj` have said since the daemon was started.
#[derive(Default)]
pub struct RepoReader(Mutex<Answers>);

impl RepoReader {
    fn answers(&self) -> MutexGuard<'_, Answers> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The state of `workspace` at each of `operations`. Without `tools`, because the Space is not
    /// mounted, only what was asked before is known. The inner error says why the installed `jj`
    /// cannot be used.
    pub async fn jj_states(
        &self,
        tools: Option<&RepoTools>,
        workspace: &WorkspaceName,
        operations: &BTreeSet<String>,
    ) -> Result<std::result::Result<BTreeMap<String, JjState>, String>> {
        let mut states = {
            let answers = self.answers();
            let known = answers.states.get(workspace).cloned();
            known.unwrap_or_default()
        };
        states.retain(|operation, _| operations.contains(operation));
        for operation in operations {
            if states.contains_key(operation) {
                continue;
            }
            let Some(tools) = tools else {
                return Err(SpaceError::Conflict {
                    reason: "the jj repository cannot be read while the Space is not mounted"
                        .into(),
                });
            };
            if let Err(reason) = check_jj().await {
                return Ok(Err(reason));
            }
            let state = tools.jj_state(workspace, operation).await?;
            states.insert(operation.clone(), state);
        }
        debug_assert_eq!(states.len(), operations.len());
        let mut answers = self.answers();
        answers.states.insert(workspace.clone(), states.clone());
        Ok(Ok(states))
    }

    /// Objects that `tips` lead to and the refs among earlier ones did not, or `None` if that is
    /// not known. Those that only the index of a worktree has named may be among them again.
    pub async fn new_objects(
        &self,
        tools: Option<&RepoTools>,
        tips: &Tips,
    ) -> Option<BTreeSet<Oid>> {
        let known = self.answers().tips.clone();
        let all = tips.refs.iter().chain(&tips.staged);
        // Large repositories have a hundred thousand files, and Git looks up each name.
        let new: BTreeSet<Oid> = all.filter(|oid| !known.contains(oid)).copied().collect();
        if new.is_empty() {
            return Some(BTreeSet::new());
        }
        let mut known = known.refs;
        let tools = tools?;
        let found = async {
            // Git may have deleted some of them since, if no ref needs them any more.
            for missing in tools.missing_objects(&known).await? {
                known.remove(&missing);
            }
            tools.objects_of(&new, &known).await
        };
        match found.await {
            Ok(objects) => Some(objects),
            Err(error) => {
                tracing::warn!(%error, "which objects the branches need is not known");
                None
            }
        }
    }

    /// Note that every object of other hosts that `tips` lead to is marked as needed.
    pub fn note_tips(&self, tips: Tips) {
        self.answers().tips = tips;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{path::Path, process::Command, sync::Arc, time::Duration};

    fn git(repo: &Path, script: &str) -> BTreeSet<Oid> {
        let mut command = Command::new("bash");
        command.args(["-ec", script]).current_dir(repo);
        command.env_clear();
        command.env("PATH", std::env::var_os("PATH").unwrap());
        command.env("GIT_CONFIG_NOSYSTEM", "1");
        command.env("GIT_CONFIG_GLOBAL", "/dev/null");
        for role in ["AUTHOR", "COMMITTER"] {
            command.env(format!("GIT_{role}_NAME"), "Kleya");
            command.env(format!("GIT_{role}_EMAIL"), "k@example.com");
        }
        let output = command.output().unwrap();
        assert!(output.status.success(), "{script}: {output:?}");
        let printed = String::from_utf8(output.stdout).unwrap();
        printed.lines().map(|oid| Oid::new(oid).unwrap()).collect()
    }

    #[tokio::test]
    async fn only_what_is_new_is_looked_for() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let tools = RepoTools::new(
            dir.path().to_owned(),
            Duration::from_secs(60),
            Arc::default(),
        );
        let reader = RepoReader::default();
        let tips = || Tips {
            refs: git(&repo, "git rev-parse HEAD"),
            staged: git(&repo, "git ls-files -s | cut -d\x27 \x27 -f2"),
        };
        let all = "git rev-list --objects --no-object-names --all";
        git(
            &repo,
            "git init -q; echo 1 > a; echo 2 > b; git add .; git commit -qm 1",
        );
        let first = tips();
        let found = reader.new_objects(Some(&tools), &first).await.unwrap();
        assert_eq!(found, git(&repo, all));
        assert_eq!(found.len(), 4);
        reader.note_tips(first.clone());
        // Without tools, only what was asked before is known.
        let again = reader.new_objects(None, &first).await;
        assert_eq!(again, Some(BTreeSet::new()));

        git(
            &repo,
            "echo 3 > b; git commit -qam 2; echo 4 > c; git add c",
        );
        let second = tips();
        assert_eq!(reader.new_objects(None, &second).await, None);
        let before = found;
        let found = reader.new_objects(Some(&tools), &second).await.unwrap();
        assert!(found.is_disjoint(&before), "{found:?}");
        assert_eq!(found.len(), 4, "a commit, its directory and two files");
        assert!(second
            .staged
            .iter()
            .all(|oid| found.contains(oid) || before.contains(oid)));
        reader.note_tips(second);

        // Git has deleted the commit that was known.
        git(
            &repo,
            "git checkout -q --orphan other; git commit -qm 3; git branch -D master main \
             > /dev/null 2>&1 || true; git reflog expire --expire=now --all; git gc -q --prune=now",
        );
        let found = reader.new_objects(Some(&tools), &tips()).await.unwrap();
        assert_eq!(found, git(&repo, all));
    }
}
