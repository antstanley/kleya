//! `kleya/node/1` wire protocol types, stream roles, and `NodeDaemonConfig`.

use crate::{
    blake3_hex, config_invalid, is_lower_hex_64,
    library::{LibraryPayload, LibraryReport},
    MemoryShortage, RemoteArgv, RunCredentialsId, TaskId, TaskNote, TaskStatus, TaskUntil,
    FILE_MAX, FRAME_MAX,
};
use kleya_core::{limits::REMOTE_REASON_CHARS_MAX, remote::MemorySize, Result};
use serde::{Deserialize, Serialize};

/// ALPN registered by `kleya-noded` with local `kleyad`.
pub const NODE_ALPN: &str = "kleya/node/1";

/// Unidirectional stream role: Controller -> Node foreground stdin / PTY keystrokes.
pub const STREAM_ROLE_INPUT: u8 = 1;
/// Unidirectional stream role: Node -> Controller foreground stdout / merged PTY output.
pub const STREAM_ROLE_OUTPUT: u8 = 2;
/// Unidirectional stream role: Node -> Controller foreground stderr (pipe mode).
pub const STREAM_ROLE_STDERR: u8 = 3;
/// Unidirectional stream role: Controller -> Node `RemoteMachine` JSON (`<= 1 MiB`).
pub const STREAM_ROLE_MACHINE: u8 = 4;
/// Unidirectional stream role: Controller -> Node `RemoteJob` JSON (`<= 64 KiB`).
pub const STREAM_ROLE_JOB: u8 = 5;
/// Unidirectional stream role: Controller -> Node optional Bash script (`<= 1 MiB`).
pub const STREAM_ROLE_SCRIPT: u8 = 6;
/// Unidirectional stream role: Node -> Controller regular file bytes (`copy` download).
pub const STREAM_ROLE_FETCH: u8 = 7;
/// Unidirectional stream role: Controller -> Node regular file bytes (`copy` upload).
pub const STREAM_ROLE_STORE: u8 = 8;
/// Unidirectional stream role: Controller -> Node bundle of a Library (`<= 16 MiB`).
pub const STREAM_ROLE_LIBRARY: u8 = 9;

/// Role tag byte identifying dedicated unidirectional payload streams on `kleya/node/1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum StreamRole {
    /// Foreground program stdin or PTY keystrokes.
    Input = STREAM_ROLE_INPUT,
    /// Foreground program stdout or merged PTY output.
    Output = STREAM_ROLE_OUTPUT,
    /// Foreground program stderr in pipe mode.
    Stderr = STREAM_ROLE_STDERR,
    /// `RemoteMachine` JSON document (`<= 1 MiB`).
    Machine = STREAM_ROLE_MACHINE,
    /// `RemoteJob` JSON document (`<= 64 KiB`).
    Job = STREAM_ROLE_JOB,
    /// Optional `RemoteJob` Bash script (`<= 1 MiB`).
    Script = STREAM_ROLE_SCRIPT,
    /// Regular file bytes from Node to Controller.
    Fetch = STREAM_ROLE_FETCH,
    /// Regular file bytes from Controller to Node.
    Store = STREAM_ROLE_STORE,
    /// Bundle of a Library (`<= 16 MiB`).
    Library = STREAM_ROLE_LIBRARY,
}

impl StreamRole {
    /// Wire byte representation.
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Decode a wire role byte.
    #[must_use]
    pub const fn from_u8(byte: u8) -> Option<Self> {
        match byte {
            STREAM_ROLE_INPUT => Some(Self::Input),
            STREAM_ROLE_OUTPUT => Some(Self::Output),
            STREAM_ROLE_STDERR => Some(Self::Stderr),
            STREAM_ROLE_MACHINE => Some(Self::Machine),
            STREAM_ROLE_JOB => Some(Self::Job),
            STREAM_ROLE_SCRIPT => Some(Self::Script),
            STREAM_ROLE_FETCH => Some(Self::Fetch),
            STREAM_ROLE_STORE => Some(Self::Store),
            STREAM_ROLE_LIBRARY => Some(Self::Library),
            _ => None,
        }
    }
}

/// Pluggable readiness check strategy for `kleya-noded`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum NodeReadinessProbe {
    /// Verify that `cloud-init` ended without errors and no OpenSSH units/listeners exist.
    CloudInit,
    /// Report ready immediately once `kleya-noded` has initialized.
    Immediate,
    /// Execute a literal argv probe with a 5-second timeout; exit code 0 means ready.
    Command {
        /// Executable and literal arguments.
        argv: RemoteArgv,
    },
}

/// Configuration loaded by `kleya-noded` at startup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeDaemonConfig {
    /// Readiness probe evaluated on `NodeFrame::Check`.
    pub readiness: NodeReadinessProbe,
    /// Private state directory for machine revisions and locks.
    pub state_dir: String,
    /// Optional explicit path to `kleyad.sock` (resolved automatically if omitted/null).
    #[serde(default)]
    pub kleyad_socket: Option<String>,
}

