//! Which files in `artifacts/` are published, and the listing of both kinds.
//!
//! A file is published by renaming it, or a directory that it is in, to a path in `artifacts/`.
//! From then on its content cannot change. A file that a program writes there directly is not
//! published, because nobody can tell when it is complete.

use super::{attribute_files::last_name, change_failed, SpaceVfs};
use crate::{
    proto::{FType3, NfsStat3, WccData},
    stability::Touched,
    storage::{StoreTx, StoreView, StoredInode},
};
use space_core::{
    artifacts::{
        artifact_key, compare_keys, is_removed, is_transient, ArtifactEntry, ArtifactPage,
        ARTIFACTS_DIR,
    },
    attribute_files::{is_attribute_file, is_attribute_name, ATTRIBUTE_HEAD_BYTES},
    limits::{ARTIFACT_HEADS_SECONDS, ARTIFACT_KEY_BYTES_MAX},
    Result,
};
use std::{
    collections::{btree_map, BTreeMap},
    time::Duration,
};
use tokio::time::{timeout_at, Instant};

/// How much of a file [`is_attribute_file`] needs, as a read wants it.
const HEAD_BYTES: u32 = 4;
const _: () = assert!(HEAD_BYTES as usize == ATTRIBUTE_HEAD_BYTES);

impl SpaceVfs {
    /// Note for the files in `moved`, which has just been renamed, whether they are published at
    /// their new path.
    ///
    /// Attribute files of macOS are no artifacts, and can be changed at any time.
    ///
    /// The client learns from the time of the change that it may no longer write to a file.
    pub(super) fn publish_moved(
        &self,
        tx: &mut StoreTx<'_>,
        moved: &StoredInode,
        from_rel: &str,
        to_rel: &str,
    ) -> Result<()> {
        if !is_in_artifacts(from_rel) && !is_in_artifacts(to_rel) {
            return Ok(());
        }
        let mut changed = Vec::new();
        let mut waiting = vec![(moved.clone(), to_rel.to_owned())];
        while let Some((mut inode, path)) = waiting.pop() {
            match inode.ftype {
                FType3::Dir => {
                    for (name, child) in tx.dirents(inode.ino)? {
                        let child = tx.inode(child)?;
                        waiting.extend(child.map(|child| (child, format!("{path}/{name}"))));
                    }
                }
                FType3::Reg => {
                    let is_published = (artifact_key(&path).is_some()
                        && !tx.is_attribute_file(last_name(&path), &inode)?)
                        || (inode.artifact_published
                            && inode.nlink > 1
                            && self.has_other_key(inode.ino, from_rel));
                    if inode.artifact_published != is_published {
                        inode.artifact_published = is_published;
                        inode.ctime_ns = inode.ctime_ns.max(moved.ctime_ns);
                        changed.push(inode);
                    }
                }
                FType3::Lnk => {}
            }
        }
        tx.make_room_for_inodes(changed.len())?;
        changed.iter().try_for_each(|inode| tx.put_inode(inode))
    }

    /// Whether a file has the name of an artifact besides those at `moved` or below it, where the
    /// bookkeeping still has the names that a rename has just taken away.
    fn has_other_key(&self, ino: u64, moved: &str) -> bool {
        let is_moved = |name: &str| {
            let rest = name.strip_prefix(moved);
            rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        };
        let names = self.names_of(ino);
        let mut others = names.iter().filter(|name| !is_moved(name));
        others.any(|name| artifact_key(name).is_some())
    }

