//! `kleya terminate` for a Node that has ended, or that its provider has forgotten.

use super::{described, ended, in_state, node, nodes, refusal, Lab};
use crate::on_terminal::OnTerminal;
use kleya_cli::bindings::BindingStore;
use kleya_ipc::{HostBinding, HostBindingState};
use serde_json::{json, Value};
use std::{
    fs,
    process::Stdio,
    time::{Duration, SystemTime},
};

const HERE: &str = "123456789012/eu-west-1";
/// `NODE_RECORD_SETTLE_SECONDS`, in seconds.
const SETTLED: u64 = 600;
const QUESTION: &str = "n-1 does not exist any more in 123456789012/eu-west-1. Remove the record \
                        of 'dev' from this host? [y/N]";
const YES: [&str; 3] = ["terminate", "dev", "--yes"];

fn absent(scope: Option<&str>) -> Value {
    let mut answer = refusal("not-found", "no machine n-1");
    if let Some(scope) = scope {
        answer["scope"] = scope.into();
    }
    answer
}

impl Lab {
    fn store(&self) -> BindingStore {
        BindingStore::open_at(self.tmp.path().join("bindings")).unwrap()
    }

    /// Know the Node `n-1` as `dev`, by a record in `scope` that is `age` seconds old.
    fn know(&self, provider: &str, scope: &str, age: u64) {
        self.bind("n-1", "dev", provider);
        self.change(|record| record.scope = scope.into());
        self.touch(SystemTime::now() - Duration::from_secs(age));
    }

    fn change(&self, change: impl FnOnce(&mut HostBinding)) {
        let mut record = self.store().read_by_id("n-1").unwrap().unwrap();
        change(&mut record);
        self.store().save(&record, None).unwrap();
    }

    fn touch(&self, time: SystemTime) {
        let path = self.tmp.path().join("bindings/n-1.json");
        let file = fs::File::options().write(true).open(path).unwrap();
        file.set_modified(time).unwrap();
    }

    fn on_terminal(&self, args: &[&str]) -> OnTerminal {
        let mut command = self.command(args);
        command.stdout(Stdio::piped());
        OnTerminal::start(command, "")
    }

    /// Check that `kleya terminate` ends with `code` and `reason`, asks nothing, and leaves the
    /// record as it is.
    fn assert_kept(&self, code: i32, reason: &str) {
        let before = self.records();
        for args in [&YES[..2], &YES[..], &["terminate", "n-1", "--yes"]] {
            let shown = self.run(args);
            assert_eq!(
                (shown.code, shown.out.as_str()),
                (code, ""),
                "{}",
                shown.err
            );
            assert!(shown.err.contains(reason), "{reason}: {}", shown.err);
            assert!(!shown.err.contains("[y/N]"), "{}", shown.err);
        }
        assert_eq!(self.records(), before);
        assert_eq!(self.ended(), [] as [&str; 0]);
    }
}

#[test]
fn the_record_of_a_machine_that_is_gone_is_removed() {
    for state in [HostBindingState::Pending, HostBindingState::Revoked] {
        let lab = Lab::new(&[("describe", absent(Some(HERE))), ended()]);
        lab.know("mock", HERE, SETTLED);
        lab.change(|record| record.state = HostBindingState::Paired);
        if state == HostBindingState::Revoked {
            lab.change(|record| record.state = state);
        }
        lab.touch(SystemTime::now() - Duration::from_secs(SETTLED));
        let shown = lab.run(&YES);
        let told = (shown.code, shown.out.as_str());
        assert_eq!(told, (0, "gone: id=n-1 name=dev\n"), "{}", shown.err);
        assert_eq!(lab.ended(), [] as [&str; 0]);
        for handle in ["dev", "n-1"] {
            assert_eq!(lab.store().resolve(handle).unwrap(), None);
        }
    }
}

