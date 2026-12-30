//! `coord`: Git refs and config, the heads of the commit tables of `jj`, and `shared/`.

use super::{
    bases::{read_slice, update, update_alone, CoordBases, StoredBases as _},
    local::LocalArea,
    paths::{apply_paths, follow, Manifests},
    slice::{back_off, is_conflict, CoordTurn, Place, Progress, SliceJob, StoredSlice},
    union::Source,
};
use crate::{
    contributions::{
        apply::{change_refs, is_locked, replace_refs, GIT_DIR},
        repository::Repository,
        restore::{held_refs, local_refs},
        tools::{config_entries, edit_config},
        Copies,
    },
    snapshot_build::FileContent,
};
use space_core::{
    limits::{REPO_FILE_BYTES_MAX, SHARED_REFS_BYTES_MAX, SLICE_CAS_ATTEMPTS_MAX},
    model::{Blake3Digest, InodePayload, SharedSlice, WorkspaceName},
    shared::{
        classify_repo_path, encode_config, encode_refs, merge_config, merge_heads, merge_paths,
        merge_refs, merge_refs_of_limited_writer, read_refs, shareable_config, Ancestry,
        AncestryQuestion, ConfigMerge, HeadMerge, HeldRefs, Listing, Oid, PathMerge,
        PathMergeInput, RefChange, RefFiles, RefMap, RefMerge, RefMergeInput, RefName, RefValue,
        RepoPath, SharedConfig, SharedEntry, SliceBases, SHOWN_REMOTE,
    },
    vcs::ensure_managed_git_config,
    Result, SpaceError,
};
use space_nfs::{crash_point, FlushedFile, SharedChange, SpaceVfs, Staged};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

const SLICE: SharedSlice = SharedSlice::Coord;
const FILE_MODE: u32 = 0o644;
const TABLES: &str = ".jj/repo/store/extra";
const TABLE_HEADS: &str = ".jj/repo/store/extra/heads";
const CONFIG: &str = ".git/config";
const PACKED_REFS: &str = ".git/packed-refs";
/// Rounds of asking Git about commits. One answer can lead to other questions, but not to many.
const ROUNDS_MAX: usize = 16;

/// What `coord` holds of the repository.
#[derive(Debug, Clone, Default)]
pub struct CoordState {
    refs: RefFiles,
    config: SharedConfig,
    tables: BTreeSet<String>,
}

impl CoordState {
    /// Whether nobody has published anything of a repository.
    pub(super) fn is_empty(&self) -> bool {
        self.refs.refs.is_empty() && self.config.values.is_empty() && self.tables.is_empty()
    }
}

/// What this host has of the repository.
pub(super) struct LocalRepo {
    refs: RefFiles,
    held: HeldRefs,
    config: SharedConfig,
    /// The file that `config` is from.
    config_file: Vec<u8>,
    tables: BTreeSet<String>,
    /// Whether it has only what every host has from the first mount on.
    is_unused: bool,
}

/// What this host has of everything in `coord`.
#[derive(Default)]
pub(super) struct CoordLocal {
    /// `None` if this host has no repository that can be shared.
    pub(super) repo: Option<LocalRepo>,
    pub(super) area: BTreeMap<String, SharedEntry>,
    /// Paths of files whose content is not known.
    pub(super) unknown: BTreeSet<String>,
    /// How snapshots have the content of attribute files of macOS, if one does.
    attributes: BTreeMap<String, InodePayload>,
    manifests: Manifests,
    /// Number and time of the content of each file.
    inos: BTreeMap<String, (u64, u64)>,
    read: Vec<FlushedFile>,
}

