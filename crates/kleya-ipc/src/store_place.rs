//! Where the local store of a Space is: the record of it, the marker in a chosen place, and the
//! comparison with what the configuration says.
//!
//! `kleya`, `kleyad` and `kleya-spaced` all come here, so none of them has rules of its own. Only
//! the daemon that holds the lock of the Space changes anything, and it does that elsewhere.

use kleya_core::{
    limits::{STORE_LOCATION_BYTES_MAX, STORE_PATH_BYTES_MAX, STORE_PLACE_CHECK_TIMEOUT_SECONDS},
    Blake3Digest, Error, Result,
};
use nix::fcntl::OFlag;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{
    fs::{self, OpenOptions},
    io::{self, ErrorKind, Read as _},
    os::unix::fs::{MetadataExt as _, OpenOptionsExt as _},
    path::{Path, PathBuf},
    sync::mpsc,
    time::Duration,
};

/// Record of the place, in the state directory of a Space.
pub const STORE_LOCATION_FILE: &str = "store-location.json";
/// Marker in a chosen place.
pub const STORE_PLACE_FILE: &str = "place.json";
/// Highest epochs of the leases of this host, in the state directory of a Space.
pub const LEASE_MARKS_FILE: &str = "lease-marks.json";
/// File systems on which a store can rely on `fsync`, atomic renames, modes and names that
/// survive a power failure. Whatever is not on the list is refused for a new place.
pub const STORE_FILE_SYSTEMS: &[&str] = if cfg!(target_os = "macos") {
    &["apfs"]
} else {
    &["ext4", "xfs"]
};
/// Directory of the store in its place.
const STORE_DIR: &str = "store";
/// File that makes a directory a store.
const STORE_RECORD_FILE: &str = "store.json";
/// Version of both files that this program writes and reads.
const VERSION: u32 = 1;
/// Limit on looking at a place, whose volume may not answer.
const LOOK_LIMIT: Duration = Duration::from_secs(STORE_PLACE_CHECK_TIMEOUT_SECONDS);

// A quote or a backslash takes two bytes in JSON, and nothing else in a path takes more.
const _: () = assert!(3 * (2 * STORE_PATH_BYTES_MAX + 256) < STORE_LOCATION_BYTES_MAX);

/// A place for the local store of one Space.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum StorePlace {
    /// `<state_dir>/<space>`.
    Default(DefaultPlace),
    /// A directory that the user has chosen.
    Chosen(ChosenPlace),
}

/// The word that stands for the default place.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DefaultPlace {
    /// `"default"`.
    #[serde(rename = "default")]
    Default,
}

/// A place that the user has chosen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChosenPlace {
    /// Absolute path of `<dir>/<space>` without symbolic links.
    pub path: String,
    /// What its marker says.
    pub place_id: Blake3Digest,
}

/// `store-location.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoreLocation {
    version: u32,
    /// The one place that counts.
    pub current: StorePlace,
    /// A place where nothing counts and that is to be deleted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leftover: Option<StorePlace>,
    /// A place of an earlier version that is being taken over. It is never deleted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub takeover: Option<StorePlace>,
}

/// `place.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StorePlaceMarker {
    version: u32,
    /// The random identifier that `store-location.json` has too.
    pub place_id: Blake3Digest,
}

/// Where the store of a Space is or will be. The place is there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreAt {
    /// `<dir>/<space>`.
    pub place: PathBuf,
    /// Whether this host has recorded it.
    pub is_recorded: bool,
}

impl StoreAt {
    /// The directory of the store in this place.
    #[must_use]
    pub fn store(&self) -> PathBuf {
        store_in(&self.place)
    }
}

fn invalid(reason: String) -> Error {
    Error::ConfigInvalid { reason }
}

/// `path` as one word for a shell, so that a command in a message can be pasted.
#[must_use]
pub fn quoted(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', r"'\''"))
}

/// The directory of the store in `place`.
#[must_use]
pub fn store_in(place: &Path) -> PathBuf {
    place.join(STORE_DIR)
}

