//! Where the configuration wants the local store of a Space, compared with where it is.
//!
//! The daemon decides, because it holds the lock of the Space. What is here asks it, and explains
//! the answer.

use super::{map_space_ipc_error, send_local_space_ipc, start_local_space, utc};
use crate::{
    bus::{is_invalid_reply, resolve_runtime_paths},
    config_loader::{self, unusual_file},
    exit_code, output,
};
use kleya_core::{limits::STORE_PLACE_CHECK_TIMEOUT_SECONDS, Error, ParsedConfig, Result};
use kleya_ipc::{
    has_local_store, is_system_runtime_dir, spaces_state_dir_beside,
    store_place::{
        answer_within, counting_place, has_store_in, is_same_dir, named_place, names_place, quoted,
        StoreLocation, StorePlace, LEASE_MARKS_FILE, STORE_FILE_SYSTEMS,
    },
};
use space_core::{
    limits::IPC_VERSION_V1,
    model::{
        LocalCopyState, SpaceIpcErrorCode, SpaceIpcRequest, SpaceIpcResponse, SpaceName,
        StorePlaceState, StoreVolume,
    },
};
use std::{
    io,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio_util::sync::CancellationToken;

/// How a daemon of an earlier version begins its answer to a request that it does not know. Its
/// code alone would also stand for a place that cannot be used.
pub(super) const OLDER_REASON: &str = "invalid SpaceIpcRequest JSON: unknown variant";

const STATUS: SpaceIpcRequest = SpaceIpcRequest::Status {
    ipc_version: IPC_VERSION_V1,
};

fn invalid(reason: String) -> Error {
    Error::ConfigInvalid { reason }
}

/// Print a refusal that has several lines, and return its exit code. The lines come from this
/// host: from here, or from the daemon of its owner.
pub(super) fn refuse(reason: String) -> i32 {
    reason.lines().for_each(output::hint);
    exit_code::code_for(&invalid(reason))
}

/// What the configuration of this command says of one Space.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Setting {
    /// `store_dir`, or `None` for the default place.
    dir: Option<PathBuf>,
    /// Name of the setting that says so.
    key: Option<String>,
    file: Option<PathBuf>,
    /// Whether another command only sees it with `--config`.
    needs_option: bool,
}

impl Setting {
    pub(super) fn of(cfg: &ParsedConfig, space: &SpaceName) -> Result<Self> {
        let setting = cfg.store_dir_of(space.as_str())?;
        let (dir, key) = setting.map(|set| (set.dir, set.key)).unzip();
        Ok(Self {
            dir,
            key,
            needs_option: unusual_file(cfg).is_some(),
            file: cfg.file.clone(),
        })
    }

    /// The setting and its file, in parentheses.
    fn source(&self) -> String {
        match (&self.key, &self.file) {
            (Some(key), Some(file)) => format!("({key} in {})", quoted(file)),
            (_, Some(file)) => format!("(no store_dir in {})", quoted(file)),
            (_, None) => "(no configuration file)".into(),
        }
    }

    /// `kleya space <words>` with the same configuration.
    pub(super) fn command(&self, words: &str) -> String {
        match self.option() {
            Some(option) => format!("kleya {option} space {words}"),
            None => format!("kleya space {words}"),
        }
    }

    /// The file in which a line can be added.
    fn file_to_edit(&self) -> PathBuf {
        config_loader::file_to_edit(self.file.as_deref())
    }

    /// The option that another command needs to have the same configuration.
    pub(super) fn option(&self) -> Option<String> {
        let file = self.file.as_ref().filter(|_| self.needs_option);
        file.map(|file| format!("--config {}", quoted(file)))
    }

    /// The directory as a request names it.
    fn dir_text(&self) -> Result<Option<String>> {
        let text = |dir: &PathBuf| {
            let text = dir.to_str().map(str::to_owned);
            text.ok_or_else(|| invalid(format!("{} is not valid UTF-8", quoted(dir))))
        };
        self.dir.as_ref().map(text).transpose()
    }