impl NodeDaemonConfig {
    /// Validate configuration bounds.
    ///
    /// # Errors
    ///
    /// Returns [`kleya_core::Error::ConfigInvalid`] if paths are empty or contain NUL bytes.
    pub fn validate(&self) -> Result<()> {
        if self.state_dir.is_empty() || self.state_dir.contains('\0') {
            return Err(config_invalid("state_dir must be a nonempty NUL-free path"));
        }
        if let Some(sock) = &self.kleyad_socket {
            if sock.is_empty() || sock.contains('\0') {
                return Err(config_invalid(
                    "kleyad_socket must be a nonempty NUL-free path when set",
                ));
            }
        }
        Ok(())
    }

    /// Parse and validate a bounded `NodeDaemonConfig` JSON document (`<= 64 KiB`).
    ///
    /// # Errors
    ///
    /// Returns [`kleya_core::Error::ConfigInvalid`] on size, syntax, or validation failure.
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > FRAME_MAX {
            return Err(config_invalid("node daemon config exceeds size limit"));
        }
        let cfg: Self = serde_json::from_slice(bytes).map_err(|e| {
            config_invalid(format!(
                "invalid node daemon config at line {} column {}",
                e.line(),
                e.column()
            ))
        })?;
        cfg.validate()?;
        Ok(cfg)
    }
}

/// Declared length and BLAKE3 digest of a bounded stream payload (`<= 1 MiB`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Payload {
    /// Exact payload byte length (`0..=1_048_576`).
    pub size: usize,
    /// Lowercase 64-character hex BLAKE3 digest.
    pub blake3: String,
}

impl Payload {
    /// Construct a [`Payload`] descriptor from an in-memory buffer.
    ///
    /// # Errors
    ///
    /// Returns [`kleya_core::Error::ConfigInvalid`] if `data.len() > FILE_MAX`.
    pub fn from_bytes(data: &[u8]) -> Result<Self> {
        if data.len() > FILE_MAX {
            return Err(config_invalid("payload exceeds maximum size"));
        }
        let payload = Self {
            size: data.len(),
            blake3: blake3_hex(data),
        };
        debug_assert!(payload.size <= FILE_MAX);
        debug_assert!(is_lower_hex_64(&payload.blake3));
        Ok(payload)
    }

    /// Validate payload size and digest shape.
    ///
    /// # Errors
    ///
    /// Returns [`kleya_core::Error::ConfigInvalid`] if `size > FILE_MAX` or `blake3` is malformed.
    pub fn validate(&self) -> Result<()> {
        if self.size > FILE_MAX {
            return Err(config_invalid("payload size exceeds 1 MiB limit"));
        }
        if !is_lower_hex_64(&self.blake3) {
            return Err(config_invalid("payload blake3 digest is invalid"));
        }
        Ok(())
    }
}

/// Byte count and whole-prefix/whole-file BLAKE3 digest of a file transfer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sum {
    /// Number of uncompressed bytes covered.
    pub size: u64,
    /// Lowercase 64-character hex BLAKE3 digest.
    pub blake3: String,
}

impl Sum {
    /// Validate digest syntax.
    ///
    /// # Errors
    ///
    /// Returns [`kleya_core::Error::ConfigInvalid`] if `blake3` is not 64 lowercase hex chars.
    pub fn validate(&self) -> Result<()> {
        if !is_lower_hex_64(&self.blake3) {
            return Err(config_invalid("file sum blake3 digest is invalid"));
        }
        Ok(())
    }
}

/// Interactive terminal window dimensions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalSize {
    /// Row count (`1..=65535`).
    pub rows: u16,
    /// Column count (`1..=65535`).
    pub cols: u16,
}

impl TerminalSize {
    /// Validate non-zero dimensions.
    ///
    /// # Errors
    ///
    /// Returns [`kleya_core::Error::ConfigInvalid`] if `rows == 0` or `cols == 0`.
    pub fn validate(self) -> Result<()> {
        if self.rows == 0 || self.cols == 0 {
            return Err(config_invalid("terminal dimensions must be at least 1x1"));
        }
        Ok(())
    }
}