/// How a publication or an application of `coord` ended.
#[derive(Debug, Clone, Default)]
pub struct CoordOutcome {
    /// Whether a root was written.
    pub is_published: bool,
    /// Refs that keep another value here, with the name that has it or the reason.
    pub diverged: BTreeMap<RefName, Option<RefName>>,
    /// Refs whose stored value is not applied, because they are in use here.
    pub withheld: BTreeSet<RefName>,
    /// Refs that a limited writer has changed and keeps.
    pub kept: BTreeSet<RefName>,
    /// Refs that wait for the next pass, because they have changed or are locked.
    pub waiting: BTreeSet<RefName>,
    /// The first of them that Git has locked.
    pub locked: Option<RefName>,
    /// Marks of `jj` that this host has deleted and the store still has.
    pub deleted_marks: BTreeMap<RefName, Oid>,
    /// Paths in `shared/` that this host has changed and may not publish.
    pub unpublished: BTreeSet<String>,
    /// Refs whose commits are not here, or all that change if nobody can tell.
    pub incomplete: BTreeSet<RefName>,
    /// Whether Git has said that commits of the refs in `incomplete` are missing.
    pub lacks_commits: bool,
    /// Files of refs that cannot be read.
    pub unreadable: BTreeSet<String>,
    /// A path in `shared/` that has changed meanwhile, so that the rest waits.
    pub stopped_at: Option<String>,
}

impl CoordOutcome {
    /// Whether another pass can apply more, although the store does not change.
    #[must_use]
    pub fn is_waiting(&self) -> bool {
        !self.waiting.is_empty() || !self.incomplete.is_empty() || self.stopped_at.is_some()
    }

    /// Whether operations of `jj` have to wait for refs that this pass could not apply. A mark of
    /// `jj` whose commit is missing is none of them: no operation may need it any more, and nobody
    /// can delete it from the store.
    #[must_use]
    pub fn lacks_refs(&self) -> bool {
        let names = self.waiting.union(&self.incomplete);
        let mut names = names.filter(|name| !self.is_mark_without_commit(name));
        names.next().is_some()
    }

    /// Whether marks of `jj` are not applied, because their commits are missing.
    #[must_use]
    pub fn lacks_marked_commits(&self) -> bool {
        let mut names = self.incomplete.iter();
        names.any(|name| self.is_mark_without_commit(name))
    }

    fn is_mark_without_commit(&self, name: &RefName) -> bool {
        name.is_mark_of_jj() && self.incomplete.contains(name)
    }
}

/// The merges of all kinds of data in `coord`.
struct CoordMerge {
    refs: RefMerge,
    config: ConfigMerge,
    tables: HeadMerge<String>,
    area: PathMerge,
    /// Whether the first three are about anything.
    has_repo: bool,
}

impl CoordMerge {
    /// Record in the bases what the store has now.
    fn note(&self, vfs: &SpaceVfs, is_published: bool) -> Result<()> {
        type Bases = SliceBases<CoordBases>;
        update_alone(vfs, CoordBases::NAME, |bases: &mut Bases| {
            self.record(&mut bases.bases, is_published);
            Ok(())
        })
    }

    /// What is known of the outcome before anything is changed.
    fn outcome(&self) -> CoordOutcome {
        CoordOutcome {
            diverged: self.refs.diverged.clone(),
            withheld: self.refs.withheld.clone(),
            kept: self.refs.kept.clone(),
            deleted_marks: self.refs.deleted_marks.clone(),
            ..CoordOutcome::default()
        }
    }

    const fn publishes(&self) -> bool {
        self.refs.publishes() || self.config.publishes() || self.area.publishes()
    }

    fn sending(&self, bases: &mut CoordBases, snapshot: Blake3Digest) {
        if self.has_repo {
            bases.refs.sending(snapshot, &self.refs);
            bases.config.sending(snapshot, &self.config.agreed);
            bases.tables.sending(snapshot, &self.tables.agreed);
        }
        bases.area.sending(snapshot, &self.area.agreed);
    }

    fn record(&self, bases: &mut CoordBases, is_published: bool) {
        if self.has_repo {
            bases.refs.record(&self.refs, is_published);
            bases.config.record(&self.config.agreed, is_published);
            bases.tables.record(&self.tables.agreed, is_published);
        }
        bases.area.record(&self.area.agreed, is_published);
    }
}

fn as_pairs(entries: &[(String, String)]) -> impl Iterator<Item = (&str, &str)> + Clone {
    entries
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
}

impl LocalRepo {
    pub(super) fn new(
        repository: &Repository,
        held: HeldRefs,
        config: &[(String, String)],
    ) -> Self {
        Self {
            refs: repository.refs.clone(),
            held,
            config: shareable_config(as_pairs(config)),
            config_file: repository.config.clone(),
            tables: repository.table_heads.clone(),
            is_unused: repository.is_unused(),
        }
    }
}

