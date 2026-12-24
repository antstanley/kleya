//! Which files in `artifacts/` are published, and the listing of both kinds.
//!
//! A file is published by renaming it, or a directory that it is in, to a path in `artifacts/`.
//! From then on its content cannot change. A file that a program writes there directly is not
//! published, because nobody can tell when it is complete.

use super::SpaceVfs;
use crate::{
    proto::FType3,
    storage::{StoreTx, StoreView, StoredInode},
};
use space_core::{
    artifacts::{artifact_key, may_follow, ArtifactEntry, ArtifactPage, ARTIFACTS_DIR},
    limits::ARTIFACT_KEY_BYTES_MAX,
    Result,
};

impl SpaceVfs {
    /// Note for the files in `moved`, which has just been renamed, whether they are published at
    /// their new path.
    ///
    /// The client learns from the time of the change that it may no longer write to a file.
    pub(super) fn publish_moved(
        tx: &mut StoreTx<'_>,
        moved: &StoredInode,
        from_rel: &str,
        to_rel: &str,
    ) -> Result<()> {
        if !is_in_artifacts(from_rel) && !is_in_artifacts(to_rel) {
            return Ok(());
        }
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
                    let is_published = artifact_key(&path).is_some()
                        // Another name of it may still be that of an artifact.
                        || (inode.artifact_published && inode.nlink > 1);
                    if inode.artifact_published != is_published {
                        inode.artifact_published = is_published;
                        inode.ctime_ns = inode.ctime_ns.max(moved.ctime_ns);
                        tx.put_inode(&inode)?;
                    }
                }
                FType3::Lnk => {}
            }
        }
        Ok(())
    }

    /// List files in `artifacts/` from the first one after the key `after`.
    pub fn list_artifacts(&self, after: Option<&str>) -> Result<ArtifactPage> {
        let mut page = ArtifactPage::default();
        let view = self.store.view()?;
        let root = self.lookup_rel_path(ARTIFACTS_DIR)?;
        let after = after.unwrap_or("");
        let mut waiting = Vec::new();
        if let Some(root) = root {
            waiting = entries_after(&view, root, "", after)?;
        }
        while let Some((key, ino)) = waiting.pop() {
            let Some(inode) = view.inode(ino)? else {
                continue;
            };
            match inode.ftype {
                FType3::Dir => {
                    waiting.extend(entries_after(&view, ino, &format!("{key}/"), after)?);
                }
                FType3::Reg if key != after => {
                    let entry = ArtifactEntry {
                        key,
                        published: inode.artifact_published,
                    };
                    if !page.push(entry) {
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

/// Keys and inodes of what is in a directory and does not come before `after`, last one first.
///
/// A path that is longer than any program can open is left out.
fn entries_after(
    view: &StoreView,
    dir: u64,
    prefix: &str,
    after: &str,
) -> Result<Vec<(String, u64)>> {
    let entries = view.dirents(dir)?.into_iter().rev();
    let entries = entries.map(|(name, ino)| (format!("{prefix}{name}"), ino));
    let is_listed = |key: &str| {
        key.len() <= ARTIFACT_KEY_BYTES_MAX
            && artifact_key(&format!("{ARTIFACTS_DIR}/{key}")).is_some()
            && may_follow(key, after)
    };
    Ok(entries.filter(|(key, _)| is_listed(key)).collect())
}

#[cfg(test)]
mod tests;