    fn request(&self) -> Result<SpaceIpcRequest> {
        Ok(SpaceIpcRequest::UseStoreDir {
            ipc_version: IPC_VERSION_V1,
            dir: self.dir_text()?,
        })
    }

    pub(super) fn move_request(&self, cancel: bool) -> Result<SpaceIpcRequest> {
        Ok(SpaceIpcRequest::MoveStore {
            ipc_version: IPC_VERSION_V1,
            dir: self.dir_text()?,
            cancel,
        })
    }
}

/// The place that the next attach uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Place {
    path: String,
    had_store: bool,
    was_recorded: bool,
    taken_over: bool,
    volume: Option<StoreVolume>,
}

/// What the comparison means for a mount.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Compared {
    Ready(Place),
    /// The mount goes on with the store that a daemon of an earlier version has.
    KeepsStore,
    /// The setting names another place. The mount goes on as long as the Space is mounted or a
    /// local copy.
    OnlyRenews,
    /// The mount stops with this exit code, and the user has been told why.
    Refused(i32),
}

/// Pass the setting to the daemon of `space`, which is started if none runs.
pub(super) async fn compare(
    cfg: &ParsedConfig,
    space: &SpaceName,
    setting: &Setting,
    cancel: &CancellationToken,
) -> Result<Compared> {
    let request = setting.request()?;
    let asked = async {
        match send_local_space_ipc(space.as_str(), &request).await {
            Err(err) if !is_invalid_reply(&err) => {
                // A wrong setting is found before a program is started for it.
                request.validate().map_err(super::map_space_err)?;
                start_local_space(cfg, space.as_str(), &request, cancel).await
            }
            answered => answered,
        }
    };
    let answer = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(Error::UserAborted),
        answer = asked => answer?,
    };
    match answer {
        SpaceIpcResponse::StorePlace {
            state: StorePlaceState::Ready,
            store_dir,
            has_store,
            was_recorded,
            taken_over,
            volume,
            ..
        } => Ok(Compared::Ready(Place {
            path: store_dir,
            had_store: has_store,
            was_recorded,
            taken_over,
            volume,
        })),
        SpaceIpcResponse::StorePlace {
            store_dir,
            configured_store_dir,
            ..
        } => {
            let places = (store_dir.as_str(), configured_store_dir.as_str());
            Ok(stop_at_difference(space, setting, places).await)
        }
        SpaceIpcResponse::Error { code, reason } => {
            if code == SpaceIpcErrorCode::Invalid && reason.starts_with(OLDER_REASON) {
                let status = send_local_space_ipc(space.as_str(), &STATUS).await;
                let has_store = matches!(status, Ok(SpaceIpcResponse::Status { .. }));
                return goes_on_with_older(space, has_store);
            }
            explain(code, space, reason).map(Compared::Refused)
        }
        _ => Err(Error::Io(io::Error::other(
            "unexpected SpaceIpcResponse to UseStoreDir",
        ))),
    }
}

/// The exit code for a failure of the daemon, whose text can have several lines.
pub(super) fn explain(code: SpaceIpcErrorCode, space: &SpaceName, reason: String) -> Result<i32> {
    if code == SpaceIpcErrorCode::Invalid && reason.contains('\n') {
        return Ok(refuse(reason));
    }
    Err(map_space_ipc_error(code, space.as_str(), None, reason))
}

/// A daemon of an earlier version goes on with the store that it has open or has found. It must
/// not be given a first one, because it would not look at the setting.
fn goes_on_with_older(space: &SpaceName, has_store: bool) -> Result<Compared> {
    if !has_store {
        return Err(invalid(format!(
            "the running kleya-spaced of space '{space}' is of an earlier version and does not \
             know where its local store should be; run `kleya space daemon stop {space}` and \
             repeat the command"
        )));
    }
    output::hint(format_args!(
        "the running kleya-spaced of space '{space}' is of an earlier version and goes on with \
         the local store that it has; store_dir takes effect after an unmount"
    ));
    Ok(Compared::KeepsStore)
}