#[test]
fn a_record_stays_if_the_provider_can_be_wrong() {
    let other = "the record of 'dev' is for 123456789012/eu-west-1, and the provider looked in ";
    for (answered, reason) in [
        (Some("123456789012/us-west-1"), other),
        (Some("210987654321/eu-west-1"), other),
        (Some("eu-west-1"), other),
        // A plugin from before this answer never says it.
        (
            None,
            "the provider did not say in which account it looked, so the record of 'dev' stays. \
             If its plugin is older than this kleya, run: kleya node provider update mock\n",
        ),
    ] {
        let lab = Lab::new(&[("describe", absent(answered)), ended()]);
        lab.know("mock", HERE, 86_400);
        lab.assert_kept(3, reason);
    }
    let lab = Lab::new(&[("describe", absent(Some(HERE))), ended()]);
    lab.know("mock", "eu-west-1", 86_400);
    lab.assert_kept(
        3,
        "the record of 'dev' is for eu-west-1, and the provider looked in 1",
    );

    // Such an answer can be about something else.
    let lab = Lab::unaddressed(&[("describe", absent(Some(HERE))), ended()]);
    lab.know("mock", HERE, 86_400);
    lab.assert_kept(3, "the provider did not say in which account it looked");
}

#[test]
fn a_new_record_stays() {
    let new = "the record of 'dev' was written less than 10 min ago";
    let now = SystemTime::now;
    let lab = Lab::new(&[("describe", absent(Some(HERE))), ended()]);
    for age in [0, SETTLED - 60] {
        lab.know("mock", HERE, age);
        lab.assert_kept(3, new);
    }
    lab.touch(now() + Duration::from_hours(24));
    lab.assert_kept(3, new);
}

/// The answer is then about a time before the record.
#[test]
fn a_record_that_is_written_while_the_provider_answers_stays() {
    let answer = [("describe", absent(Some(HERE))), ended()];
    let lab = Lab::doing(&answer, "touch bindings/n-1.json");
    lab.know("mock", HERE, 86_400);
    lab.assert_kept(3, "the record of 'dev' was written less than 10 min ago");

    let lab = Lab::doing(&answer, "rm -f bindings/n-1.json");
    lab.know("mock", HERE, 86_400);
    let shown = lab.run(&YES);
    assert_eq!((shown.code, shown.out.as_str()), (3, ""), "{}", shown.err);
    assert!(shown.err.contains("another command has"), "{}", shown.err);
}

#[test]
fn an_error_or_an_incomplete_answer_proves_nothing() {
    let mut scoped = refusal("provider", "expired login");
    scoped["scope"] = HERE.into();
    let mut empty = absent(None);
    empty["scope"] = "".into();
    for (answer, code) in [
        (refusal("provider", "expired login"), 70),
        (scoped, 70),
        (refusal("timeout", "slow"), 70),
        (empty, 74),
        (json!({"kind": "error", "id": 0, "code": "not-found"}), 74),
        (json!({"kind": "ok", "id": 0}), 74),
        (
            json!({"kind": "error", "id": 99, "code": "not-found", "message": "x"}),
            74,
        ),
    ] {
        let lab = Lab::new(&[("describe", answer), ended()]);
        lab.know("mock", HERE, 86_400);
        lab.assert_kept(code, "");
    }
    // The plugin ends without an answer.
    let lab = Lab::doing(&[], "exit 1");
    lab.know("mock", HERE, 86_400);
    lab.assert_kept(74, "");
}

/// Its disk can still hold a key, and nobody can say whether it is gone.
#[test]
fn a_node_that_was_enrolled_by_hand_is_never_gone() {
    let way_on = "'dev' was enrolled by hand, so no provider can end it or say that it is gone. \
                  'kleya node revoke dev' ends the trust of this host in it";
    for (answer, code) in [
        (absent(Some(HERE)), 3),
        (absent(None), 3),
        (refusal("config-invalid", "that is no ID"), 2),
    ] {
        let lab = Lab::new(&[("describe", answer), ended()]);
        lab.know("manual", HERE, 86_400);
        lab.assert_kept(code, way_on);
    }
    let lab = Lab::new(&[("describe", refusal("config-invalid", "no ID")), ended()]);
    lab.know("mock", HERE, 86_400);
    let shown = lab.run(&YES);
    assert_eq!(shown.code, 2, "{}", shown.err);
    assert!(!shown.err.contains("by hand"), "{}", shown.err);
}

