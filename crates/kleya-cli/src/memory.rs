//! What a command on a Node says and returns if its session ran out of memory.

use crate::output;
use kleya_core::{Error, Result};
use node_core::{MemoryShortage, ShortageScope};

/// Status with which programs, and `kleya` itself, report a lost workspace. That needs another
/// answer than a lack of memory.
const STATUS_WORKSPACE_LOST: i32 = 75;
const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;

/// The end of a session on a Node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub struct SessionEnd {
    /// Status of the program.
    pub status: i32,
    /// What the session lost for lack of memory.
    pub memory: Option<MemoryShortage>,
    /// Whether a message on stderr would continue a line of the program, which can have been
    /// ended within one.
    pub within_line: bool,
}

impl SessionEnd {
    /// The end of a session whose output, if any, is a number of whole lines.
    pub const fn new(status: i32, memory: Option<MemoryShortage>) -> Self {
        Self {
            status,
            memory,
            within_line: false,
        }
    }

    /// The exit code of a command that ran one program or job.
    ///
    /// # Errors
    ///
    /// Returns [`Error::MemoryExhausted`] if the program failed and its session had lost a
    /// process for lack of memory. A program that ended with 0 has coped with that.
    pub fn of_command(self) -> Result<i32> {
        let Some(memory) = &self.memory else {
            return Ok(self.status);
        };
        let error = exhausted(memory, self.status);
        self.end_line();
        if [0, STATUS_WORKSPACE_LOST].contains(&self.status) {
            output::hint(error);
            return Ok(self.status);
        }
        Err(error)
    }

    /// The exit code of a shell for people: always its own, which is that of its last command.
    #[must_use]
    pub fn of_shell(self) -> i32 {
        if let Some(memory) = &self.memory {
            self.end_line();
            output::hint(exhausted(memory, self.status));
        }
        self.status
    }

    fn end_line(self) {
        if self.within_line {
            output::hint("");
        }
    }
}

/// The end of a session whose command still waits, for the rest of the output or for `kleyad`.
///
/// If that wait fails or is interrupted, dropping this says what the session has lost. Declared
/// before a raw terminal, it does so on a restored one.
#[derive(Debug, Default)]
pub struct Unsaid(Option<SessionEnd>);

impl Unsaid {
    /// Keep `end` until its command takes over.
    pub fn hold(&mut self, end: SessionEnd) {
        debug_assert!(self.0.is_none(), "a session ends once");
        self.0 = Some(end);
    }

    /// Say nothing, because the command itself will.
    pub fn release(&mut self) {
        self.0 = None;
    }
}

impl Drop for Unsaid {
    fn drop(&mut self) {
        if let Some(end) = self.0.take() {
            let _ = end.of_shell();
        }
    }
}

/// What a session lost whose program ended with `status`.
pub(crate) fn exhausted(memory: &MemoryShortage, status: i32) -> Error {
    let ended = memory.ended;
    let processes = if ended == 1 { "process" } else { "processes" };
    let limit = memory.limit_bytes.map(size);
    let cause = match (memory.scope, limit) {
        (ShortageScope::Session, Some(limit)) => format!("which reached its limit of {limit}"),
        (ShortageScope::Session, None) => "which reached its limit".into(),
        (ShortageScope::Node, Some(limit)) => {
            format!("because all programs on the Node together reached {limit}")
        }
        (ShortageScope::Node, None) => {
            "because all programs on the Node together reached their limit".into()
        }
        (ShortageScope::Machine, _) => "because the machine had no memory left".into(),
    };
    let reason = format!(
        "the kernel ended {ended} {processes} of this session, {cause}. \
         The program ended with status {status}"
    );
    Error::MemoryExhausted { reason }
}

/// `bytes` in GiB, or in MiB below that, rounded to one decimal place.
fn size(bytes: u64) -> String {
    let (unit, name) = if bytes >= GIB {
        (GIB, "GiB")
    } else {
        (MIB, "MiB")
    };
    let tenths = (u128::from(bytes) * 10 + u128::from(unit) / 2) / u128::from(unit);
    match (tenths / 10, tenths % 10) {
        (whole, 0) => format!("{whole} {name}"),
        (whole, tenth) => format!("{whole}.{tenth} {name}"),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::exit_code::code_for;

    fn end(status: i32, ended: u32, scope: ShortageScope, limit_bytes: Option<u64>) -> SessionEnd {
        let memory = Some(MemoryShortage {
            ended,
            scope,
            limit_bytes,
        });
        SessionEnd::new(status, memory)
    }

    #[test]
    fn only_a_command_that_failed_after_a_loss_has_a_code_of_its_own() {
        for (status, code) in [(0, 0), (1, 77), (74, 77), (75, 75), (76, 77), (137, 77)] {
            let lost = end(status, 1, ShortageScope::Session, Some(GIB));
            let of_command = lost.of_command().unwrap_or_else(|e| code_for(&e));
            assert_eq!((of_command, lost.of_shell()), (code, status));
            let whole = SessionEnd::new(status, None);
            assert_eq!(whole.of_command().unwrap(), status);
            assert_eq!(whole.of_shell(), status);
        }
    }

    #[test]
    fn the_reason_names_the_loss_the_limit_and_the_status() {
        let said = |end: SessionEnd| end.of_command().unwrap_err().to_string();
        let session = "memory ran out: the kernel ended 1 process of this session, which reached \
             its limit of 8 GiB. The program ended with status 101";
        let limit = Some(8 * GIB);
        assert_eq!(said(end(101, 1, ShortageScope::Session, limit)), session);
        let node = "memory ran out: the kernel ended 2 processes of this session, because all \
             programs on the Node together reached 26.1 GiB. The program ended with status 137";
        let limit = Some(28_024_635_392);
        assert_eq!(said(end(137, 2, ShortageScope::Node, limit)), node);
        for (scope, cause) in [
            (ShortageScope::Session, "which reached its limit. The"),
            (ShortageScope::Node, "together reached their limit. The"),
            (
                ShortageScope::Machine,
                "the machine had no memory left. The",
            ),
        ] {
            let reason = said(end(1, 1, scope, None));
            assert!(reason.contains(cause), "{reason}");
        }
    }

    #[test]
    fn a_size_has_at_most_one_decimal_place() {
        for (bytes, shown) in [
            (1, "0 MiB"),
            (64 * MIB, "64 MiB"),
            (MIB + MIB / 2, "1.5 MiB"),
            (GIB - MIB, "1023 MiB"),
            (GIB, "1 GiB"),
            (GIB + GIB / 21, "1 GiB"),
            (GIB + GIB / 19, "1.1 GiB"),
            (u64::MAX, "17179869184 GiB"),
        ] {
            assert_eq!(size(bytes), shown);
        }
    }
}
