//! Changes of names that the store decides before they are made here.

use super::{claims::Place, SpaceVfs};
use crate::{
    names::{
        CheckedCall, CreateReply, Decided, LinkReply, NameAt, NameCall, NamePaths, NameReply,
        NameStore, RemoveReply, RenameReply,
    },
    proto::{CreateHow3, NfsStat3, WccData},
    storage::StoreTx,
};
use space_core::{
    artifacts::is_removed,
    attribute_files::is_attribute_name,
    slices::{route_path, SliceRoute},
    Result,
};
use std::sync::Arc;

const SHARED_AREA: &str = "shared/";

/// How far a change to names goes.
#[derive(Clone, Copy)]
pub(super) enum Step<'a> {
    /// Find out whether it can be made, and leave everything as it is.
    Check,
    /// Make it, after the store has it if that decides.
    Make(Option<&'a Decided<'a>>),
}

impl Step<'_> {
    /// Make a change that is decided here.
    pub(super) const HERE: Self = Self::Make(None);

    pub(super) const fn is_check(self) -> bool {
        matches!(self, Self::Check)
    }

    /// Modification time of a new object if the change is made at `now`.
    pub(super) const fn mtime(self, now: u64) -> u64 {
        match self {
            Self::Make(Some(decided)) => decided.mtime_ns,
            Self::Check | Self::Make(None) => now,
        }
    }

    /// Make the notes that belong to the change.
    pub(super) fn note(self, tx: &mut StoreTx<'_>) -> Result<()> {
        match self {
            Self::Make(Some(decided)) => (decided.note)(tx),
            Self::Check | Self::Make(None) => Ok(()),
        }
    }
}

impl SpaceVfs {
    /// Have `names` decide what happens to names in `shared/`.
    #[must_use]
    pub fn with_name_store(mut self, names: Arc<dyn NameStore>) -> Self {
        self.names = Some(names);
        self
    }

    /// Carry out a request that gives, takes or moves names.
    pub async fn change_names(&self, call: NameCall) -> NameReply {
        let store = self.names.as_ref().filter(|_| self.writes_shared());
        let store = store.filter(|_| self.is_decided_by_store(&call));
        match store {
            Some(store) => store.change(call).await,
            None => self.change_names_here(&call).await,
        }
    }

    /// Carry out a request, and answer it in a way that the client of this system understands.
    async fn answer_client(&self, call: NameCall) -> NameReply {
        if !cfg!(target_os = "macos") || !self.is_decided_by_store(&call) {
            return self.change_names(call).await;
        }
        let reply = self.change_names(call.clone()).await;
        call.told_to_macos(reply)
    }

    /// Carry out a request that creates something.
    pub async fn create_name(&self, call: NameCall) -> CreateReply {
        match self.answer_client(call).await {
            NameReply::Created(reply) => reply,
            _ => Err((NfsStat3::Io, WccData::NONE)),
        }
    }

    /// Carry out a request that removes something.
    pub async fn remove_name(&self, call: NameCall) -> RemoveReply {
        match self.answer_client(call).await {
            NameReply::Removed(reply) => reply,
            _ => Err((NfsStat3::Io, WccData::NONE)),
        }
    }

    /// Give an object another name.
    #[allow(clippy::result_large_err)]
    pub async fn rename_name(&self, from: NameAt, to: NameAt) -> RenameReply {
        match self.answer_client(NameCall::Rename { from, to }).await {
            NameReply::Renamed(reply) => reply,
            _ => Err((NfsStat3::Io, WccData::NONE, WccData::NONE)),
        }
    }

    /// Give a file one more name.
    #[allow(clippy::result_large_err)]
    pub async fn link_name(&self, file: u64, at: NameAt) -> LinkReply {
        match self.answer_client(NameCall::Link { file, at }).await {
            NameReply::Linked(reply) => reply,
            _ => Err((NfsStat3::Io, None, WccData::NONE)),
        }
    }

