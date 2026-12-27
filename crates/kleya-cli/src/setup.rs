//! `kleya node provider setup` and `teardown`: show what the provider would make or remove in the
//! account of the operator, ask, and do it. `cli/specs/01-command-tree.md` specifies the steps.

use crate::{
    clap_args::{Cli, SetupArgs, TeardownArgs},
    config_loader::{file_to_edit, unusual_file},
    dispatch::{can_ask, confirm_or_cancel, discard_typed_ahead},
    envelope::{print_json_data, SetupReport, SetupResult},
    output::{self, Results},
    plugin::{build_provider_config, resolve_node_provider_binary, NodeProviderClient},
};
use kleya_core::{
    limits::{SETUP_STEP_POLL_SECONDS, SETUP_STEP_WAIT_SECONDS_MAX},
    util::{shell_word, wait_or_cancel},
    Error, ParsedConfig, PluginName, Result,
};
use kleya_ipc::store_place::quoted;
use node_core::{
    SetupAction, SetupDirection, SetupPlan, SetupSpec, SetupStep, SetupStepOutcome, SetupStepState,
    SpaceAccess,
};
use std::time::Duration;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// Whoever carries out a step: the provider plugin.
trait Steps {
    async fn step(&mut self, id: &str, cancel: &CancellationToken) -> Result<SetupStepOutcome>;
}

impl Steps for NodeProviderClient {
    async fn step(&mut self, id: &str, cancel: &CancellationToken) -> Result<SetupStepOutcome> {
        self.setup_step(id, cancel).await
    }
}

fn refused(reason: impl Into<String>) -> Error {
    let reason = reason.into();
    Error::ConfigInvalid { reason }
}

/// What the operator asked for, by either command. Every name in it is checked.
#[derive(Debug)]
pub struct Asked {
    provider: PluginName,
    /// Without the pinned account.
    spec: SetupSpec,
    /// `--account`.
    account: Option<String>,
    dry_run: bool,
    yes: bool,
    json: bool,
    /// The options of the command that are not for both, for the command that goes on.
    options: Vec<(&'static str, Option<String>)>,
}

fn accesses(texts: &[String]) -> Result<Vec<SpaceAccess>> {
    texts.iter().map(|text| text.parse()).collect()
}

fn options(flag: &'static str, values: &[String]) -> Vec<(&'static str, Option<String>)> {
    let values = values.iter().cloned();
    values.map(|value| (flag, Some(value))).collect()
}

impl Asked {
    /// Check the options of a setup.
    pub fn setup(args: &SetupArgs) -> Result<Self> {
        let mut spec = SetupSpec::setup(None, args.backends.clone());
        spec.spaces.clone_from(&args.spaces);
        spec.space_region.clone_from(&args.space_region);
        spec.space_access = accesses(&args.space_access)?;
        spec.validate()?;
        let region = args.space_region.as_slice();
        Ok(Self {
            provider: PluginName::new(&args.provider)?,
            spec,
            account: args.account.clone(),
            dry_run: args.dry_run,
            yes: args.yes,
            json: args.json,
            options: [
                options("--backend", &args.backends),
                options("--space", &args.spaces),
                options("--space-region", region),
                options("--space-access", &args.space_access),
            ]
            .concat(),
        })
    }

    /// Check the options of a teardown.
    pub fn teardown(args: &TeardownArgs) -> Result<Self> {
        let mut spec = SetupSpec::setup(None, Vec::new());
        spec.direction = SetupDirection::Teardown;
        spec.space_access = accesses(&args.space_access)?;
        spec.delete_space_bucket
            .clone_from(&args.delete_space_bucket);
        spec.delete_enrollment_key = args.delete_enrollment_key;
        spec.validate()?;
        let mut all = options("--space-access", &args.space_access);
        let bucket = args.delete_space_bucket.as_slice();
        all.extend(options("--delete-space-bucket", bucket));
        if args.delete_enrollment_key {
            all.push(("--delete-enrollment-key", None));
        }
        Ok(Self {
            provider: PluginName::new(&args.provider)?,
            spec,
            account: args.account.clone(),
            dry_run: args.dry_run,
            yes: args.yes,
            json: args.json,
            options: all,
        })
    }
}

/// The command, as messages name it.
const fn verb(direction: SetupDirection) -> &'static str {
    match direction {
        SetupDirection::Setup => "setup",
        SetupDirection::Teardown => "teardown",
    }
}

