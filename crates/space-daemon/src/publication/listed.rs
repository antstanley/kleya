//! What all snapshots of `union-cas` list together, and what this host does if that is less than
//! it took for shared.

use super::slice::{adopt_files, ChunkSet, SliceJob};
use crate::contributions::{
    reader::Tips,
    repository::{files_below, is_shared, SmallFiles},
};
use space_core::{
    model::UnpublishedArea,
    shared::{classify_repo_path, Listing, RepoPath},
    Result,
};
use space_nfs::{
    storage::{Contributed, EditMark},
    SpaceVfs,
};
use std::{collections::BTreeSet, sync::Arc};
use tracing::warn;

/// What this host remembers of a part of a listing. The part itself never changes.
#[derive(Debug, Clone, Default)]
pub(super) struct KnownPart {
    /// Digests of the chunks of its files, with those of `halves`.
    pub(super) chunks: ChunkSet,
    /// Paths of its files below `repo/`, without those of `halves`.
    paths: Arc<BTreeSet<String>>,
    /// Files of packs of which it does not have all that Git needs.
    halves: Arc<Listing>,
}

impl KnownPart {
    /// `listing` is what the part has apart from `halves`.
    pub(super) fn of(listing: &Listing, halves: Listing) -> Result<Self> {
        let mut chunks = listing.chunks()?;
        chunks.append(&mut halves.chunks()?);
        Ok(Self {
            chunks: Arc::new(chunks),
            paths: Arc::new(listing.repo.keys().cloned().collect()),
            halves: Arc::new(halves),
        })
    }
}

/// The files below `repo/` that the snapshots of `union-cas` list, as Git can use them.
pub(super) struct Listed {
    /// What the first snapshot lists itself.
    own: Arc<Listing>,
    /// Paths in the parts.
    parts: Vec<Arc<BTreeSet<String>>>,
    /// Packs whose files are in several of the snapshots.
    pub(super) divided: Arc<Listing>,
}

/// Paths of the pack and of the index that the file of a pack at `path` belongs to.
fn pack_files(path: &str) -> [String; 2] {
    let stem = path.rsplit_once('.').map_or(path, |(stem, _)| stem);
    ["pack", "idx"].map(|end| format!("{stem}.{end}"))
}

impl Listed {
    /// `halves` are the files of packs that the first snapshot has only half of, beside `own`.
    pub(super) fn new<'a>(
        own: Arc<Listing>,
        halves: &Listing,
        parts: impl Iterator<Item = &'a KnownPart>,
    ) -> Self {
        let parts: Vec<&KnownPart> = parts.collect();
        let of_parts = parts.iter().map(|part| part.halves.as_ref());
        let mut divided = Listing::join_half_packs(of_parts.chain([halves]));
        let mut listed = Self {
            own,
            parts: parts.iter().map(|part| Arc::clone(&part.paths)).collect(),
            divided: Arc::default(),
        };
        // One that is whole somewhere is not divided any more, whatever else there is of it: no
        // root could take that in alone, so each host would write one after the other.
        let is_whole = |path: &str| pack_files(path).iter().any(|file| listed.contains(file));
        divided.repo.retain(|path, _| !is_whole(path));
        divided.retain_needed_manifests();
        listed.divided = Arc::new(divided);
        listed
    }

    /// Whether other hosts find the file at `path` below `repo/`.
    fn contains(&self, path: &str) -> bool {
        self.own.repo.contains_key(path)
            || self.divided.repo.contains_key(path)
            || self.parts.iter().any(|part| part.contains(path))
    }

    /// Files below `repo/` that this host takes for shared although nothing lists them: objects
    /// of Git, and the rest.
    fn unlisted(&self, vfs: &SpaceVfs) -> Result<[Vec<u64>; 2]> {
        let view = vfs.store().view()?;
        let small = SmallFiles { vfs, view: &view };
        let (mut objects, mut others) = (Vec::new(), Vec::new());
        for dir in [".git/objects", ".jj/repo"] {
            for (path, inode) in files_below(&small, dir)? {
                if !is_shared(&inode) || self.contains(&path) {
                    continue;
                }
                match classify_repo_path(&path) {
                    RepoPath::GitObject(_) | RepoPath::GitPack { .. } => objects.push(inode.ino),
                    _ => others.push(inode.ino),
                }
            }
        }
        Ok([objects, others])
    }
}