    /// Carry out a request that this host decides alone.
    async fn change_names_here(&self, call: &NameCall) -> NameReply {
        match call {
            NameCall::Create { at, how } => {
                NameReply::Created(self.create(at.dir, &at.name, *how).await)
            }
            NameCall::Remove(at) => NameReply::Removed(self.remove(at.dir, &at.name).await),
            call => self.change_names_now(call, Step::HERE),
        }
    }

    /// Whether the store decides a request, because it is about names in `shared/`. Whoever
    /// creates a file without asking whether it exists needs no decision. Nor does an attribute
    /// file of macOS, which the store never holds.
    fn is_decided_by_store(&self, call: &NameCall) -> bool {
        let places: &[&NameAt] = match call {
            NameCall::Create {
                how: CreateHow3::Unchecked(_),
                ..
            } => return false,
            NameCall::Create { at, .. }
            | NameCall::MakeDir { at, .. }
            | NameCall::Symlink { at, .. }
            | NameCall::Link { at, .. }
            | NameCall::Remove(at)
            | NameCall::RemoveDir(at) => &[at],
            NameCall::Rename { from, to } => &[from, to],
        };
        let is_elsewhere = |at: &&NameAt| self.claims_place(at.dir, &at.name) == Place::Elsewhere;
        let (taken, given) = self.stored_paths(call);
        places.iter().all(is_elsewhere) && (taken.is_some() || given.is_some())
    }

    /// The paths in `shared/` that the store no longer has after a request, and that it gets by
    /// it.
    ///
    /// A new file under the name of an attribute file is not asked for, because macOS makes one for
    /// almost every file. If it does not become one, it goes to the store as a new file does that
    /// was created without asking.
    fn stored_paths(&self, call: &NameCall) -> (Option<String>, Option<String>) {
        let ino = |at: &NameAt| {
            let entries = self.store.get_dirents(at.dir).ok()?;
            entries.get(&at.name).copied()
        };
        let holds = |ino: Option<u64>, name: &str| {
            ino.is_some_and(|ino| self.store.is_attribute_file(name, ino).unwrap_or(false))
        };
        match call {
            NameCall::Create { at, .. } => {
                let is_stored = !is_attribute_name(&at.name);
                (None, self.shared_path(at).filter(|_| is_stored))
            }
            NameCall::MakeDir { at, .. } | NameCall::Symlink { at, .. } => {
                (None, self.shared_path(at))
            }
            NameCall::Link { file, at } => {
                let is_stored = !holds(Some(*file), &at.name);
                (None, self.shared_path(at).filter(|_| is_stored))
            }
            NameCall::Remove(at) | NameCall::RemoveDir(at) => {
                let is_stored = !holds(ino(at), &at.name);
                (self.shared_path(at).filter(|_| is_stored), None)
            }
            NameCall::Rename { from, to } => {
                let moved = ino(from);
                let was_stored = !holds(moved, &from.name);
                let is_stored = !holds(moved, &to.name);
                (
                    self.shared_path(from).filter(|_| was_stored),
                    self.shared_path(to).filter(|_| is_stored),
                )
            }
        }
    }

    /// Path in `shared/` of a name that the store can hold.
    fn shared_path(&self, at: &NameAt) -> Option<String> {
        let path = self.rel_path_for(at.dir, Some(&at.name));
        let route = route_path(&path, &self.current_ignore());
        let is_stored = route == SliceRoute::Coord { is_shared: true } && !is_removed(&at.name);
        let path = path.strip_prefix(SHARED_AREA).filter(|_| is_stored)?;
        (!path.is_empty()).then(|| path.to_owned())
    }