/// Operation payload carried inside [`NodeFrame::Start`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum NodeRequest {
    /// Replace persistent `RemoteMachine` configuration.
    Configure {
        /// Metadata for the `MACHINE` stream (`<= 1 MiB`).
        document: Payload,
    },
    /// Execute a `RemoteJob` document and optional script.
    Apply {
        /// Metadata for the `JOB` stream (`<= 64 KiB`).
        document: Payload,
        /// Optional metadata for the `SCRIPT` stream (`<= 1 MiB`).
        #[serde(default)]
        script: Option<Payload>,
        /// Memory that the session may use, in place of that of the machine settings.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        memory: Option<MemorySize>,
        /// Secrets that were sent for this run before, in memory only.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        credentials: Option<RunCredentialsId>,
    },
    /// Run a foreground program in pipe or PTY mode.
    Run {
        /// Direct executable and literal arguments.
        argv: RemoteArgv,
        /// Optional PTY dimensions (`None` selects pipe mode).
        #[serde(default)]
        pty: Option<TerminalSize>,
        /// Optional `TERM` override for PTY sessions.
        #[serde(default)]
        term: Option<String>,
        /// Compress `INPUT`, `OUTPUT`, and `STDERR` with zstd level 1 (pipe mode).
        zstd: bool,
        /// Memory that the session may use, in place of that of the machine settings.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        memory: Option<MemorySize>,
        /// Secrets that were sent for this run before, in memory only.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        credentials: Option<RunCredentialsId>,
        /// Add the credentials that the Node has for the MCP servers of its Library. A `Shell` and
        /// a `Terminal` always have them.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        library_env: bool,
    },
    /// Open an interactive login shell in PTY mode.
    Shell {
        /// Initial PTY dimensions.
        size: TerminalSize,
        /// Optional `TERM` override.
        #[serde(default)]
        term: Option<String>,
        /// Memory that the session may use, in place of that of the machine settings.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        memory: Option<MemorySize>,
        /// Secrets that were sent for this run before, in memory only.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        credentials: Option<RunCredentialsId>,
    },
    /// Launch a configured remote `TerminalAdapter` with literal child argv.
    Terminal {
        /// Literal arguments forwarded to the adapter.
        argv: RemoteArgv,
        /// Secrets that were sent for this run before, in memory only.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        credentials: Option<RunCredentialsId>,
    },
    /// Download one regular file from the Node (`FETCH` stream).
    Fetch {
        /// Target path on the Node.
        path: String,
        /// Optional verified local prefix for `--resume`.
        #[serde(default)]
        resume: Option<Sum>,
        /// Compress the `FETCH` stream as one zstd frame.
        zstd: bool,
    },
    /// Upload one regular file to the Node (`STORE` stream).
    Store {
        /// Destination path on the Node.
        path: String,
        /// Source basename used when `path` is a directory.
        name: String,
        /// Unix permission mode bits (`0..=0o777`).
        mode: u32,
        /// Overwrite existing destination when true.
        force: bool,
        /// Compress the `STORE` stream as one zstd frame.
        zstd: bool,
    },
    /// Install a Library in place of the attached one.
    LibraryAttach {
        /// Metadata for the `LIBRARY` stream (`<= 16 MiB`).
        bundle: LibraryPayload,
        /// Only say what would change.
        dry_run: bool,
        /// Overwrite what somebody has changed since Kleya wrote it.
        force: bool,
    },
    /// Remove the attached Library.
    LibraryDetach {
        /// Only say what would change.
        dry_run: bool,
        /// Remove what somebody has changed since Kleya wrote it, too.
        force: bool,
    },
    /// Compare the attached Library with the files on the Node.
    LibraryStatus,
    /// Start a program that goes on without the controller.
    TaskStart {
        /// Direct executable and literal arguments.
        argv: RemoteArgv,
        /// Metadata for the `INPUT` stream, which is the whole input (`<= 1 MiB`).
        input: Payload,
        /// Memory that the task may use, in place of that of the machine settings.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        memory: Option<MemorySize>,
        /// Add the credentials that the Node has for the MCP servers of its Library.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        library_env: bool,
        /// What the Node keeps for the controller.
        note: TaskNote,
    },
    /// Say how all tasks are.
    TaskList {},
    /// Send what is kept of the output of a task.
    TaskLog {
        /// The task.
        task: TaskId,
        /// How long to go on.
        until: TaskUntil,
    },
    /// End a task and everything that it has started.
    TaskStop {
        /// The task.
        task: TaskId,
    },
    /// Delete the output and the record of a task that does not run.
    TaskRemove {
        /// The task.
        task: TaskId,
    },
}

impl NodeRequest {
    /// The secrets that this request asks for.
    #[must_use]
    pub const fn credentials(&self) -> Option<&RunCredentialsId> {
        match self {
            Self::Apply { credentials, .. }
            | Self::Run { credentials, .. }
            | Self::Shell { credentials, .. }
            | Self::Terminal { credentials, .. } => credentials.as_ref(),
            Self::Configure { .. }
            | Self::Fetch { .. }
            | Self::Store { .. }
            | Self::LibraryAttach { .. }
            | Self::LibraryDetach { .. }
            | Self::LibraryStatus
            | Self::TaskStart { .. }
            | Self::TaskList {}
            | Self::TaskLog { .. }
            | Self::TaskStop { .. }
            | Self::TaskRemove { .. } => None,
        }
    }

