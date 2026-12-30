//! Tasks: programs on a Node that go on without the `kleya` that started them.

use crate::{
    config_invalid, is_lower_hex_64, is_valid_node_name, validate_argv, wire::validate_reason,
    MemoryShortage, RemoteArgv,
};
use kleya_core::{limits::TASK_NOTE_BYTES_MAX, remote::MemorySize, Error, Result};
use serde::{Deserialize, Serialize};
use std::fmt;

/// Reason with which a Node refuses a request about a task that it does not have.
pub const NO_SUCH_TASK: &str = "no such task";

/// Characters of a [`TaskId`].
const TASK_ID_CHARS: usize = 8;
/// Longest name of a workspace in bytes.
const WORKSPACE_BYTES_MAX: usize = 63;

/// Names a task on its Node: the first 8 hexadecimal digits of the ID of its start.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct TaskId(String);

impl TaskId {
    /// Check `id`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::ConfigInvalid`] unless it has 8 lowercase hexadecimal characters.
    pub fn new(id: impl Into<String>) -> Result<Self> {
        let id = id.into();
        let is_digit = |b: u8| b.is_ascii_digit() || matches!(b, b'a'..=b'f');
        if id.len() != TASK_ID_CHARS || !id.bytes().all(is_digit) {
            return Err(config_invalid(
                "the ID of a task has 8 lowercase hexadecimal characters",
            ));
        }
        Ok(Self(id))
    }

    /// The ID of the task that the operation `op_id` starts.
    ///
    /// # Errors
    ///
    /// Returns [`Error::ConfigInvalid`] unless `op_id` has 64 lowercase hexadecimal characters.
    pub fn of_operation(op_id: &str) -> Result<Self> {
        if !is_lower_hex_64(op_id) {
            return Err(config_invalid("start id must be 64 lowercase hex chars"));
        }
        Self::new(&op_id[..TASK_ID_CHARS])
    }

    /// The characters of the ID.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for TaskId {
    type Error = Error;

    fn try_from(id: String) -> Result<Self> {
        Self::new(id)
    }
}

impl std::str::FromStr for TaskId {
    type Err = Error;

    fn from_str(id: &str) -> Result<Self> {
        Self::new(id)
    }
}

impl From<TaskId> for String {
    fn from(id: TaskId) -> Self {
        id.0
    }
}

impl fmt::Display for TaskId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// What `kleya` leaves with a task. It writes and reads this, and the Node only stores it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskNote {
    /// The program as it was typed.
    pub argv: RemoteArgv,
    /// Space of the workspace in which the program runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub space: Option<String>,
    /// Workspace in which the program runs. There exactly with `space`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ws: Option<String>,
    /// Memory limit that was asked for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<MemorySize>,
    /// Whether the program got an input that is not empty.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub input: bool,
    /// Whether `kleya node harness` started it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub harness: bool,
}

impl TaskNote {
    /// Check the names, and that the JSON has at most [`TASK_NOTE_BYTES_MAX`] bytes.
    ///
    /// # Errors
    ///
    /// Returns [`Error::ConfigInvalid`] if that is not so.
    pub fn validate(&self) -> Result<()> {
        validate_argv(self.argv.as_slice())?;
        match (&self.space, &self.ws) {
            (None, None) => {}
            (Some(space), Some(ws)) if is_valid_node_name(space) && is_workspace_name(ws) => {}
            _ => return Err(config_invalid("a task names a Space and its workspace")),
        }
        let json = serde_json::to_vec(self).map_err(|_| config_invalid("invalid task record"))?;
        if json.len() > TASK_NOTE_BYTES_MAX {
            return Err(config_invalid(format!(
                "the command of a task has at most {TASK_NOTE_BYTES_MAX} bytes"
            )));
        }
        Ok(())
    }
}

fn is_workspace_name(name: &str) -> bool {
    let is_first = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    name.len() <= WORKSPACE_BYTES_MAX
        && name.bytes().next().is_some_and(is_first)
        && name
            .bytes()
            .all(|b| is_first(b) || matches!(b, b'-' | b'_'))
}

/// How a task is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TaskState {
    /// Its program runs.
    Running,
    /// Its program has ended, by itself or because it was stopped.
    Ended,
    /// Nobody saw its program end.
    Lost,
    /// Its record was written by another revision and cannot be read.
    Unknown,
}

/// What a program has written to one stream.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskOutput {
    /// All that it wrote, in bytes.
    pub bytes: u64,
    /// What is not kept of that.
    pub dropped: u64,
}