    /// Give an artifact a second name for programs that have it open, when an NFS client asks to
    /// rename it so that it can replace or remove it.
    ///
    /// The key keeps the file until another one replaces it, so that a crash in between does not
    /// lose it, and nobody removes an artifact by accident.
    pub(super) fn keep_for_reader(
        &self,
        mut tx: StoreTx<'_>,
        mut dir: StoredInode,
        mut entries: BTreeMap<String, u64>,
        mut artifact: StoredInode,
        name: &str,
    ) -> std::result::Result<WccData, NfsStat3> {
        assert!(artifact.artifact_published && is_removed(name));
        let before = dir.to_fattr3().to_wcc_attr();
        if entries.contains_key(name) {
            return Err(NfsStat3::Exist);
        }
        let path = self.rel_path_for(dir.ino, Some(name));
        let now = self.store.next_monotonic_ns();
        entries.insert(name.to_owned(), artifact.ino);
        artifact.nlink = artifact.nlink.saturating_add(1);
        artifact.ctime_ns = now;
        dir.mtime_ns = now;
        dir.ctime_ns = now;
        tx.put_inode(&artifact)
            .and_then(|()| tx.put_dirents(dir.ino, &entries))
            .and_then(|()| tx.put_inode(&dir))
            .and_then(|()| self.commit_edit(tx, &[path], Touched::Other))
            .map_err(|err| change_failed(&err))?;
        self.add_link(artifact.ino, dir.ino, name);
        Ok(WccData {
            before: Some(before),
            after: Some(dir.to_fattr3()),
        })
    }

    /// Whether macOS keeps the attributes of another file in this one. `false` if its content is
    /// not here by `until`, and for an empty file: that has no attributes, and can be a user's own.
    async fn holds_attributes(&self, ino: u64, name: &str, until: Instant) -> bool {
        if !is_attribute_name(name) {
            return false;
        }
        // Content that is here is read even when the time is over.
        let head = timeout_at(until, self.read(ino, 0, HEAD_BYTES)).await;
        matches!(head, Ok(Ok(head)) if !head.data.is_empty() && is_attribute_file(name, &head.data))
    }

    /// List files in `artifacts/` from the first one after the key `after`, without those in which
    /// macOS keeps attributes.
    ///
    /// Reads the database between two awaits, so this needs a thread that may block.
    pub async fn list_artifacts(&self, after: Option<&str>) -> Result<ArtifactPage> {
        let heads_until = Instant::now() + Duration::from_secs(ARTIFACT_HEADS_SECONDS);
        let mut page = ArtifactPage::default();
        let view = self.store.view()?;
        let after = after.unwrap_or("");
        let Some(root) = self.lookup_rel_path(ARTIFACTS_DIR)? else {
            return Ok(page);
        };
        // The directories on the way to the next file, with what is left of each.
        let mut dirs = vec![(String::new(), entries_after(&view, root, "", after)?)];
        while let Some((prefix, entries)) = dirs.last_mut() {
            let Some((name, ino)) = entries.next() else {
                dirs.pop();
                continue;
            };
            let key = format!("{prefix}{name}");
            // No program can open a path that is longer.
            if is_transient(&name) || key.len() > ARTIFACT_KEY_BYTES_MAX {
                continue;
            }
            let Some(inode) = view.inode(ino)? else {
                continue;
            };
            match inode.ftype {
                FType3::Dir => {
                    let prefix = key + "/";
                    let entries = entries_after(&view, ino, &prefix, after)?;
                    dirs.push((prefix, entries));
                }
                FType3::Reg if compare_keys(&key, after).is_gt() => {
                    let is_attributes = match view.is_attribute_file(&name, &inode)? {
                        Some(known) => known,
                        None => self.holds_attributes(ino, &name, heads_until).await,
                    };
                    if is_attributes {
                        continue;
                    }
                    let published = inode.artifact_published;
                    if !page.push(ArtifactEntry { key, published }) {
                        break;
                    }
                }
                FType3::Reg | FType3::Lnk => {}
            }
        }
        assert!(!page.more || !page.artifacts.is_empty());
        Ok(page)
    }
}

fn is_in_artifacts(rel_path: &str) -> bool {
    let rest = rel_path.strip_prefix(ARTIFACTS_DIR);
    rest.is_some_and(|rest| rest.starts_with('/'))
}

/// Names and inodes in the directory at `prefix`, without those that come before `after`.
fn entries_after(
    view: &StoreView,
    dir: u64,
    prefix: &str,
    after: &str,
) -> Result<btree_map::IntoIter<String, u64>> {
    let mut entries = view.dirents(dir)?;
    // Elsewhere all of them follow, or the listing would not have come here.
    if let Some(rest) = after.strip_prefix(prefix) {
        let name = rest.split('/').next().unwrap_or(rest);
        entries = entries.split_off(name);
    }
    Ok(entries.into_iter())
}

#[cfg(test)]
mod tests;