impl CoordLocal {
    /// What a host that publishes nothing knows of `area`.
    pub(super) fn known(repo: Option<LocalRepo>, area: &LocalArea) -> Self {
        let (known, unknown) = area.known();
        Self {
            repo,
            area: known,
            unknown,
            attributes: area.attributes.clone(),
            ..Self::default()
        }
    }
}

impl SliceJob {
    /// Read what `stored` says about the repository, unless this host shares none.
    async fn coord_state(&self, stored: &StoredSlice, local: &CoordLocal) -> Result<CoordState> {
        if local.repo.is_none() {
            return Ok(CoordState::default());
        }
        let listing = &stored.listing;
        let (mut packed, mut beside) = (None, Vec::new());
        let mut state = CoordState::default();
        for (path, entry) in &listing.repo {
            let max = match classify_repo_path(path) {
                RepoPath::JjTableHead(id) => {
                    state.tables.insert(id);
                    continue;
                }
                RepoPath::GitConfig => REPO_FILE_BYTES_MAX,
                RepoPath::PackedRefs | RepoPath::GitRef(_) => SHARED_REFS_BYTES_MAX,
                _ => continue,
            };
            let content = self.applier.listed_content(entry, &listing.manifests, max);
            let content = content.await?;
            match path.as_str() {
                PACKED_REFS => packed = Some(content),
                CONFIG => {
                    let entries = config_entries(self.applier.tools.place(), &content).await?;
                    state.config = shareable_config(as_pairs(&entries));
                }
                _ => {
                    let name = path.strip_prefix(".git/").unwrap_or(path);
                    beside.push((name.to_owned(), content));
                }
            }
        }
        let beside = beside.iter();
        let beside = beside.map(|(name, content)| (name.as_str(), content.as_slice()));
        state.refs = read_refs(packed.as_deref(), beside)?;
        Ok(state)
    }

    /// Store the content of everything in `shared/`. Also returns the files whose content is gone.
    pub(super) async fn store_coord(
        &self,
        source: &Source,
        repo: Option<LocalRepo>,
        area: &mut LocalArea,
        carry: &Arc<BTreeSet<Blake3Digest>>,
        progress: &mut Progress,
    ) -> Result<(CoordLocal, BTreeSet<String>)> {
        let files = &mut area.files;
        let gone = self.retain_readable(files, SLICE.area(), carry).await?;
        let inos = files.iter();
        let inos = inos.map(|(path, it)| (path.clone(), (it.ino, it.content_ns)));
        let inos = inos.collect();
        let files = files.clone().into_iter();
        let files = files.map(|(path, it)| (path, FileContent::Captured(Box::new(it))));
        let stored = self.store(SLICE, source, files.collect(), carry, progress);
        let stored = stored.await?;
        let mut entries = stored.entries;
        entries.extend(area.entries.clone());
        let local = CoordLocal {
            attributes: std::mem::take(&mut area.attributes),
            repo,
            area: entries,
            unknown: BTreeSet::new(),
            manifests: stored.manifests,
            inos,
            read: stored.read,
        };
        Ok((local, gone))
    }

    /// Merge refs, and ask Git about commits until nothing is open.
    async fn merge_refs(
        &self,
        local: &LocalRepo,
        bases: &SliceBases<CoordBases>,
        stored: &RefFiles,
        known: &mut Ancestry,
    ) -> Result<RefMerge> {
        let skipped = local.refs.skipped.union(&stored.skipped).cloned().collect();
        let mut held = local.held.clone();
        if self.is_copied {
            // Programs use the repository without the daemon, so every branch counts as in use.
            let refs = local.refs.refs.keys().chain(stored.refs.keys());
            held.0.extend(refs.cloned());
        }
        let mut ancestry = known.clone();
        for _ in 0..ROUNDS_MAX {
            let input = RefMergeInput {
                endpoint: &self.endpoint,
                bases: &bases.bases.refs,
                local: &local.refs.refs,
                stored: &stored.refs,
                skipped: &skipped,
                held: &held,
                ancestry: &ancestry,
            };
            let mut merge = if self.may_publish() {
                merge_refs(&input)
            } else {
                merge_refs_of_limited_writer(&input)
            };
            if merge.open.is_empty() {
                return Ok(merge);
            }
            for question in std::mem::take(&mut merge.open) {
                let AncestryQuestion {
                    ancestor,
                    descendant,
                } = question;
                let answer = match self.tools() {
                    Some(tools) => tools.is_ancestor(&ancestor, &descendant).await?,
                    None => None,
                };
                if let Some(answer) = answer {
                    known.insert(question, answer);
                }
                ancestry.insert(question, answer.unwrap_or(false));
            }
        }
        Err(SpaceError::PublicationIncomplete {
            slice: SLICE,
            reason: format!("the refs could not be merged in {ROUNDS_MAX} rounds"),
        })
    }