/// Say that the store is not where the setting names it. That stops a mount, unless programs use
/// the Space and only its grant is renewed: the store that counts is open then, and a grant that
/// ends would unmount the Space, or leave the files of a local copy to themselves.
async fn stop_at_difference(
    space: &SpaceName,
    setting: &Setting,
    places: (&str, &str),
) -> Compared {
    let status = send_local_space_ipc(space.as_str(), &STATUS).await;
    let open = status.ok().as_ref().and_then(Open::of);
    let text = difference(space, setting, places, open);
    if open.is_some_and(Open::is_in_use) {
        text.lines().for_each(output::hint);
        return Compared::OnlyRenews;
    }
    Compared::Refused(refuse(text))
}

/// Fail unless the Space is still mounted or a local copy, before a grant that was only to be
/// renewed is sent. Otherwise the attach would open a store that is not where the setting names it.
pub(super) async fn check_still_mounted(space: &SpaceName) -> Result<()> {
    let status = send_local_space_ipc(space.as_str(), &STATUS).await;
    let open = status.ok().as_ref().and_then(Open::of);
    if open.is_some_and(Open::is_in_use) {
        return Ok(());
    }
    Err(invalid(format!(
        "space '{space}' is not mounted any more, so its grant was not renewed. Nothing was \
         mounted or changed; repeat the command"
    )))
}

/// How a daemon has a store open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Open {
    Mounted,
    /// A local copy, also one whose files could not be copied in, or were not read again yet.
    Copied,
    /// Attached, for example by the controller of a Node with `--no-mount`.
    WithoutMount {
        grant_ends: Option<u64>,
    },
    Suspended,
}

impl Open {
    /// Whether programs have the files of the Space, so that a mount only renews its grant.
    const fn is_in_use(self) -> bool {
        matches!(self, Self::Mounted | Self::Copied)
    }

    /// `None` if no store is open.
    fn of(status: &SpaceIpcResponse) -> Option<Self> {
        let SpaceIpcResponse::Status {
            store_retained,
            mounted,
            grant,
            hydration,
            copy,
            ..
        } = status
        else {
            return None;
        };
        if *store_retained {
            // A daemon that has had no grant since its start has only found the store.
            return hydration.is_some().then_some(Self::Suspended);
        }
        if *mounted {
            return Some(Self::Mounted);
        }
        match copy.as_ref().map(|copy| copy.state) {
            // Only its files are there, and no store.
            Some(LocalCopyState::Left) if hydration.is_none() => return None,
            // Also if the daemon still reads what an earlier one has left, or could not.
            Some(_) => return Some(Self::Copied),
            None => {}
        }
        let grant_ends = grant.as_ref().map(|grant| grant.expires_at);
        Some(Self::WithoutMount { grant_ends })
    }
}

fn difference(
    space: &SpaceName,
    setting: &Setting,
    (current, configured): (&str, &str),
    open: Option<Open>,
) -> String {
    let current = Path::new(current);
    let above = current.parent().unwrap_or(current);
    let move_store = setting.command(&format!("store move {space}"));
    let outcome = match open {
        Some(Open::Mounted) => "The Space stays mounted with it, and only its grant is renewed.",
        Some(Open::Copied) => "The local copy goes on with it, and only its grant is renewed.",
        _ => "Nothing was mounted or changed.",
    };
    let mut lines = vec![format!(
        "the local store of space '{space}' is not where the configuration says. {outcome}\n  \
         it is at:            {}\n  it should be at:     {} {}",
        quoted(current),
        quoted(Path::new(configured)),
        setting.source()
    )];
    match open {
        None => lines.push(format!("to move it there:      {move_store}")),
        Some(open) => {
            match open {
                Open::Mounted | Open::Copied => {}
                Open::Suspended => lines.push("the Space is suspended".into()),
                Open::WithoutMount { grant_ends } => {
                    let until = grant_ends.map(utc);
                    let until =
                        until.map_or_else(String::new, |end| format!(", and its grant ends {end}"));
                    lines.push(format!("the Space is attached without a mount{until}"));
                }
            }
            lines.push(format!(
                "to move it there, run these and repeat the command:\n  {}\n  {move_store}",
                setting.command(&format!("unmount {space} --offline"))
            ));
        }
    }
    lines.push(format!(
        "to leave it there:     set spaces.{space}.store_dir to {}",
        quoted(above)
    ));
    lines.join("\n")
}

