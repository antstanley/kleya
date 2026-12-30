//! What the daemon itself writes to the repository of a copy beside the objects: the refs that
//! show the work of other hosts, and the file with the signers that this host trusts.
//!
//! The store says what they are, and programs have no say in it: a pass takes nothing of them over,
//! and what a program changes there is undone. Git itself changes the refs, because it holds the
//! locks that other commands of Git wait for. Here is only found out what it has to do.

use super::{
    disk::{at, is_replaced, set_mode, Disk, OWN_DIR},
    end::set_dir_aside,
    pass::Stop,
    reading::Clock,
};
use crate::contributions::apply::{unpack_refs, GIT_DIR};
use space_core::{
    limits::SHARED_REFS_BYTES_MAX,
    local_copy::DiskKind,
    shared::{
        is_managed, Branches, Folding, Oid, RefName, Spellings, CONTRIBUTED_REFS,
        EARLIER_CONTRIBUTED_REFS, MANAGED_REFS,
    },
    Result, SpaceError,
};
use space_nfs::{SharedChange, SpaceVfs, Staged};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{Read as _, Write as _},
    path::Path,
};
use tracing::debug;

const SIGNERS_DIR: &str = "repo/.git/kleya-space";
const SIGNERS: &str = "repo/.git/kleya-space/allowed_signers";
const FILE_MODE: u32 = 0o644;
/// No file with one ref is longer, in bytes: an object ID and the end of its line.
const REF_BYTES_MAX: u64 = 1_024;

/// Whether only the daemon writes the ref `name`.
#[must_use]
pub fn is_own_ref(name: &str) -> bool {
    is_managed(name) && !is_in_the_way(name)
}

/// Whether a ref with this name is in the place of a directory of the daemon. Git can then write
/// no ref below it.
fn is_in_the_way(name: &str) -> bool {
    MANAGED_REFS.contains(&name)
}

/// What Git has to change so that the disk has the refs of the daemon.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct RefsToBring {
    /// Refs that the store does not have.
    pub delete: BTreeSet<RefName>,
    /// Refs that are missing or have another value.
    pub update: Branches,
}

/// Refs in the list `packed` that `is_wanted` takes, each with its commit, if that can be read.
fn packed_refs(packed: &[u8], is_wanted: fn(&str) -> bool) -> BTreeMap<String, Option<Oid>> {
    let packed = String::from_utf8_lossy(packed);
    let lines = packed
        .lines()
        .filter(|line| !line.starts_with(['#', '^']))
        .filter_map(|line| line.split_once(' '));
    let wanted = lines.filter(|(_, name)| is_wanted(name));
    wanted
        .map(|(oid, name)| (name.to_owned(), Oid::new(oid).ok()))
        .collect()
}

fn loose_value(content: &[u8]) -> Option<Oid> {
    let text = std::str::from_utf8(content).ok()?;
    Oid::new(text.trim_end()).ok()
}

/// The refs that the store has in files of their own. They are the ones that count: a pass can
/// bring older ones back into the list, because the disk still has them there.
fn stored_refs(change: &SharedChange<'_>) -> Result<Branches> {
    let mut refs = Branches::new();
    for dir in MANAGED_REFS {
        for path in change.files(&format!("{GIT_DIR}/{dir}"))? {
            let name = path.strip_prefix(&format!("{GIT_DIR}/"));
            let name = name.and_then(|name| RefName::new(name).ok());
            let oid = loose_value(&change.read(&path)?.unwrap_or_default());
            refs.extend(name.zip(oid));
        }
    }
    Ok(refs)
}

/// Give each ref of the daemon that is only in the list of the store a file of its own, before the
/// repository is written to a disk. Git has packed them while the Space was mounted.
pub fn unpack_own_refs(vfs: &SpaceVfs) -> Result<()> {
    let unpacked = vfs.change_shared(|change| {
        let packed = change.read(&format!("{GIT_DIR}/packed-refs"))?;
        let packed = packed_refs(&packed.unwrap_or_default(), is_own_ref);
        if packed.is_empty() {
            return Ok(None);
        }
        for (name, oid) in &packed {
            let path = format!("{GIT_DIR}/{name}");
            let is_free = change.obstacle(&path)?.is_none() && !change.exists(&path)?;
            if let (Some(oid), Ok(_), true) = (oid, RefName::new(name.as_str()), is_free) {
                let content = format!("{oid}\n").into_bytes();
                change.put(&path, Staged::local(FILE_MODE, content))?;
            }
        }
        unpack_refs(change, is_own_ref).map(Some)
    });
    unpacked.map(drop)
}

