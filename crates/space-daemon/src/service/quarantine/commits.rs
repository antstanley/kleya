//! Shows the commits, branches and artifacts of a quarantine, and finds those that nothing else
//! has.

use super::{Job, QuarantinedTree};
use crate::{
    contributions::{apply::Large, carried::not_contained, restore::local_refs, tools::RepoTools},
    limits::QUARANTINE_LOST_NAMED_MAX,
};
use space_core::{
    model::{InodeEntry, InodePayload, QuarantineId, ShownCommits},
    shared::{Branches, ContributedBranches, Oid, RefValue, CONTRIBUTED_REFS},
    slices::CONTRIBUTED_ARTIFACTS,
    Result, SpaceError,
};
use space_nfs::{beside_tasks, Kept, SpaceVfs};
use std::collections::{BTreeMap, BTreeSet};

/// Where the commits of a quarantine are shown, if it has any or should have.
pub(super) fn shown_commits(id: &QuarantineId, tree: &QuarantinedTree) -> Option<ShownCommits> {
    let header = &tree.bundle.header;
    let has_any = header.linked_tree.is_some() || header.lacks_contribution;
    has_any.then(|| ShownCommits {
        refs: format!("{CONTRIBUTED_REFS}/{}/", id.name),
        problem: None,
    })
}

/// Show what a quarantine contributes. Returns why a part of it is not shown.
pub(super) async fn show_contribution(
    id: &QuarantineId,
    job: &Job,
    tree: &QuarantinedTree,
) -> Result<Option<String>> {
    if tree.bundle.header.lacks_contribution {
        return Ok(Some("the host could not store its commits".into()));
    }
    let Some(applier) = &job.applier else {
        return Ok(Some("the Space is not mounted".into()));
    };
    let mut linked = tree.bundle.linked_files()?;
    if beside_tasks(|| job.local_trees())?.contains(id) {
        // This host has made them, and has not lost its store since. They are in `artifacts/`.
        linked.artifacts = None;
    }
    let bundle = &tree.bundle;
    let installed = applier.install(bundle, &linked, Large::Fetch).await?;
    let name = id.name.to_string();
    let shown = applier.show(&name, Some(bundle), &linked, None).await?;
    let problem = installed.problem.or(shown.problem);
    if linked.artifacts.is_none() {
        return Ok(problem);
    }
    let kept = keep_artifacts(&job.vfs, &name).await?;
    Ok(problem.or(kept))
}

/// Store the content of the artifacts that are shown below `name` with them, because the bucket
/// keeps it only for as long as the quarantine is there. Returns why that is not possible.
async fn keep_artifacts(vfs: &SpaceVfs, name: &str) -> Result<Option<String>> {
    let mut found = BTreeMap::new();
    beside_tasks(|| {
        vfs.change_shared(|change| {
            for path in change.files(&format!("{CONTRIBUTED_ARTIFACTS}/{name}"))? {
                let inode = change.inode(&path)?;
                // That of a small file is part of its entry.
                let is_in_chunks = |payload: &InodePayload| {
                    use InodePayload::{Chunked, SingleChunk};
                    matches!(payload, SingleChunk { .. } | Chunked { .. })
                };
                let inode = inode.filter(|inode| {
                    let payload = inode.remote_payload.as_ref();
                    payload.is_some_and(is_in_chunks)
                });
                found.extend(inode.map(|inode| (path, inode.ino)));
            }
            Ok(None::<()>)
        })
    })?;
    for (path, ino) in found {
        match vfs.store_content(ino).await? {
            Kept::Here => {}
            Kept::Nowhere => return Ok(Some(format!("the bucket lacks '{path}'"))),
            Kept::Unreadable(error) => return Ok(Some(format!("'{path}': {error}"))),
        }
    }
    Ok(None)
}