/// Say on stderr what the attach has made of `place`, if that is new. `now` is the place that the
/// daemon has now.
pub(super) fn report_attached(
    space: &SpaceName,
    setting: &Setting,
    place: &Place,
    now: Option<&str>,
) {
    let path = now.unwrap_or(&place.path);
    let is_same = path == place.path;
    let volume = place.volume.as_ref().filter(|_| is_same);
    if place.taken_over && is_same {
        output::hint(format_args!(
            "space '{space}' goes on with what an earlier version of Kleya has kept at {}",
            quoted(Path::new(path))
        ));
    }
    if !place.had_store {
        let on = volume.map_or_else(String::new, |volume| format!(" ({})", describe(volume)));
        output::hint(format_args!(
            "made a new local store for space '{space}' at {}{on}",
            quoted(Path::new(path))
        ));
        if !place.was_recorded {
            output::hint(format_args!(
                "if an earlier version of Kleya kept a store of it on this host with \
                 XDG_STATE_HOME set, that one is still there. To use it, unmount the Space \
                 without --offline, set spaces.{space}.store_dir to \
                 '<XDG_STATE_HOME>/kleya/spaces', and mount again. Edits there that the bucket \
                 does not have are then in quarantine, if their workspace has been attached with \
                 another store since, as by this mount: `kleya space quarantine list {space}` \
                 shows them, and `kleya space quarantine restore {space} <QUARANTINE>` brings \
                 them back"
            ));
        }
    }
    if !is_same {
        output::hint(format_args!(
            "another command has chosen that place at the same moment, and the configuration \
             names {} {}",
            quoted(Path::new(&place.path)),
            setting.source()
        ));
    }
    if !place.had_store || place.taken_over {
        volume.into_iter().for_each(warn_of_volume);
    }
}

/// `volume '/', apfs, 212 GiB free`.
pub(super) fn describe(volume: &StoreVolume) -> String {
    format!(
        "volume {}, {}, {} free",
        quoted(Path::new(&volume.mountpoint)),
        volume.file_system,
        size(volume.available_bytes)
    )
}

/// Say what a store on `volume` cannot rely on.
pub(super) fn warn_of_volume(volume: &StoreVolume) {
    let mountpoint = quoted(Path::new(&volume.mountpoint));
    if volume.ignores_owners {
        output::hint(format_args!(
            "this volume ignores owners: other users of this computer can delete or replace the \
             files there, but not read their content; `sudo diskutil enableOwnership \
             {mountpoint}` changes that"
        ));
    }
    if !STORE_FILE_SYSTEMS.contains(&volume.file_system.as_str()) {
        output::hint(format_args!(
            "the file system of volume {mountpoint} is {}, on which a local store may not survive \
             a power failure; {} is known to be safe",
            volume.file_system,
            STORE_FILE_SYSTEMS.join(" or ")
        ));
    }
}

/// `bytes` in the largest unit of which there is one, with a decimal below 100.
pub(crate) fn size(bytes: u64) -> String {
    let (name, unit) = unit_of(bytes);
    format!("{} {name}", in_units(bytes, unit))
}

/// `3.1 of 12.4 GiB`: both in the unit of `total`.
pub(super) fn part(done: u64, total: u64) -> String {
    let (name, unit) = unit_of(total);
    format!(
        "{} of {} {name}",
        in_units(done, unit),
        in_units(total, unit)
    )
}

