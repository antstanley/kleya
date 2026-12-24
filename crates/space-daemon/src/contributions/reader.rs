//! Asks Git and `jj` about the repository as a snapshot has captured it, and remembers the answers
//! for the next one.

use super::tools::{check_jj, JjState, RepoTools};
use space_core::{model::WorkspaceName, shared::Oid, Result, SpaceError};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Mutex, MutexGuard, PoisonError},
};

#[derive(Default)]
struct Answers {
    /// Every object that these lead to is known to be this host's own, or is marked as needed.
    tips: BTreeSet<Oid>,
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

    /// Objects that `tips` lead to and earlier ones did not, or `None` if that is not known.
    pub async fn new_objects(
        &self,
        tools: Option<&RepoTools>,
        tips: &BTreeSet<Oid>,
    ) -> Option<BTreeSet<Oid>> {
        let mut known = self.answers().tips.clone();
        if tips.is_subset(&known) {
            return Some(BTreeSet::new());
        }
        let tools = tools?;
        let found = async {
            // Git may have deleted some of them since, if no ref needs them any more.
            for missing in tools.missing_objects(&known).await? {
                known.remove(&missing);
            }
            tools.objects_of(tips, &known).await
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
    pub fn note_tips(&self, tips: BTreeSet<Oid>) {
        self.answers().tips = tips;
    }
}
