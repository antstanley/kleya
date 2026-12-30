//! Whether an approval in advance allows one delivery without a question, or why not.

use super::{now_unix, plan::HOUR_SECONDS, servers::ToServers, Result};
use crate::{
    caller::Kleya,
    creds::{utc_minutes, SecretApproval, SecretInfo, SecretStore, ServerDigests, Standing},
    launch_rest::operand,
};
use kleya_core::{limits::SECRET_COPY_HOURS, remote::Enrollment, Error};
use node_core::library::LibraryServerName;
use std::fmt;

/// What is to happen with a secret, as far as an approval depends on it.
#[derive(Debug, Clone, Copy)]
pub(super) struct Use<'a> {
    /// How this machine came to trust the Node. `None` if the receiver is this machine itself.
    pub enrollment: Option<Enrollment>,
    /// The MCP servers that get it. `None` for programs.
    pub servers: Option<ToServers<'a>>,
    /// Life of the copy in a daemon. `None` for the programs of one command.
    pub copy_hours: Option<u64>,
    /// Unix time at which that copy ends, once it is settled.
    pub copy_until: Option<u64>,
}

/// Why a person has to be asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Reason {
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
    /// The approval is for programs, and servers would get the secret.
    OnlyPrograms,
    /// The approval is for servers, and programs would get the secret.
    OnlyServers,
    /// The approval is for servers, and not for all of these as they are now.
    OtherServers {
        changed: Vec<LibraryServerName>,
        added: Vec<LibraryServerName>,
    },
    /// The servers on the Node can be others than those of the approval.
    ChangedOnNode,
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
            Self::OnlyPrograms => f.write_str(
                "its approval is for programs, and not for the MCP servers of a Library",
            ),
            Self::OnlyServers => f.write_str(
                "its approval is for the MCP servers of a Library, and not for programs",
            ),
            Self::OtherServers { changed, added } => {
                let changed = changed
                    .iter()
                    .map(|name| format!("the server '{name}' has changed since it was approved"));
                let added = added
                    .iter()
                    .map(|name| format!("the server '{name}' is not in its approval"));
                f.write_str(&changed.chain(added).collect::<Vec<_>>().join(", and "))
            }
            Self::ChangedOnNode => f.write_str(
                "somebody has changed files of the Library on the Node, and an approval covers \
                 only servers as they are in the Library",
            ),
        }
    }
}

