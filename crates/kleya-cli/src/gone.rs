//! The record of a machine that its provider does not know any more.
//!
//! It holds the key without which this host cannot reach the Node again, and is often the only
//! trace of a machine that costs money. So `kleya terminate` removes it only if the provider was
//! asked about the right place, and long enough after the record was written.
//! `06-launch-and-connect.md` says why under "A machine that is gone".

use crate::{
    bindings::{is_manual, is_settled, BindingStore},
    caller::Kleya,
    creds::{warn_of_deliveries, Parting},
    dispatch::{confirm_or_cancel, drop_typed_ahead},
    node_revoke::same_machine,
    output,
    plugin::Absence,
};
use kleya_core::{limits::NODE_RECORD_SETTLE_SECONDS, util::shell_word, Error, Result};
use kleya_ipc::HostBinding;
use std::time::SystemTime;
use tokio_util::sync::CancellationToken;

const SETTLE_MINUTES: u64 = NODE_RECORD_SETTLE_SECONDS / 60;
const _: () = assert!(SETTLE_MINUTES * 60 == NODE_RECORD_SETTLE_SECONDS);

/// Why a Node can still be there although the provider does not know it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Doubt {
    /// No provider has ever known it.
    EnrolledByHand,
    /// The provider does not say where it looked.
    NoPlace,
    /// It looked in this account and region, and the Node is in another.
    OtherPlace(String),
    /// The provider may not show the Node yet.
    TooNew,
}

/// A record whose Node the provider does not know.
pub(crate) struct Missing<'a> {
    pub(crate) store: &'a BindingStore,
    pub(crate) record: &'a HostBinding,
    /// The name of the Node on this host, if it has one.
    pub(crate) name: Option<&'a str>,
    pub(crate) absence: Absence,
    /// When the provider was asked. Its answer says nothing about what was written later.
    pub(crate) asked_at: SystemTime,
}

impl Missing<'_> {
    /// Remove the record if the machine is certainly gone and the operator agrees, or has agreed
    /// before with `yes`. Otherwise it stays as it is.
    pub(crate) async fn settle(self, yes: bool, cancel: &CancellationToken) -> Result<i32> {
        let Self { store, record, .. } = self;
        let id = &record.host_id;
        let label = self.name.unwrap_or(id);
        let Some(written) = store.written_at(id)? else {
            return Err(self.changed(label));
        };
        if let Some(doubt) = doubt(record, written, &self.absence, self.asked_at) {
            output::hint(reason(&doubt, label, record));
            return Err(self.absence.into_error());
        }
        if !yes {
            let question = format!(
                "{id} does not exist any more in {}. Remove the record of '{label}' from this \
                 host?",
                record.scope
            );
            drop_typed_ahead()?;
            if !confirm_or_cancel(question, cancel).await? {
                return Err(Error::UserAborted);
            }
        }
        // Before the record goes, which knows the other names of the machine.
        let host_ids = same_machine(record);
        if !store.remove_settled(record, self.asked_at)? {
            return Err(self.changed(label));
        }
        let name = self.name.unwrap_or("-");
        let shown = output::line(format_args!("gone: id={id} name={name}"));
        warn_of_deliveries(id, &host_ids, Parting::Terminated);
        shown.map(|()| 0)
    }

    fn changed(self, label: &str) -> Error {
        output::hint(format_args!(
            "another command has changed or removed the record of '{label}' meanwhile: repeat the \
             command"
        ));
        self.absence.into_error()
    }
}

/// What speaks against the end of the machine of `record`, which was written at `written`.
fn doubt(
    record: &HostBinding,
    written: SystemTime,
    absence: &Absence,
    asked_at: SystemTime,
) -> Option<Doubt> {
    if is_manual(&record.provider) {
        return Some(Doubt::EnrolledByHand);
    }
    let Some(asked) = &absence.scope else {
        return Some(Doubt::NoPlace);
    };
    if *asked != record.scope {
        return Some(Doubt::OtherPlace(asked.clone()));
    }
    (!is_settled(written, asked_at)).then_some(Doubt::TooNew)
}

