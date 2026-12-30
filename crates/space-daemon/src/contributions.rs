//! What a host contributes from the shared areas in the snapshots of a workspace, and what it
//! shows of the contributions of others.

pub mod apply;
pub mod carried;
pub(crate) mod checkouts;
pub mod earlier;
pub mod excludes;
pub(crate) mod jj_setting;
pub mod objects;
pub mod reader;
pub(crate) mod repository;
pub mod restore;
pub mod tools;
pub(crate) mod trial;

use serde::{Deserialize, Serialize};
use space_core::{
    limits::LEFT_OUT_NAMES_MAX, model::WorkspaceName, shared::WithoutRoom, Result, SpaceError,
};
use space_nfs::{EncryptedLocalStore, SharedChange, SpaceVfs};
use std::collections::BTreeSet;

/// Name in the local store of the digest of the snapshot whose contribution is shown.
#[must_use]
pub fn applied_name(workspace: &WorkspaceName) -> String {
    format!("contribution/{workspace}")
}

/// Name in the local store of the branches that this host has contributed through a workspace
/// last, or has taken over with it.
#[must_use]
pub fn bases_name(workspace: &WorkspaceName) -> String {
    format!("contributed/{workspace}")
}

/// Name in the local store of the refs that came with a workspace and that the disk of a local copy
/// has no room for.
fn without_room_name(workspace: &WorkspaceName) -> String {
    format!("without-room/{workspace}")
}

/// The refs that came with `workspace` and that the disk has no room for under their names.
pub fn without_room(store: &EncryptedLocalStore, workspace: &WorkspaceName) -> Result<WithoutRoom> {
    let stored = store.get_meta(&without_room_name(workspace))?;
    WithoutRoom::read(&stored.unwrap_or_default())
}

/// What of the last holder's contribution this host still has to take over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unrestored {
    /// All of it. Until then, snapshots repeat it as it is.
    All,
    /// There is none, but what an earlier holder contributed may still be shown.
    Shown,
    /// The files of the workspace are this host's own, but what the last holder contributed is
    /// carried only. The grant of this host has become limited to workspaces since.
    Areas,
}

impl Unrestored {
    /// Name of the mark in the local store.
    #[must_use]
    pub fn name(workspace: &WorkspaceName) -> String {
        format!("unrestored/{workspace}")
    }

    /// The content of the mark. An empty one says that nothing is left to do.
    #[must_use]
    pub const fn mark(self) -> &'static [u8] {
        match self {
            Self::All => b"all",
            Self::Shown => b"shown",
            Self::Areas => b"areas",
        }
    }

    /// Read the mark of a workspace that this host holds.
    pub fn read(store: &EncryptedLocalStore, workspace: &WorkspaceName) -> Result<Option<Self>> {
        let mark = store.get_meta(&Self::name(workspace))?;
        let mark = mark.filter(|mark| !mark.is_empty());
        // Whatever is not understood is kept.
        Ok(mark.map(|mark| match mark.as_slice() {
            b"shown" => Self::Shown,
            b"areas" => Self::Areas,
            _ => Self::All,
        }))
    }
}

/// Copies that were made because this host had something else than a workspace that it took over.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Copies {
    /// Names of refs.
    pub refs: BTreeSet<String>,
    /// Paths of files in the Space.
    pub paths: BTreeSet<String>,
}

impl Copies {
    const NAME: &str = "contribution-copies";

    fn stored(store: &EncryptedLocalStore) -> Result<Self> {
        let Some(stored) = store.get_meta(Self::NAME)? else {
            return Ok(Self::default());
        };
        serde_json::from_slice(&stored).map_err(|err| SpaceError::Serialization {
            reason: format!("the list of copies is damaged: {err}"),
        })
    }

    /// The copies that still exist.
    pub fn read(vfs: &SpaceVfs) -> Result<Self> {
        let mut copies = Self::stored(vfs.store())?;
        if copies == Self::default() {
            return Ok(copies);
        }
        vfs.change_shared(|change| {
            copies.retain_existing(change)?;
            Ok(None::<()>)
        })?;
        Ok(copies)
    }

    fn retain_existing(&mut self, change: &SharedChange<'_>) -> Result<()> {
        let packed = change.read(&format!("{}/packed-refs", apply::GIT_DIR))?;
        let packed = String::from_utf8_lossy(&packed.unwrap_or_default()).into_owned();
        let packed: BTreeSet<&str> = packed
            .lines()
            .filter_map(|line| line.split_once(' ').map(|(_, name)| name))
            .collect();
        for name in std::mem::take(&mut self.refs) {
            let path = format!("{}/{name}", apply::GIT_DIR);
            if packed.contains(name.as_str()) || change.exists(&path)? {
                self.refs.insert(name);
            }
        }
        for path in std::mem::take(&mut self.paths) {
            if change.exists(&path)? {
                self.paths.insert(path);
            }
        }
        Ok(())
    }

    /// Store the copies that exist and `new` ones, as many as a status may list.
    pub(crate) fn add(
        change: &mut SharedChange<'_>,
        store: &EncryptedLocalStore,
        new: Self,
    ) -> Result<()> {
        if new == Self::default() {
            return Ok(());
        }
        let mut copies = Self::stored(store)?;
        copies.refs.extend(new.refs);
        copies.paths.extend(new.paths);
        copies.retain_existing(change)?;
        for names in [&mut copies.refs, &mut copies.paths] {
            while names.len() > LEFT_OUT_NAMES_MAX {
                names.pop_last();
            }
        }
        let stored = serde_json::to_vec(&copies).map_err(|err| SpaceError::Serialization {
            reason: format!("failed to encode the list of copies: {err}"),
        })?;
        change.put_meta(Self::NAME, &stored)
    }
}
