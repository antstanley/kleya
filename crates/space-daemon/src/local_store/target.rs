//! What is at the place that the setting names.

use super::volume::{accepted, is_accepted, volume_of};
use crate::host_files::BELOW_CACHES;
use kleya_core::{
    limits::{STORE_PATH_BYTES_MAX, STORE_PLACE_CHECK_TIMEOUT_SECONDS},
    Blake3Digest,
};
use kleya_ipc::store_place::{
    answer_within, has_store_in, names_place, quoted, read_marker, store_in, ChosenPlace, Missing,
    StorePlace, STORE_PLACE_FILE,
};
use space_core::model::{SpaceId, LOCAL_STORE_RECORD_FILE};
use space_nfs::EncryptedLocalStore;
use std::{
    fs,
    io::ErrorKind,
    os::unix::fs::MetadataExt as _,
    path::{Path, PathBuf},
    time::Duration,
};

/// Everything that an earlier version has put into the directory of a Space.
const EARLIER_FILES: [&str; 4] = [
    "store",
    super::LOCK_FILE,
    "lease-marks.json",
    "access.signed",
];

/// The place that a setting names.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Target {
    Default,
    /// A place in a directory that is there. `path` has no symbolic links.
    At {
        path: String,
        found: Found,
    },
    /// Why no store can be begun there.
    Unusable(String),
}

/// What is in a place.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Found {
    /// Nothing, or no directory, on a volume that suits a store.
    Empty,
    /// What an earlier version has left.
    Earlier { has_store: bool },
    /// The marker of a place.
    Marked {
        place_id: Blake3Digest,
        has_store: bool,
    },
}

impl Target {
    /// Look at the place that `dir` names. A volume that does not answer is not waited for.
    pub(super) fn find(state_dir: &Path, space: &str, dir: Option<&Path>) -> Self {
        let Some(dir) = dir else { return Self::Default };
        if names_place(Some(dir), state_dir, &StorePlace::DEFAULT) {
            return Self::Default;
        }
        let limit = Duration::from_secs(STORE_PLACE_CHECK_TIMEOUT_SECONDS);
        let (state_dir, space, named) = (state_dir.to_owned(), space.to_owned(), dir.to_owned());
        let looked = answer_within(limit, move || look(&state_dir, &space, &named));
        match looked {
            Some(Ok(target)) => target,
            Some(Err(why)) => Self::Unusable(format!(
                "no local store can be begun in {}: {why}. Nothing was changed",
                quoted(dir)
            )),
            None => Self::Unusable(format!(
                "{} did not answer within {STORE_PLACE_CHECK_TIMEOUT_SECONDS} s. Nothing was \
                 changed",
                quoted(dir)
            )),
        }
    }
}

fn look(state_dir: &Path, space: &str, dir: &Path) -> Result<Target, String> {
    let resolved = fs::canonicalize(dir).map_err(|err| match err.kind() {
        ErrorKind::NotFound => {
            "the directory does not exist; connect its disk, or create it".to_owned()
        }
        _ => err.to_string(),
    })?;
    if !resolved.is_dir() {
        return Err("it is not a directory".into());
    }
    // A directory of that name could be the state directory of another Space.
    if fs::canonicalize(state_dir).is_ok_and(|state| resolved.starts_with(state)) {
        return Err("it is in the state directory of Kleya".into());
    }
    // The Space that has the other place would delete this one together with its own store.
    if resolved
        .ancestors()
        .any(|dir| matches!(read_marker(dir), Ok(Some(_))))
    {
        return Err("it is in the place of a local store".into());
    }
    if is_among_host_files(&resolved) {
        return Err("it is among the host files of a Space, which are deleted with it".into());
    }
    let place = resolved.join(space);
    let path = checked_path(&place)?;
    let found = find_in(&place)?;
    if found == Found::Empty {
        // Any other use of the place goes on with a store that works there already.
        let volume = volume_of(&resolved).map_err(|err| err.to_string())?;
        if !is_accepted(&volume.file_system) {
            return Err(format!(
                "its file system is {}, and a local store needs {}",
                volume.file_system,
                accepted()
            ));
        }
    }
    Ok(Target::At { path, found })
}

/// Whether `dir`, a path without links, is in what some Space keeps outside its mount. The daemon
/// of that Space deletes everything there, and knows only its own store. It can have been started
/// with another directory for caches, so only the end of the path counts.
fn is_among_host_files(dir: &Path) -> bool {
    dir.ancestors().any(|dir| {
        let is_space = |name: &str| SpaceId::from_hex(name).is_ok();
        let name = dir.file_name().and_then(|name| name.to_str());
        name.is_some_and(is_space) && dir.parent().is_some_and(|dir| dir.ends_with(BELOW_CACHES))
    })
}

fn checked_path(place: &Path) -> Result<String, String> {
    let path = place.to_str().ok_or("its path is not valid UTF-8")?;
    if path.chars().any(|c| c.is_ascii_control()) {
        return Err("its path has control characters".into());
    }
    if path.len() > STORE_PATH_BYTES_MAX {
        return Err(format!(
            "its path, with the name of the Space, is longer than {STORE_PATH_BYTES_MAX} bytes"
        ));
    }
    Ok(path.to_owned())
}

