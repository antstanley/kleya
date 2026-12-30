//! Whether an approval in advance allows one delivery without a question, or why not.

use super::{now_unix, plan::HOUR_SECONDS, Result};
use crate::{
    caller::Kleya,
    creds::{utc_minutes, SecretApproval, SecretInfo, SecretStore, Standing},
};
use kleya_core::{limits::SECRET_COPY_HOURS, remote::Enrollment, Error};
use std::fmt;

/// What is to happen with a secret, as far as an approval depends on it.
#[derive(Debug, Clone, Copy)]
pub(super) struct Use {
    /// How this machine came to trust the Node. `None` if the receiver is this machine itself.
    pub enrollment: Option<Enrollment>,
    /// Whether MCP servers of a Library get it.
    pub for_servers: bool,
    /// Life of the copy in a daemon. `None` for the programs of one command.
    pub copy_hours: Option<u64>,
    /// Unix time at which that copy ends, once it is settled.
    pub copy_until: Option<u64>,
}

/// Why a person has to be asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Reason {
    Servers,
    ThisMachine,
    EnrolledByHand,
    LongCopy,
    NoApproval,
    /// With what is wrong with the file of the approval.
    NotUsed(String),
    OtherValue,
    NotYet,
    /// The clock was set back after the end of the copy was settled.
    SetBack,
    Ended(u64),
}

/// No approval covers a delivery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct NotCovered {
    pub reason: Reason,
    /// Whether the operator has approved the secret at all, and so can wonder about a question.
    pub was_approved: bool,
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Servers => {
                f.write_str("an approval covers programs, and not the MCP servers of a Library")
            }
            Self::ThisMachine => f.write_str("an approval covers Nodes, and not this machine"),
            Self::EnrolledByHand => f.write_str(
                "the Node was enrolled by hand, and an approval covers only those that this \
                 machine has launched",
            ),
            Self::LongCopy => write!(
                f,
                "an approval covers a copy for at most {SECRET_COPY_HOURS} hours, and --ttl-hours \
                 is longer"
            ),
            Self::NoApproval => f.write_str("there is no approval for it"),
            Self::NotUsed(why) => write!(f, "its approval counts as none: {why}"),
            Self::OtherValue => {
                f.write_str("it has been stored again or removed since it was approved")
            }
            Self::NotYet => f.write_str(
                "the clock of this machine shows a time before that at which it was approved",
            ),
            Self::SetBack => write!(
                f,
                "the clock of this machine was set back while this command ran, and the copy would \
                 last longer than the {SECRET_COPY_HOURS} hours that an approval covers"
            ),
            Self::Ended(at) => write!(f, "its approval ended at {}", utc_minutes(*at)),
        }
    }
}

impl NotCovered {
    /// What the operator can do about it.
    pub(super) fn way_out(&self, info: &SecretInfo) -> String {
        let one = match self.reason {
            Reason::Servers | Reason::ThisMachine | Reason::EnrolledByHand => {
                return "The operator can repeat the command at a terminal".to_owned();
            }
            Reason::LongCopy => {
                return "Leave out --ttl-hours, or the operator can repeat the command at a \
                        terminal"
                    .to_owned();
            }
            Reason::SetBack => return "Repeat the command".to_owned(),
            Reason::NoApproval => "one",
            Reason::NotUsed(_) | Reason::OtherValue | Reason::NotYet | Reason::Ended(_) => {
                "a new one"
            }
        };
        format!(
            "The operator can give {one} at a terminal: {Kleya} creds approve {}",
            info.name
        )
    }
}

/// What the store says about one secret now.
struct Found {
    /// The secret that is stored now, if any.
    current: Option<SecretInfo>,
    approval: std::result::Result<Option<SecretApproval>, String>,
}

