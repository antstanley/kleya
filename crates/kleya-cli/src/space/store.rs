//! `kleya space store move`: have the daemon move the local store to where the configuration
//! names it, and follow that until it is done.

use super::{
    access::INTERRUPTED,
    ask_local_space, load_space_config,
    place::{self, both_places, Setting, OLDER_REASON},
    send_local_space_ipc,
    start::{is_absent, start_local_space, Unmounting, SPACED_AUTOSTART_POLL},
};
use crate::{
    bus::{is_invalid_reply, resolve_runtime_paths},
    envelope::print_json_data,
    output,
};
use kleya_core::{Error, ParsedConfig, Result};
use kleya_ipc::{
    is_system_runtime_dir, spaces_state_dir_beside,
    store_place::{has_store_in, quoted, StoreLocation, StorePlace},
};
use space_core::{
    limits::{STORE_MOVE_ANSWER_SECONDS, STORE_MOVE_PROGRESS_SECONDS},
    model::{SpaceIpcErrorCode, SpaceIpcResponse, SpaceName, StoreMoveState, StoreVolume},
};
use std::{
    io,
    path::Path,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

/// How long a Node may take to start its daemon again after an unmount: twice the pause that
/// systemd makes.
const NODE_DAEMON_TIMEOUT: Duration = Duration::from_secs(10);

/// How long an interrupted command waits for an answer. A daemon that works gives it in less.
const INTERRUPT_ANSWER_TIMEOUT: Duration = Duration::from_secs(2);
const _: () = assert!(INTERRUPT_ANSWER_TIMEOUT.as_secs() > STORE_MOVE_ANSWER_SECONDS);

const PROGRESS: Duration = Duration::from_secs(STORE_MOVE_PROGRESS_SECONDS);

/// One answer of the daemon.
#[derive(Debug, Clone)]
struct Answer {
    state: StoreMoveState,
    store_dir: String,
    done_bytes: u64,
    total_bytes: u64,
    volume: Option<StoreVolume>,
    leftover: Option<String>,
}

/// Decides which of the answers the user sees, and when.
struct Reporter {
    /// The place that the configuration names.
    to: String,
    last_state: StoreMoveState,
    last_line: Instant,
}

impl Reporter {
    const fn new(to: String, now: Instant) -> Self {
        Self {
            to,
            last_state: StoreMoveState::Checking,
            last_line: now,
        }
    }

    /// The line for `answer` at `now`, if there is something new or the last one is old.
    fn line(&mut self, answer: &Answer, now: Instant) -> Option<String> {
        let is_new = answer.state != self.last_state;
        let is_due = now.saturating_duration_since(self.last_line) >= PROGRESS;
        let is_shown = match answer.state {
            StoreMoveState::Copying | StoreMoveState::Comparing => is_new || is_due,
            StoreMoveState::Checking | StoreMoveState::Deleting => is_due,
            StoreMoveState::Done | StoreMoveState::Cancelled => false,
        };
        self.last_state = answer.state;
        if !is_shown {
            return None;
        }
        self.last_line = now;
        let (done, total) = (answer.done_bytes, answer.total_bytes);
        Some(match answer.state {
            StoreMoveState::Copying if is_new => {
                let volume = answer.volume.as_ref().map(place::describe);
                format!(
                    "copying {} from {} to {}{}",
                    place::size(total),
                    quoted(Path::new(&answer.store_dir)),
                    quoted(Path::new(&self.to)),
                    volume.map_or_else(String::new, |volume| format!(" ({volume})"))
                )
            }
            StoreMoveState::Copying => format!("copied {}", place::part(done, total)),
            StoreMoveState::Comparing if is_new => "comparing the copy".into(),
            StoreMoveState::Comparing => format!("compared {}", place::part(done, total)),
            StoreMoveState::Deleting => "deleting what does not count any more".into(),
            _ => "looking at both places".into(),
        })
    }
}

/// Dispatch `kleya space store move NAME`.
pub(super) async fn run_move(
    cfg: &ParsedConfig,
    space: &SpaceName,
    json: bool,
    cancel: &CancellationToken,
) -> Result<i32> {
    check_known(space)?;
    place::check_earlier(cfg, space, &format!("store move {space}"))?;
    let setting = Setting::of(cfg, space)?;
    let (_, to) = both_places(space, &setting)?;
    let mut reporter = Reporter::new(to, Instant::now());
    let mut has_warned = false;
    let mut next = match begin(cfg, space, &setting, cancel).await {
        Err(Error::UserAborted) => give_up(space, &setting).await?,
        begun => Some(begun?),
    };
    let mut unmounting = Unmounting::new(space.as_str());
    while let Some(answer) = next {
        // The move waits for an unmount, and then only the next daemon can make it.
        if answer.is_stopping() {
            tokio::select! {
                biased;
                () = cancel.cancelled() => return Ok(INTERRUPTED),
                paused = unmounting.pause() => paused?,
            }
            next = match begin(cfg, space, &setting, cancel).await {
                Err(Error::UserAborted) => give_up(space, &setting).await?,
                begun => Some(begun?),
            };
            continue;
        }
        let now = match answer {
            SpaceIpcResponse::StoreMove {
                state,
                store_dir,
                done_bytes,
                total_bytes,
                volume,
                leftover,
            } => Answer {
                state,
                store_dir,
                done_bytes,
                total_bytes,
                volume,
                leftover,
            },
            SpaceIpcResponse::Error { code, reason } => {
                return explain(code, space, &setting, reason);
            }
            _ => {
                return Err(Error::Io(io::Error::other(
                    "unexpected SpaceIpcResponse to MoveStore",
                )))
            }
        };
        if let Some(line) = reporter.line(&now, Instant::now()) {
            output::hint(line);
        }
        // Once, and before the copy is complete unless that is a matter of moments.
        let is_copied = now.state != StoreMoveState::Checking && now.total_bytes > 0;
        if is_copied && !std::mem::replace(&mut has_warned, true) {
            now.volume.iter().for_each(place::warn_of_volume);
        }
        match now.state {
            StoreMoveState::Done => return report(space, &now, json),
            StoreMoveState::Cancelled => {
                output::hint(format_args!(
                    "the local store of space '{space}' stays at {}",
                    quoted(Path::new(&now.store_dir))
                ));
                return Ok(INTERRUPTED);
            }
            _ => {}
        }
        next = follow(space, &setting, cancel).await?;
    }
    Ok(INTERRUPTED)
}

/// Ask for the state of the move, or for its end once the user has interrupted the command.
/// Returns nothing if the daemon does not answer after an interrupt.
async fn follow(
    space: &SpaceName,
    setting: &Setting,
    cancel: &CancellationToken,
) -> Result<Option<SpaceIpcResponse>> {
    if cancel.is_cancelled() {
        return give_up(space, setting).await;
    }
    let request = setting.move_request(false)?;
    // An answer comes within a second, and an interrupt does not end the wait for it. It could be
    // the end of the move, which the daemon tells only once.
    let is_late = async {
        cancel.cancelled().await;
        tokio::time::sleep(INTERRUPT_ANSWER_TIMEOUT).await;
    };
    tokio::select! {
        biased;
        answer = send_local_space_ipc(space.as_str(), &request) => {
            answer.map(Some).map_err(|err| lost(space, &err))
        }
        () = is_late => Ok(hint_no_answer(space)),
    }
}

/// End the move after an interrupt. The daemon can have had a request without an answer to it.
///
/// Returns nothing if no daemon runs, or if it does not answer.
async fn give_up(space: &SpaceName, setting: &Setting) -> Result<Option<SpaceIpcResponse>> {
    let request = setting.move_request(true)?;
    let asked = send_local_space_ipc(space.as_str(), &request);
    match tokio::time::timeout(INTERRUPT_ANSWER_TIMEOUT, asked).await {
        Ok(Err(Error::Io(err))) if is_absent(&err) => Ok(None),
        Ok(answer) => answer.map(Some).map_err(|err| lost(space, &err)),
        Err(_) => Ok(hint_no_answer(space)),
    }
}

fn hint_no_answer(space: &SpaceName) -> Option<SpaceIpcResponse> {
    output::hint(format_args!(
        "interrupted; kleya-spaced of space '{space}' does not answer. It can still move the \
         store or leave it where it is, and one whole store counts in any case"
    ));
    None
}

fn lost(space: &SpaceName, err: &Error) -> Error {
    Error::Io(io::Error::other(format!(
        "kleya-spaced of space '{space}' does not answer any more: {err}. One whole local store \
         counts, wherever the move has ended. Repeat the command, which completes it"
    )))
}

/// Fail if this workstation knows nothing of `space`. A Node may be told the place first.
fn check_known(space: &SpaceName) -> Result<()> {
    let runtime_dir = resolve_runtime_paths()?.runtime_dir;
    if is_system_runtime_dir(&runtime_dir) {
        return Ok(());
    }
    let state = spaces_state_dir_beside(&runtime_dir)?.join(space.as_str());
    if state.is_dir() || load_space_config(space.as_str()).is_ok() {
        return Ok(());
    }
    Err(Error::InstanceNotFound {
        name: format!("space '{space}'"),
        region: "this host".into(),
    })
}

/// Send the first request, to a daemon that is started if none runs.
async fn begin(
    cfg: &ParsedConfig,
    space: &SpaceName,
    setting: &Setting,
    cancel: &CancellationToken,
) -> Result<SpaceIpcResponse> {
    let request = setting.move_request(false)?;
    request.validate().map_err(super::map_space_err)?;
    let deadline = Instant::now() + restart_patience(space)?;
    loop {
        match ask_local_space(space, &request, cancel).await {
            Err(Error::UserAborted) => return Err(Error::UserAborted),
            Err(err) if !is_invalid_reply(&err) => {}
            answered => return answered,
        }
        if Instant::now() >= deadline {
            return start_local_space(cfg, space.as_str(), &request, cancel).await;
        }
        tokio::time::sleep(SPACED_AUTOSTART_POLL).await;
    }
}

/// How long to wait for a daemon that something else starts. On a Node that is systemd, after it
/// has seen the last one end with a store or a chosen place.
fn restart_patience(space: &SpaceName) -> Result<Duration> {
    let runtime_dir = resolve_runtime_paths()?.runtime_dir;
    if !is_system_runtime_dir(&runtime_dir) {
        return Ok(Duration::ZERO);
    }
    let state_dir = spaces_state_dir_beside(&runtime_dir)?;
    let recorded = StoreLocation::read(&state_dir, space.as_str())?;
    let has_place = recorded.is_some_and(|it| !matches!(it.current, StorePlace::Default(_)));
    let is_expected = has_place || place::may_have_store(space)?;
    Ok(if is_expected {
        NODE_DAEMON_TIMEOUT
    } else {
        Duration::ZERO
    })
}

/// The exit code for a move that was refused or has failed.
fn explain(
    code: SpaceIpcErrorCode,
    space: &SpaceName,
    setting: &Setting,
    reason: String,
) -> Result<i32> {
    if code == SpaceIpcErrorCode::Invalid && reason.starts_with(OLDER_REASON) {
        return Err(Error::ConfigInvalid {
            reason: format!(
                "the running kleya-spaced of space '{space}' is of an earlier version and cannot \
                 move its local store; run `kleya space daemon stop {space}` and repeat the command"
            ),
        });
    }
    let has_commands = reason.contains("\n  kleya space ");
    let refused = place::explain(code, space, reason)?;
    if let Some(option) = setting.option().filter(|_| has_commands) {
        output::hint(format_args!(
            "each of these commands needs `{option}` after `kleya`, as this one did"
        ));
    }
    Ok(refused)
}

/// Print the end of the move.
fn report(space: &SpaceName, end: &Answer, json: bool) -> Result<i32> {
    if let Some(leftover) = &end.leftover {
        output::hint(format_args!(
            "the old local store at {} could not be deleted. Nothing in it counts any more, and \
             you can delete it",
            quoted(Path::new(leftover))
        ));
    }
    if json {
        print_json_data(&serde_json::json!({
            "space_name": space,
            "store_dir": end.store_dir,
            "copied_bytes": end.total_bytes,
            "leftover": end.leftover,
        }))?;
        return Ok(0);
    }
    let path = quoted(Path::new(&end.store_dir));
    if has_store_in(Path::new(&end.store_dir))? {
        output::line(format_args!(
            "the local store of space '{space}' is at {path}"
        ))?;
    } else {
        output::line(format_args!(
            "space '{space}' has no local store on this host; the next mount makes it at {path}"
        ))?;
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer(state: StoreMoveState, done_bytes: u64) -> Answer {
        Answer {
            state,
            store_dir: "/old/alpha".into(),
            done_bytes,
            total_bytes: 3 << 30,
            volume: Some(StoreVolume {
                mountpoint: "/disk".into(),
                file_system: "apfs".into(),
                available_bytes: 5 << 40,
                ignores_owners: false,
            }),
            leftover: None,
        }
    }

    #[test]
    fn a_line_of_progress_comes_after_five_seconds_and_not_before() {
        use StoreMoveState::{Cancelled, Checking, Comparing, Copying, Deleting, Done};
        let begun = Instant::now();
        let at = |ms| begun + Duration::from_millis(ms);
        let mut reporter = Reporter::new("/new/alpha".into(), begun);
        let steps = [
            (0, Checking, 0, None),
            (4_999, Checking, 0, None),
            (5_000, Checking, 0, Some("looking at both places")),
            (
                5_100,
                Copying,
                0,
                Some("copying 3.0 GiB from '/old/alpha' to '/new/alpha' (volume '/disk', apfs, 5.0 TiB free)"),
            ),
            (10_099, Copying, 1 << 30, None),
            (10_100, Copying, 1 << 30, Some("copied 1.0 of 3.0 GiB")),
            (10_200, Comparing, 0, Some("comparing the copy")),
            (15_199, Comparing, 1 << 20, None),
            (15_200, Comparing, 1 << 20, Some("compared 0.0 of 3.0 GiB")),
            (15_300, Deleting, 0, None),
            (20_200, Deleting, 0, Some("deleting what does not count any more")),
            (30_000, Done, 0, None),
            (40_000, Cancelled, 0, None),
        ];
        for (ms, state, done, line) in steps {
            let shown = reporter.line(&answer(state, done), at(ms));
            assert_eq!(shown.as_deref(), line, "{state:?} at {ms}");
        }
    }
}