    async fn merge_coord(
        &self,
        local: &CoordLocal,
        state: &CoordState,
        stored: &StoredSlice,
        ancestry: &mut Ancestry,
    ) -> Result<CoordMerge> {
        let bases: SliceBases<CoordBases> = read_slice(self.vfs().store())?;
        let none = LocalRepo {
            refs: state.refs.clone(),
            held: HeldRefs::default(),
            config: state.config.clone(),
            config_file: Vec::new(),
            tables: state.tables.clone(),
            is_unused: true,
        };
        // Every host has a `HEAD`, which says nothing until one of them has commits.
        let is_shared = |repo: &&LocalRepo| !repo.is_unused || !state.is_empty();
        let repo = local.repo.as_ref().filter(is_shared).unwrap_or(&none);
        let refs = self.merge_refs(repo, &bases, &state.refs, ancestry).await?;
        let area = if self.may_publish() {
            merge_paths(&PathMergeInput {
                endpoint: &self.endpoint,
                bases: &bases.bases.area,
                local: &local.area,
                stored: &stored.listing.area,
            })
        } else {
            let (known, unknown) = (&local.area, &local.unknown);
            let there = &stored.listing.area;
            follow(&self.endpoint, &bases.bases.area, known, unknown, there)
        };
        Ok(CoordMerge {
            refs,
            config: merge_config(&bases.bases.config, &repo.config, &state.config),
            tables: merge_heads(&bases.bases.tables, &repo.tables, &state.tables),
            area,
            has_repo: local.repo.is_some(),
        })
    }

    /// Publish `local`, and apply what others have changed.
    pub(super) async fn publish_coord(
        &self,
        mut place: Place,
        local: CoordLocal,
        source: &Source,
        turn: &mut CoordTurn,
        ancestry: &mut Ancestry,
        progress: &mut Progress,
    ) -> Result<CoordOutcome> {
        for attempt in 1..=SLICE_CAS_ATTEMPTS_MAX {
            if attempt > 1 {
                back_off(attempt - 1).await;
                place = self.next_place::<CoordBases>(&place).await?;
                self.load(SLICE, place.root.as_ref(), &mut turn.cache)
                    .await?;
            }
            let stored = turn.cache.stored.clone().unwrap_or_default();
            let state = self.coord_state(&stored, &local).await?;
            let merge = self.merge_coord(&local, &state, &stored, ancestry).await?;
            let merge = Arc::new(merge);
            let is_needed = merge.publishes()
                || merge.has_repo && merge.tables.publishes()
                || turn.cache.is_in_doubt()
                || place.root.is_none();
            if is_needed {
                let listing = self
                    .coord_listing(&merge, &local, &stored, source, progress)
                    .await?;
                let (sent, recorded) = (Arc::clone(&merge), Arc::clone(&merge));
                let written = self.commit(
                    &place,
                    listing,
                    move |bases: &mut CoordBases, snapshot| sent.sending(bases, snapshot),
                    move |bases: &mut CoordBases| recorded.record(bases, true),
                    &mut turn.cache,
                    progress,
                );
                match written.await {
                    Err(error) if is_conflict(&error) => continue,
                    written => written?,
                }
            }
            let mut outcome = self.finish_coord(local, &merge, turn, true).await?;
            outcome.is_published = is_needed;
            return Ok(outcome);
        }
        Err(SpaceError::PublicationIncomplete {
            slice: SLICE,
            reason: format!("other hosts were faster {SLICE_CAS_ATTEMPTS_MAX} times"),
        })
    }

