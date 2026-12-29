//! Asks Git and `jj` about the repository as a snapshot has captured it, and remembers the answers
//! for the next one.

use super::{
    carried::Carried,
    jj_setting::Unasked,
    tools::{check_jj, JjState, RepoTools},
};
use space_core::{model::WorkspaceName, shared::Oid, Result, SpaceError};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

/// What somebody on this host uses of the repository.
#[derive(Debug, Clone, Default)]
pub struct Tips {
    /// Objects that refs name. They lead to others.
    pub refs: BTreeSet<Oid>,
    /// Objects in the index of a worktree: one for each file of a commit.
    pub staged: BTreeSet<Oid>,
    /// Whatever else the files of a worktree name, such as the commit that is being merged. It may
    /// be gone, because Git keeps the names of earlier commits for longer than the commits.
    pub named: BTreeSet<Oid>,
}

impl Tips {
    /// Whether `oid` is one of them.
    #[must_use]
    pub fn contains(&self, oid: &Oid) -> bool {
        let sets = [&self.refs, &self.staged, &self.named];
        sets.iter().any(|set| set.contains(oid))
    }
}

#[derive(Default)]
struct Answers {
    /// Every object that these lead to is known to be this host's own, or is marked as needed.
    tips: Tips,
    /// Objects of tags and remote-tracking refs that were there. Git keeps them while the refs are.
    named: BTreeSet<Oid>,
    /// What each workspace was at an operation. Operations never change.
    states: BTreeMap<WorkspaceName, BTreeMap<String, JjState>>,
    /// What each workspace repeats of its last holder, by the epoch in which this host holds it.
    carried: BTreeMap<WorkspaceName, (u64, Arc<Carried>)>,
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
            if let Err(reason) = check_jj().await? {
                return Ok(Err(reason));
            }
            match tools.may_ask_jj(workspace).await? {
                Ok(()) => {}
                Err(Unasked::Elsewhere(reason) | Unasked::OldSettings(reason)) => {
                    return Ok(Err(reason));
                }
            }
            let state = tools.jj_state(workspace, operation).await?;
            states.insert(operation.clone(), state);
        }
        debug_assert_eq!(states.len(), operations.len());
        let mut answers = self.answers();
        answers.states.insert(workspace.clone(), states.clone());
        Ok(Ok(states))
    }

    /// What `workspace` repeats of its last holder since `epoch`, if it was read before.
    pub fn carried(&self, workspace: &WorkspaceName, epoch: u64) -> Option<Arc<Carried>> {
        let answers = self.answers();
        let known = answers.carried.get(workspace);
        known
            .filter(|(of, _)| *of == epoch)
            .map(|(_, carried)| Arc::clone(carried))
    }

    /// Remember what `workspace` repeats of its last holder since `epoch`.
    pub fn note_carried(&self, workspace: &WorkspaceName, epoch: u64, carried: Arc<Carried>) {
        let mut answers = self.answers();
        answers.carried.insert(workspace.clone(), (epoch, carried));
    }

    /// Which of `named`, the objects of tags and remote-tracking refs, are not here. One that
    /// nobody can tell of counts as one that is.
    pub async fn missing(&self, tools: Option<&RepoTools>, named: BTreeSet<Oid>) -> BTreeSet<Oid> {
        let known = self.answers().named.clone();
        let new: BTreeSet<Oid> = named.difference(&known).copied().collect();
        let Some(tools) = tools.filter(|_| !new.is_empty()) else {
            return BTreeSet::new();
        };
        let there = match tools.peeled(&new).await {
            Ok(there) => there,
            Err(error) => {
                tracing::warn!(%error, "whether the objects of tags are here is not known");
                return BTreeSet::new();
            }
        };
        let (there, missing): (BTreeSet<Oid>, BTreeSet<Oid>) = named
            .into_iter()
            .partition(|oid| known.contains(oid) || there.contains_key(oid));
        self.answers().named = there;
        missing
    }

    /// Objects that `tips` lead to and the refs among earlier ones did not, or `None` if that is
    /// not known. Those that only the files of a worktree have named may be among them again.
    /// Removes the names from `tips` that no longer have to lead anywhere.
    pub async fn new_objects(
        &self,
        tools: Option<&RepoTools>,
        tips: &mut Tips,
    ) -> Option<BTreeSet<Oid>> {
        let known = self.answers().tips.clone();
        let is_new = |oid: &&Oid| !known.contains(oid);
        // Large repositories have a hundred thousand files, and Git looks up each name.
        let all = tips.refs.iter().chain(&tips.staged);
        let mut new: BTreeSet<Oid> = all.filter(is_new).copied().collect();
        let named: BTreeSet<Oid> = tips.named.iter().filter(is_new).copied().collect();
        if new.is_empty() && named.is_empty() {
            return Some(BTreeSet::new());
        }
        let mut known = known.refs;
        let tools = tools?;
        let found = async {
            let gone = tools.missing_objects(&named).await?;
            tips.named.retain(|oid| !gone.contains(oid));
            new.extend(named.difference(&gone));
            if new.is_empty() {
                return Ok(new);
            }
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
    use std::{
        path::{Path, PathBuf},
        process::Command,
        sync::Arc,
        time::Duration,
    };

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

    const ALL: &str = "git rev-list --objects --no-object-names --all";

    /// A repository with a commit of two files, in the directory that the last two are for.
    fn repository() -> (tempfile::TempDir, PathBuf, RepoTools) {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let limit = Duration::from_secs(60);
        let tools = RepoTools::new(dir.path().to_owned(), limit, Arc::default());
        git(
            &repo,
            "git init -q; echo 1 > a; echo 2 > b; git add .; git commit -qm 1",
        );
        (dir, repo, tools)
    }

    fn tips_of(repo: &Path) -> Tips {
        Tips {
            refs: git(repo, "git rev-parse HEAD"),
            staged: git(repo, "git ls-files -s | cut -d' ' -f2"),
            named: BTreeSet::new(),
        }
    }

    #[tokio::test]
    async fn only_what_is_new_is_looked_for() {
        let (_dir, repo, tools) = repository();
        let reader = RepoReader::default();
        let tips = || tips_of(&repo);
        let mut first = tips();
        let found = reader.new_objects(Some(&tools), &mut first).await.unwrap();
        assert_eq!(found, git(&repo, ALL));
        assert_eq!(found.len(), 4);
        reader.note_tips(first.clone());
        // Without tools, only what was asked before is known.
        let again = reader.new_objects(None, &mut first).await;
        assert_eq!(again, Some(BTreeSet::new()));

        git(
            &repo,
            "echo 3 > b; git commit -qam 2; echo 4 > c; git add c",
        );
        let mut second = tips();
        assert_eq!(reader.new_objects(None, &mut second).await, None);
        let before = found;
        let found = reader.new_objects(Some(&tools), &mut second).await;
        let found = found.unwrap();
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
        let found = reader.new_objects(Some(&tools), &mut tips()).await;
        assert_eq!(found.unwrap(), git(&repo, ALL));
    }

    #[tokio::test]
    async fn what_a_file_of_the_worktree_names_counts_if_it_is_there() {
        let (_dir, repo, tools) = repository();
        let reader = RepoReader::default();
        let merged = "git commit-tree -m merged HEAD^{tree}";
        let merged = git(&repo, merged);
        let gone = Oid::new(&"1".repeat(40)).unwrap();
        let mut last = tips_of(&repo);
        reader.note_tips(last.clone());
        last.named = merged.iter().copied().chain([gone]).collect();
        assert_eq!(reader.new_objects(None, &mut last).await, None);
        let found = reader.new_objects(Some(&tools), &mut last).await;
        assert!(found.unwrap().is_superset(&merged));
        assert_eq!(last.named, merged);
        assert!(merged.iter().all(|oid| last.contains(oid)));
        reader.note_tips(last.clone());
        let again = reader.new_objects(None, &mut last).await;
        assert_eq!(again, Some(BTreeSet::new()));
    }
}