/// Dispatch `kleya node provider setup <provider>` and `teardown <provider>`.
pub async fn run(
    asked: Asked,
    cli: &Cli,
    cfg: &ParsedConfig,
    cancel: &CancellationToken,
) -> Result<i32> {
    let provider = &asked.provider;
    let pin = pinned_account(&asked, cfg)?;
    if asked.yes && !asked.dry_run && pin.is_none() {
        return Err(refused(format!(
            "--yes needs to know the account, because nobody sees the question that names it: \
             add --account ID, or set account_id in [providers.{provider}]"
        )));
    }
    let direction = asked.spec.direction;
    let mut spec = asked.spec.clone();
    spec.account = pin;
    spec.validate()?;
    let binary = resolve_node_provider_binary(cfg, provider)?;
    let pcfg = build_provider_config(cfg, provider);
    let mut client = NodeProviderClient::spawn(provider.clone(), &binary)?;
    let planned = client.setup_plan(spec, pcfg, cancel).await;
    let plan = planned.map_err(|err| interrupted(err, provider, direction))?;
    check_scope(&plan, cli)?;
    check_direction(&plan, direction)?;

    let mut report = new_report(&asked, plan);
    let ended = proceed(&asked, &mut client, &mut report, cancel).await;
    if report.result == SetupResult::Done {
        for line in what_next(cfg, &report.plan.next, direction) {
            output::hint(line);
        }
    }
    let _ = client.shutdown().await;
    if let (Err(_), SetupResult::Failed | SetupResult::Cancelled) = (&ended, report.result) {
        output::hint(way_on(&asked, cli, &report));
        // The next plan does not have what is gone, so nothing later could name the way back.
        if direction == SetupDirection::Teardown && may_be_gone(&report) {
            for line in &report.plan.next {
                output::hint(line);
            }
        }
    }
    let printed = if asked.json {
        print_json_data(&report)
    } else {
        Ok(())
    };
    ended.and(printed).map(|()| 0)
}

/// The only account in which anything may happen, by the option or the configuration.
fn pinned_account(asked: &Asked, cfg: &ParsedConfig) -> Result<Option<String>> {
    let provider = &asked.provider;
    let table = cfg.providers.get(provider);
    let configured = match table.and_then(|table| table.get("account_id")) {
        None => None,
        Some(serde_json::Value::String(id)) => Some(id.clone()),
        Some(_) => {
            return Err(refused(format!(
                "account_id in [providers.{provider}] must be a string: put it in quotes"
            )));
        }
    };
    match (&asked.account, configured) {
        (Some(id), Some(configured)) if *id != configured => Err(refused(format!(
            "--account {id} is not the account_id {configured} in [providers.{provider}]"
        ))),
        (Some(id), _) => Ok(Some(id.clone())),
        (None, configured) => Ok(configured),
    }
}

fn check_scope(plan: &SetupPlan, cli: &Cli) -> Result<()> {
    match cli.expected_account.as_deref() {
        Some(expected) if plan.scope != expected => Err(refused(format!(
            "the provider works in '{}', and this session is pinned to '{expected}'",
            plan.scope
        ))),
        _ => Ok(()),
    }
}

/// Whether the plan does only what the command is for. A setup deletes nothing, and a teardown
/// makes nothing, whatever a provider says.
fn check_direction(plan: &SetupPlan, direction: SetupDirection) -> Result<()> {
    let wrong = |step: &&SetupStep| match direction {
        SetupDirection::Setup => step.action == SetupAction::Delete,
        SetupDirection::Teardown => {
            matches!(step.action, SetupAction::Create | SetupAction::Update)
        }
    };
    match plan.steps.iter().find(wrong) {
        Some(step) => Err(refused(format!(
            "the provider would {} {} in a {}. Nothing was changed",
            step.action.as_str(),
            step.name,
            verb(direction)
        ))),
        None => Ok(()),
    }
}

