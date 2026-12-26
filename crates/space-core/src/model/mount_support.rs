//! Whether a host can mount a Space, as `enroll-info` says it.

use crate::{
    error::{Result, SpaceError},
    limits::MOUNT_REASON_CHARS_MAX,
};
use serde::{Deserialize, Serialize};

/// Whether the host of a daemon can mount a Space.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "kebab-case", deny_unknown_fields)]
pub enum MountSupport {
    /// It can.
    Yes,
    /// Neither the daemon nor a program that it starts will ever be able to.
    Impossible {
        /// What shows that.
        reason: String,
    },
    /// It could not be found out. The daemon tries again when it is asked again.
    Failed {
        /// What went wrong.
        reason: String,
    },
}

impl MountSupport {
    /// [`Self::Impossible`], with as much of `reason` as an answer has room for.
    #[must_use]
    pub fn impossible(reason: &str) -> Self {
        Self::Impossible {
            reason: short(reason),
        }
    }

    /// [`Self::Failed`], with as much of `reason` as an answer has room for.
    #[must_use]
    pub fn failed(reason: &str) -> Self {
        Self::Failed {
            reason: short(reason),
        }
    }

    /// Check what another program has sent.
    pub fn validate(&self) -> Result<()> {
        let (Self::Impossible { reason } | Self::Failed { reason }) = self else {
            return Ok(());
        };
        let chars = reason.chars().count();
        if (1..=MOUNT_REASON_CHARS_MAX).contains(&chars) {
            return Ok(());
        }
        Err(SpaceError::Validation {
            reason: format!(
                "the reason in mount_support must have 1 to {MOUNT_REASON_CHARS_MAX} characters"
            ),
        })
    }
}

fn short(reason: &str) -> String {
    let reason = if reason.is_empty() {
        "no reason was given"
    } else {
        reason
    };
    let short: String = reason.chars().take(MOUNT_REASON_CHARS_MAX).collect();
    assert!(!short.is_empty() && short.chars().count() <= MOUNT_REASON_CHARS_MAX);
    short
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reason_is_cut_and_a_longer_one_is_refused() {
        for (chars, kept) in [
            (MOUNT_REASON_CHARS_MAX - 1, MOUNT_REASON_CHARS_MAX - 1),
            (MOUNT_REASON_CHARS_MAX, MOUNT_REASON_CHARS_MAX),
            (MOUNT_REASON_CHARS_MAX + 1, MOUNT_REASON_CHARS_MAX),
        ] {
            let reason = "é".repeat(chars);
            for cut in [
                MountSupport::impossible(&reason),
                MountSupport::failed(&reason),
            ] {
                cut.validate().unwrap();
                let (MountSupport::Impossible { reason } | MountSupport::Failed { reason }) = cut
                else {
                    panic!("expected a reason");
                };
                assert_eq!(reason.chars().count(), kept);
            }
            let sent = MountSupport::Failed { reason };
            assert_eq!(sent.validate().is_ok(), chars <= MOUNT_REASON_CHARS_MAX);
        }
        let empty = MountSupport::Impossible {
            reason: String::new(),
        };
        assert!(empty.validate().is_err());
        MountSupport::failed("").validate().unwrap();
        MountSupport::Yes.validate().unwrap();
    }

    #[test]
    fn the_form_on_the_wire_is_the_one_of_the_schema() {
        for (support, json) in [
            (MountSupport::Yes, r#"{"result":"yes"}"#),
            (
                MountSupport::impossible("no"),
                r#"{"result":"impossible","reason":"no"}"#,
            ),
            (
                MountSupport::failed("late"),
                r#"{"result":"failed","reason":"late"}"#,
            ),
        ] {
            assert_eq!(serde_json::to_string(&support).unwrap(), json);
            assert_eq!(serde_json::from_str::<MountSupport>(json).unwrap(), support);
        }
        for refused in [
            r#"{"result":"impossible"}"#,
            r#"{"result":"failed"}"#,
            r#"{"result":"maybe","reason":"no"}"#,
            r#"{"result":"failed","reason":"no","more":1}"#,
            r#"{"reason":"no"}"#,
        ] {
            assert!(
                serde_json::from_str::<MountSupport>(refused).is_err(),
                "{refused}"
            );
        }
    }
}