    /// Apply what others have published, without publishing anything.
    pub(super) async fn follow_coord(
        &self,
        local: CoordLocal,
        turn: &mut CoordTurn,
        ancestry: &mut Ancestry,
    ) -> Result<CoordOutcome> {
        let stored = turn.cache.stored.clone().unwrap_or_default();
        let state = self.coord_state(&stored, &local).await?;
        let merge = self.merge_coord(&local, &state, &stored, ancestry).await?;
        let (here, there) = (&merge.area.stored, &stored.listing.area);
        let names = here.keys().chain(there.keys());
        let is_unknown = |path: &str| {
            let mut dirs = path.match_indices('/').map(|(at, _)| &path[..at]);
            dirs.any(|dir| local.unknown.contains(dir))
        };
        // They are left out of what this host has, and are still as the others have stored them.
        let is_attributes = |path: &String| {
            let known = local.attributes.get(path);
            let is_known = |payload: &InodePayload| known == Some(payload);
            matches!(there.get(path), Some(SharedEntry::File { payload, .. }) if is_known(payload))
        };
        let differ = names.filter(|path| here.get(*path) != there.get(*path));
        let differ = differ.filter(|path| !is_unknown(path) && !is_attributes(path));
        // The content of the others was never read, so it is from this host.
        let unpublished: BTreeSet<&String> = differ.chain(&local.unknown).collect();
        let unpublished = unpublished
            .into_iter()
            .map(|path| format!("{}/{path}", SLICE.area()));
        let unpublished: BTreeSet<String> = unpublished.collect();
        let mut outcome = self
            .finish_coord(local, &Arc::new(merge), turn, false)
            .await?;
        outcome.unpublished = unpublished;
        Ok(outcome)
    }

    /// What the next snapshot of `coord` lists.
    async fn coord_listing(
        &self,
        merge: &CoordMerge,
        local: &CoordLocal,
        stored: &StoredSlice,
        source: &Source,
        progress: &mut Progress,
    ) -> Result<Listing> {
        let mut listing = Listing::clone(&stored.listing);
        if merge.has_repo {
            let refs = encode_refs(&merge.refs.stored)?;
            let made = |content: String| FileContent::Made(content.into_bytes());
            let mut files = BTreeMap::new();
            files.insert(PACKED_REFS.to_owned(), made(refs.packed));
            for (name, content) in refs.beside {
                files.insert(format!(".git/{name}"), made(content));
            }
            if !merge.config.stored.is_empty() {
                let config = encode_config(&merge.config.stored);
                files.insert(CONFIG.to_owned(), made(config));
            }
            for id in &merge.tables.merged {
                files.insert(format!("{TABLE_HEADS}/{id}"), made(String::new()));
            }
            let made = self.store(SLICE, source, files, &stored.chunks, progress);
            let made = made.await?;
            listing.repo = made.entries;
            listing.manifests.extend(made.manifests);
        }
        listing.area.clone_from(&merge.area.stored);
        listing.manifests.extend(local.manifests.clone());
        listing.retain_needed_manifests();
        Ok(listing)
    }

    /// Of the refs that `merge` changes, those whose commits are not all here.
    async fn incomplete(&self, merge: &RefMerge) -> Result<BTreeSet<RefName>> {
        let wanted = merge.changes.iter();
        let mut wanted: BTreeMap<RefName, Oid> = wanted
            .filter_map(|change| Some((change.name.clone(), change.to.as_ref()?.oid()?)))
            .collect();
        wanted.extend(merge.shown.clone());
        if self.tools().is_none() {
            // Nobody can tell, and nobody sees them. They are applied after the next mount.
            return Ok(wanted.into_keys().collect());
        }
        self.applier.complete(wanted).await.map(|(_, rest)| rest)
    }