/// What a Node says about one task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskStatus {
    /// The task.
    pub id: TaskId,
    /// How it is.
    pub state: TaskState,
    /// Exit status of the program. There exactly with [`TaskState::Ended`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<i32>,
    /// Why the task was lost, if the Node knows it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Processes of the task that the kernel ended for lack of memory, if there are any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<MemoryShortage>,
    /// Since the program started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_seconds_ago: Option<u64>,
    /// Since the program wrote something. Absent if it has written nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_seconds_ago: Option<u64>,
    /// What it wrote to stdout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdout: Option<TaskOutput>,
    /// What it wrote to stderr.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stderr: Option<TaskOutput>,
    /// What `kleya` left with it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<TaskNote>,
}

impl TaskStatus {
    /// A task of which only the ID can be read.
    #[must_use]
    pub const fn unknown(id: TaskId) -> Self {
        Self {
            id,
            state: TaskState::Unknown,
            status: None,
            reason: None,
            memory: None,
            started_seconds_ago: None,
            output_seconds_ago: None,
            stdout: None,
            stderr: None,
            note: None,
        }
    }

    /// Check that each field is there exactly where the state has it.
    ///
    /// # Errors
    ///
    /// Returns [`Error::ConfigInvalid`] if that is not so, or if a part is not valid.
    pub fn validate(&self) -> Result<()> {
        let known = self.state != TaskState::Unknown;
        let described = self.started_seconds_ago.is_some()
            && self.stdout.is_some()
            && self.stderr.is_some()
            && self.note.is_some();
        if known && !described {
            return Err(config_invalid("a task lacks what is known of it"));
        }
        if self.status.is_some() != (self.state == TaskState::Ended) {
            return Err(config_invalid(
                "a task has a status exactly when it has ended",
            ));
        }
        if let Some(reason) = &self.reason {
            if self.state != TaskState::Lost {
                return Err(config_invalid("only a lost task has a reason"));
            }
            validate_reason(reason)?;
        }
        let outputs = [self.stdout, self.stderr];
        if outputs.iter().flatten().any(|o| o.dropped > o.bytes) {
            return Err(config_invalid("a task dropped more than it has written"));
        }
        self.memory
            .as_ref()
            .map_or(Ok(()), MemoryShortage::validate)?;
        self.note.as_ref().map_or(Ok(()), TaskNote::validate)
    }
}

