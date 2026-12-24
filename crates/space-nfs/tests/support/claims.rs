//! Claims that are kept in memory, in place of those that the object store decides about.

use async_trait::async_trait;
use space_core::{
    limits::{CLAIMS_PER_WORKSPACE_MAX, CLAIM_BYTES_MAX},
    model::ClaimName,
};
use space_nfs::{ClaimEdit, ClaimFile, ClaimMode, ClaimRefusal, DirChange, SharedClaims};
use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex, MutexGuard,
    },
};

const CLAIMED_AT: u64 = 1_700_000_000;

#[derive(Default)]
struct State {
    files: BTreeMap<ClaimName, (ClaimFile, ClaimMode)>,
    last: u64,
}

/// Claims without a store. They cannot be changed while `is_cut`.
#[derive(Default)]
pub struct MemoryClaims {
    state: Mutex<State>,
    pub is_cut: AtomicBool,
}

impl MemoryClaims {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    /// Whoever changes something waits, as for a store.
    async fn wait(&self) -> Result<(), ClaimRefusal> {
        tokio::task::yield_now().await;
        if self.is_cut.load(Ordering::SeqCst) {
            return Err(ClaimRefusal::Undecided);
        }
        Ok(())
    }

    /// Put a file there as another host does, which this one may not change.
    pub fn put_foreign(&self, name: &str, content: &[u8]) {
        let mut state = self.state();
        let name = ClaimName::new(name).unwrap();
        let file = new_file(&mut state, &name, content, false);
        state.files.insert(name, (file, ClaimMode::Guarded));
    }
}

fn new_file(state: &mut State, name: &ClaimName, content: &[u8], is_changeable: bool) -> ClaimFile {
    state.last += 1;
    ClaimFile {
        number: state.last,
        name: name.clone(),
        content: content.into(),
        claimed_at: CLAIMED_AT,
        change: state.last,
        is_changeable,
    }
}

fn change_of(state: &State, before: u64) -> DirChange {
    DirChange {
        before,
        after: state.last,
    }
}

#[async_trait]
impl SharedClaims for MemoryClaims {
    fn changed_at(&self) -> u64 {
        self.state().last
    }

    fn files(&self) -> Vec<ClaimFile> {
        let state = self.state();
        state.files.values().map(|(file, _)| file.clone()).collect()
    }

    fn file(&self, number: u64) -> Option<ClaimFile> {
        let mut files = self.files().into_iter();
        files.find(|file| file.number == number)
    }

    fn find(&self, name: &ClaimName) -> Option<ClaimFile> {
        let state = self.state();
        state.files.get(name).map(|(file, _)| file.clone())
    }

    async fn create(
        &self,
        name: ClaimName,
        mode: ClaimMode,
        size: usize,
    ) -> Result<(ClaimFile, DirChange), ClaimRefusal> {
        self.wait().await?;
        let mut state = self.state();
        let before = state.last;
        if let Some((file, made_by)) = state.files.get(&name) {
            let is_repeated = matches!(mode, ClaimMode::Exclusive(_)) && *made_by == mode;
            if is_repeated || mode == ClaimMode::Unchecked {
                return Ok((file.clone(), change_of(&state, before)));
            }
            return Err(ClaimRefusal::Exists);
        }
        if state.files.len() >= CLAIMS_PER_WORKSPACE_MAX {
            return Err(ClaimRefusal::TooMany);
        }
        let file = new_file(&mut state, &name, &vec![0; size], true);
        state.files.insert(name, (file.clone(), mode));
        Ok((file, change_of(&state, before)))
    }

    async fn change(&self, number: u64, edit: ClaimEdit) -> Result<[ClaimFile; 2], ClaimRefusal> {
        self.wait().await?;
        let old = self.file(number).ok_or(ClaimRefusal::Gone)?;
        if !old.is_changeable {
            return Err(ClaimRefusal::Denied);
        }
        let mut content = old.content.to_vec();
        match edit {
            ClaimEdit::Write { offset, data } => {
                let start = usize::try_from(offset).unwrap();
                content.resize(content.len().max(start + data.len()), 0);
                content[start..start + data.len()].copy_from_slice(&data);
            }
            ClaimEdit::Resize(size) => content.resize(usize::try_from(size).unwrap(), 0),
        }
        if content.len() > CLAIM_BYTES_MAX {
            return Err(ClaimRefusal::TooLarge);
        }
        let mut state = self.state();
        state.last += 1;
        let mut new = old.clone();
        new.change = state.last;
        new.content = content.into();
        state.files.get_mut(&new.name).unwrap().0 = new.clone();
        Ok([old, new])
    }

    async fn release(&self, name: ClaimName) -> Result<DirChange, ClaimRefusal> {
        self.wait().await?;
        let file = self.find(&name).ok_or(ClaimRefusal::NotFound)?;
        if !file.is_changeable {
            return Err(ClaimRefusal::Denied);
        }
        let mut state = self.state();
        let before = state.last;
        state.files.remove(&name);
        state.last += 1;
        Ok(change_of(&state, before))
    }
}