/// Whether there is a store in `place`, also one that cannot be used.
pub fn has_store_in(place: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(store_in(place).join(STORE_RECORD_FILE)) {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

impl StorePlace {
    /// The default place.
    pub const DEFAULT: Self = Self::Default(DefaultPlace::Default);

    /// The path of the place for `space`.
    #[must_use]
    pub fn path(&self, state_dir: &Path, space: &str) -> PathBuf {
        match self {
            Self::Default(_) => state_dir.join(space),
            Self::Chosen(chosen) => PathBuf::from(&chosen.path),
        }
    }

    /// Whether this is the default place.
    #[must_use]
    pub const fn is_default(&self) -> bool {
        matches!(self, Self::Default(_))
    }
}

impl ChosenPlace {
    fn validate(&self, space: &str) -> std::result::Result<(), &'static str> {
        let path = Path::new(&self.path);
        if !path.is_absolute() || path.file_name().and_then(|name| name.to_str()) != Some(space) {
            return Err("it has a path that is not that of a place for this Space");
        }
        if self.path.len() > STORE_PATH_BYTES_MAX || self.path.chars().any(|c| c.is_ascii_control())
        {
            return Err("it has a path that is too long or has control characters");
        }
        Ok(())
    }

    /// Look whether the place is there. Fails with the reason why it is missing, and otherwise
    /// says whether it has a store.
    pub fn look(&self) -> std::result::Result<bool, Missing> {
        let own = self.clone();
        answer_within(LOOK_LIMIT, move || own.look_now()).unwrap_or(Err(Missing::Silent))
    }

    fn look_now(&self) -> std::result::Result<bool, Missing> {
        let path = Path::new(&self.path);
        check_private_dir(path)?;
        match read_marker(path) {
            Ok(Some(marker)) if marker.place_id == self.place_id => {}
            Ok(Some(_)) => return Err(Missing::Unfit("it has the marker of another place".into())),
            Ok(None) => return Err(Missing::Absent),
            Err(err) => return Err(Missing::Unfit(err.to_string())),
        }
        has_store_in(path).map_err(|err| Missing::Unfit(err.to_string()))
    }
}

/// Why a chosen place cannot be used now. The store there may still exist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Missing {
    /// Nothing is there, or no marker, as at the mountpoint of a volume that is not mounted.
    Absent,
    /// Something is there that is not the place, or not as it was made.
    Unfit(String),
    /// The volume does not answer.
    Silent,
}

impl Missing {
    /// The reason, after a comma.
    #[must_use]
    pub fn why(&self) -> String {
        match self {
            Self::Absent => "which is not there".to_owned(),
            Self::Unfit(why) => format!("which is not there as it was made: {why}"),
            Self::Silent => {
                format!("which did not answer within {STORE_PLACE_CHECK_TIMEOUT_SECONDS} s")
            }
        }
    }

    /// The message for the user of `space`, whose store is at `place`.
    #[must_use]
    pub fn message(&self, space: &str, place: &Path) -> String {
        format!(
            "the local store of space '{space}' is at {}, {}. It may have edits that are \
             stored nowhere else. Nothing was changed. Connect the disk and repeat the command. \
             If the disk has another path now, set `spaces.store_dir` or \
             `spaces.{space}.store_dir` to the directory that has '{space}' in it. If the store \
             is lost, `kleya space unmount {space} --discard` gives it up",
            quoted(place),
            self.why()
        )
    }
}

/// Run `work` on a thread of its own, and wait for `limit`. `None` if it takes longer.
///
/// A volume that does not answer cannot be interrupted, so the thread stays until it does.
pub fn answer_within<T: Send + 'static>(
    limit: Duration,
    work: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let (answer, answered) = mpsc::sync_channel(1);
    let worker = std::thread::Builder::new().name("store-place".into());
    let started = worker.spawn(move || {
        // Nobody listens any more if it took too long.
        let _ = answer.send(work());
    });
    started.ok()?;
    answered.recv_timeout(limit).ok()
}