fn find_in(place: &Path) -> Result<Found, String> {
    let shown = || quoted(place);
    let meta = match fs::symlink_metadata(place) {
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Found::Empty),
        meta => meta.map_err(|err| format!("{}: {err}", shown()))?,
    };
    if !meta.is_dir() {
        return Err(format!("{} is not a directory", shown()));
    }
    if meta.uid() != nix::unistd::geteuid().as_raw() {
        return Err(format!("{} belongs to another user", shown()));
    }
    let names = names_in(place).map_err(|err| format!("{}: {err}", shown()))?;
    let has_store = has_store_in(place).map_err(|err| format!("{}: {err}", shown()))?;
    if names.iter().any(|name| name == STORE_PLACE_FILE) {
        let marker = read_marker(place).map_err(|err| err.to_string())?;
        let marker = marker.ok_or_else(|| format!("{} changes", shown()))?;
        let place_id = marker.place_id;
        return Ok(Found::Marked {
            place_id,
            has_store,
        });
    }
    if names.is_empty() {
        return Ok(Found::Empty);
    }
    if let Some(other) = names
        .iter()
        .find(|name| !EARLIER_FILES.contains(&name.as_str()))
    {
        return Err(format!(
            "{} is not empty: it has '{other}', which is not of a local store",
            shown()
        ));
    }
    if let Some(other) = foreign_in_store(place).map_err(|err| format!("{}: {err}", shown()))? {
        return Err(format!(
            "{} is not empty: it has 'store/{other}', which is not of a local store",
            shown()
        ));
    }
    if meta.mode() & 0o777 != 0o700 {
        return Err(format!("{} has files, and its mode is not 0700", shown()));
    }
    Ok(Found::Earlier { has_store })
}

/// A name in the directory `store/` of `place` that no version of this program has put there.
///
/// Whoever creates a store deletes what an interrupted creation has left in that directory. Files
/// of somebody else in a directory with that name are no such remains.
fn foreign_in_store(place: &Path) -> std::io::Result<Option<String>> {
    let store = store_in(place);
    match fs::symlink_metadata(&store) {
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Ok(meta) if !meta.is_dir() => return Err(ErrorKind::NotADirectory.into()),
        Ok(_) => {}
        Err(err) => return Err(err),
    }
    let unfinished = format!("{LOCAL_STORE_RECORD_FILE}.tmp");
    let is_known = |name: &str| {
        let is_record = name == LOCAL_STORE_RECORD_FILE || name == unfinished;
        is_record || EncryptedLocalStore::NAMES.contains(&name)
    };
    for entry in fs::read_dir(store)? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        if !is_known(&name) {
            return Ok(Some(name));
        }
    }
    Ok(None)
}

/// Fail unless the directory that is being taken over is still at its recorded path. Another disk
/// may be mounted there, also one with the place of another host.
pub(super) fn check_taken(taken: &ChosenPlace) -> Result<(), Missing> {
    let limit = Duration::from_secs(STORE_PLACE_CHECK_TIMEOUT_SECONDS);
    let own = taken.clone();
    let look = move || {
        let place = Path::new(&own.path);
        let resolved = fs::canonicalize(place).map_err(|err| match err.kind() {
            ErrorKind::NotFound => Missing::Absent,
            _ => Missing::Unfit(err.to_string()),
        })?;
        if resolved != place {
            return Err(Missing::Unfit(
                "there is a symbolic link on its path".into(),
            ));
        }
        match find_in(place).map_err(Missing::Unfit)? {
            Found::Earlier { .. } => Ok(()),
            Found::Marked { place_id, .. } if place_id == own.place_id => Ok(()),
            Found::Marked { .. } => {
                Err(Missing::Unfit("it has the marker of another place".into()))
            }
            Found::Empty => Err(Missing::Absent),
        }
    };
    answer_within(limit, look).unwrap_or(Err(Missing::Silent))
}

/// Names in `place`, but not that of a marker which a crash has left unfinished.
pub(super) fn names_in(place: &Path) -> std::io::Result<Vec<String>> {
    let unfinished = format!("{STORE_PLACE_FILE}.tmp");
    let mut names = Vec::new();
    for entry in fs::read_dir(place)? {
        names.push(entry?.file_name().to_string_lossy().into_owned());
    }
    names.retain(|name| *name != unfinished);
    names.sort();
    Ok(names)
}

/// Whether nothing is in `place`, which is there.
pub(super) fn is_empty(place: &Path) -> bool {
    names_in(place).is_ok_and(|names| names.is_empty())
}

/// Whether the directory that would hold `place` is there.
pub(super) fn has_dir_above(place: &Path) -> bool {
    place
        .parent()
        .map(PathBuf::from)
        .is_some_and(|dir| dir.is_dir())
}