    /// Find out what the local tree says about a request, and change nothing. The caller sees to
    /// it that no other request that the store decides is carried out before it ends this one.
    pub fn check_call(&self, call: &NameCall) -> Result<CheckedCall> {
        let known = match call {
            NameCall::Create { at, how } => {
                let checked = self.check_new_file(at.dir, &at.name, *how);
                checked
                    .map_or_else(|err| Some(Err(err)), |found| found.map(Ok))
                    .map(NameReply::Created)
            }
            call => {
                let checked = self.change_names_now(call, Step::Check);
                checked.refusal().is_some().then_some(checked)
            }
        };
        if let Some(known) = known {
            return Ok(CheckedCall::Answer(known));
        }
        let (taken, given) = self.stored_paths(call);
        let source = match call {
            NameCall::Link { file, .. } => Some(self.rel_path_for(*file, None)),
            NameCall::Rename { from, to } => {
                let ino = |at: &NameAt| -> Result<Option<u64>> {
                    Ok(self.store.get_dirents(at.dir)?.get(&at.name).copied())
                };
                if ino(from)? == ino(to)? {
                    let same = self.change_names_now(call, Step::Check);
                    return Ok(CheckedCall::Answer(same));
                }
                Some(self.rel_path_for(from.dir, Some(&from.name)))
            }
            _ => None,
        };
        let paths = NamePaths {
            source,
            taken,
            given,
        };
        Ok(CheckedCall::Possible(paths))
    }

    /// Whether the change that `reply` reports for `call` is still what this host has.
    #[must_use]
    pub fn shows(&self, call: &NameCall, reply: &NameReply) -> bool {
        let ino = |at: &NameAt| {
            let entries = self.store.get_dirents(at.dir).ok()?;
            entries.get(&at.name).copied()
        };
        match (call, reply) {
            (
                NameCall::Create { at, .. }
                | NameCall::MakeDir { at, .. }
                | NameCall::Symlink { at, .. },
                NameReply::Created(Ok(made)),
            ) => ino(at) == Some(made.ino),
            (NameCall::Remove(at) | NameCall::RemoveDir(at), NameReply::Removed(Ok(_))) => {
                ino(at).is_none()
            }
            (NameCall::Rename { from, to }, NameReply::Renamed(Ok(_))) => {
                ino(from).is_none() && ino(to).is_some()
            }
            (NameCall::Link { file, at }, NameReply::Linked(Ok(_))) => ino(at) == Some(*file),
            _ => false,
        }
    }

    /// Make a change that the store has, together with the notes in `decided`. The local tree can
    /// still refuse it, because files are also created and written without the store. Then nothing
    /// changes, and no note is made.
    pub fn finish_call(&self, call: &NameCall, decided: &Decided<'_>) -> NameReply {
        self.change_names_now(call, Step::Make(Some(decided)))
    }

    /// Carry out a request, without waiting for anything.
    fn change_names_now(&self, call: &NameCall, step: Step<'_>) -> NameReply {
        let once = || match call {
            NameCall::Create { at, how } => {
                NameReply::Created(self.create_now(at.dir, &at.name, *how, step))
            }
            NameCall::MakeDir { at, sattr } => {
                NameReply::Created(self.mkdir_once(at.dir, &at.name, *sattr, step))
            }
            NameCall::Symlink { at, target, sattr } => {
                NameReply::Created(self.symlink_once(at.dir, &at.name, target, *sattr, step))
            }
            NameCall::Remove(at) => NameReply::Removed(self.remove_now(at.dir, &at.name, step)),
            NameCall::RemoveDir(at) => NameReply::Removed(self.rmdir_now(at.dir, &at.name, step)),
            NameCall::Rename { from, to } => {
                let (from, to) = ((from.dir, from.name.as_str()), (to.dir, to.name.as_str()));
                NameReply::Renamed(self.rename_now(from, to, step))
            }
            NameCall::Link { file, at } => {
                NameReply::Linked(self.link_once(*file, at.dir, &at.name, step))
            }
        };
        let reply = once();
        let needs_room = reply.refusal() == Some(NfsStat3::NoSpc);
        if needs_room && self.reclaim_at_once(1, None) {
            return once();
        }
        reply
    }
}

#[cfg(test)]
mod tests;
