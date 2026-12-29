//! `union-cas`: Git objects, the store and the operations of `jj`, and `artifacts/`.

use super::{
    bases::{read_slice, update_alone, Adopted, StoredBases, UnionBases, ADOPTED},
    local::LocalArea,
    paths::{apply_paths, follow, Manifests},
    slice::{back_off, is_conflict, Place, Progress, SliceCache, SliceJob, StoredSlice},
};
use crate::{
    contributions::repository::{RepoFiles, Repository},
    snapshot_build::{store_files, FileContent},
};
use space_core::{
    limits::SLICE_CAS_ATTEMPTS_MAX,
    model::{Blake3Digest, InodePayload, SharedSlice},
    shared::{
        classify_repo_path, merge_paths, Listing, PathMerge, PathMergeInput, RepoPath, SharedEntry,
        SliceBases,
    },
    Result, SpaceError,
};
use space_nfs::{
    crash_point,
    storage::{ExtentPin, StoreView, StoredInode},
    FlushedFile,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

const SLICE: SharedSlice = SharedSlice::UnionCas;

/// The files of a capture, which are read while the pin exists.
#[derive(Clone)]
pub(super) struct Source {
    pub(super) view: StoreView,
    pub(super) pin: Arc<ExtentPin>,
}

/// Files of this host as a snapshot stores them.
#[derive(Default)]
pub(super) struct Stored {
    pub(super) entries: BTreeMap<String, SharedEntry>,
    pub(super) manifests: Manifests,
    pub(super) read: Vec<FlushedFile>,
}

/// What this host has to publish in `union-cas`.
#[derive(Default)]
pub(super) struct UnionLocal {
    /// Files below `repo/` that the slice lacks.
    repo: BTreeMap<String, SharedEntry>,
    area: BTreeMap<String, SharedEntry>,
    manifests: Manifests,
    /// Number and time of the content of each file.
    inos: BTreeMap<String, (u64, u64)>,
    read: Vec<FlushedFile>,
}

/// How a publication of `union-cas` ended.
#[derive(Debug, Default)]
pub struct UnionOutcome {
    /// Whether a root was written.
    pub is_published: bool,
    /// An artifact that has changed meanwhile, so that the rest waits.
    pub stopped_at: Option<String>,
    /// Files that cannot be published, because their content is gone.
    pub left_out: BTreeSet<String>,
}

/// Chunks of a file whose stored form is known.
pub(super) fn chunks_of(inode: &StoredInode) -> Vec<Blake3Digest> {
    match &inode.remote_payload {
        Some(InodePayload::SingleChunk { blake3 }) => vec![*blake3],
        Some(InodePayload::Chunked { .. }) => {
            let manifest = inode.remote_manifest.iter().flat_map(|refs| refs.iter());
            manifest.map(|chunk| chunk.blake3).collect()
        }
        _ => Vec::new(),
    }
}

impl UnionLocal {
    /// Leave out the files below `repo/` that `stored` has by now.
    fn retain_lacking(&mut self, stored: &StoredSlice) -> Result<()> {
        let mut held = Vec::new();
        for path in self.repo.keys() {
            if stored.holds(path)? {
                held.push(path.clone());
            }
        }
        for path in held {
            self.repo.remove(&path);
        }
        Ok(())
    }
}

/// Refuse to go on without the files `gone`, paths in the Space, if `stored` names one of them just
/// as this host knows it. Its absence would look like a deletion, and other hosts may still have
/// the content.
pub(super) fn check_not_shared<T: StoredBases>(
    bases: &mut T,
    gone: &BTreeSet<String>,
    stored: &StoredSlice,
) -> Result<()> {
    let area = T::SLICE.area();
    let there = &stored.listing.area;
    let known = bases.area();
    let in_area = gone.iter().filter_map(|path| path.strip_prefix(area));
    let mut in_area = in_area.filter_map(|path| path.strip_prefix('/'));
    let lost = in_area.find(|path| {
        let there = there.get(*path);
        there.is_some() && known.get(&(*path).to_owned(), there) == there
    });
    lost.map_or(Ok(()), |path| {
        Err(SpaceError::PublicationIncomplete {
            slice: T::SLICE,
            reason: format!(
                "the content of '{area}/{path}' is neither here nor in the bucket; let a host \
                 that has it publish it, or run `kleya space recover --shared`"
            ),
        })
    })
}

impl SliceJob {
    /// Leave out the files whose content is neither here nor in the bucket any more, so that they
    /// do not keep the others from being published.
    pub(super) async fn retain_readable(
        &self,
        files: &mut RepoFiles,
        dir: &str,
        carry: &BTreeSet<Blake3Digest>,
    ) -> Result<BTreeSet<String>> {
        let mut gone = BTreeSet::new();
        for (path, inode) in files.iter().filter(|(_, inode)| inode.is_remote()) {
            for chunk in chunks_of(inode) {
                if carry.contains(&chunk) {
                    continue;
                }
                let read = self.vfs().flights().read_for_flush(&chunk).await;
                if read.map_err(std::io::Error::other)?.is_none() {
                    gone.insert(path.clone());
                    break;
                }
            }
        }
        files.retain(|path, _| !gone.contains(path));
        Ok(gone
            .into_iter()
            .map(|path| format!("{dir}/{path}"))
            .collect())
    }

    /// Store the content of `files`.
    pub(super) async fn store(
        &self,
        slice: SharedSlice,
        source: &Source,
        files: BTreeMap<String, FileContent>,
        carry: &Arc<BTreeSet<Blake3Digest>>,
        progress: &mut Progress,
    ) -> Result<Stored> {
        let uploader = self.uploader(slice, Arc::clone(carry));
        let from = (&source.view, &source.pin);
        let stored = Box::pin(store_files(&uploader, from, files, progress)).await?;
        let entries = stored.entries.iter();
        let entries = entries.map(|(path, entry)| (path.clone(), entry.into()));
        Ok(Stored {
            entries: entries.collect(),
            manifests: stored.manifests,
            read: stored.read,
        })
    }

    /// Store the content of everything that `union-cas` lacks. `area` is `artifacts/`.
    pub(super) async fn store_union(
        &self,
        source: &Source,
        repository: &mut Repository,
        area: &mut LocalArea,
        stored: &StoredSlice,
        progress: &mut Progress,
    ) -> Result<(UnionLocal, BTreeSet<String>)> {
        let mut own = std::mem::take(&mut repository.own);
        let operations = std::mem::take(&mut repository.operations);
        let is_object = |path: &String| classify_repo_path(path) == RepoPath::JjObject;
        own.extend(operations.into_iter().filter(|(path, _)| is_object(path)));
        let mut lacking = BTreeMap::new();
        for (path, inode) in own {
            if !stored.holds(&path)? {
                lacking.insert(path, inode);
            }
        }
        let mut own = lacking;
        let carry = &stored.chunks;
        let mut gone = self.retain_readable(&mut own, "repo", carry).await?;
        let files = &mut area.files;
        gone.extend(self.retain_readable(files, SLICE.area(), carry).await?);

        // Paths of both are different, because the first ones begin with a dot.
        let inos = own.iter().chain(area.files.iter());
        let inos = inos.map(|(path, it)| (path.clone(), (it.ino, it.content_ns)));
        let mut local = UnionLocal {
            inos: inos.collect(),
            ..UnionLocal::default()
        };
        let captured = |(path, inode)| (path, FileContent::Captured(Box::new(inode)));
        let repo = own.into_iter().map(captured).collect();
        let repo = self.store(SLICE, source, repo, carry, progress).await?;
        let files = area.files.clone().into_iter().map(captured).collect();
        let files = self.store(SLICE, source, files, carry, progress).await?;
        local.repo = repo.entries;
        local.area = files.entries;
        local.area.extend(area.entries.clone());
        local.manifests = repo.manifests;
        local.manifests.extend(files.manifests);
        local.read = repo.read;
        local.read.extend(files.read);
        Ok((local, gone))
    }

    fn merge_area(
        &self,
        local: &BTreeMap<String, SharedEntry>,
        stored: &StoredSlice,
    ) -> Result<PathMerge> {
        let bases: SliceBases<UnionBases> = read_slice(self.vfs().store())?;
        Ok(merge_paths(&PathMergeInput {
            endpoint: &self.endpoint,
            bases: &bases.bases.area,
            local,
            stored: &stored.listing.area,
        }))
    }

    /// Publish `local`, and apply what others have changed in `artifacts/`. The slice gets a root
    /// even if it holds nothing.
    pub(super) async fn publish_union(
        &self,
        mut place: Place,
        mut local: UnionLocal,
        cache: &mut SliceCache,
        progress: &mut Progress,
    ) -> Result<UnionOutcome> {
        for attempt in 1..=SLICE_CAS_ATTEMPTS_MAX {
            if attempt > 1 {
                back_off(attempt - 1).await;
                place = self.next_place::<UnionBases>(&place).await?;
                self.load(SLICE, place.root.as_ref(), cache).await?;
            }
            let stored = cache.stored.clone().unwrap_or_default();
            let is_in_doubt = cache.is_in_doubt();
            local.retain_lacking(&stored)?;
            let merge = self.merge_area(&local.area, &stored)?;
            let is_needed = !local.repo.is_empty()
                || !stored.divided.repo.is_empty()
                || merge.publishes()
                || place.is_repair()
                || is_in_doubt
                || place.root.is_none();
            let mut listed = Vec::new();
            if is_needed {
                let mut listing = Listing::clone(&stored.listing);
                // Hosts of an earlier version look for a whole pack in each snapshot alone.
                listing.repo.extend(stored.divided.repo.clone());
                listing.manifests.extend(stored.divided.manifests.clone());
                listing.repo.extend(local.repo.clone());
                listing.area.clone_from(&merge.stored);
                listing.manifests.extend(local.manifests.clone());
                drop(listing.take_half_packs());
                let ours = local.repo.keys();
                listed.extend(
                    ours.filter(|path| listing.repo.contains_key(*path))
                        .cloned(),
                );
                listing.retain_needed_manifests();
                let (sent, agreed) = (merge.agreed.clone(), merge.agreed.clone());
                let written = self.commit(
                    &place,
                    listing,
                    move |bases: &mut UnionBases, snapshot| bases.area.sending(snapshot, &sent),
                    move |bases: &mut UnionBases| bases.area.record(&agreed, true),
                    cache,
                    progress,
                );
                match written.await {
                    Err(error) if is_conflict(&error) => continue,
                    written => written?,
                }
            }
            let now = cache.stored.clone().unwrap_or_default();
            let published = is_needed.then_some(listed);
            let finished = self.finish_union(local, merge, published, now).await;
            if finished.is_err() || is_in_doubt {
                // The next pass reads the root again, and notes which files it holds.
                *cache = SliceCache::default();
            }
            return finished;
        }
        Err(SpaceError::PublicationIncomplete {
            slice: SLICE,
            reason: format!("other hosts were faster {SLICE_CAS_ATTEMPTS_MAX} times"),
        })
    }

    /// Note what is published now, and make the changes that `merge` asks for. `published` are
    /// the files below `repo/` that this host has added to the root, if it wrote one.
    async fn finish_union(
        &self,
        local: UnionLocal,
        merge: PathMerge,
        published: Option<Vec<String>>,
        stored: StoredSlice,
    ) -> Result<UnionOutcome> {
        let UnionLocal {
            area, inos, read, ..
        } = local;
        let endpoint = self.endpoint;
        self.blocking(move |vfs| {
            vfs.record_flushed(&read)?;
            let is_same = |path: &String| area.get(path) == merge.stored.get(path);
            let artifacts = area.keys().filter(|path| is_same(path));
            let shared = published.iter().flatten().chain(artifacts);
            let shared = shared.filter_map(|path| inos.get(path).copied());
            vfs.note_shared(&shared.collect::<Vec<_>>())?;
            crash_point();
            if published.is_some() {
                let adopted = Adopted {
                    snapshot: stored.root.as_ref().map(|root| root.root().root_snapshot),
                    parts: stored.parts.iter().copied().collect(),
                };
                update_alone(vfs, ADOPTED, |known: &mut Adopted| {
                    known.clone_from(&adopted);
                    Ok(())
                })?;
            } else {
                let agreed = &merge.agreed;
                update_alone(
                    vfs,
                    UnionBases::NAME,
                    |bases: &mut SliceBases<UnionBases>| {
                        bases.bases.area.record(agreed, true);
                        Ok(())
                    },
                )?;
            }
            let manifests = &stored.listing.manifests;
            let applied = apply_paths::<UnionBases>(vfs, &endpoint, &merge, manifests, true)?;
            Ok(UnionOutcome {
                is_published: published.is_some(),
                stopped_at: applied.stopped_at,
                left_out: BTreeSet::new(),
            })
        })
        .await
    }

    /// Apply what others have published in `artifacts/`, without publishing anything.
    pub(super) async fn follow_union(
        &self,
        area: &LocalArea,
        stored: &StoredSlice,
    ) -> Result<UnionOutcome> {
        let (known, unknown) = area.known();
        let bases: SliceBases<UnionBases> = read_slice(self.vfs().store())?;
        let merge = follow(
            &self.endpoint,
            &bases.bases.area,
            &known,
            &unknown,
            &stored.listing.area,
        );
        let listing = Arc::clone(&stored.listing);
        let endpoint = self.endpoint;
        self.blocking(move |vfs| {
            update_alone(
                vfs,
                UnionBases::NAME,
                |bases: &mut SliceBases<UnionBases>| {
                    bases.bases.area.record(&merge.agreed, false);
                    Ok(())
                },
            )?;
            let applied =
                apply_paths::<UnionBases>(vfs, &endpoint, &merge, &listing.manifests, false)?;
            Ok(UnionOutcome {
                is_published: false,
                stopped_at: applied.stopped_at,
                left_out: BTreeSet::new(),
            })
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::publication::bases::CoordBases;

    #[test]
    fn a_shared_file_without_its_content_is_not_a_deleted_one() {
        let entry = |mtime_ns| SharedEntry::File {
            payload: InodePayload::SingleChunk {
                blake3: Blake3Digest::hash(b"content"),
            },
            mode: 0o644,
            size: 7,
            mtime_ns,
        };
        let mut bases = CoordBases::default();
        bases.area.applied(&"dir/a".to_owned(), Some(&entry(1)));
        let mut check = |gone: &str, stored: Option<u64>| {
            let area = stored.map(|at| ("dir/a".to_owned(), entry(at)));
            let listing = Listing {
                area: area.into_iter().collect(),
                ..Listing::default()
            };
            let stored = StoredSlice {
                listing: Arc::new(listing),
                ..StoredSlice::default()
            };
            check_not_shared(&mut bases, &[gone.to_owned()].into(), &stored)
        };
        let refused = check("shared/dir/a", Some(1)).unwrap_err().to_string();
        assert!(refused.contains("'shared/dir/a'"), "{refused}");
        // Another host has changed or removed it, which stands without the content here.
        assert!(check("shared/dir/a", Some(2)).is_ok());
        assert!(check("shared/dir/a", None).is_ok());
        // Nobody else knows of these.
        for path in ["shared/dir/b", "repo/dir/a", "artifacts/dir/a"] {
            assert!(check(path, Some(1)).is_ok(), "{path}");
        }
    }
}