    /// Whether this request may start on a Node that is not ready, if its `Start` asks for that.
    /// It then helps to examine the Node, or starts nothing.
    #[must_use]
    pub const fn can_ignore_readiness(&self) -> bool {
        matches!(
            self,
            Self::Run { .. }
                | Self::Shell { .. }
                | Self::TaskList {}
                | Self::TaskLog { .. }
                | Self::TaskStop { .. }
                | Self::TaskRemove { .. }
        )
    }

    /// Validate request fields against protocol bounds.
    ///
    /// # Errors
    ///
    /// Returns [`kleya_core::Error::ConfigInvalid`] if any nested payload, size,
    /// path, or permission mode is out of range.
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::LibraryAttach { bundle, .. } => bundle.validate(),
            // An ID was checked when it was read.
            Self::LibraryDetach { .. }
            | Self::LibraryStatus
            | Self::TaskList {}
            | Self::TaskLog { .. }
            | Self::TaskStop { .. }
            | Self::TaskRemove { .. } => Ok(()),
            Self::TaskStart {
                argv, input, note, ..
            } => {
                crate::validate_argv(argv.as_slice())?;
                input.validate()?;
                note.validate()
            }
            Self::Configure { document } => document.validate(),
            Self::Apply {
                document, script, ..
            } => {
                document.validate()?;
                if document.size > FRAME_MAX {
                    return Err(config_invalid("job document payload exceeds 64 KiB"));
                }
                if let Some(script) = script {
                    script.validate()?;
                }
                Ok(())
            }
            Self::Run {
                argv,
                pty,
                term,
                zstd,
                ..
            } => {
                crate::validate_argv(argv.as_slice())?;
                if let Some(size) = pty {
                    size.validate()?;
                    if *zstd {
                        return Err(config_invalid(
                            "PTY sessions must not enable zstd compression",
                        ));
                    }
                }
                if term.as_deref().is_some_and(|t| t.contains('\0')) {
                    return Err(config_invalid("TERM value must not contain NUL"));
                }
                Ok(())
            }
            Self::Shell { size, term, .. } => {
                size.validate()?;
                if term.as_deref().is_some_and(|t| t.contains('\0')) {
                    return Err(config_invalid("TERM value must not contain NUL"));
                }
                Ok(())
            }
            Self::Terminal { argv, .. } => crate::validate_argv(argv.as_slice()),
            Self::Fetch { path, resume, .. } => {
                if path.is_empty() || path.contains('\0') {
                    return Err(config_invalid("fetch path must be nonempty and NUL-free"));
                }
                if let Some(sum) = resume {
                    sum.validate()?;
                }
                Ok(())
            }
            Self::Store {
                path, name, mode, ..
            } => {
                if path.is_empty() || path.contains('\0') {
                    return Err(config_invalid("store path must be nonempty and NUL-free"));
                }
                if name.is_empty() || name.contains('\0') {
                    return Err(config_invalid("store name must be nonempty and NUL-free"));
                }
                if *mode > 0o777 {
                    return Err(config_invalid("store mode must be in 0..=0o777"));
                }
                Ok(())
            }
        }
    }
}

/// Control frame exchanged over `kleya/node/1` bidirectional control streams.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum NodeFrame {
    /// Controller requests readiness evaluation.
    Check,
    /// Node answers readiness probe result.
    Ready {
        /// `true` when the Node is ready to serve operations.
        ready: bool,
        /// Why the Node is not ready. Absent when it is.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        /// Whether the result cannot change without an operator. Absent when the Node is ready.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        is_final: Option<bool>,
    },
    /// Controller starts one operation identified by a unique 64-hex op-ID.
    Start {
        /// 64-character lowercase hex operation ID.
        id: String,
        /// Operation payload.
        request: NodeRequest,
        /// Run a program or shell although the Node is not ready.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        ignore_readiness: bool,
    },
    /// Node announces the 1-based step index of a running `RemoteJob`.
    Step {
        /// 1-based step number.
        step: u16,
    },
    /// Node indicates the current job step's output streams have completed.
    StepDone,
    /// Operation exited with status code `status`.
    Finished {
        /// Exit status code (`0` for success).
        status: i32,
        /// Processes of the session that the kernel ended for lack of memory, if there are any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        memory: Option<MemoryShortage>,
    },
    /// Remote terminal adapter returned a validated session reference.
    Created {
        /// Nonempty control-free session reference.
        reference: String,
    },
    /// Operation input was rejected before/during validation.
    Invalid {
        /// Sanitized failure reason free of secrets or payload contents.
        reason: String,
    },
    /// Operation failed during execution.
    Failed {
        /// Sanitized failure reason free of secrets or payload contents.
        reason: String,
    },
    /// Controller notifies Node of a PTY resize event.
    Resize {
        /// Updated terminal dimensions.
        size: TerminalSize,
    },
    /// Controller requests cancellation of the active operation.
    Cancel,
    /// Controller confirms it has drained all output for the preceding job step.
    Drained,
    /// File transfer header; data stream starts at uncompressed `offset`.
    File {
        /// Source file size in uncompressed bytes (0 for upload acknowledgement).
        size: u64,
        /// Permission bits masked to `0o777`.
        mode: u32,
        /// Starting byte offset in uncompressed stream.
        offset: u64,
    },
    /// Sender announces final uncompressed byte count and BLAKE3 digest.
    Sent {
        /// Whole-file byte count and BLAKE3 digest.
        sum: Sum,
    },
    /// Node answers a request about its Library.
    Library {
        /// What the request did, and what is attached now.
        report: LibraryReport,
    },
    /// Node says how one task is.
    Task {
        /// The task.
        task: TaskStatus,
    },
}

