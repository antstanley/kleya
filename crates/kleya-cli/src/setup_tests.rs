#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use crate::exit_code::code_for;
use clap::Parser as _;
use kleya_core::Config;
use node_core::SetupAction;
use std::collections::VecDeque;

/// Answers each request with the next outcome, or the last one again and again.
struct Script {
    answers: VecDeque<Result<(SetupStepState, &'static str)>>,
    asked: Vec<String>,
}

impl Script {
    fn of(answers: impl IntoIterator<Item = Result<(SetupStepState, &'static str)>>) -> Self {
        let answers = answers.into_iter().collect();
        let asked = Vec::new();
        Self { answers, asked }
    }
}

impl Steps for Script {
    async fn step(&mut self, id: &str, _: &CancellationToken) -> Result<SetupStepOutcome> {
        tokio::task::yield_now().await;
        self.asked.push(id.to_owned());
        let (state, detail) = self.answers.pop_front().expect("another request")?;
        Ok(SetupStepOutcome::new(id, state, Some(detail.into())))
    }
}

const DONE: (SetupStepState, &str) = (SetupStepState::Done, "");
const PENDING: (SetupStepState, &str) = (SetupStepState::Pending, "it is being built");

fn step(id: &str, action: SetupAction) -> SetupStep {
    SetupStep {
        id: id.into(),
        action,
        resource: "thing".into(),
        name: format!("kleya-{id}"),
        detail: "for the test".into(),
    }
}

fn report(steps: Vec<SetupStep>) -> SetupReport {
    let plan = SetupPlan {
        scope: "lab/one".into(),
        caller: "operator".into(),
        steps,
        next: Vec::new(),
    };
    new_report(&parsed(&["mock"]).1, plan)
}

fn parsed(args: &[&str]) -> (Cli, Asked) {
    use crate::clap_args::{Cmd, NodeCommand, ProviderCommand};
    let verb = match args {
        [_, options @ ..] if options.iter().any(|o| o.starts_with("--delete")) => "teardown",
        _ => "setup",
    };
    let words = ["kleya", "node", "provider", verb];
    let all = || words.iter().chain(args).copied();
    let Cmd::Node { action } = Cli::try_parse_from(all()).unwrap().command else {
        panic!("a node command");
    };
    let NodeCommand::Provider { action } = action else {
        panic!("a provider command");
    };
    let asked = match action {
        ProviderCommand::Setup(args) => Asked::setup(&args),
        ProviderCommand::Teardown(args) => Asked::teardown(&args),
        _ => panic!("a setup or teardown"),
    };
    (Cli::try_parse_from(all()).unwrap(), asked.unwrap())
}

fn mock() -> PluginName {
    PluginName::new("mock").unwrap()
}

#[tokio::test(start_paused = true)]
async fn a_pending_step_is_asked_for_again_until_the_limit() {
    let attempts = usize::try_from(SETUP_STEP_WAIT_SECONDS_MAX / SETUP_STEP_POLL_SECONDS).unwrap();
    // The first request is made at once, and the last one exactly at the limit.
    for (pending, done) in [
        (1, true),
        (attempts - 1, true),
        (attempts, true),
        (attempts + 1, false),
    ] {
        let answers = (0..pending).map(|_| Ok(PENDING)).chain([Ok(DONE)]);
        let mut script = Script::of(answers);
        let start = Instant::now();
        let step = step("image", SetupAction::Create);
        let ended = carry_out(&mut script, &mock(), &step, &CancellationToken::new()).await;
        assert_eq!(ended.is_ok(), done, "{pending}: {ended:?}");
        assert!(start.elapsed().as_secs() <= SETUP_STEP_WAIT_SECONDS_MAX);
        if let Err(err) = ended {
            assert_eq!(code_for(&err), 6);
            assert!(err.to_string().contains("1800s"), "{err}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn an_interruption_ends_the_wait_for_a_step() {
    let cancel = CancellationToken::new();
    let mut script = Script::of([Ok(PENDING), Ok(PENDING)]);
    let mut report = report(vec![
        step("one", SetupAction::Create),
        step("two", SetupAction::Create),
    ]);
    let provider = mock();
    let applied = apply(&mut script, &provider, &mut report, &cancel);
    let (ended, ()) = tokio::join!(applied, async {
        tokio::time::sleep(Duration::from_secs(7)).await;
        cancel.cancel();
    });
    let err = interrupted(ended.unwrap_err(), &mock(), SetupDirection::Setup);
    assert_eq!(code_for(&err), 130);
    assert_eq!(report.result, SetupResult::Cancelled);
    let states: Vec<_> = report.outcomes.iter().map(|o| o.state).collect();
    assert_eq!(
        states,
        [SetupStepState::Pending, SetupStepState::NotStarted]
    );
}

#[tokio::test]
async fn an_interruption_between_two_steps_leaves_the_next_one_unsent() {
    let cancel = CancellationToken::new();
    cancel.cancel();
    let mut script = Script::of([]);
    let mut report = report(vec![step("one", SetupAction::Create)]);
    let ended = apply(&mut script, &mock(), &mut report, &cancel).await;
    assert!(matches!(ended, Err(Error::UserAborted)));
    assert_eq!(report.result, SetupResult::Cancelled);
    assert_eq!(report.outcomes[0].state, SetupStepState::NotStarted);
}

#[tokio::test]
async fn only_steps_that_change_something_are_asked_for_and_the_first_failure_ends_it() {
    let steps = vec![
        step("one", SetupAction::Keep),
        step("two", SetupAction::Create),
        step("three", SetupAction::Update),
        step("four", SetupAction::Create),
    ];
    let failed = (SetupStepState::Failed, "it cannot be built");
    let lost = || Error::Io(std::io::Error::other("the provider is gone"));
    for (second, state, code) in [
        (Ok(failed), SetupStepState::Failed, 70),
        (Err(refused("it changed")), SetupStepState::Failed, 2),
        (Err(lost()), SetupStepState::Pending, 74),
    ] {
        let mut script = Script::of([Ok(DONE), second]);
        let mut report = report(steps.clone());
        let cancel = CancellationToken::new();
        let ended = apply(&mut script, &mock(), &mut report, &cancel).await;
        assert_eq!(code_for(&ended.unwrap_err()), code);
        assert_eq!(script.asked, ["two", "three"]);
        assert_eq!(report.result, SetupResult::Failed);
        let states: Vec<_> = report.outcomes.iter().map(|o| o.state).collect();
        assert_eq!(
            states,
            [SetupStepState::Done, state, SetupStepState::NotStarted]
        );
        assert!(report.outcomes[1].detail.is_some());
    }
}

#[test]
fn the_two_pins_have_to_agree() {
    let config = |value: Option<serde_json::Value>| {
        let mut raw = Config::default();
        let table = value.map(|id| ("account_id".to_owned(), id));
        raw.providers.insert(mock(), table.into_iter().collect());
        raw.parse().unwrap()
    };
    let pin = |args: &[&str], value| pinned_account(&parsed(args).1, &config(value));
    let (one, two) = (["mock", "--account", "one"], serde_json::json!("two"));
    assert_eq!(pin(&["mock"], None).unwrap(), None);
    assert_eq!(pin(&one, None).unwrap().as_deref(), Some("one"));
    assert_eq!(
        pin(&["mock"], Some(two.clone())).unwrap().as_deref(),
        Some("two")
    );
    assert_eq!(
        pin(&one, Some("one".into())).unwrap().as_deref(),
        Some("one")
    );
    assert_eq!(code_for(&pin(&one, Some(two)).unwrap_err()), 2);
    let number = pin(&["mock"], Some(serde_json::json!(12))).unwrap_err();
    assert!(number.to_string().contains("quotes"), "{number}");
}

#[test]
fn the_command_is_repeated_as_a_shell_reads_it() {
    let (cli, args) = parsed(&[
        "aws",
        "--backend=ec2",
        "--space=work",
        "--space=play",
        "--space-region=us-east-1",
        "--space-access=my-bucket/team/work",
        "--profile=my admin's",
        "--region=eu-west-1",
        "--account=111122223333",
        "--yes",
        "--json",
    ]);
    let command = repeated(&args, &cli);
    let expected = r"kleya --profile 'my admin'\''s' --region eu-west-1 node provider setup aws \
        --backend ec2 --space work --space play --space-region us-east-1 \
        --space-access my-bucket/team/work --account 111122223333 --yes --json";
    let expected: Vec<_> = expected.split_whitespace().filter(|w| *w != r"\").collect();
    assert_eq!(command, expected.join(" "));

    let (cli, args) = parsed(&["aws", "--profile=-odd"]);
    let command = repeated(&args, &cli);
    assert_eq!(command, "kleya --profile=-odd node provider setup aws");
}

#[test]
fn a_teardown_is_repeated_with_what_it_deletes() {
    let bucket = "kleya-spaces-eu-west-1-0123456789ab";
    let option = format!("--delete-space-bucket={bucket}");
    let (cli, asked) = parsed(&[
        "aws",
        &option,
        "--delete-enrollment-key",
        "--region=eu-west-1",
    ]);
    assert_eq!(asked.spec.direction, SetupDirection::Teardown);
    assert_eq!(asked.spec.delete_space_bucket.as_deref(), Some(bucket));
    assert!(asked.spec.delete_enrollment_key);
    let expected = format!(
        "kleya --region eu-west-1 node provider teardown aws --delete-space-bucket {bucket} \
         --delete-enrollment-key"
    );
    assert_eq!(repeated(&asked, &cli), expected);
}

#[test]
fn a_plan_that_goes_the_other_way_is_refused() {
    use SetupAction::{Conflict, Create, Delete, Keep, Update};
    for (direction, allowed) in [
        (
            SetupDirection::Setup,
            [Create, Update, Keep, Conflict].as_slice(),
        ),
        (SetupDirection::Teardown, &[Delete, Keep, Conflict]),
    ] {
        for action in [Create, Update, Keep, Delete, Conflict] {
            let plan = report(vec![step("one", Keep), step("two", action)]).plan;
            let checked = check_direction(&plan, direction);
            assert_eq!(
                checked.is_ok(),
                allowed.contains(&action),
                "{direction:?} {action:?}"
            );
            if let Err(err) = checked {
                assert_eq!(code_for(&err), 2);
                assert!(err.to_string().contains("kleya-two"), "{err}");
            }
        }
    }
}
