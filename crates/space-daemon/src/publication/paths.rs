//! Changes in `artifacts/` and `shared/` that a merge asks for.

use super::{
    bases::{update, StoredBases},
    local::{entry_of, payload_of, stays_here},
};
use crate::contributions::Copies;
use serde::{de::DeserializeOwned, Serialize};
use space_core::{
    model::{Blake3Digest, ChunkRef, InodePayload, IrohEndpointId, SharedSlice},
    shared::{
        conflict_name, merge_paths, Bases, PathChange, PathMerge, PathMergeInput, SharedEntry,
        SliceBases,
    },
    Result, SpaceError,
};
use space_nfs::{proto::FType3, storage::StoredInode, SharedChange, SpaceVfs, Staged};
use std::collections::{BTreeMap, BTreeSet};

/// Files that change together, at most, so that programs wait for no longer.
const BATCH_CHANGES: usize = 128;
/// Names that are tried for a file that has to make room.
const CONFLICT_NAMES_MAX: usize = 1_024;

/// Chunks of the files that have more than one.
pub(super) type Manifests = BTreeMap<Blake3Digest, Vec<ChunkRef>>;

/// A file that a slice lists, before it is here.
pub(super) fn stage(entry: &SharedEntry, manifests: &Manifests) -> Result<Staged> {
    let (payload, mode, size, mtime_ns) = match entry {
        SharedEntry::Dir { mode } => return Ok(Staged::dir(*mode, BTreeMap::new())),
        SharedEntry::File {
            payload,
            mode,
            size,
            mtime_ns,
        } => (payload, *mode, *size, *mtime_ns),
    };
    let staged = match payload {
        InodePayload::Symlink { target } => Staged::symlink(mode, target.clone())?,
        InodePayload::Dir { .. } => {
            return Err(SpaceError::Validation {
                reason: "a file is listed as a directory".into(),
            })
        }
        InodePayload::Chunked { manifest_blake3 } => {
            let manifest = manifests.get(manifest_blake3).cloned();
            let manifest = manifest.ok_or_else(|| SpaceError::Validation {
                reason: format!("a listing lacks the manifest {manifest_blake3}"),
            })?;
            Staged::file(mode, size, payload.clone(), Some(manifest))?
        }
        _ => Staged::file(mode, size, payload.clone(), None)?,
    };
    Ok(staged.with_mtime(mtime_ns).shared())
}

/// The entry of an object as a listing would have it, or `None` if its content is not known.
pub(super) fn current(inode: &StoredInode) -> Option<SharedEntry> {
    match inode.ftype {
        FType3::Dir => Some(SharedEntry::Dir {
            mode: inode.mode & space_core::limits::MODE_MASK,
        }),
        FType3::Lnk => {
            let target = inode.symlink_target.clone()?;
            Some(entry_of(inode, InodePayload::Symlink { target }))
        }
        FType3::Reg => Some(entry_of(inode, payload_of(inode)?)),
    }
}

/// What this host has at `path` that hosts can share. An attribute file of macOS counts as
/// nothing, and gives way to whatever the store has there.
fn shareable(change: &SharedChange<'_>, path: &str) -> Result<Option<StoredInode>> {
    if change.is_attribute_file(path)? {
        return Ok(None);
    }
    change.inode(path)
}

/// Merge the area of a slice on a host that publishes nothing. Files in `unknown`, whose content
/// has not been read yet, stay as they are for now.
pub(super) fn follow(
    endpoint: &IrohEndpointId,
    bases: &Bases<String, SharedEntry>,
    local: &BTreeMap<String, SharedEntry>,
    unknown: &BTreeSet<String>,
    stored: &BTreeMap<String, SharedEntry>,
) -> PathMerge {
    let mut stored = stored.clone();
    for path in unknown {
        let below = format!("{path}/");
        stored.retain(|other, _| other != path && !other.starts_with(&below));
    }
    let mut merge = merge_paths(&PathMergeInput {
        endpoint,
        bases,
        local,
        stored: &stored,
    });
    merge.agreed.retain(|path, _| !unknown.contains(path));
    merge
}

