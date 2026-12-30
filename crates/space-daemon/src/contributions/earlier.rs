//! Moves contributions from `refs/remotes/space/`, where they were shown before, to `refs/space/`.
//!
//! `jj` takes what is below `refs/remotes/` for bookmarks of a remote. It drops them when the refs
//! are gone, and without its managed setting it would also hide their commits and remove the files
//! of what is built on them. So the refs are copied first, before anything else uses the new place.
//! The old ones go once `jj` keeps the commits of refs that are gone.

use super::{
    applied_name,
    apply::{is_locked, own_refs_at, refs_at, replace_refs, unpack_own_refs, Applier, GIT_DIR},
};
use space_core::{
    model::WorkspaceName,
    shared::{Branches, RefName, CONTRIBUTED_REFS, EARLIER_CONTRIBUTED_REFS},
    Result,
};
use space_nfs::{SharedChange, SpaceVfs};
use std::collections::BTreeMap;
use tracing::{debug, info};

/// Name in the local store of the mark that the new place is the one that counts.
pub const COPIED: &str = "contributions-at-refs-space";

/// Contributions by the name of the workspace or quarantine, with their refs at the new place.
type Places = BTreeMap<String, Branches>;

/// What is shown at the earlier place. A ref without a name of a workspace is none of the daemon.
fn earlier_places(change: &SharedChange<'_>) -> Result<Places> {
    let mut places = Places::new();
    for (name, oid) in own_refs_at(change, EARLIER_CONTRIBUTED_REFS)? {
        let below = name.as_str().strip_prefix(EARLIER_CONTRIBUTED_REFS);
        let below = below.and_then(|below| below.strip_prefix('/'));
        let Some((place, branch)) = below.and_then(|below| below.split_once('/')) else {
            continue;
        };
        let new = RefName::new(format!("{CONTRIBUTED_REFS}/{place}/{branch}"))?;
        places.entry(place.to_owned()).or_default().insert(new, oid);
    }
    Ok(places)
}

fn is_copied(change: &SharedChange<'_>) -> Result<bool> {
    let mark = change.meta(COPIED)?;
    Ok(mark.is_some_and(|mark| !mark.is_empty()))
}

/// Show at the new place what the earlier version of the daemon has shown at the other. This
/// happens once: afterwards, what is at the earlier place is only left over.
fn copy(change: &mut SharedChange<'_>) -> Result<()> {
    for (place, refs) in earlier_places(change)? {
        replace_refs(change, &format!("{CONTRIBUTED_REFS}/{place}"), &refs)?;
    }
    change.put_meta(COPIED, b"1")
}

/// Do so before programs can use the repository.
pub fn copy_earlier_refs(vfs: &SpaceVfs) -> Result<()> {
    let copied = vfs.change_shared(|change| {
        if is_copied(change)? {
            return Ok(None);
        }
        copy(change).map(Some)
    });
    copied.map(drop)
}

/// Bring to the new place what only the earlier one has, before that is emptied.
///
/// If this host went back to an earlier version for a while, that one has shown newer contributions
/// there, and has noted them as applied. Those that differ are therefore looked at again. Nothing
/// shows a restored quarantine again, so its refs are copied if the new place has none of them.
/// The new place also counts if the first copy has failed, because contributions are shown there
/// since.
fn keep_what_differs(change: &mut SharedChange<'_>) -> Result<()> {
    let is_copied = is_copied(change)?;
    for (place, refs) in earlier_places(change)? {
        let new = format!("{CONTRIBUTED_REFS}/{place}");
        let shown = own_refs_at(change, &new)?;
        let workspace = WorkspaceName::new(place).ok();
        if shown.is_empty() && (workspace.is_none() || !is_copied) {
            replace_refs(change, &new, &refs)?;
        }
        if let Some(workspace) = workspace.filter(|_| shown != refs) {
            change.put_meta(&applied_name(&workspace), b"")?;
        }
    }
    Ok(())
}

/// Remove everything at the earlier place, after it was copied. Returns whether there was
/// something. Nothing changes while Git has locked one of the refs.
pub fn drop_earlier_refs(vfs: &SpaceVfs) -> Result<bool> {
    let dropped = vfs.change_shared(|change| {
        let files = refs_at(change, EARLIER_CONTRIBUTED_REFS)?;
        let refs = own_refs_at(change, EARLIER_CONTRIBUTED_REFS)?;
        if files.is_empty() && refs.is_empty() {
            return Ok(None);
        }
        let names = files.keys().map(String::as_str);
        let names = names.chain(refs.keys().map(RefName::as_str));
        let is_lock = |name: &String| name.as_bytes().ends_with(b".lock");
        if files.keys().any(is_lock) || is_locked(change, names)? {
            return Ok(None);
        }
        keep_what_differs(change)?;
        change.put_meta(COPIED, b"1")?;
        unpack_own_refs(change, EARLIER_CONTRIBUTED_REFS)?;
        change.remove(&format!("{GIT_DIR}/{EARLIER_CONTRIBUTED_REFS}"))?;
        Ok(Some(()))
    });
    Ok(dropped?.is_some())
}

impl Applier {
    /// Drop the refs at the earlier place. They stay for the next pass if that is not possible.
    /// Returns whether there were any. Contributions then have to be looked at again.
    pub async fn drop_earlier_refs(&self) -> bool {
        match self.blocking(drop_earlier_refs).await {
            Ok(true) => {
                info!("contributions are shown at refs/space/ only");
                true
            }
            Ok(false) => false,
            Err(error) => {
                debug!(%error, "refs/remotes/space/ was not removed");
                false
            }
        }
    }
}