/// Until when an approval covers sending each of `infos` for `what`, or why none does.
///
/// Comes before the question, and again before anything is sent. Nothing but the source `stored`
/// has a [`SecretInfo`], so what a plugin or a binding supplies is never covered.
pub(super) fn check(
    store: &SecretStore,
    infos: &[SecretInfo],
    what: Use,
) -> Result<Vec<std::result::Result<u64, NotCovered>>> {
    let found: Vec<Found> = infos.iter().map(|info| look_up(store, info)).collect();
    // After the files, so that one of them is not from a time that this command has not seen yet.
    let now = now_unix()?;
    let decided = infos
        .iter()
        .zip(&found)
        .map(|(info, found)| decide(info, found, what, now));
    Ok(decided.collect())
}

fn look_up(store: &SecretStore, info: &SecretInfo) -> Found {
    let approval = store.approval(&info.name).map_err(|error| match error {
        Error::ConfigInvalid { reason } => reason,
        other => other.to_string(),
    });
    Found {
        // A file of a secret that cannot be used any more is not the one that was approved.
        current: store.info(&info.name).ok().flatten(),
        approval,
    }
}

fn decide(
    info: &SecretInfo,
    found: &Found,
    what: Use,
    now: u64,
) -> std::result::Result<u64, NotCovered> {
    let refuse = |reason| {
        Err(NotCovered {
            reason,
            was_approved: !matches!(found.approval, Ok(None)),
        })
    };
    // First what no approval could change.
    if what.for_servers {
        return refuse(Reason::Servers);
    }
    match what.enrollment {
        None => return refuse(Reason::ThisMachine),
        Some(Enrollment::Fingerprint) => return refuse(Reason::EnrolledByHand),
        Some(Enrollment::Secret) => {}
    }
    if what
        .copy_hours
        .is_some_and(|hours| hours > SECRET_COPY_HOURS)
    {
        return refuse(Reason::LongCopy);
    }
    let approval = match &found.approval {
        Ok(Some(approval)) => approval,
        Ok(None) => return refuse(Reason::NoApproval),
        Err(why) => return refuse(Reason::NotUsed(why.clone())),
    };
    // The value that is about to be sent has to be the one that is stored now.
    let current = found.current.as_ref().map(|it| &it.fingerprint);
    if current != Some(&info.fingerprint) {
        return refuse(Reason::OtherValue);
    }
    let copy_max = now.saturating_add(SECRET_COPY_HOURS * HOUR_SECONDS);
    match approval.standing(current, now) {
        Standing::InForce if what.copy_until.is_some_and(|until| until > copy_max) => {
            refuse(Reason::SetBack)
        }
        Standing::InForce => Ok(approval.expires),
        Standing::OtherValue => refuse(Reason::OtherValue),
        Standing::NotYet => refuse(Reason::NotYet),
        Standing::Ended => refuse(Reason::Ended(approval.expires)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::creds::{store_tests, SecretFingerprint};

    const GIVEN: u64 = 1_000_000;
    const HOUR: u64 = 3_600;
    const ENDS: u64 = GIVEN + 12 * HOUR;
    const TO_LAUNCHED: Use = Use {
        enrollment: Some(Enrollment::Secret),
        for_servers: false,
        copy_hours: None,
        copy_until: None,
    };

    fn info(digit: &str) -> SecretInfo {
        SecretInfo {
            name: store_tests::name("npm"),
            variable: store_tests::variable("NPM_TOKEN"),
            fingerprint: SecretFingerprint::try_from(digit.repeat(16)).unwrap(),
        }
    }

    /// The secret `a`, stored and approved.
    fn approved() -> Found {
        let approval = serde_json::json!({
            "version": "1", "fingerprint": "a".repeat(16), "given": GIVEN, "expires": ENDS,
        });
        Found {
            current: Some(info("a")),
            approval: Ok(Some(serde_json::from_value(approval).unwrap())),
        }
    }

    fn why(info: &SecretInfo, found: &Found, what: Use, now: u64) -> Reason {
        decide(info, found, what, now).unwrap_err().reason
    }

    #[test]
    fn an_approval_counts_from_its_first_second_to_the_one_before_its_end() {
        for (now, expected) in [
            (0, Err(Reason::NotYet)),
            (GIVEN - 1, Err(Reason::NotYet)),
            (GIVEN, Ok(ENDS)),
            (GIVEN + 1, Ok(ENDS)),
            (ENDS - 1, Ok(ENDS)),
            (ENDS, Err(Reason::Ended(ENDS))),
            (ENDS + 1, Err(Reason::Ended(ENDS))),
            // A machine that has slept for long.
            (u64::MAX, Err(Reason::Ended(ENDS))),
        ] {
            let decided = decide(&info("a"), &approved(), TO_LAUNCHED, now);
            assert_eq!(decided.map_err(|it| it.reason), expected, "{now}");
        }
    }

    #[test]
    fn only_the_value_that_is_approved_stored_and_about_to_be_sent_is_covered() {
        // Another one is to be sent than the one that is approved and stored.
        let of = |info: &SecretInfo, found: &Found| why(info, found, TO_LAUNCHED, GIVEN);
        assert_eq!(of(&info("b"), &approved()), Reason::OtherValue);
        // Stored again after this command has read the value.
        for current in [Some(info("b")), None] {
            let found = Found {
                current,
                ..approved()
            };
            assert_eq!(of(&info("a"), &found), Reason::OtherValue);
            assert_eq!(of(&info("b"), &found), Reason::OtherValue);
        }
    }

    #[test]
    fn what_no_approval_covers_is_said_before_all_else() {
        let none = || Found {
            approval: Ok(None),
            ..approved()
        };
        let of = |enrollment, copy_hours| Use {
            enrollment,
            copy_hours,
            ..TO_LAUNCHED
        };
        let to_servers = Use {
            for_servers: true,
            ..TO_LAUNCHED
        };
        let by_hand = of(Some(Enrollment::Fingerprint), None);
        for (what, reason) in [
            (to_servers, Reason::Servers),
            (of(None, None), Reason::ThisMachine),
            (by_hand, Reason::EnrolledByHand),
            (of(Some(Enrollment::Secret), Some(25)), Reason::LongCopy),
        ] {
            for (found, was_approved) in [(approved(), true), (none(), false)] {
                let refused = decide(&info("a"), &found, what, GIVEN).unwrap_err();
                assert_eq!(refused.reason, reason);
                assert_eq!(refused.was_approved, was_approved);
                assert!(!refused.way_out(&info("a")).contains("approve"));
            }
        }
        assert_eq!(
            why(&info("a"), &none(), TO_LAUNCHED, GIVEN),
            Reason::NoApproval
        );
        let covered = Use {
            copy_hours: Some(SECRET_COPY_HOURS),
            ..TO_LAUNCHED
        };
        assert_eq!(decide(&info("a"), &approved(), covered, GIVEN), Ok(ENDS));
    }

    #[test]
    fn a_clock_that_is_set_back_does_not_make_a_copy_last_longer() {
        const COPY: u64 = SECRET_COPY_HOURS * HOUR;
        for (copy_until, expected) in [
            (GIVEN + HOUR + COPY - 1, Ok(ENDS)),
            (GIVEN + HOUR + COPY, Ok(ENDS)),
            (GIVEN + HOUR + COPY + 1, Err(Reason::SetBack)),
        ] {
            let what = Use {
                copy_hours: Some(SECRET_COPY_HOURS),
                copy_until: Some(copy_until),
                ..TO_LAUNCHED
            };
            let decided = decide(&info("a"), &approved(), what, GIVEN + HOUR);
            assert_eq!(decided.map_err(|it| it.reason), expected, "{copy_until}");
        }
    }

    #[test]
    fn a_file_that_is_not_used_counts_as_none_and_is_named() {
        let found = Found {
            approval: Err("'/x/npm.json' is not used".into()),
            ..approved()
        };
        let refused = decide(&info("a"), &found, TO_LAUNCHED, GIVEN).unwrap_err();
        let text = refused.reason.to_string();
        assert_eq!(
            text,
            "its approval counts as none: '/x/npm.json' is not used"
        );
        let way_out = refused.way_out(&info("a"));
        assert!(way_out.ends_with("a new one at a terminal: kleya creds approve npm"));
    }
}