/// The largest unit of which `bytes` has one, and its size.
fn unit_of(bytes: u64) -> (&'static str, u64) {
    const STEP: u64 = 1024;
    let units = [
        ("TiB", STEP.pow(4)),
        ("GiB", STEP.pow(3)),
        ("MiB", STEP.pow(2)),
        ("KiB", STEP),
    ];
    let found = units.into_iter().find(|(_, unit)| bytes >= *unit);
    found.unwrap_or(("bytes", 1))
}

/// Rounded down, so that it never says there is more than there is.
fn in_units(bytes: u64, unit: u64) -> String {
    let whole = bytes / unit;
    if unit == 1 || whole >= 100 {
        return whole.to_string();
    }
    format!("{whole}.{}", (bytes % unit) * 10 / unit)
}

fn state_dir() -> Result<PathBuf> {
    spaces_state_dir_beside(&resolve_runtime_paths()?.runtime_dir)
}

/// The place that counts on this host. It may be missing.
fn current_place(state_dir: &Path, space: &SpaceName) -> Result<StorePlace> {
    counting_place(state_dir, space.as_str())
}

/// The place that counts, and the one that the setting names, which is the same path if they
/// agree.
pub(super) fn both_places(space: &SpaceName, setting: &Setting) -> Result<(String, String)> {
    let state_dir = state_dir()?;
    let current = current_place(&state_dir, space)?;
    let dir = setting.dir.as_deref();
    let shown = |path: PathBuf| path.display().to_string();
    let place = shown(current.path(&state_dir, space.as_str()));
    let configured = if names_place(dir, &state_dir, &current) {
        place.clone()
    } else {
        shown(named_place(dir, &state_dir, space.as_str()))
    };
    Ok((place, configured))
}

/// The recorded place if it is missing.
pub(super) fn missing_place(space: &SpaceName) -> Result<Option<PathBuf>> {
    Ok(match current_place(&state_dir()?, space)? {
        StorePlace::Chosen(chosen) if chosen.look().is_err() => Some(PathBuf::from(chosen.path)),
        _ => None,
    })
}

/// Whether this host keeps a store of `space`, or may do so.
pub(super) fn may_have_store(space: &SpaceName) -> Result<bool> {
    Ok(has_local_store(&state_dir()?, space.as_str()))
}

/// Whether this host has or had a daemon for `space`.
pub(super) fn has_state(space: &SpaceName) -> Result<bool> {
    let known = kleya_ipc::spaces_with_state(&state_dir()?)?;
    Ok(known.iter().any(|name| name == space.as_str()))
}

/// Say which store counts after one was given up, if there is one.
pub(super) fn hint_counting(space: &SpaceName) -> Result<()> {
    let state_dir = state_dir()?;
    let place = current_place(&state_dir, space)?.path(&state_dir, space.as_str());
    if has_store_in(&place)? {
        output::hint(format_args!(
            "the local store of space '{space}' at {} counts from now on",
            quoted(&place)
        ));
    }
    Ok(())
}

/// Do not overlook what an earlier version has kept below `XDG_STATE_HOME`, by which it went.
/// `words` is the command after `kleya space`.
///
/// A Node never went by that variable.
pub(super) fn check_earlier(cfg: &ParsedConfig, space: &SpaceName, words: &str) -> Result<()> {
    let runtime_dir = resolve_runtime_paths()?.runtime_dir;
    let base = std::env::var_os("XDG_STATE_HOME").map(PathBuf::from);
    let Some(base) = base.filter(|base| base.is_absolute()) else {
        return Ok(());
    };
    if is_system_runtime_dir(&runtime_dir) {
        return Ok(());
    }
    let state_dir = spaces_state_dir_beside(&runtime_dir)?;
    let setting = Setting::of(cfg, space)?;
    check_below(&base, &state_dir, space, &setting, words)
}