    /// Note what the store has now, and make the changes that `merge` asks for.
    async fn finish_coord(
        &self,
        local: CoordLocal,
        merge: &Arc<CoordMerge>,
        turn: &mut CoordTurn,
        is_published: bool,
    ) -> Result<CoordOutcome> {
        let incomplete = if merge.has_repo {
            self.incomplete(&merge.refs).await?
        } else {
            BTreeSet::new()
        };
        let config = match &local.repo {
            Some(repo) if !merge.config.changes.is_empty() => {
                let (file, changes) = (&repo.config_file, &merge.config.changes);
                let place = self.applier.tools.place();
                Some(edit_config(place, &self.applier.scratch, file, changes).await?)
            }
            _ => None,
        };
        let listing = turn
            .cache
            .stored
            .as_ref()
            .map(|stored| Arc::clone(&stored.listing));
        let listing = listing.unwrap_or_default();
        let (merge, held) = (Arc::clone(merge), self.held.clone());
        let (endpoint, can_tell) = (self.endpoint, self.tools().is_some());
        turn.applied = None;
        let finished = self.blocking(move |vfs| {
            vfs.record_flushed(&local.read)?;
            let is_same = |path: &String| local.area.get(path) == merge.area.stored.get(path);
            let shared = local.inos.iter().filter(|(path, _)| is_same(path));
            let shared: Vec<(u64, u64)> = shared.map(|(_, it)| *it).collect();
            if is_published {
                vfs.note_shared(&shared)?;
            }
            merge.note(vfs, is_published)?;
            let mut outcome = merge.outcome();
            if let Some(repo) = local.repo.as_ref() {
                outcome.unreadable.clone_from(&repo.refs.unreadable);
                (outcome.waiting, outcome.locked) =
                    apply_refs(vfs, &merge.refs, &held, &incomplete, is_published)?;
                outcome.lacks_commits = can_tell && !incomplete.is_empty();
                if let Some(config) = config {
                    apply_config(vfs, &merge.config, &repo.config_file, &config)?;
                }
                apply_tables(vfs, &merge.tables)?;
            }
            outcome.incomplete = incomplete;
            let paths = apply_paths::<CoordBases>(
                vfs,
                &endpoint,
                &merge.area,
                &listing.manifests,
                is_published,
            )?;
            outcome.stopped_at = paths.stopped_at;
            Ok(outcome)
        });
        let outcome = finished.await?;
        if outcome.stopped_at.is_none() {
            turn.applied = turn.etag();
        }
        Ok(outcome)
    }
}

/// Whether Git cannot keep `name` beside the refs in `refs`.
fn is_blocked(refs: &RefMap, name: &RefName) -> bool {
    let dir = format!("{name}/");
    let is_near = |other: &RefName| {
        let above = name.as_str().strip_prefix(other.as_str());
        other.as_str().starts_with(&dir) || above.is_some_and(|rest| rest.starts_with('/'))
    };
    refs.keys().any(is_near)
}

/// Whether the ref `name` has to keep its commit, because the copy that `merge` makes of it is
/// among those that are `waiting`. The copy may have a later commit, so its name decides.
fn waits_for_copy(merge: &RefMerge, name: &RefName, waiting: &BTreeSet<RefName>) -> bool {
    let copy = merge.diverged.get(name).and_then(Option::as_ref);
    copy.is_some_and(|copy| waiting.contains(copy))
}

/// Refs that only show what the store has, without those whose commits are not here.
fn complete_shown(merge: &RefMerge, incomplete: &BTreeSet<RefName>) -> BTreeMap<RefName, Oid> {
    let shown = merge.shown.iter();
    let shown = shown.filter(|(name, _)| !incomplete.contains(*name));
    shown.map(|(name, oid)| (name.clone(), *oid)).collect()
}