/// Fail if a deletion would take commits or artifacts away that this host has nowhere else, or if
/// that cannot be told. What a restore has shown does not count, because it goes as well.
pub(super) async fn check_commits_are_kept(
    id: &QuarantineId,
    job: &Job,
    tree: Result<QuarantinedTree>,
) -> Result<()> {
    let lost = match tree {
        Ok(tree) => only_there(job, &tree).await,
        Err(error) => Err(error),
    };
    let reason = match lost {
        Ok(lost) if lost.is_empty() => return Ok(()),
        Ok(lost) => {
            let named: Vec<&str> = lost.iter().map(String::as_str).collect();
            let named = named[..named.len().min(QUARANTINE_LOST_NAMED_MAX)].join(", ");
            format!(
                "quarantine {id} has {} commits, branches, tags or artifacts that are nowhere else \
                 on this host: {named}; restore it, merge what is in {CONTRIBUTED_REFS}/{name}/, \
                 make each tag that is named here with 'git update-ref <name> <object>', and copy \
                 what is in {CONTRIBUTED_ARTIFACTS}/{name}/",
                lost.len(),
                name = id.name,
            )
        }
        Err(error) => format!("it cannot be told whether quarantine {id} has commits: {error}"),
    };
    Err(SpaceError::Conflict {
        reason: format!("{reason}, or delete it with --discard-commits"),
    })
}

/// Commits, branches, tags and artifacts of a quarantine that no ref of this host and no file in
/// `artifacts/` has.
async fn only_there(job: &Job, tree: &QuarantinedTree) -> Result<BTreeSet<String>> {
    let linked = tree.bundle.linked_files()?;
    let mut lost = BTreeSet::new();
    if linked.refs.is_some() || linked.head.is_some() {
        let applier = job.applier.as_ref().ok_or_else(|| SpaceError::Conflict {
            reason: "the Space is not mounted".into(),
        })?;
        let offered = applier.branches(&tree.bundle, &linked).await?;
        let offered = offered.unwrap_or_default();
        let kept = beside_tasks(|| local_tips(&job.vfs))?;
        lost.extend(lost_tags(&offered, &kept, &applier.tools).await?);
        let branches = offered.branches;
        let is_named = |head: &Oid| branches.values().any(|oid| oid == head);
        let head = linked.head.filter(|head| !is_named(head));
        let left = not_contained(branches, &kept, Some(&applier.tools)).await;
        lost.extend(left.into_iter().map(|(name, oid)| format!("{name} {oid}")));
        if let Some(head) = head {
            let is_kept = !kept.is_empty() && applier.tools.is_contained(&head, &kept).await?;
            lost.extend((!is_kept).then(|| format!("HEAD {head}")));
        }
    }
    if let Some(root) = &linked.artifacts {
        let files = tree.bundle.artifact_files(root)?;
        beside_tasks(|| lost_artifacts(&job.vfs, &files, &mut lost))?;
    }
    Ok(lost)
}

/// Tags in `offered` that take something with them that `kept`, the objects that refs of this host
/// name, do not lead to: a commit, another object, or the message of the tag itself.
async fn lost_tags(
    offered: &ContributedBranches,
    kept: &BTreeSet<Oid>,
    tools: &RepoTools,
) -> Result<BTreeSet<String>> {
    let tags = offered.tags().filter(|(_, oid)| !kept.contains(oid));
    let tags: Branches = tags.map(|(name, oid)| (name.clone(), oid)).collect();
    let peeled = tools.peeled(&tags.values().copied().collect()).await?;
    let (plain, mut lost): (Branches, Branches) = tags
        .into_iter()
        .partition(|(_, oid)| peeled.get(oid) == Some(oid));
    lost.extend(not_contained(plain, kept, Some(tools)).await);
    let lost = lost.into_iter();
    Ok(lost.map(|(name, oid)| format!("{name} {oid}")).collect())
}

/// Commits that the refs of this host name, without those that it only shows.
fn local_tips(vfs: &SpaceVfs) -> Result<BTreeSet<Oid>> {
    let mut tips = BTreeSet::new();
    vfs.change_shared(|change| {
        let local = local_refs(change)?;
        tips.extend(local.refs.values().filter_map(RefValue::oid));
        Ok(None::<()>)
    })?;
    Ok(tips)
}

fn lost_artifacts(
    vfs: &SpaceVfs,
    files: &[(String, &InodeEntry)],
    lost: &mut BTreeSet<String>,
) -> Result<()> {
    vfs.change_shared(|change| {
        for (path, entry) in files {
            let path = format!("artifacts/{path}");
            if change.stored_as(&path)?.as_ref() != Some(&entry.payload) {
                lost.insert(path);
            }
        }
        Ok(None::<()>)
    })?;
    Ok(())
}