fn check_below(
    base: &Path,
    state_dir: &Path,
    space: &SpaceName,
    setting: &Setting,
    words: &str,
) -> Result<()> {
    let below = base.join("kleya/spaces");
    let place = below.join(space.as_str());
    let looked = {
        let (base, place) = (base.to_path_buf(), place.clone());
        let look = move || (base.is_dir(), has_earlier_data(&place));
        answer_within(Duration::from_secs(STORE_PLACE_CHECK_TIMEOUT_SECONDS), look)
    };
    let (is_there, has_data) = looked.unwrap_or((false, false));
    let recorded = StoreLocation::read(state_dir, space.as_str())?;
    let has_store = has_local_store(state_dir, space.as_str());
    if !is_there && setting.dir.is_none() && recorded.is_none() && !has_store {
        return Err(invalid(format!(
            "XDG_STATE_HOME names {}, which is not there, and an earlier version of Kleya may \
             have kept a local store of space '{space}' below it. Nothing was changed. If it is \
             on a disk, connect that and repeat the command. To go on without it, run `env -u \
             XDG_STATE_HOME {}`",
            quoted(base),
            setting.command(words)
        )));
    }
    let counts = recorded.map(|location| location.current.path(state_dir, space.as_str()));
    let is_known = [Some(state_dir), setting.dir.as_deref()]
        .into_iter()
        .chain([counts.as_deref().and_then(Path::parent)])
        .flatten()
        .any(|dir| is_same_dir(dir, &below));
    if !has_data || is_known {
        return Ok(());
    }
    if has_store {
        output::hint(format_args!(
            "an earlier version of Kleya has also kept data of space '{space}' in {}, because \
             XDG_STATE_HOME is set; it is not used",
            quoted(&place)
        ));
        return Ok(());
    }
    Err(invalid(earlier_text(space, &below, setting)))
}

/// The line that is missing in the configuration.
fn earlier_text(space: &SpaceName, below: &Path, setting: &Setting) -> String {
    let key = match &setting.key {
        None => "spaces.store_dir".to_owned(),
        Some(_) => format!("spaces.{space}.store_dir"),
    };
    format!(
        "an earlier version of Kleya has kept data of space '{space}' in {}, because \
         XDG_STATE_HOME is set. Kleya no longer goes by that variable. To use it, set {key} to \
         {} in {} and repeat the command",
        quoted(&below.join(space.as_str())),
        quoted(below),
        quoted(&setting.file_to_edit())
    )
}

/// Whether `place` has a store or lease marks. `true` if that cannot be found out.
fn has_earlier_data(place: &Path) -> bool {
    let has_marks = place.join(LEASE_MARKS_FILE).try_exists();
    has_store_in(place).unwrap_or(true) || has_marks.unwrap_or(true)
}

/// Stop a command that needs the lease marks of this host while an earlier version's are at the
/// place that the setting names, where only a daemon brings them from.
pub(super) fn check_marks(cfg: &ParsedConfig, space: &SpaceName, words: &str) -> Result<()> {
    check_earlier(cfg, space, words)?;
    let setting = Setting::of(cfg, space)?;
    let state_dir = state_dir()?;
    let Some(dir) = &setting.dir else {
        return Ok(());
    };
    let current = current_place(&state_dir, space)?;
    let is_used = |place| names_place(Some(dir), &state_dir, place);
    if is_used(&current) || is_used(&StorePlace::DEFAULT) {
        return Ok(());
    }
    let marks = dir.join(space.as_str()).join(LEASE_MARKS_FILE);
    let limit = Duration::from_secs(STORE_PLACE_CHECK_TIMEOUT_SECONDS);
    let look = {
        let marks = marks.clone();
        move || marks.try_exists()
    };
    if matches!(answer_within(limit, look), Some(Ok(false))) {
        return Ok(());
    }
    Err(invalid(format!(
        "an earlier version of Kleya has kept lease marks of space '{space}' in {}, and this \
         command needs them. Nothing was changed. Run `{}` first",
        quoted(&marks),
        setting.command(&format!("store move {space}"))
    )))
}

#[cfg(test)]
mod tests;