#[tokio::test]
async fn the_record_goes_only_with_consent() {
    for (entered, is_removed) in [("y\n", true), ("n\n", false), ("\n", false)] {
        let lab = Lab::new(&[("describe", absent(Some(HERE))), ended()]);
        lab.know("mock", HERE, 86_400);
        let before = lab.records();
        let mut run = lab.on_terminal(&YES[..2]);
        run.wait_for(QUESTION).await;
        run.enter(entered);
        let (code, out, screen) = run.end().await;
        if is_removed {
            assert_eq!(
                (code, out.as_str()),
                (0, "gone: id=n-1 name=dev\n"),
                "{screen}"
            );
            assert_eq!(lab.store().resolve("dev").unwrap(), None);
        } else {
            assert_eq!((code, out.as_str()), (10, ""), "{screen}");
            assert_eq!(lab.records(), before);
        }
        assert_eq!(lab.ended(), [] as [&str; 0]);
    }
}

#[tokio::test]
async fn a_record_that_changes_during_the_question_stays() {
    for is_paired in [true, false] {
        let lab = Lab::new(&[("describe", absent(Some(HERE))), ended()]);
        lab.know("mock", HERE, 86_400);
        let mut run = lab.on_terminal(&YES[..2]);
        run.wait_for(QUESTION).await;
        if is_paired {
            // By another launch, which had the time of its file set back.
            lab.change(|record| {
                record.nonce = kleya_core::Blake3Digest::new("9".repeat(64)).unwrap();
            });
            lab.touch(SystemTime::now() - Duration::from_hours(24));
        } else {
            lab.touch(SystemTime::now());
        }
        let before = lab.records();
        run.enter("y\n");
        let (code, out, screen) = run.end().await;
        assert_eq!((code, out.as_str()), (3, ""), "{screen}");
        assert!(screen.contains("another command has changed"), "{screen}");
        assert_eq!(lab.records(), before);
    }
}

