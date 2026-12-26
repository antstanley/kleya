//! What a Node says about a session that lost processes for lack of memory.

use crate::config_invalid;
use kleya_core::Result;
use serde::{Deserialize, Serialize};

/// Whose memory was used up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ShortageScope {
    /// That of the session.
    Session,
    /// That of all programs which `kleya-noded` starts.
    Node,
    /// That of the whole machine.
    Machine,
}

/// Processes of a session that the kernel ended for lack of memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryShortage {
    /// How many, at least one.
    pub ended: u32,
    /// Whose memory was used up.
    pub scope: ShortageScope,
    /// The limit that was reached. Absent for [`ShortageScope::Machine`], or if it is not known or
    /// a program set it for a group of its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_bytes: Option<u64>,
}

impl MemoryShortage {
    /// Validate that this describes a loss.
    ///
    /// # Errors
    ///
    /// Returns [`kleya_core::Error::ConfigInvalid`] if no process was ended, or if the limit is
    /// zero or that of a machine.
    pub fn validate(&self) -> Result<()> {
        if self.ended == 0 {
            return Err(config_invalid("a memory shortage has ended no process"));
        }
        if self.limit_bytes == Some(0) {
            return Err(config_invalid("a memory limit must not be zero"));
        }
        if self.scope == ShortageScope::Machine && self.limit_bytes.is_some() {
            return Err(config_invalid("the memory of a machine is not a limit"));
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use crate::{MemoryShortage, NodeFrame, ShortageScope};

    #[test]
    fn a_frame_without_a_shortage_does_not_mention_one() {
        let frame = NodeFrame::finished(3);
        let json = String::from_utf8(frame.to_json_bytes().unwrap()).unwrap();
        assert_eq!(json, r#"{"kind":"finished","status":3}"#);
        assert_eq!(NodeFrame::from_json_bytes(json.as_bytes()).unwrap(), frame);
    }

    #[test]
    fn a_shortage_is_part_of_the_last_frame() {
        let shortage = |ended, scope, limit_bytes| MemoryShortage {
            ended,
            scope,
            limit_bytes,
        };
        for (memory, json) in [
            (
                shortage(1, ShortageScope::Session, Some(1)),
                r#"{"ended":1,"scope":"session","limit_bytes":1}"#,
            ),
            (
                shortage(u32::MAX, ShortageScope::Node, None),
                r#"{"ended":4294967295,"scope":"node"}"#,
            ),
            (
                shortage(2, ShortageScope::Machine, None),
                r#"{"ended":2,"scope":"machine"}"#,
            ),
        ] {
            let (status, memory) = (137, Some(memory));
            let frame = NodeFrame::Finished { status, memory };
            let json = format!(r#"{{"kind":"finished","status":137,"memory":{json}}}"#);
            assert_eq!(frame.to_json_bytes().unwrap(), json.as_bytes());
            assert_eq!(NodeFrame::from_json_bytes(json.as_bytes()).unwrap(), frame);
        }
    }

    #[test]
    fn a_shortage_that_describes_no_loss_is_refused() {
        for memory in [
            r#"{"ended":0,"scope":"session"}"#,
            r#"{"ended":-1,"scope":"session"}"#,
            r#"{"ended":4294967296,"scope":"session"}"#,
            r#"{"ended":1,"scope":"cluster"}"#,
            r#"{"ended":1}"#,
            r#"{"scope":"node"}"#,
            r#"{"ended":1,"scope":"node","limit_bytes":0}"#,
            r#"{"ended":1,"scope":"machine","limit_bytes":1}"#,
            r#"{"ended":1,"scope":"node","more":1}"#,
        ] {
            let json = format!(r#"{{"kind":"finished","status":1,"memory":{memory}}}"#);
            let read = NodeFrame::from_json_bytes(json.as_bytes());
            assert!(read.is_err(), "{memory}");
        }
    }
}