fn interrupted(err: Error, provider: &PluginName, direction: SetupDirection) -> Error {
    match err {
        Error::UserAborted => Error::NodeWaitCancelled {
            node: format!("{} of provider '{provider}'", verb(direction)),
        },
        other => other,
    }
}

fn new_report(asked: &Asked, plan: SetupPlan) -> SetupReport {
    let waiting = |step: &SetupStep| {
        let state = SetupStepState::NotStarted;
        SetupStepOutcome::new(step.id.as_str(), state, None)
    };
    SetupReport {
        direction: asked.spec.direction,
        dry_run: asked.dry_run,
        result: SetupResult::Planned,
        outcomes: plan.changes().map(waiting).collect(),
        plan,
    }
}

/// Print the plan: one line for each step, with columns for what happens to which resource.
fn show(plan: &SetupPlan, asked: &Asked, to: Results) -> Result<()> {
    to.line(format_args!(
        "{} of provider '{}' in {}, as {}",
        verb(asked.spec.direction),
        asked.provider,
        plan.scope,
        plan.caller
    ))?;
    let width = |field: fn(&SetupStep) -> &str| {
        let lengths = plan.steps.iter().map(|step| field(step).chars().count());
        lengths.max().unwrap_or(0)
    };
    let action = width(|step| step.action.as_str());
    let (resource, name) = (width(|step| &step.resource), width(|step| &step.name));
    for step in &plan.steps {
        to.line(format_args!(
            "  {:action$}  {:resource$}  {:name$}  {}",
            step.action.as_str(),
            step.resource,
            step.name,
            step.detail
        ))?;
    }
    Ok(())
}

/// From the plan to its end. `report` says how far that came, also after an error.
async fn proceed(
    asked: &Asked,
    steps: &mut impl Steps,
    report: &mut SetupReport,
    cancel: &CancellationToken,
) -> Result<()> {
    let to = if asked.dry_run {
        Results::beside(asked.json)
    } else {
        Results::Stderr
    };
    show(&report.plan, asked, to)?;
    let conflicts = report.plan.conflicts().count();
    if conflicts > 0 {
        report.result = SetupResult::Conflict;
        return Err(refused(format!(
            "nothing was changed, because the plan has {}: see there what each needs",
            counted(conflicts, "conflict")
        )));
    }
    if asked.dry_run {
        output::hint("dry run: nothing was changed");
        return Ok(());
    }
    let changes = report.outcomes.len();
    if changes > 0 {
        if !asked.yes {
            consent(asked, report, cancel).await?;
        }
        let applied = apply(steps, &asked.provider, report, cancel).await;
        applied.map_err(|err| interrupted(err, &asked.provider, asked.spec.direction))?;
    }
    report.result = SetupResult::Done;
    let done = Results::beside(asked.json).line(finished(asked, &report.plan, changes));
    if asked.spec.direction == SetupDirection::Teardown {
        for step in &report.plan.steps {
            if step.action == SetupAction::Keep {
                let (resource, name, why) = (&step.resource, &step.name, &step.detail);
                output::hint(format_args!("not removed: {resource} {name}: {why}"));
            }
        }
    }
    done
}

/// What the provider says about the time after the command. A setup also has lines for what the
/// provider calls the configuration file of kleya. Only this program knows which one that is.
fn what_next(cfg: &ParsedConfig, next: &[String], direction: SetupDirection) -> Vec<String> {
    if next.is_empty() || direction == SetupDirection::Teardown {
        return next.to_vec();
    }
    let file = quoted(&file_to_edit(cfg.file.as_deref()));
    let option = unusual_file(cfg).map_or_else(String::new, |_| {
        format!(", which other commands read only with --config {file} or KLEYA_CONFIG")
    });
    let named = format!("the configuration file of kleya is {file}{option}");
    std::iter::once(named).chain(next.iter().cloned()).collect()
}