impl NotCovered {
    /// What the operator can do about it, for the servers of `library` if there is one.
    pub(super) fn way_out(&self, info: &SecretInfo, library: Option<&str>) -> String {
        let one = match self.reason {
            Reason::ThisMachine | Reason::EnrolledByHand | Reason::ChangedOnNode => {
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
            Reason::OnlyPrograms | Reason::OnlyServers | Reason::OtherServers { .. } => {
                "a new one, which replaces it,"
            }
        };
        let library = library.map(|it| format!(" --library {}", operand(it)));
        format!(
            "The operator can give {one} at a terminal: {Kleya} creds approve {}{}",
            info.name,
            library.unwrap_or_default()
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
    what: Use<'_>,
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
    what: Use<'_>,
    now: u64,
) -> std::result::Result<u64, NotCovered> {
    let refuse = |reason| {
        Err(NotCovered {
            reason,
            was_approved: !matches!(found.approval, Ok(None)),
        })
    };
    // First what no approval could change.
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
        Standing::InForce => {}
        Standing::OtherValue => return refuse(Reason::OtherValue),
        Standing::NotYet => return refuse(Reason::NotYet),
        Standing::Ended => return refuse(Reason::Ended(approval.expires)),
    }
    let wanted = what.servers.map(|it| it.of(&info.name));
    if let Some(reason) = for_others(approval.servers(), wanted.as_ref()) {
        return refuse(reason);
    }
    if what.servers.is_some_and(|it| it.changed_on_node) {
        return refuse(Reason::ChangedOnNode);
    }
    if what.copy_until.is_some_and(|until| until > copy_max) {
        return refuse(Reason::SetBack);
    }
    Ok(approval.expires)
}

/// Why an approval for the servers `approved` is not for `wanted`. `None` if it covers each of
/// them, or if both are `None`, which means programs.
fn for_others(approved: Option<&ServerDigests>, wanted: Option<&ServerDigests>) -> Option<Reason> {
    let (approved, wanted) = match (approved, wanted) {
        (None, None) => return None,
        (None, Some(_)) => return Some(Reason::OnlyPrograms),
        (Some(_), None) => return Some(Reason::OnlyServers),
        (Some(approved), Some(wanted)) => (approved, wanted),
    };
    assert!(!wanted.is_empty(), "every secret is there for a server");
    let (mut changed, mut added) = (Vec::new(), Vec::new());
    for (name, digest) in wanted {
        match approved.get(name) {
            Some(same) if same == digest => {}
            Some(_) => changed.push(name.clone()),
            None => added.push(name.clone()),
        }
    }
    let is_covered = changed.is_empty() && added.is_empty();
    (!is_covered).then_some(Reason::OtherServers { changed, added })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        creds::{store_tests, SecretFingerprint},
        session::{needs_of, servers::tests::library},
    };
    use kleya_core::Blake3Digest;

    const GIVEN: u64 = 1_000_000;
    const HOUR: u64 = 3_600;
    const ENDS: u64 = GIVEN + 12 * HOUR;
    const TO_LAUNCHED: Use<'_> = Use {
        enrollment: Some(Enrollment::Secret),
        servers: None,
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

    fn why(info: &SecretInfo, found: &Found, what: Use<'_>, now: u64) -> Reason {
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
        let by_hand = of(Some(Enrollment::Fingerprint), None);
        for (what, reason) in [
            (of(None, None), Reason::ThisMachine),
            (by_hand, Reason::EnrolledByHand),
            (of(Some(Enrollment::Secret), Some(25)), Reason::LongCopy),
        ] {
            for (found, was_approved) in [(approved(), true), (none(), false)] {
                let refused = decide(&info("a"), &found, what, GIVEN).unwrap_err();
                assert_eq!(refused.reason, reason);
                assert_eq!(refused.was_approved, was_approved);
                assert!(!refused
                    .way_out(&info("a"), Some("team"))
                    .contains("approve"));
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
        let way_out = refused.way_out(&info("a"), None);
        assert!(way_out.ends_with("a new one at a terminal: kleya creds approve npm"));
        let way_out = refused.way_out(&info("a"), Some("-my team/x"));
        let command = "kleya creds approve npm --library './-my team/x'";
        assert!(way_out.ends_with(command), "{way_out}");
    }

    /// Servers with these definitions, all of which get `npm`.
    fn servers(definitions: &[(&str, char)]) -> ServerDigests {
        let of = |(name, digit): &(&str, char)| {
            let digest = Blake3Digest::new(digit.to_string().repeat(64)).unwrap();
            (LibraryServerName::new(*name).unwrap(), digest)
        };
        definitions.iter().map(of).collect()
    }

    #[test]
    fn an_approval_for_servers_covers_these_as_they_were_and_nothing_else() {
        let names = |names: &[&str]| -> Vec<_> {
            let names = names.iter();
            names
                .map(|it| LibraryServerName::new(*it).unwrap())
                .collect()
        };
        let others = |changed: &[&str], added: &[&str]| {
            Some(Reason::OtherServers {
                changed: names(changed),
                added: names(added),
            })
        };
        let approved = servers(&[("docs", '1'), ("search", '2')]);
        for (wanted, expected) in [
            (&[("docs", '1'), ("search", '2')][..], None),
            // Fewer servers do not matter.
            (&[("docs", '1')], None),
            (&[("search", '2')], None),
            (&[("docs", '2')], others(&["docs"], &[])),
            (&[("docs", '1'), ("web", '1')], others(&[], &["web"])),
            (&[("web", '1')], others(&[], &["web"])),
            (
                &[("docs", '3'), ("search", '1'), ("web", '1')],
                others(&["docs", "search"], &["web"]),
            ),
        ] {
            let wanted = servers(wanted);
            assert_eq!(for_others(Some(&approved), Some(&wanted)), expected);
        }
        let reason = others(&["docs"], &["web"]).unwrap().to_string();
        assert_eq!(
            reason,
            "the server 'docs' has changed since it was approved, and the server 'web' is not in \
             its approval"
        );
        assert_eq!(for_others(None, None), None);
        let only = for_others(Some(&approved), None);
        assert_eq!(only, Some(Reason::OnlyServers));
        assert_eq!(
            for_others(None, Some(&approved)),
            Some(Reason::OnlyPrograms)
        );
    }

    #[test]
    fn servers_change_nothing_about_the_other_rules() {
        const COPY: u64 = SECRET_COPY_HOURS * HOUR;
        let mcp = serde_json::json!({"docs": {
            "url": "https://mcp.example.com", "bearer": {"credential": "npm"},
        }});
        let library = library(&mcp);
        let needs = needs_of(&library).unwrap();
        let to = ToServers {
            library: "team",
            needs: &needs,
            changed_on_node: false,
        };
        let what = Use {
            servers: Some(to),
            copy_hours: Some(SECRET_COPY_HOURS),
            copy_until: Some(GIVEN + COPY),
            ..TO_LAUNCHED
        };
        let mut found = approved();
        assert_eq!(why(&info("a"), &found, what, GIVEN), Reason::OnlyPrograms);
        found.approval = Ok(Some(
            serde_json::from_value(serde_json::json!({
                "version": "1", "fingerprint": "a".repeat(16), "given": GIVEN, "expires": ENDS,
                "servers": to.of(&store_tests::name("npm")),
            }))
            .unwrap(),
        ));
        assert_eq!(decide(&info("a"), &found, what, GIVEN), Ok(ENDS));
        let of = |what, now| why(&info("a"), &found, what, now);
        assert_eq!(of(TO_LAUNCHED, GIVEN), Reason::OnlyServers);
        assert_eq!(why(&info("b"), &found, what, GIVEN), Reason::OtherValue);
        assert_eq!(of(what, GIVEN - 1), Reason::NotYet);
        assert_eq!(of(what, ENDS), Reason::Ended(ENDS));
        let with = |enrollment, copy_hours, copy_until| Use {
            enrollment,
            copy_hours: Some(copy_hours),
            copy_until: Some(copy_until),
            ..what
        };
        let launched = Some(Enrollment::Secret);
        let by_hand = with(Some(Enrollment::Fingerprint), 24, GIVEN);
        assert_eq!(of(by_hand, GIVEN), Reason::EnrolledByHand);
        assert_eq!(of(with(launched, 25, GIVEN), GIVEN), Reason::LongCopy);
        let late = with(launched, 24, GIVEN + COPY + 1);
        assert_eq!(of(late, GIVEN), Reason::SetBack);
        let changed = Use {
            servers: Some(ToServers {
                changed_on_node: true,
                ..to
            }),
            ..what
        };
        let refused = decide(&info("a"), &found, changed, GIVEN).unwrap_err();
        assert_eq!(refused.reason, Reason::ChangedOnNode);
        assert!(refused.was_approved);
        // Another approval would not help.
        let way_out = refused.way_out(&info("a"), Some("team"));
        assert!(!way_out.contains("approve"), "{way_out}");
    }
}