/// A directory of the owner alone, with no symbolic link on its path.
fn check_private_dir(path: &Path) -> std::result::Result<(), Missing> {
    let unfit = |why: &str| Missing::Unfit(why.to_owned());
    let failed = |err: io::Error| match err.kind() {
        ErrorKind::NotFound | ErrorKind::NotADirectory => Missing::Absent,
        _ => Missing::Unfit(err.to_string()),
    };
    let meta = fs::symlink_metadata(path).map_err(failed)?;
    if meta.is_symlink() || fs::canonicalize(path).map_err(failed)? != path {
        return Err(unfit("there is a symbolic link on its path"));
    }
    if !meta.is_dir() {
        return Err(unfit("it is not a directory"));
    }
    if meta.uid() != rustix::process::geteuid().as_raw() {
        return Err(unfit("it belongs to another user"));
    }
    if meta.mode() & 0o777 != 0o700 {
        return Err(unfit("its mode is not 0700"));
    }
    Ok(())
}

/// Read a small file of this program. `None` if there is none.
fn read_file<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    let unusable = |why: &str| invalid(format!("{} cannot be used: {why}", quoted(path)));
    // Without `O_NONBLOCK`, opening a named pipe would wait for a writer.
    let flags = OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK;
    let opened = OpenOptions::new()
        .read(true)
        .custom_flags(flags.bits())
        .open(path);
    let file = match opened {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(unusable(&err.to_string())),
    };
    if !file.metadata()?.is_file() {
        return Err(unusable("it is not a regular file"));
    }
    let limit = u64::try_from(STORE_LOCATION_BYTES_MAX + 1).unwrap_or(u64::MAX);
    let mut raw = Vec::new();
    file.take(limit).read_to_end(&mut raw)?;
    if raw.len() > STORE_LOCATION_BYTES_MAX {
        return Err(unusable(&format!(
            "it is larger than {STORE_LOCATION_BYTES_MAX} bytes"
        )));
    }
    let read = serde_json::from_slice(&raw).map_err(|_| unusable("it is damaged"))?;
    Ok(Some(read))
}

/// Read the marker in `place`. `None` if there is none.
pub fn read_marker(place: &Path) -> Result<Option<StorePlaceMarker>> {
    let path = place.join(STORE_PLACE_FILE);
    match read_file::<StorePlaceMarker>(&path)? {
        Some(marker) if marker.version != VERSION => Err(invalid(format!(
            "{} cannot be used: it has version {}, not {VERSION}",
            quoted(&path),
            marker.version
        ))),
        read => Ok(read),
    }
}

impl StorePlaceMarker {
    /// The marker of a place.
    #[must_use]
    pub const fn new(place_id: Blake3Digest) -> Self {
        Self {
            version: VERSION,
            place_id,
        }
    }
}

impl StoreLocation {
    /// A record that names only the place that counts.
    #[must_use]
    pub const fn new(current: StorePlace) -> Self {
        Self {
            version: VERSION,
            current,
            leftover: None,
            takeover: None,
        }
    }

    /// Read the record of `space`. `None` if this host has recorded nothing. A record that cannot
    /// be used is an error that names the file, and never stands for the default place.
    pub fn read(state_dir: &Path, space: &str) -> Result<Option<Self>> {
        let path = state_dir.join(space).join(STORE_LOCATION_FILE);
        let Some(read) = read_file::<Self>(&path)? else {
            return Ok(None);
        };
        let checked = read.validate(space);
        checked.map_err(|why| invalid(format!("{} cannot be used: {why}", quoted(&path))))?;
        Ok(Some(read))
    }

    /// Check what the form of the file does not say.
    pub fn validate(&self, space: &str) -> std::result::Result<(), &'static str> {
        if self.version != VERSION {
            return Err("it has another version");
        }
        let named = [
            Some(&self.current),
            self.leftover.as_ref(),
            self.takeover.as_ref(),
        ];
        let places: Vec<&StorePlace> = named.into_iter().flatten().collect();
        for (at, place) in places.iter().enumerate() {
            if let StorePlace::Chosen(chosen) = place {
                chosen.validate(space)?;
            }
            let path = |place: &StorePlace| place.path(Path::new("default"), space);
            if places[..at].iter().any(|other| path(other) == path(place)) {
                return Err("it names one place twice");
            }
        }
        Ok(())
    }
}