/// The result of a command that did everything.
fn finished(asked: &Asked, plan: &SetupPlan, changes: usize) -> String {
    let (provider, scope) = (&asked.provider, &plan.scope);
    match (asked.spec.direction, changes) {
        (SetupDirection::Setup, 0) => format!(
            "provider '{provider}' is set up in {scope}: everything was in place, nothing was \
             changed"
        ),
        (SetupDirection::Setup, _) => format!(
            "provider '{provider}' is set up in {scope}: {} made",
            counted(changes, "change")
        ),
        (SetupDirection::Teardown, 0) => format!(
            "teardown of provider '{provider}' in {scope}: there was nothing to remove, nothing \
             was changed"
        ),
        (SetupDirection::Teardown, _) => format!(
            "teardown of provider '{provider}' in {scope}: {} removed",
            counted(changes, "resource")
        ),
    }
}

fn counted(count: usize, what: &str) -> String {
    let plural = if count == 1 { "" } else { "s" };
    format!("{count} {what}{plural}")
}

/// Ask before anything is changed.
async fn consent(
    asked: &Asked,
    report: &mut SetupReport,
    cancel: &CancellationToken,
) -> Result<()> {
    let changes = report.outcomes.len();
    assert!(changes > 0, "there is nothing to ask about");
    if !can_ask() {
        return Err(refused(
            "nothing was changed: without a terminal nobody can be asked. Look at the plan, and \
             add --yes and --account ID",
        ));
    }
    // An answer to something else is no consent to this.
    discard_typed_ahead()?;
    let what = match asked.spec.direction {
        SetupDirection::Setup => format!("make {}", counted(changes, "change")),
        SetupDirection::Teardown => format!("remove {}", counted(changes, "resource")),
    };
    let (provider, direction) = (&asked.provider, asked.spec.direction);
    let question = format!(
        "{what} in {} with provider '{provider}'?",
        report.plan.scope
    );
    match confirm_or_cancel(question, cancel).await {
        Ok(true) if !cancel.is_cancelled() => Ok(()),
        Ok(false) => {
            report.result = SetupResult::Declined;
            Err(Error::UserAborted)
        }
        Ok(true) | Err(Error::UserAborted) => {
            report.result = SetupResult::Cancelled;
            // The cursor is still behind the question.
            output::hint("");
            Err(interrupted(Error::UserAborted, provider, direction))
        }
        Err(err) => Err(err),
    }
}

/// Carry out the steps in order, until one fails.
async fn apply(
    steps: &mut impl Steps,
    provider: &PluginName,
    report: &mut SetupReport,
    cancel: &CancellationToken,
) -> Result<()> {
    let planned: Vec<_> = report.plan.changes().cloned().collect();
    assert_eq!(planned.len(), report.outcomes.len());
    let all = planned.len();
    for (at, step) in planned.iter().enumerate() {
        if cancel.is_cancelled() {
            report.result = SetupResult::Cancelled;
            return Err(Error::UserAborted);
        }
        let what = format!("{} {}", step.resource, step.name);
        let ended = carry_out(steps, provider, step, cancel).await;
        let detail = ended.as_ref().err().map(ToString::to_string);
        let (state, result) = match &ended {
            Ok(()) => (SetupStepState::Done, report.result),
            Err(Error::UserAborted) => (SetupStepState::Pending, SetupResult::Cancelled),
            // Only the provider knows whether it is done.
            Err(Error::NodeWaitTimeout { .. } | Error::Io(_)) => {
                (SetupStepState::Pending, SetupResult::Failed)
            }
            Err(_) => (SetupStepState::Failed, SetupResult::Failed),
        };
        let detail = match state {
            SetupStepState::Pending if result == SetupResult::Cancelled => {
                Some("interrupted before the provider answered".to_owned())
            }
            _ => detail,
        };
        report.result = result;
        report.outcomes[at] = SetupStepOutcome::new(step.id.as_str(), state, detail);
        if ended.is_err() {
            let how = match state {
                SetupStepState::Failed => "failed",
                _ => "is not finished",
            };
            output::hint(format_args!("[{}/{all}] {what} {how}", at + 1));
            return ended;
        }
        let action = step.action.as_str();
        output::hint(format_args!("[{}/{all}] {action} {what}: done", at + 1));
    }
    Ok(())
}