/// How long a `task-log` goes on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TaskUntil {
    /// Send what is there.
    Now,
    /// Send also what comes until the task ends.
    Follow,
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::{NodeFrame, NodeRequest, Payload, FRAME_MAX};

    fn note(argv: &[&str]) -> TaskNote {
        let argv = argv.iter().map(|arg| (*arg).to_owned()).collect();
        TaskNote {
            argv: RemoteArgv::new(argv).unwrap(),
            space: None,
            ws: None,
            memory: None,
            input: false,
            harness: false,
        }
    }

    fn running() -> TaskStatus {
        TaskStatus {
            state: TaskState::Running,
            started_seconds_ago: Some(1),
            stdout: Some(TaskOutput::default()),
            stderr: Some(TaskOutput::default()),
            note: Some(note(&["true"])),
            ..TaskStatus::unknown(TaskId::new("3fa91c02").unwrap())
        }
    }

    #[test]
    fn an_id_is_the_beginning_of_that_of_the_start() {
        let op_id = format!("3fa91c02{}", "0".repeat(56));
        let id = TaskId::of_operation(&op_id).unwrap();
        assert_eq!(id.as_str(), "3fa91c02");
        assert_eq!(id.to_string().parse::<TaskId>().unwrap(), id);
        assert!(TaskId::of_operation(&op_id[1..]).is_err());
        for bad in [
            "",
            "3fa91c0",
            "3fa91c021",
            "3FA91C02",
            "3fa91c0g",
            "../../ab",
        ] {
            assert!(TaskId::new(bad).is_err(), "{bad}");
            let json = serde_json::to_string(bad).unwrap();
            assert!(serde_json::from_str::<TaskId>(&json).is_err());
        }
    }

    /// A note of `bytes` bytes as JSON.
    fn note_of(bytes: usize) -> TaskNote {
        let empty = serde_json::to_vec(&note(&["a", ""])).unwrap().len();
        let filled = note(&["a", &"x".repeat(bytes - empty)]);
        assert_eq!(serde_json::to_vec(&filled).unwrap().len(), bytes);
        filled
    }

    #[test]
    fn a_note_has_a_limit_and_fits_a_frame_with_its_program() {
        for (bytes, valid) in [
            (TASK_NOTE_BYTES_MAX - 1, true),
            (TASK_NOTE_BYTES_MAX, true),
            (TASK_NOTE_BYTES_MAX + 1, false),
        ] {
            let note = note_of(bytes);
            assert_eq!(note.validate().is_ok(), valid, "{bytes}");
            let request = NodeRequest::TaskStart {
                argv: note.argv.clone(),
                input: Payload::from_bytes(b"prompt").unwrap(),
                memory: Some("8GiB".parse().unwrap()),
                library_env: true,
                note: note.clone(),
            };
            let start = NodeFrame::Start {
                id: "a".repeat(64),
                request,
                ignore_readiness: false,
            };
            let task = TaskStatus {
                note: Some(note),
                ..running()
            };
            for frame in [start, NodeFrame::Task { task }] {
                assert_eq!(frame.to_json_bytes().is_ok(), valid, "{bytes}");
            }
        }
        const { assert!(TASK_NOTE_BYTES_MAX < FRAME_MAX) };
    }

    #[test]
    fn a_note_names_a_space_with_its_workspace_or_none() {
        let long = "a".repeat(63);
        let longer = "a".repeat(64);
        for (space, ws, valid) in [
            (None, None, true),
            (Some("work"), Some("api_2-b"), true),
            (Some(long.as_str()), Some(long.as_str()), true),
            (Some(longer.as_str()), Some("api"), false),
            (Some("work"), Some(longer.as_str()), false),
            (Some("work"), None, false),
            (None, Some("api"), false),
            (Some("wo_rk"), Some("api"), false),
            (Some("work"), Some("_api"), false),
            (Some("work"), Some("a\u{1b}"), false),
            (Some("work"), Some(""), false),
        ] {
            let note = TaskNote {
                space: space.map(str::to_owned),
                ws: ws.map(str::to_owned),
                ..note(&["true"])
            };
            assert_eq!(note.validate().is_ok(), valid, "{space:?} {ws:?}");
        }
    }

    #[test]
    fn each_state_has_its_fields_and_no_other() {
        let output = |bytes, dropped| Some(TaskOutput { bytes, dropped });
        let ended = TaskStatus {
            state: TaskState::Ended,
            status: Some(1),
            ..running()
        };
        let lost = TaskStatus {
            state: TaskState::Lost,
            ..running()
        };
        let with = |change: fn(&mut TaskStatus), task: &TaskStatus| {
            let mut task = task.clone();
            change(&mut task);
            task.validate().is_ok()
        };
        let same: fn(&mut TaskStatus) = |_| {};
        assert!(with(same, &running()) && with(same, &ended) && with(same, &lost));
        assert!(with(same, &TaskStatus::unknown(ended.id.clone())));
        assert!(with(|t| t.reason = Some("why".into()), &lost));
        assert!(!with(|t| t.reason = Some("a\nb".into()), &lost));
        assert!(!with(|t| t.reason = Some("why".into()), &ended));
        assert!(!with(|t| t.status = None, &ended));
        assert!(!with(|t| t.status = Some(0), &running()));
        assert!(!with(|t| t.status = Some(0), &lost));
        assert!(!with(|t| t.started_seconds_ago = None, &running()));
        assert!(!with(|t| t.stdout = None, &running()));
        assert!(!with(|t| t.stderr = None, &running()));
        assert!(!with(|t| t.note = None, &running()));
        let lossy = |bytes, dropped| TaskStatus {
            stderr: output(bytes, dropped),
            ..running()
        };
        assert!(lossy(2, 2).validate().is_ok());
        assert!(lossy(2, 3).validate().is_err());
    }

    #[test]
    fn the_wire_form_is_fixed() {
        for json in [
            r#"{"kind":"task-list"}"#,
            r#"{"kind":"task-log","task":"3fa91c02","until":"now"}"#,
            r#"{"kind":"task-log","task":"3fa91c02","until":"follow"}"#,
            r#"{"kind":"task-stop","task":"3fa91c02"}"#,
            r#"{"kind":"task-remove","task":"3fa91c02"}"#,
        ] {
            let request: NodeRequest = serde_json::from_str(json).unwrap();
            assert!(request.validate().is_ok() && request.can_ignore_readiness());
            assert_eq!(serde_json::to_string(&request).unwrap(), json);
        }
        for bad in [
            r#"{"kind":"task-list","more":1}"#,
            r#"{"kind":"task-stop"}"#,
            r#"{"kind":"task-stop","task":"dev"}"#,
            r#"{"kind":"task-log","task":"3fa91c02"}"#,
        ] {
            assert!(serde_json::from_str::<NodeRequest>(bad).is_err(), "{bad}");
        }
        let digest = "a".repeat(64);
        let start = format!(
            r#"{{"kind":"task-start","argv":["a"],"input":{{"size":0,"blake3":"{digest}"}},"note":{{"argv":["a"]}}}}"#
        );
        let request: NodeRequest = serde_json::from_str(&start).unwrap();
        assert!(request.validate().is_ok() && !request.can_ignore_readiness());
        assert_eq!(serde_json::to_string(&request).unwrap(), start);
    }
}