/// Remove the refs of the daemon from the list of the store once the repository has left the disk,
/// from which a pass may have brought old ones.
pub fn drop_packed_own_refs(vfs: &SpaceVfs) -> Result<()> {
    let dropped = vfs.remove_shared(|change| unpack_refs(change, is_own_ref).map(Some));
    dropped.map(drop)
}

fn read_small(disk: &Disk, path: &str) -> Result<Option<Vec<u8>>> {
    let file = match disk.open_file(path) {
        Err(err) if is_replaced(&err) => return Ok(None),
        file => file.map_err(|err| at("read", path, &err))?,
    };
    let mut content = Vec::new();
    let most = SHARED_REFS_BYTES_MAX as u64 + 1;
    let read = file.take(most).read_to_end(&mut content);
    read.map_err(|err| at("read", path, &err))?;
    if content.len() > SHARED_REFS_BYTES_MAX {
        return Err(SpaceError::PayloadTooLarge {
            kind: "file of the repository",
            bytes: content.len(),
            max: SHARED_REFS_BYTES_MAX,
        });
    }
    Ok(Some(content))
}

/// Add the refs in files of their own below `dir` to `found`. A file that is no ref would stop
/// every later change of the refs, so it is deleted. Locks stay.
fn add_loose(
    disk: &Disk,
    dir: &str,
    found: &mut BTreeMap<String, Option<Oid>>,
    check: &dyn Fn() -> Result<()>,
) -> Result<()> {
    let mut waiting = vec![dir.to_owned()];
    while let Some(dir) = waiting.pop() {
        check()?;
        let below = format!("{GIT_DIR}/{dir}");
        let names = disk.names(&below);
        for name in names.map_err(|err| at("list", &below, &err))? {
            let (name, path) = (format!("{dir}/{name}"), format!("{below}/{name}"));
            let seen = disk
                .state(&path)
                .map_err(|err| at("look at", &path, &err))?;
            let Some(seen) = seen else { continue };
            if seen.state.kind.is_dir() {
                waiting.push(name);
                continue;
            }
            let end = Path::new(&name).extension();
            if end.is_some_and(|end| end == "lock") {
                continue;
            }
            let can_be_ref = seen.state.kind == DiskKind::File && seen.state.size <= REF_BYTES_MAX;
            let content = if can_be_ref {
                read_small(disk, &path)?
            } else {
                None
            };
            let oid = content.as_deref().and_then(loose_value);
            if oid.is_some() && RefName::new(name.as_str()).is_ok() {
                found.insert(name, oid);
                continue;
            }
            delete_if_there(disk, &path)?;
        }
    }
    Ok(())
}

fn delete_if_there(disk: &Disk, path: &str) -> Result<()> {
    match disk.delete_file(path) {
        Err(err) if !is_replaced(&err) => Err(at("delete", path, &err)),
        _ => Ok(()),
    }
}

/// See to it that `dir`, which only the daemon writes, is a directory or not there. A link in its
/// place would lead what is written to it out of the copy.
fn clear_own_dir(disk: &Disk, dir: &str) -> Result<()> {
    let seen = disk.state(dir).map_err(|err| at("look at", dir, &err))?;
    if seen.is_some_and(|seen| !seen.state.kind.is_dir()) {
        delete_if_there(disk, dir)?;
    }
    Ok(())
}

/// Fail if a directory above the refs of the daemon is a link or a file. It is not that of the
/// daemon, so it stays.
fn check_dirs_above(disk: &Disk) -> Result<()> {
    for dir in ["refs", "refs/remotes"] {
        let path = format!("{GIT_DIR}/{dir}");
        let seen = disk
            .state(&path)
            .map_err(|err| at("look at", &path, &err))?;
        if seen.is_some_and(|seen| !seen.state.kind.is_dir()) {
            return Err(SpaceError::Conflict {
                reason: format!(
                    "'{path}' in the local copy is no directory; the refs of other hosts are \
                     shown once it is one"
                ),
            });
        }
    }
    Ok(())
}