/// How far the changes of a merge got.
#[derive(Debug, Default)]
pub(super) struct Applied {
    /// The first path that has changed since the capture. It and all after it wait for the next
    /// merge.
    pub(super) stopped_at: Option<String>,
}

/// Make the changes of `merge` in the area of the slice, in order. Those that the store does not
/// hold, because `is_published` is not set, are made as well, but are no bases.
pub(super) fn apply_paths<T: StoredBases>(
    vfs: &SpaceVfs,
    endpoint: &IrohEndpointId,
    merge: &PathMerge,
    manifests: &Manifests,
    is_published: bool,
) -> Result<Applied>
where
    SliceBases<T>: DeserializeOwned + Serialize,
{
    let sources: BTreeMap<&str, &str> = merge
        .conflicts
        .iter()
        .map(|(from, to)| (to.as_str(), from.as_str()))
        .collect();
    let mut moved: BTreeSet<&str> = BTreeSet::new();
    for batch in merge.changes.chunks(BATCH_CHANGES) {
        let mut stopped_at = None;
        vfs.change_shared(|change| {
            let mut applied = Vec::with_capacity(batch.len());
            let mut copies = Copies::default();
            for item in batch {
                let source = sources.get(item.path.as_str()).copied();
                let aside = Aside {
                    endpoint,
                    slice: T::SLICE,
                };
                copies.paths.extend(aside.make_room(change, item)?);
                match apply_one(change, T::SLICE, item, source, &moved, manifests)? {
                    Made::Yes => {}
                    Made::Kept => continue,
                    Made::Changed => {
                        stopped_at = Some(item.path.clone());
                        break;
                    }
                }
                if source.is_some() {
                    let copy = format!("{}/{}", T::SLICE.area(), item.path);
                    copies.paths.insert(copy);
                }
                moved.extend(source);
                if item.is_stored || is_published {
                    applied.push(item);
                }
            }
            Copies::add(change, vfs.store(), copies)?;
            update(change, T::NAME, |bases: &mut SliceBases<T>| {
                for item in applied {
                    bases.bases.area().applied(&item.path, item.to.as_ref());
                }
                Ok(())
            })
            .map(Some)
        })?;
        space_nfs::crash_point();
        if stopped_at.is_some() {
            return Ok(Applied { stopped_at });
        }
    }
    Ok(Applied::default())
}

/// What became of a change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Made {
    Yes,
    /// The directory stays, because it has files that only this host knows of.
    Kept,
    /// The path is no longer what it was when the merge was made.
    Changed,
}

/// Moves files that stay on this host away from paths that the store needs. They keep their
/// content, and programs that have them open go on with them.
struct Aside<'a> {
    endpoint: &'a IrohEndpointId,
    slice: SharedSlice,
}

impl Aside<'_> {
    /// Make room for the new entry of `item`. Returns the new path of what was there.
    fn make_room(
        &self,
        change: &mut SharedChange<'_>,
        item: &PathChange,
    ) -> Result<Option<String>> {
        let Some(to) = &item.to else {
            return Ok(None);
        };
        let path = format!("{}/{}", self.slice.area(), item.path);
        let Some(here) = shareable(change, &path)? else {
            return Ok(None);
        };
        let is_in_the_way = match here.ftype {
            FType3::Reg => item.from.is_none() && stays_here(self.slice, &here),
            FType3::Dir => {
                let is_dir = matches!(to, SharedEntry::Dir { .. });
                !is_dir && has_only_own(change, self.slice, &path)?
            }
            FType3::Lnk => false,
        };
        if !is_in_the_way {
            return Ok(None);
        }
        for number in 1..=CONFLICT_NAMES_MAX {
            let copy = conflict_name(&path, self.endpoint, number);
            if !change.exists(&copy)? {
                change.rename(&path, &copy)?;
                if here.ftype == FType3::Dir {
                    // The merge expects a directory here.
                    change.put(&path, Staged::dir(here.mode, BTreeMap::new()))?;
                }
                return Ok(Some(copy));
            }
        }
        Err(SpaceError::Conflict {
            reason: format!("'{path}' has {CONFLICT_NAMES_MAX} conflict copies"),
        })
    }
}