/// Change the refs of this host in one transaction. Returns those that have to wait, and the first
/// one that Git has locked.
fn apply_refs(
    vfs: &SpaceVfs,
    merge: &RefMerge,
    workspaces: &BTreeSet<WorkspaceName>,
    incomplete: &BTreeSet<RefName>,
    is_published: bool,
) -> Result<(BTreeSet<RefName>, Option<RefName>)> {
    let (mut waiting, mut locked) = (BTreeSet::new(), None);
    vfs.change_shared(|change| {
        let mut now = local_refs(change)?.refs;
        let held = held_refs(change, workspaces)?;
        let mut done: Vec<&RefChange> = Vec::new();
        // On the disk of a copy, branches belong to the programs.
        let is_copied = change.is_copied()?;
        for item in merge.changes.iter().filter(|_| !is_copied) {
            let name = &item.name;
            let is_ready = !incomplete.contains(name)
                && (is_published || !item.after_publish)
                && now.get(name) == item.from.as_ref()
                && !waits_for_copy(merge, name, &waiting)
                && !held.0.contains(name)
                && (item.to.is_some() || name.as_str() != "HEAD")
                && !(item.to.is_some() && is_blocked(&now, name));
            let is_free = is_ready && !is_locked(change, [name.as_str()])?;
            if is_free {
                match &item.to {
                    Some(value) => now.insert(name.clone(), value.clone()),
                    None => now.remove(name),
                };
                done.push(item);
                continue;
            }
            if is_ready {
                locked.get_or_insert_with(|| name.clone());
            }
            waiting.insert(name.clone());
        }
        let changes: BTreeMap<RefName, Option<RefValue>> = done
            .iter()
            .map(|item| (item.name.clone(), item.to.clone()))
            .collect();
        if !changes.is_empty() {
            change_refs(change, &changes)?;
        }
        let copies = merge.diverged.values().flatten().map(ToString::to_string);
        let copies = Copies {
            refs: copies.collect(),
            ..Copies::default()
        };
        Copies::add(change, vfs.store(), copies)?;
        replace_refs(change, SHOWN_REMOTE, &complete_shown(merge, incomplete))?;
        update(
            change,
            CoordBases::NAME,
            |bases: &mut SliceBases<CoordBases>| {
                for item in done {
                    bases.bases.refs.applied(item);
                }
                Ok(())
            },
        )
        .map(Some)
    })?;
    crash_point();
    Ok((waiting, locked))
}

/// Replace the config, unless somebody has changed it since it was read. It is then merged again
/// by the next pass. If the file had been lost, it is one of a repository afterwards. On the disk
/// of a copy, only programs change it.
fn apply_config(vfs: &SpaceVfs, merge: &ConfigMerge, before: &[u8], after: &[u8]) -> Result<()> {
    let path = format!("{GIT_DIR}/config");
    let changed = vfs.change_shared(|change| {
        let is_same = change.read(&path)?.unwrap_or_default() == before;
        if change.is_copied()? || !is_same || change.exists(&format!("{path}.lock"))? {
            return Ok(None);
        }
        let after = ensure_managed_git_config(after);
        change.put(&path, Staged::local(FILE_MODE, after))?;
        update(
            change,
            CoordBases::NAME,
            |bases: &mut SliceBases<CoordBases>| {
                for (key, values) in &merge.changes {
                    bases.bases.config.applied(key, values.as_ref());
                }
                Ok(())
            },
        )
        .map(Some)
    });
    changed.map(drop)
}

/// Add and remove heads among the commit tables of `jj`.
fn apply_tables(vfs: &SpaceVfs, merge: &HeadMerge<String>) -> Result<()> {
    if merge.add.is_empty() && merge.remove.is_empty() {
        return Ok(());
    }
    let changed = vfs.change_shared(|change| {
        let head = |id: &String| format!("repo/{TABLE_HEADS}/{id}");
        let mut added = Vec::new();
        for id in &merge.add {
            if !change.exists(&format!("repo/{TABLES}/{id}"))? {
                return Ok(None);
            }
            add_head(change, &head(id))?;
            added.push(id);
        }
        for id in &merge.remove {
            change.remove(&head(id))?;
        }
        update(
            change,
            CoordBases::NAME,
            |bases: &mut SliceBases<CoordBases>| {
                for id in added {
                    bases
                        .bases
                        .tables
                        .applied(id, Some(&space_core::shared::Head::Here));
                }
                for id in &merge.remove {
                    bases.bases.tables.applied(id, None);
                }
                Ok(())
            },
        )
        .map(Some)
    });
    changed.map(drop)
}