#[tokio::test]
async fn an_interrupt_keeps_the_record() {
    let lab = Lab::new(&[("describe", absent(Some(HERE))), ended()]);
    lab.know("mock", HERE, 86_400);
    let before = lab.records();
    let run = lab.on_terminal(&YES[..2]);
    run.wait_for(QUESTION).await;
    run.interrupt();
    let (code, out, screen) = run.end().await;
    assert_eq!((code, out.as_str()), (10, ""), "{screen}");
    assert_eq!(lab.records(), before);

    // While the provider looks.
    let slow = [("describe", absent(Some(HERE))), ended()];
    let lab = Lab::doing(&slow, "echo asked >&2; sleep 1");
    lab.know("mock", HERE, 86_400);
    let before = lab.records();
    let run = lab.on_terminal(&YES);
    let started = std::time::Instant::now();
    while lab.asked("describe").is_empty() {
        assert!(started.elapsed() < crate::on_terminal::PATIENCE);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    run.interrupt();
    let (code, out, screen) = run.end().await;
    assert_eq!((code, out.as_str()), (10, ""), "{screen}");
    assert_eq!(lab.records(), before);
    assert_eq!(lab.ended(), [] as [&str; 0]);
}

/// EC2 takes the name and the mark of kleya off an instance some time after its end.
#[test]
fn a_node_that_has_ended_is_still_terminated_and_no_space_is_asked() {
    for state in ["terminating", "terminated"] {
        for (name, managed) in [(Some("dev"), true), (None, false)] {
            let mut over = in_state("n-1", "dev", state);
            over["name"] = name.into();
            over["managed"] = managed.into();
            let lab = Lab::new(&[("describe", described(&over)), ended()]);
            lab.know("mock", HERE, 0);
            // With a Space to unmount, the command would have to reach the Node.
            let spaces = lab.tmp.path().join("spaces");
            fs::create_dir_all(&spaces).unwrap();
            fs::write(spaces.join("docs.json"), "{}").unwrap();

            let shown = lab.run(&YES[..2]);
            let question = match name {
                Some(_) => "terminate 'dev' (n-1), which has already ended? [y/N]",
                None => "terminate n-1, given as 'dev', which has already ended? [y/N]",
            };
            assert_eq!(shown.code, 10, "{}", shown.err);
            assert!(shown.err.contains(question), "{}", shown.err);
            assert_eq!(lab.ended(), [] as [&str; 0]);

            let shown = lab.run(&YES);
            let told = (shown.code, shown.out.as_str());
            assert_eq!(told, (0, "terminated: id=n-1 name=dev\n"), "{}", shown.err);
            assert!(!shown.err.contains("space"), "{}", shown.err);
            assert_eq!(lab.ended(), ["n-1"]);
            assert_eq!(lab.store().resolve("n-1").unwrap(), None);
        }
    }
}

/// Without a record of its launch, nothing says that `kleya` has started it.
#[test]
fn an_unmanaged_node_that_has_ended_needs_a_record_of_its_provider() {
    let mut over = in_state("n-1", "dev", "terminated");
    over["managed"] = false.into();
    let lab = Lab::new(&[("describe", described(&over)), ended()]);
    assert_eq!(lab.run(&["terminate", "n-1", "--yes"]).code, 9);
    lab.know("manual", HERE, 86_400);
    lab.assert_kept(9, "n-1");
}

#[test]
fn a_node_that_the_provider_does_not_end_keeps_its_record() {
    for (answer, code) in [
        (refusal("provider", "its request may start another"), 70),
        (refusal("not-found", "none"), 3),
    ] {
        for state in ["stopped", "terminated"] {
            let found = described(&in_state("n-1", "dev", state));
            let lab = Lab::new(&[("describe", found), ("terminate", answer.clone())]);
            lab.know("mock", HERE, 86_400);
            let before = lab.records();
            let shown = lab.run(&YES);
            assert_eq!(
                (shown.code, shown.out.as_str()),
                (code, ""),
                "{}",
                shown.err
            );
            assert_eq!(lab.records(), before);
        }
    }
}

#[test]
fn the_expected_account_is_that_of_the_record_or_else_of_the_node() {
    let found = |known: bool| {
        let one = node("n-1", Some("dev"));
        let lab = Lab::new(&[
            (
                "describe",
                if known { described(&one) } else { absent(None) },
            ),
            ("list", nodes(&[one])),
            ended(),
        ]);
        if known {
            lab.know("mock", HERE, 0);
        }
        lab
    };
    for (known, right) in [(true, HERE), (false, "lab")] {
        let lab = found(known);
        let shown = lab.run(&["terminate", "dev", "--yes", "--expected-account", "other"]);
        assert_eq!(shown.code, 2, "{}", shown.err);
        assert!(shown.err.contains("'other'"), "{}", shown.err);
        assert_eq!(lab.ended(), [] as [&str; 0]);
        let shown = lab.run(&["terminate", "dev", "--yes", "--expected-account", right]);
        assert_eq!(shown.code, 0, "{}", shown.err);
        assert_eq!(lab.ended(), ["n-1"]);
    }
}

#[test]
fn the_line_of_a_node_without_a_name_has_a_dash() {
    let lab = Lab::new(&[("describe", described(&node("n-1", None))), ended()]);
    let shown = lab.run(&["terminate", "n-1", "--yes"]);
    let told = (shown.code, shown.out.as_str());
    assert_eq!(told, (0, "terminated: id=n-1 name=-\n"), "{}", shown.err);
}