/// Whether the ref `name` shows the current commit of a workspace.
fn is_head(name: &str) -> bool {
    let mut places = [CONTRIBUTED_REFS, EARLIER_CONTRIBUTED_REFS].into_iter();
    let below = places.find_map(|place| name.strip_prefix(place)?.strip_prefix('/'));
    let place = below.and_then(|below| below.strip_suffix("/head"));
    place.is_some_and(|place| !place.contains('/'))
}

/// Says of one after another of the refs of the daemon whether the disk has room for it beside
/// those before. It has none for a name that it takes for another one: Git would refuse the change
/// of all of them for it.
pub(super) struct RoomForRefs(Spellings);

impl RoomForRefs {
    /// For refs among which are `names`.
    pub(super) fn new<'a>(folding: Folding, names: impl Iterator<Item = &'a str>) -> Self {
        // A branch `Head` must not take the place of the current commit of its workspace.
        let heads = names.filter(|name| is_head(name));
        let heads: BTreeSet<_> = heads.filter_map(|name| RefName::new(name).ok()).collect();
        Self(Spellings::new(folding, &heads))
    }

    /// Whether there is room for `name`, a ref or a directory of refs, which then has it.
    pub(super) fn take(&mut self, name: &str) -> bool {
        let has_room = self.0.add(name);
        if !has_room {
            debug!(%name, "not shown in the local copy: the disk takes it for another ref");
        }
        has_room
    }
}

/// Compare the refs of the daemon on the disk with those of the store.
pub fn compare_refs(
    vfs: &SpaceVfs,
    disk: &Disk,
    folding: Folding,
    (stop, clock): (&Stop, &Clock),
) -> Result<RefsToBring> {
    let mut wanted = Branches::new();
    vfs.change_shared(|change| {
        wanted = stored_refs(change)?;
        Ok(None::<()>)
    })?;
    let mut room = RoomForRefs::new(folding, wanted.keys().map(RefName::as_str));
    wanted.retain(|name, _| room.take(name.as_str()));
    // Git moves refs from their files to the list, so the files are read first.
    let mut loose = BTreeMap::new();
    check_dirs_above(disk)?;
    for dir in MANAGED_REFS {
        clear_own_dir(disk, &format!("{GIT_DIR}/{dir}"))?;
        add_loose(disk, dir, &mut loose, &|| stop.check(clock()))?;
    }
    let packed = read_small(disk, &format!("{GIT_DIR}/packed-refs"))?.unwrap_or_default();
    let mut found = packed_refs(&packed, is_own_ref);
    found.extend(loose);
    let mut bring = RefsToBring::default();
    for name in found
        .keys()
        .chain(packed_refs(&packed, is_in_the_way).keys())
    {
        // Git ignores a name in the list that it would not write.
        let name = RefName::new(name.as_str()).ok();
        bring
            .delete
            .extend(name.filter(|name| !wanted.contains_key(name)));
    }
    for (name, oid) in wanted {
        if found.get(name.as_str()) != Some(&Some(oid)) {
            bring.update.insert(name, oid);
        }
    }
    Ok(bring)
}

/// Write the file with the trusted signers, unless it has that content. Git reads it whole or not
/// at all.
pub fn bring_signers(disk: &Disk, content: &[u8]) -> Result<()> {
    clear_own_dir(disk, SIGNERS_DIR)?;
    let there = disk
        .state(SIGNERS)
        .map_err(|err| at("look at", SIGNERS, &err))?;
    if there.is_some_and(|there| there.state.kind.is_dir()) {
        // No file takes the place of a directory, and what programs have in it may be all there is.
        set_dir_aside(disk, SIGNERS)?;
    }
    if read_small(disk, SIGNERS)?.as_deref() == Some(content) {
        return Ok(());
    }
    let new = format!("{OWN_DIR}/signers");
    let written = || {
        match disk.delete_file(&new) {
            Err(err) if !is_replaced(&err) => return Err(err),
            _ => {}
        }
        let mut file = disk.create_file(&new)?;
        file.write_all(content)?;
        set_mode(&file, FILE_MODE)?;
        disk.ensure_dir(SIGNERS_DIR)?;
        disk.rename(&new, SIGNERS)
    };
    written().map_err(|err| at("write", SIGNERS, &err))
}