/// Put the empty file that makes something a head.
pub(super) fn add_head(change: &mut SharedChange<'_>, path: &str) -> Result<()> {
    if change.exists(path)? {
        return Ok(());
    }
    change.put(path, Staged::local(FILE_MODE, Vec::new()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use space_core::{model::IrohEndpointId, shared::RefBases};

    #[test]
    fn a_branch_waits_for_its_copy_also_if_that_has_a_later_commit() {
        let endpoint = IrohEndpointId::from_bytes([7; 32]);
        let oid = |digit: &str| Oid::new(&digit.repeat(40)).unwrap();
        let refs = |all: &[(&str, &str)]| -> RefMap {
            let refs = all.iter();
            refs.map(|(name, digit)| (RefName::new(*name).unwrap(), RefValue::Oid(oid(digit))))
                .collect()
        };
        let (topic, other) = ("refs/heads/topic", "refs/heads/other");
        let copy = format!("refs/heads/space-diverged/topic-{}", endpoint.short_hex());
        let (bases, held, skipped) = (RefBases::default(), HeldRefs::default(), BTreeSet::new());
        let local = refs(&[(topic, "1"), (other, "1")]);
        // Commit 3 contains 1, and 2 has nothing to do with them.
        let mut ancestry = Ancestry::default();
        for (ancestor, descendant) in [("1", "2"), ("2", "1"), ("1", "3"), ("3", "1")] {
            let question = AncestryQuestion {
                ancestor: oid(ancestor),
                descendant: oid(descendant),
            };
            ancestry.insert(question, (ancestor, descendant) == ("1", "3"));
        }
        for kept in ["1", "3"] {
            let stored = refs(&[(topic, "2"), (other, "3"), (&copy, kept)]);
            let merge = merge_refs(&RefMergeInput {
                endpoint: &endpoint,
                bases: &bases,
                local: &local,
                stored: &stored,
                skipped: &skipped,
                held: &held,
                ancestry: &ancestry,
            });
            let copy = RefName::new(copy.as_str()).unwrap();
            assert_eq!(merge.stored.get(&copy), Some(&RefValue::Oid(oid(kept))));
            let [topic, other] = [topic, other].map(|name| RefName::new(name).unwrap());
            let waiting = BTreeSet::from([copy]);
            assert!(waits_for_copy(&merge, &topic, &waiting), "{kept}");
            assert!(!waits_for_copy(&merge, &topic, &BTreeSet::new()));
            assert!(
                !waits_for_copy(&merge, &other, &waiting),
                "it loses nothing"
            );
        }
    }

    #[test]
    fn operations_wait_for_every_ref_but_a_mark_without_its_commit() {
        let [main, mark] = ["refs/heads/main", "refs/jj/keep/0123"]
            .map(|name| BTreeSet::from([RefName::new(name).unwrap()]));
        let none = BTreeSet::new();
        // The refs that wait, those of them whose commits are missing, and what follows.
        for (waiting, incomplete, lacks_refs, lacks_marked) in [
            (&none, &none, false, false),
            (&main, &none, true, false),
            (&main, &main, true, false),
            // One that is only shown is not among those that wait.
            (&none, &main, true, false),
            (&mark, &none, true, false),
            (&mark, &mark, false, true),
            (&(&main | &mark), &mark, true, true),
        ] {
            let mut outcome = CoordOutcome {
                waiting: waiting.clone(),
                incomplete: incomplete.clone(),
                ..CoordOutcome::default()
            };
            let found = (outcome.lacks_refs(), outcome.lacks_marked_commits());
            assert_eq!(found, (lacks_refs, lacks_marked), "{outcome:?}");
            let is_waiting = !waiting.is_empty() || !incomplete.is_empty();
            assert_eq!(outcome.is_waiting(), is_waiting);
            outcome.stopped_at = Some("notes.txt".into());
            assert!(outcome.is_waiting());
            assert_eq!(outcome.lacks_refs(), lacks_refs);
        }
    }

    #[test]
    fn a_ref_without_its_commits_is_not_shown() {
        let none = RefMap::default();
        let mut merge = merge_refs(&RefMergeInput {
            endpoint: &IrohEndpointId::from_bytes([7; 32]),
            bases: &RefBases::default(),
            local: &none,
            stored: &none,
            skipped: &BTreeSet::new(),
            held: &HeldRefs::default(),
            ancestry: &Ancestry::default(),
        });
        let [main, topic] =
            ["main", "topic"].map(|name| RefName::new(format!("{SHOWN_REMOTE}/{name}")).unwrap());
        let oid = Oid::new(&"1".repeat(40)).unwrap();
        merge.shown = [(main.clone(), oid), (topic.clone(), oid)].into();
        assert_eq!(complete_shown(&merge, &BTreeSet::new()), merge.shown);
        let shown = complete_shown(&merge, &BTreeSet::from([topic]));
        assert_eq!(shown, BTreeMap::from([(main, oid)]));
    }
}