/// The place whose store counts when the Space is attached next.
///
/// That is the recorded one, unless it has no store and an earlier version has made one at the
/// default place. The daemon records that before it opens a store.
pub fn counting_place(state_dir: &Path, space: &str) -> Result<StorePlace> {
    let Some(StoreLocation { current, .. }) = StoreLocation::read(state_dir, space)? else {
        return Ok(StorePlace::DEFAULT);
    };
    let StorePlace::Chosen(chosen) = &current else {
        return Ok(current);
    };
    // In this order, because the volume of the chosen place may not answer.
    if has_store_in(&state_dir.join(space))? && chosen.look() == Ok(false) {
        return Ok(StorePlace::DEFAULT);
    }
    Ok(current)
}

/// Where the local store of `space` is or will be. Fails if the record cannot be used or the
/// place is missing, and says what to do.
pub fn store_place(state_dir: &Path, space: &str) -> Result<StoreAt> {
    let is_recorded = StoreLocation::read(state_dir, space)?.is_some();
    let current = counting_place(state_dir, space)?;
    let place = current.path(state_dir, space);
    if let StorePlace::Chosen(chosen) = &current {
        let looked = chosen.look();
        looked.map_err(|missing| invalid(missing.message(space, &place)))?;
    }
    Ok(StoreAt { place, is_recorded })
}

/// Whether the host keeps a local store of `space`, which may have edits that exist nowhere else.
/// `true` also if that cannot be found out, and for a place that is missing.
///
/// This can take [`STORE_PLACE_CHECK_TIMEOUT_SECONDS`].
#[must_use]
pub fn has_local_store(state_dir: &Path, space: &str) -> bool {
    // Also if another place counts: an earlier version may have made it.
    if has_store_in(&state_dir.join(space)).unwrap_or(true) {
        return true;
    }
    match StoreLocation::read(state_dir, space) {
        Err(_) => true,
        Ok(None) => false,
        Ok(Some(location)) => match location.current {
            _ if location.takeover.is_some() => true,
            StorePlace::Default(_) => false,
            StorePlace::Chosen(chosen) => chosen.look().unwrap_or(true),
        },
    }
}

/// Whether `dir`, the `store_dir` of the configuration, is the directory that has `place` in it.
/// `None` stands for the default place. Directories are compared by device and inode, because one
/// can have several paths, and one that is not there agrees with nothing.
#[must_use]
pub fn names_place(dir: Option<&Path>, state_dir: &Path, place: &StorePlace) -> bool {
    let Some(dir) = dir else {
        return place.is_default();
    };
    let above = match place {
        StorePlace::Default(_) => state_dir.to_path_buf(),
        StorePlace::Chosen(chosen) => match Path::new(&chosen.path).parent() {
            Some(above) => above.to_path_buf(),
            None => return false,
        },
    };
    is_same_dir(dir, &above)
}

/// Whether two paths lead to one directory that is there.
#[must_use]
pub fn is_same_dir(a: &Path, b: &Path) -> bool {
    let (a, b) = (a.to_path_buf(), b.to_path_buf());
    let look = move || {
        let of = |path: &Path| fs::metadata(path).map(|meta| (meta.dev(), meta.ino()));
        matches!((of(&a), of(&b)), (Ok(a), Ok(b)) if a == b)
    };
    answer_within(LOOK_LIMIT, look).unwrap_or(false)
}

/// The place that `dir` names for `space`, as it is shown to the user.
#[must_use]
pub fn named_place(dir: Option<&Path>, state_dir: &Path, space: &str) -> PathBuf {
    dir.unwrap_or(state_dir).join(space)
}

#[cfg(test)]
mod tests;