impl SliceJob {
    /// Have the files of the packs that no snapshot lists as a whole. Only the memory of this
    /// daemon says that they are here, because the next root of a host that may publish lists them
    /// again.
    pub(super) async fn adopt_divided(&self, divided: Arc<Listing>) -> Result<()> {
        if divided.repo.is_empty() {
            return Ok(());
        }
        let may_publish = self.may_publish();
        self.blocking(move |vfs| {
            adopt_files(vfs, &divided)?;
            if may_publish {
                // Until that root is there, hosts of an earlier version lack them.
                let repo = [EditMark::Area(UnpublishedArea::Repo)];
                vfs.change_shared(|change| change.mark(&repo).map(Some))?;
            }
            Ok(())
        })
        .await?;
        self.applier.expect_objects();
        Ok(())
    }

    /// Do not take a file for shared any longer that no snapshot lists. Whoever joins later does
    /// not get it, and this host may be the only one that can publish it.
    pub(super) async fn renounce_unlisted(&self, listed: Listed) -> Result<()> {
        if !self.may_publish() {
            return Ok(());
        }
        let count = self.blocking(move |vfs| {
            let [objects, others] = listed.unlisted(vfs)?;
            // This pass publishes the objects that a ref needs, and no others.
            vfs.renounce_shared(&objects, Some(Contributed::Unneeded))?;
            vfs.renounce_shared(&others, None)?;
            Ok(objects.len() + others.len())
        });
        let count = count.await?;
        if count > 0 {
            // It knows only which objects were needed beside those.
            self.reader.note_tips(Tips::default());
            warn!(count, "the shared data lacks files that this host has");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use space_core::{
        model::{Blake3Digest, InodePayload},
        shared::SharedEntry,
    };

    fn listing(paths: &[&str]) -> Listing {
        let entry = SharedEntry::File {
            payload: InodePayload::SingleChunk {
                blake3: Blake3Digest::hash(b"content"),
            },
            mode: 0o444,
            size: 7,
            mtime_ns: 1,
        };
        let paths = paths.iter();
        Listing {
            repo: paths
                .map(|path| ((*path).to_owned(), entry.clone()))
                .collect(),
            ..Listing::default()
        }
    }

    #[test]
    fn a_pack_is_divided_only_while_no_snapshot_lists_all_of_it() {
        let name = "a".repeat(40);
        let [index, pack] =
            ["idx", "pack"].map(|end| format!(".git/objects/pack/pack-{name}.{end}"));
        let part = |whole: &[&str], halves: &[&str]| {
            KnownPart::of(&listing(whole), listing(halves)).unwrap()
        };
        let (first, second) = (part(&["x"], &[&index]), part(&["y"], &[&pack]));
        let none = Listing::default();
        let listed = |own: &[&str], halves: &Listing, parts: &[&KnownPart]| {
            Listed::new(Arc::new(listing(own)), halves, parts.iter().copied())
        };

        let both = listed(&["z"], &none, &[&first, &second]);
        assert_eq!(both.divided.repo, listing(&[&index, &pack]).repo);
        for path in ["x", "y", "z", &index, &pack] {
            assert!(both.contains(path), "{path}");
        }
        assert!(!both.contains("other"));
        // The rest of it may be in the first snapshot.
        let with_own = listed(&[], &listing(&[&pack]), &[&first]);
        assert_eq!(with_own.divided.repo.len(), 2);

        let half = listed(&[], &none, &[&first]);
        assert!(half.divided.repo.is_empty() && !half.contains(&index));

        let again = part(&[&index, &pack], &[]);
        // The one that is whole lacks a file of it, which no root could list without the pack.
        let reverse = format!(".git/objects/pack/pack-{name}.rev");
        let third = part(&[], &[&pack, &reverse]);
        for whole in [
            listed(&[&index, &pack], &none, &[&first, &second]),
            listed(&[], &none, &[&first, &second, &again]),
            listed(&[&index, &pack], &none, &[&first, &third]),
            listed(&[], &none, &[&first, &third, &again]),
        ] {
            assert!(whole.divided.repo.is_empty());
            assert!(whole.contains(&index) && whole.contains(&pack));
        }
        let all = listed(&[], &none, &[&first, &third]);
        assert_eq!(all.divided.repo.len(), 3);
    }
}