/// Ask for one step until it is done. The last time is exactly at the end of the wait.
async fn carry_out(
    steps: &mut impl Steps,
    provider: &PluginName,
    step: &SetupStep,
    cancel: &CancellationToken,
) -> Result<()> {
    let limit = Duration::from_secs(SETUP_STEP_WAIT_SECONDS_MAX);
    let started = Instant::now();
    let mut told = None;
    loop {
        let outcome = steps.step(&step.id, cancel).await?;
        let why = outcome.detail.unwrap_or_default();
        match outcome.state {
            SetupStepState::Done => return Ok(()),
            SetupStepState::Pending => {}
            SetupStepState::Failed | SetupStepState::NotStarted => {
                return Err(Error::PluginFailed {
                    plugin: provider.to_string(),
                    code: step.id.clone(),
                    message: why,
                });
            }
        }
        if started.elapsed() >= limit {
            return Err(Error::NodeWaitTimeout {
                node: format!("{} {}", step.resource, step.name),
                elapsed_seconds: u32::try_from(limit.as_secs()).unwrap_or(u32::MAX),
            });
        }
        if told.as_ref() != Some(&why) {
            output::hint(format_args!(
                "waiting for {} {}: {why}",
                step.resource, step.name
            ));
            told = Some(why);
        }
        let pause = Duration::from_secs(SETUP_STEP_POLL_SECONDS);
        if wait_or_cancel(pause, Some(cancel)).await {
            return Err(Error::UserAborted);
        }
    }
}

/// Whether a step is done, or may be although nobody said so.
fn may_be_gone(report: &SetupReport) -> bool {
    use SetupStepState::{Done, Pending};
    let mut outcomes = report.outcomes.iter();
    outcomes.any(|outcome| matches!(outcome.state, Done | Pending))
}

fn done_steps(report: &SetupReport) -> usize {
    let done = |outcome: &&SetupStepOutcome| outcome.state == SetupStepState::Done;
    report.outcomes.iter().filter(done).count()
}

/// What is there after a step that did not end well, and the command that goes on.
fn way_on(asked: &Asked, cli: &Cli, report: &SetupReport) -> String {
    let done = done_steps(report);
    let all = report.outcomes.len();
    let what = match report.direction {
        SetupDirection::Setup => format!("{} are made, and they stay", counted(all, "change")),
        SetupDirection::Teardown => format!("{} are removed", counted(all, "resource")),
    };
    format!(
        "{done} of {what}. To plan again from what exists and go on, run: {}",
        repeated(asked, cli)
    )
}

/// This command once more, for a shell.
fn repeated(asked: &Asked, cli: &Cli) -> String {
    let mut words = vec!["kleya".to_owned()];
    let mut add = |flag: &str, value: Option<&String>| {
        if let Some(value) = value {
            // Otherwise the value would be taken for another option.
            let joint = if value.starts_with('-') { '=' } else { ' ' };
            words.push(format!("{flag}{joint}{}", shell_word(value)));
        }
    };
    add("--config", cli.config.as_ref());
    add("--profile", cli.profile.as_ref());
    add("--region", cli.region.as_ref());
    let command = format!("node provider {}", verb(asked.spec.direction));
    words.extend([command, shell_word(asked.provider.as_str())]);
    let account = asked.account.clone().map(|id| ("--account", Some(id)));
    for (flag, value) in asked.options.iter().cloned().chain(account) {
        words.push(flag.to_owned());
        words.extend(value.as_deref().map(shell_word));
    }
    for (flag, given) in [("--yes", asked.yes), ("--json", asked.json)] {
        if given {
            words.push(flag.to_owned());
        }
    }
    words.join(" ")
}

#[cfg(test)]
#[path = "setup_tests.rs"]
mod tests;