fn reason(doubt: &Doubt, label: &str, record: &HostBinding) -> String {
    match doubt {
        Doubt::EnrolledByHand => enrolled_by_hand(label),
        Doubt::NoPlace => format!(
            "the provider did not say in which account it looked, so the record of '{label}' \
             stays. If its plugin is older than this kleya, run: {Kleya} node provider update {}",
            record.provider
        ),
        Doubt::OtherPlace(asked) => format!(
            "the record of '{label}' is for {}, and the provider looked in {asked}: repeat the \
             command with the --region and --profile of the launch",
            record.scope
        ),
        Doubt::TooNew => format!(
            "the record of '{label}' was written less than {SETTLE_MINUTES} min ago, and a \
             provider can take minutes to show a new Node: repeat the command later"
        ),
    }
}

/// What to do about a Node that was enrolled by hand and that the provider does not know.
pub(crate) fn enrolled_by_hand(label: &str) -> String {
    format!(
        "'{label}' was enrolled by hand, so no provider can end it or say that it is gone. \
         '{Kleya} node revoke {}' ends the trust of this host in it, which cannot be undone",
        shell_word(label)
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn record(provider: &str, scope: &str) -> HostBinding {
        serde_json::from_value(serde_json::json!({
            "node_kind": "aws-ec2", "provider": provider, "scope": scope, "host_id": "i-1",
            "nonce": "1".repeat(64), "controller": "a".repeat(64), "enrollment": "fingerprint",
            "state": "paired",
            "node_endpoint": "b".repeat(64), "node_pqc": "2".repeat(64),
            "pairing_key": "3".repeat(64),
        }))
        .unwrap()
    }

    fn absent(scope: Option<&str>) -> Absence {
        Absence {
            message: "none".into(),
            region: "aws".into(),
            scope: scope.map(str::to_owned),
        }
    }

    #[test]
    fn a_machine_is_gone_only_if_nothing_speaks_against_it() {
        let asked_at = SystemTime::now();
        let old = asked_at - Duration::from_secs(NODE_RECORD_SETTLE_SECONDS);
        let here = "123456789012/eu-west-1";
        let judge = |provider, scope, answer| {
            doubt(&record(provider, scope), old, &absent(answer), asked_at)
        };
        assert_eq!(judge("aws", here, Some(here)), None);
        assert_eq!(judge("aws", here, None), Some(Doubt::NoPlace));
        for other in [
            "123456789012/eu-west-2",
            "210987654321/eu-west-1",
            "eu-west-1",
            "123456789012/EU-WEST-1",
        ] {
            let elsewhere = Some(Doubt::OtherPlace(other.into()));
            assert_eq!(judge("aws", here, Some(other)), elsewhere);
        }
        // STS did not answer at the launch.
        let place = Some(Doubt::OtherPlace(here.into()));
        assert_eq!(judge("aws", "eu-west-1", Some(here)), place);
        // No provider can say that such a Node is gone, whatever it calls its place.
        let by_hand = Some(Doubt::EnrolledByHand);
        assert_eq!(judge("manual", "manual", Some("manual")), by_hand);
    }

    #[test]
    fn a_record_that_was_written_just_before_the_question_to_the_provider_stays() {
        let asked_at = SystemTime::now();
        let here = "123456789012/eu-west-1";
        let judge = |written| doubt(&record("aws", here), written, &absent(Some(here)), asked_at);
        for (age, found) in [
            (0, Some(Doubt::TooNew)),
            (599, Some(Doubt::TooNew)),
            (600, None),
            (601, None),
        ] {
            assert_eq!(judge(asked_at - Duration::from_secs(age)), found, "{age}");
        }
        // The clock was wrong, or the record was written while the provider answered.
        for ahead in [1, 600, 86_400] {
            let written = asked_at + Duration::from_secs(ahead);
            assert_eq!(judge(written), Some(Doubt::TooNew), "{ahead}");
        }
    }
}