/// Check a reason that one end of a session gives the other.
pub(crate) fn validate_reason(reason: &str) -> Result<()> {
    let chars = reason.chars().count();
    if chars == 0 || chars > REMOTE_REASON_CHARS_MAX || reason.chars().any(char::is_control) {
        return Err(config_invalid(
            "error reason must be nonempty, at most 200 chars and control-free",
        ));
    }
    Ok(())
}

impl NodeFrame {
    /// The end of an operation that lost no process for lack of memory.
    #[must_use]
    pub const fn finished(status: i32) -> Self {
        Self::Finished {
            status,
            memory: None,
        }
    }

    /// Answer of a Node that is ready.
    #[must_use]
    pub const fn ready() -> Self {
        Self::Ready {
            ready: true,
            reason: None,
            is_final: None,
        }
    }

    /// Answer of a Node that is not ready. `is_final` says that waiting is useless.
    #[must_use]
    pub const fn not_ready(reason: String, is_final: bool) -> Self {
        Self::Ready {
            ready: false,
            reason: Some(reason),
            is_final: Some(is_final),
        }
    }

    /// Name of the variant, which is also the `kind` of its JSON form.
    ///
    /// For messages about a frame that must not repeat what the other side put in it.
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Check => "check",
            Self::Ready { .. } => "ready",
            Self::Start { .. } => "start",
            Self::Step { .. } => "step",
            Self::StepDone => "step-done",
            Self::Finished { .. } => "finished",
            Self::Created { .. } => "created",
            Self::Invalid { .. } => "invalid",
            Self::Failed { .. } => "failed",
            Self::Resize { .. } => "resize",
            Self::Cancel => "cancel",
            Self::Drained => "drained",
            Self::File { .. } => "file",
            Self::Sent { .. } => "sent",
            Self::Library { .. } => "library",
            Self::Task { .. } => "task",
        }
    }

    /// Validate invariants of a [`NodeFrame`].
    ///
    /// # Errors
    ///
    /// Returns [`kleya_core::Error::ConfigInvalid`] if any field violates schema bounds.
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Check | Self::Step { .. } | Self::StepDone | Self::Cancel | Self::Drained => {
                Ok(())
            }
            Self::Finished { memory, .. } => {
                memory.as_ref().map_or(Ok(()), MemoryShortage::validate)
            }
            Self::Ready {
                ready,
                reason,
                is_final,
            } => match (ready, reason, is_final) {
                (true, None, None) => Ok(()),
                (false, Some(reason), Some(_)) => validate_reason(reason),
                _ => Err(config_invalid(
                    "ready must have a reason and is_final exactly when it is false",
                )),
            },
            Self::Start { id, request, .. } => {
                if !is_lower_hex_64(id) {
                    return Err(config_invalid("start id must be 64 lowercase hex chars"));
                }
                request.validate()
            }
            Self::Created { reference } => {
                if reference.trim().is_empty() || reference.chars().any(char::is_control) {
                    return Err(config_invalid(
                        "created reference must be nonempty and free of control chars",
                    ));
                }
                Ok(())
            }
            Self::Invalid { reason } | Self::Failed { reason } => validate_reason(reason),
            Self::Resize { size } => size.validate(),
            Self::File { mode, .. } => {
                if *mode > 0o777 {
                    return Err(config_invalid("file mode must be in 0..=0o777"));
                }
                Ok(())
            }
            Self::Sent { sum } => sum.validate(),
            Self::Library { report } => report.validate(),
            Self::Task { task } => task.validate(),
        }
    }

    /// Encode this frame into a JSON byte vector capped at [`FRAME_MAX`].
    ///
    /// # Errors
    ///
    /// Returns [`kleya_core::Error::ConfigInvalid`] if validation fails or the
    /// serialized JSON exceeds [`FRAME_MAX`].
    pub fn to_json_bytes(&self) -> Result<Vec<u8>> {
        self.validate()?;
        let bytes =
            serde_json::to_vec(self).map_err(|_| config_invalid("failed to encode frame"))?;
        if bytes.len() > FRAME_MAX {
            return Err(config_invalid("encoded NodeFrame exceeds FRAME_MAX"));
        }
        Ok(bytes)
    }

    /// Decode and validate a JSON [`NodeFrame`] slice capped at [`FRAME_MAX`].
    ///
    /// # Errors
    ///
    /// Returns [`kleya_core::Error::ConfigInvalid`] if `bytes` exceeds [`FRAME_MAX`],
    /// is invalid JSON, or fails validation.
    pub fn from_json_bytes(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > FRAME_MAX {
            return Err(config_invalid("NodeFrame exceeds FRAME_MAX"));
        }
        let frame: Self =
            serde_json::from_slice(bytes).map_err(|_| config_invalid("invalid NodeFrame JSON"))?;
        frame.validate()?;
        Ok(frame)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_role_roundtrips() {
        for role in [
            StreamRole::Input,
            StreamRole::Output,
            StreamRole::Stderr,
            StreamRole::Machine,
            StreamRole::Job,
            StreamRole::Script,
            StreamRole::Fetch,
            StreamRole::Store,
            StreamRole::Library,
        ] {
            assert_eq!(StreamRole::from_u8(role.as_u8()), Some(role));
        }
        assert_eq!(StreamRole::from_u8(0), None);
        assert_eq!(StreamRole::from_u8(10), None);
    }

    #[test]
    fn node_daemon_config_variants() {
        let cloud: NodeDaemonConfig = NodeDaemonConfig::parse(
            br#"{"readiness":{"kind":"cloud-init"},"state_dir":"/var/lib/kleya"}"#,
        )
        .unwrap();
        assert_eq!(cloud.readiness, NodeReadinessProbe::CloudInit);
        assert!(cloud.kleyad_socket.is_none());

        let cmd: NodeDaemonConfig = NodeDaemonConfig::parse(
            br#"{"readiness":{"kind":"command","argv":["/bin/true"]},"state_dir":"/tmp/s","kleyad_socket":"/run/kleya/kleyad.sock"}"#,
        )
        .unwrap();
        assert_eq!(
            cmd.readiness,
            NodeReadinessProbe::Command {
                argv: RemoteArgv::new(vec!["/bin/true".into()]).unwrap()
            }
        );
        assert_eq!(cmd.kleyad_socket.as_deref(), Some("/run/kleya/kleyad.sock"));

        assert!(
            NodeDaemonConfig::parse(br#"{"readiness":{"kind":"immediate"},"state_dir":""}"#)
                .is_err()
        );
    }

    #[test]
    fn node_frame_json_matches_schema_tags() {
        let digest = "a".repeat(64);
        let frames = vec![
            NodeFrame::Check,
            NodeFrame::ready(),
            NodeFrame::not_ready("cloud-init is between two stages".into(), false),
            NodeFrame::Start {
                id: digest.clone(),
                request: NodeRequest::Run {
                    argv: RemoteArgv::new(vec!["echo".into(), "hi".into()]).unwrap(),
                    pty: Some(TerminalSize { rows: 24, cols: 80 }),
                    term: Some("xterm-256color".into()),
                    zstd: false,
                    memory: Some("8GiB".parse().unwrap()),
                    credentials: None,
                    library_env: false,
                },
                ignore_readiness: false,
            },
            NodeFrame::Start {
                id: digest.clone(),
                request: NodeRequest::Configure {
                    document: Payload::from_bytes(br#"{"version":1}"#).unwrap(),
                },
                ignore_readiness: false,
            },
            NodeFrame::Start {
                id: digest.clone(),
                request: NodeRequest::Store {
                    path: "out.txt".into(),
                    name: "out.txt".into(),
                    mode: 0o644,
                    force: true,
                    zstd: true,
                },
                ignore_readiness: false,
            },
            NodeFrame::Step { step: 1 },
            NodeFrame::StepDone,
            NodeFrame::finished(0),
            NodeFrame::Created {
                reference: "sess:1".into(),
            },
            NodeFrame::Invalid {
                reason: "bad".into(),
            },
            NodeFrame::Failed {
                reason: "boom".into(),
            },
            NodeFrame::Resize {
                size: TerminalSize {
                    rows: 40,
                    cols: 120,
                },
            },
            NodeFrame::Cancel,
            NodeFrame::Drained,
            NodeFrame::File {
                size: 1024,
                mode: 0o600,
                offset: 512,
            },
            NodeFrame::Sent {
                sum: Sum {
                    size: 1024,
                    blake3: digest,
                },
            },
        ];

        for frame in frames {
            let encoded = frame.to_json_bytes().unwrap();
            let json: serde_json::Value = serde_json::from_slice(&encoded).unwrap();
            assert_eq!(json["kind"], frame.kind());
            let decoded = NodeFrame::from_json_bytes(&encoded).unwrap();
            assert_eq!(decoded, frame);
        }

        // Verify exact kebab-case discriminator for StepDone.
        let step_done = String::from_utf8(NodeFrame::StepDone.to_json_bytes().unwrap()).unwrap();
        assert_eq!(step_done, r#"{"kind":"step-done"}"#);
    }

    #[test]
    fn a_memory_limit_is_optional_and_has_a_unit() {
        let digest = "a".repeat(64);
        let payload = format!(r#"{{"size":1,"blake3":"{digest}"}}"#);
        for request in [
            r#""kind":"run","argv":["a"],"zstd":false"#.to_owned(),
            r#""kind":"shell","size":{"rows":1,"cols":1}"#.to_owned(),
            format!(r#""kind":"apply","document":{payload}"#),
        ] {
            let read = |memory: &str| {
                let json = format!("{{{request}{memory}}}");
                serde_json::from_str::<NodeRequest>(&json)
            };
            let without = read("").unwrap();
            assert_eq!(read(r#","memory":null"#).unwrap(), without);
            assert!(!serde_json::to_string(&without).unwrap().contains("memory"));
            let limited = read(r#","memory":"64MiB""#).unwrap();
            assert!(limited != without && limited.validate().is_ok());
            assert_eq!(serde_json::to_value(&limited).unwrap()["memory"], "64MiB");
            for refused in ["63MiB", "8", "8GB"] {
                assert!(read(&format!(r#","memory":"{refused}""#)).is_err());
            }
            assert!(read(r#","memory":67108864"#).is_err());
        }
        // A terminal server can be running already.
        let terminal = r#"{"kind":"terminal","argv":["a"],"memory":"8GiB"}"#;
        assert!(serde_json::from_str::<NodeRequest>(terminal).is_err());
    }

    fn is_valid_reason(reason: &str) -> bool {
        let reason = reason.to_owned();
        let failed = NodeFrame::Failed {
            reason: reason.clone(),
        };
        let valid = failed.validate().is_ok();
        let not_ready = NodeFrame::not_ready(reason.clone(), true);
        assert_eq!(not_ready.validate().is_ok(), valid);
        assert_eq!(NodeFrame::Invalid { reason }.validate().is_ok(), valid);
        valid
    }

    #[test]
    fn a_reason_is_short_and_free_of_control_characters() {
        assert_eq!(REMOTE_REASON_CHARS_MAX, 200);
        for character in ["x", "\u{1f980}"] {
            for (chars, valid) in [
                (0, false),
                (1, true),
                (199, true),
                (200, true),
                (201, false),
            ] {
                let reason = character.repeat(chars);
                assert_eq!(is_valid_reason(&reason), valid, "{chars} of {character}");
            }
        }
        for control in [
            "\0", "\t", "\n", "\r", "\u{1b}", "\u{7f}", "\u{80}", "\u{9f}",
        ] {
            assert!(!is_valid_reason(&format!("a{control}b")), "{control:?}");
        }
        // Not a control character. It is escaped where it is printed.
        assert!(is_valid_reason("a\u{202e}b\u{2028}c"));
    }

    #[test]
    fn only_a_node_that_is_not_ready_gives_a_reason() {
        for (fields, valid) in [
            (r#""ready":true"#, true),
            (r#""ready":false,"reason":"x","is_final":false"#, true),
            (r#""ready":false,"reason":"x","is_final":true"#, true),
            (r#""ready":false"#, false),
            (r#""ready":false,"reason":"x""#, false),
            (r#""ready":false,"is_final":true"#, false),
            (r#""ready":true,"reason":"x""#, false),
            (r#""ready":true,"is_final":false"#, false),
        ] {
            let json = format!(r#"{{"kind":"ready",{fields}}}"#);
            let frame = NodeFrame::from_json_bytes(json.as_bytes());
            assert_eq!(frame.is_ok(), valid, "{json}");
            if let Ok(frame) = frame {
                assert_eq!(frame.to_json_bytes().unwrap(), json.as_bytes());
            }
        }
    }

    #[test]
    fn readiness_is_ignored_only_on_request() {
        let start = |ignore_readiness| NodeFrame::Start {
            id: "a".repeat(64),
            request: NodeRequest::Terminal {
                argv: RemoteArgv::new(vec!["x".into()]).unwrap(),
                credentials: None,
            },
            ignore_readiness,
        };
        for ignored in [false, true] {
            let json = start(ignored).to_json_bytes().unwrap();
            assert_eq!(NodeFrame::from_json_bytes(&json).unwrap(), start(ignored));
            let text = String::from_utf8(json).unwrap();
            assert_eq!(text.contains("ignore_readiness"), ignored, "{text}");
        }
    }

    #[test]
    fn a_session_reference_is_not_blank_and_has_no_control_character() {
        for (reference, valid) in [
            ("sess:1", true),
            (" sess 1 ", true),
            ("", false),
            ("  ", false),
            ("\u{2003}", false),
            ("sess\u{1b}[2J", false),
            ("sess\u{9b}", false),
        ] {
            let reference = reference.to_owned();
            let created = NodeFrame::Created { reference };
            assert_eq!(created.validate().is_ok(), valid, "{created:?}");
        }
    }

    #[test]
    fn node_frame_rejects_invalid_mode_and_size() {
        let bad_mode = NodeFrame::File {
            size: 0,
            mode: 0o1000,
            offset: 0,
        };
        assert!(bad_mode.validate().is_err());

        let bad_size = NodeFrame::Resize {
            size: TerminalSize { rows: 0, cols: 80 },
        };
        assert!(bad_size.validate().is_err());

        let pty_with_zstd = NodeRequest::Run {
            argv: RemoteArgv::new(vec!["sh".into()]).unwrap(),
            pty: Some(TerminalSize { rows: 24, cols: 80 }),
            term: None,
            zstd: true,
            memory: None,
            credentials: None,
            library_env: false,
        };
        assert!(pty_with_zstd.validate().is_err());

        let ctrl_ref = NodeFrame::Created {
            reference: "sess\n1".into(),
        };
        assert!(ctrl_ref.validate().is_err());
    }

    #[test]
    fn library_requests_have_the_form_of_the_schema() {
        let blake3 = kleya_core::Blake3Digest::from_bytes(&[1; 32]);
        for (size, valid) in [
            (0, false),
            (1, true),
            (16_777_216, true),
            (16_777_217, false),
        ] {
            let request = NodeRequest::LibraryAttach {
                bundle: LibraryPayload {
                    size,
                    blake3: blake3.clone(),
                },
                dry_run: false,
                force: true,
            };
            assert_eq!(request.validate().is_ok(), valid, "{size}");
            let json = serde_json::to_value(&request).unwrap();
            assert_eq!(json["kind"], "library-attach");
            assert_eq!(json["bundle"]["size"], size);
        }
        for (json, valid) in [
            (
                r#"{"kind":"library-detach","dry_run":true,"force":false}"#,
                true,
            ),
            (r#"{"kind":"library-detach","dry_run":true}"#, false),
            (r#"{"kind":"library-status"}"#, true),
            (
                r#"{"kind":"library-attach","dry_run":true,"force":false}"#,
                false,
            ),
        ] {
            let request = serde_json::from_str::<NodeRequest>(json);
            assert_eq!(
                request.is_ok_and(|request| request.validate().is_ok()),
                valid
            );
        }
    }

    #[test]
    fn the_largest_report_fits_into_a_frame() {
        use crate::library::{limits, LibraryCause, LibraryItem, LibraryItemState, LibraryOutcome};
        use crate::library::{LibraryServerName, LibraryVariable};
        let item = LibraryItem {
            // Each byte needs two in JSON.
            item: "\"".repeat(limits::LIBRARY_REPORT_ITEM_BYTES_MAX),
            state: LibraryItemState::Conflict,
            cause: Some(LibraryCause::Ambiguous),
        };
        let server = "a".repeat(limits::LIBRARY_SERVER_NAME_BYTES_MAX);
        let mut variable = "KLEYA_MCP_".to_owned();
        while variable.len() < limits::LIBRARY_VARIABLE_BYTES_MAX {
            variable.push('A');
        }
        let mut report = LibraryReport {
            name: Some(kleya_core::LibraryName::new("a".repeat(32)).unwrap()),
            digest: Some(kleya_core::Blake3Digest::from_bytes(&[1; 32])),
            outcome: LibraryOutcome::Unchanged,
            stale: false,
            items: vec![item; limits::LIBRARY_REPORT_ITEMS_MAX],
            items_total: u64::MAX,
            missing_commands: vec![
                LibraryServerName::new(server).unwrap();
                limits::LIBRARY_SERVERS_MAX
            ],
            credentials_needed: vec![
                LibraryVariable::new(variable).unwrap();
                limits::LIBRARY_CREDENTIAL_VALUES_MAX
            ],
            credentials_expire: Some(u64::MAX),
            loose_files: vec![
                "\"".repeat(limits::LIBRARY_REPORT_ITEM_BYTES_MAX);
                limits::LIBRARY_LOOSE_FILES_MAX
            ],
        };
        let frame = NodeFrame::Library {
            report: report.clone(),
        };
        let bytes = frame.to_json_bytes().unwrap();
        assert_eq!(NodeFrame::from_json_bytes(&bytes).unwrap(), frame);
        assert_eq!(frame.kind(), "library");
        report.items[0].item.clear();
        assert!(NodeFrame::Library { report }.to_json_bytes().is_err());
    }
}