/// Whether a directory has files that stay on this host, and nothing else but directories.
fn has_only_own(change: &SharedChange<'_>, slice: SharedSlice, dir: &str) -> Result<bool> {
    let files = change.files(dir)?;
    for file in &files {
        let inode = change.inode(file)?;
        if !inode.is_some_and(|inode| stays_here(slice, &inode)) {
            return Ok(false);
        }
    }
    Ok(!files.is_empty())
}

/// Whether `path` is a directory with anything in it that hosts can share.
fn has_entries(change: &SharedChange<'_>, path: &str) -> Result<bool> {
    let names = change.entries(path)?;
    Ok(names.is_some_and(|names| !names.is_empty()))
}

/// Give the file at `source` the name of its conflict copy, `path`.
fn move_copy(
    change: &mut SharedChange<'_>,
    slice: SharedSlice,
    source: &str,
    path: &str,
    is_free: bool,
) -> Result<Made> {
    let is_whole = |file: &StoredInode| file.ftype != FType3::Dir && !stays_here(slice, file);
    if !change.inode(source)?.is_some_and(|file| is_whole(&file)) {
        return Ok(Made::Changed);
    }
    if is_free {
        // An attribute file can have the name.
        change.remove(path)?;
    }
    // What was written to it since goes with it, and is a change of the copy from now on. A merge
    // that waits for a quiet moment would store one more copy each time.
    change.rename(source, path)?;
    Ok(Made::Yes)
}

/// Make one change. `source` is the path that a conflict copy had before.
fn apply_one(
    change: &mut SharedChange<'_>,
    slice: SharedSlice,
    item: &PathChange,
    source: Option<&str>,
    moved: &BTreeSet<&str>,
    manifests: &Manifests,
) -> Result<Made> {
    let place = |path: &str| format!("{}/{path}", slice.area());
    let path = place(&item.path);
    let here = shareable(change, &path)?;
    let is_moved = moved.contains(item.path.as_str());
    let is_expected = match (&here, &item.from) {
        (None, None) => true,
        (None, Some(_)) => is_moved,
        (Some(here), Some(from)) => !is_moved && current(here).as_ref() == Some(from),
        (Some(_), None) => false,
    };
    if !is_expected {
        return Ok(Made::Changed);
    }
    if let Some(source) = source {
        return move_copy(change, slice, &place(source), &path, here.is_none());
    }
    match (&here, &item.to) {
        (None, None) => {}
        (Some(_), None) => {
            if has_entries(change, &path)? {
                // Otherwise something has been put into the directory since.
                let is_kept = has_only_own(change, slice, &path)?;
                return Ok(if is_kept { Made::Kept } else { Made::Changed });
            }
            change.remove(&path)?;
        }
        (Some(here), Some(SharedEntry::File { .. }))
            if here.ftype == FType3::Dir && has_entries(change, &path)? =>
        {
            // The merge has emptied the directory, so this was put into it since.
            return Ok(Made::Changed);
        }
        (here, Some(to)) => {
            let same = |here: &StoredInode| match (current(here), to) {
                (Some(SharedEntry::Dir { .. }), SharedEntry::Dir { mode }) => Some((*mode, None)),
                (
                    Some(SharedEntry::File { payload: old, .. }),
                    SharedEntry::File {
                        payload,
                        mode,
                        mtime_ns,
                        ..
                    },
                ) if old == *payload => Some((*mode, Some(*mtime_ns))),
                _ => None,
            };
            match here.as_ref().and_then(same) {
                Some((mode, None)) => change.set_mode(&path, mode)?,
                Some((mode, Some(mtime_ns))) => change.set_attributes(&path, mode, mtime_ns)?,
                None => change.put(&path, stage(to, manifests)?)?,
            }
        }
    }
    Ok(Made::Yes)
}