/// Whether a worktree of any workspace is on the disk, in which a branch can be checked out.
pub fn has_worktrees(disk: &Disk) -> Result<bool> {
    let dir = format!("{GIT_DIR}/worktrees");
    let names = disk.names(&dir).map_err(|err| at("list", &dir, &err))?;
    Ok(!names.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_refs_below_its_directories_are_those_of_the_daemon() {
        for (name, is_own) in [
            ("refs/space/agent-1/main", true),
            ("refs/space", false),
            ("refs/space-diverged/tags/v1", false),
            ("refs/remotes/space/agent-1/main", true),
            ("refs/remotes/space-shared/main", true),
            ("refs/remotes/space/", true),
            ("refs/remotes/space", false),
            ("refs/remotes/spaces/x", false),
            ("refs/remotes/space-other/x", false),
            ("refs/remotes/origin/space/x", false),
            ("refs/heads/refs/remotes/space/x", false),
            ("", false),
        ] {
            assert_eq!(is_own_ref(name), is_own, "{name}");
        }
    }

    #[test]
    fn of_refs_that_a_disk_takes_for_one_the_first_is_shown() {
        let names = [
            "refs/space/agent-1/Foo",
            "refs/space/agent-1/Head",
            "refs/space/agent-1/foo",
            "refs/space/agent-1/foo/x",
            "refs/space/agent-1/head",
            "refs/space/agent-2/foo",
            "refs/remotes/space/agent-1/foo",
            "refs/remotes/space-shared/foo",
        ];
        let shown = |folding| {
            let mut room = RoomForRefs::new(folding, names.into_iter());
            let shown = names.into_iter().filter(|name| room.take(name));
            shown.collect::<Vec<_>>()
        };
        assert_eq!(shown(Folding::default()), names);
        let ignores_case = Folding {
            ignores_case: true,
            ignores_form: false,
        };
        let expected = [names[0], names[4], names[5], names[6], names[7]];
        assert_eq!(shown(ignores_case), expected);
        for (name, expected) in [
            ("refs/space/a/head", true),
            ("refs/space/a/b/head", false),
            ("refs/space/head", false),
            ("refs/space-diverged/a/head", false),
            ("refs/remotes/space/a/head", true),
            ("refs/remotes/space/a/b/head", false),
            ("refs/remotes/space/head", false),
            ("refs/remotes/space-shared/a/head", false),
        ] {
            assert_eq!(is_head(name), expected, "{name}");
        }
    }

    #[test]
    fn a_list_of_refs_is_read_with_what_is_damaged_in_it() {
        let one = "1".repeat(40);
        let packed = format!(
            "# pack-refs with: peeled fully-peeled sorted \n{one} refs/heads/main\n\
             {one} refs/remotes/space/a\n^{one}\nwhat refs/remotes/space/b\n\
             {one}\n\n{one} refs/remotes/space-shared/main"
        );
        let oid = Oid::new(&one).unwrap();
        let expected = [
            ("refs/remotes/space/a", Some(oid)),
            ("refs/remotes/space/b", None),
            ("refs/remotes/space-shared/main", Some(oid)),
        ];
        let expected = expected.map(|(name, oid)| (name.to_owned(), oid));
        assert_eq!(packed_refs(packed.as_bytes(), is_own_ref), expected.into());
        assert_eq!(packed_refs(b"\xff\xfe", is_own_ref), BTreeMap::new());
        assert_eq!(loose_value(format!("{one}\n").as_bytes()), Some(oid));
        for damaged in ["", "ref: refs/heads/main\n", &one[1..]] {
            assert_eq!(loose_value(damaged.as_bytes()), None, "{damaged}");
        }
    }
}
