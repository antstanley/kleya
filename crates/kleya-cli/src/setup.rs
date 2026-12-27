//! `kleya node provider setup`: show what the provider would make in the account of the operator,
//! ask, and make it. `cli/specs/01-command-tree.md` specifies the steps.

use crate::{
    clap_args::{Cli, SetupArgs},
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
    SetupDirection, SetupPlan, SetupSpec, SetupStep, SetupStepOutcome, SetupStepState, SpaceAccess,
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

/// Dispatch `kleya node provider setup <provider>`.
pub async fn run(
    args: &SetupArgs,
    cli: &Cli,
    cfg: &ParsedConfig,
    cancel: &CancellationToken,
) -> Result<i32> {
    let provider = PluginName::new(&args.provider)?;
    let pin = pinned_account(args, cfg, &provider)?;
    if args.yes && !args.dry_run && pin.is_none() {
        return Err(refused(format!(
            "--yes needs to know the account, because nobody sees the question that names it: \
             add --account ID, or set account_id in [providers.{provider}]"
        )));
    }
    let spec = new_spec(args, pin)?;
    let binary = resolve_node_provider_binary(cfg, &provider)?;
    let pcfg = build_provider_config(cfg, &provider);
    let mut client = NodeProviderClient::spawn(provider.clone(), &binary)?;
    let planned = client.setup_plan(spec, pcfg, cancel).await;
    let plan = planned.map_err(|err| interrupted(err, &provider))?;
    check_scope(&plan, cli)?;

    let mut report = new_report(args, plan);
    let ended = proceed(args, &provider, &mut client, &mut report, cancel).await;
    if report.result == SetupResult::Done {
        for line in what_next(cfg, &report.plan.next) {
            output::hint(line);
        }
    }
    let _ = client.shutdown().await;
    if let (Err(_), SetupResult::Failed | SetupResult::Cancelled) = (&ended, report.result) {
        output::hint(way_on(args, cli, &report));
    }
    let printed = if args.json {
        print_json_data(&report)
    } else {
        Ok(())
    };
    ended.and(printed).map(|()| 0)
}

/// What the options ask for. Every name is checked before the provider starts.
fn new_spec(args: &SetupArgs, account: Option<String>) -> Result<SetupSpec> {
    let mut spec = SetupSpec::setup(account, args.backends.clone());
    spec.spaces.clone_from(&args.spaces);
    spec.space_region.clone_from(&args.space_region);
    let access = args.space_access.iter().map(|text| text.parse());
    spec.space_access = access.collect::<Result<Vec<SpaceAccess>>>()?;
    spec.validate()?;
    Ok(spec)
}

/// The only account in which anything may happen, by the option or the configuration.
fn pinned_account(
    args: &SetupArgs,
    cfg: &ParsedConfig,
    provider: &PluginName,
) -> Result<Option<String>> {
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
    match (&args.account, configured) {
        (Some(asked), Some(configured)) if *asked != configured => Err(refused(format!(
            "--account {asked} is not the account_id {configured} in [providers.{provider}]"
        ))),
        (Some(asked), _) => Ok(Some(asked.clone())),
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

fn interrupted(err: Error, provider: &PluginName) -> Error {
    match err {
        Error::UserAborted => Error::NodeWaitCancelled {
            node: format!("setup of provider '{provider}'"),
        },
        other => other,
    }
}

fn new_report(args: &SetupArgs, plan: SetupPlan) -> SetupReport {
    let waiting = |step: &SetupStep| {
        let state = SetupStepState::NotStarted;
        SetupStepOutcome::new(step.id.as_str(), state, None)
    };
    SetupReport {
        direction: SetupDirection::Setup,
        dry_run: args.dry_run,
        result: SetupResult::Planned,
        outcomes: plan.changes().map(waiting).collect(),
        plan,
    }
}

/// Print the plan: one line for each step, with columns for what happens to which resource.
fn show(plan: &SetupPlan, provider: &PluginName, to: Results) -> Result<()> {
    to.line(format_args!(
        "setup of provider '{provider}' in {}, as {}",
        plan.scope, plan.caller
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
    args: &SetupArgs,
    provider: &PluginName,
    steps: &mut impl Steps,
    report: &mut SetupReport,
    cancel: &CancellationToken,
) -> Result<()> {
    let to = if args.dry_run {
        Results::beside(args.json)
    } else {
        Results::Stderr
    };
    show(&report.plan, provider, to)?;
    let conflicts = report.plan.conflicts().count();
    if conflicts > 0 {
        report.result = SetupResult::Conflict;
        return Err(refused(format!(
            "nothing was changed, because the plan has {}: see there what each needs",
            counted(conflicts, "conflict")
        )));
    }
    if args.dry_run {
        output::hint("dry run: nothing was changed");
        return Ok(());
    }
    let (changes, scope) = (report.outcomes.len(), report.plan.scope.clone());
    if changes > 0 {
        if !args.yes {
            consent(changes, &scope, provider, report, cancel).await?;
        }
        let applied = apply(steps, provider, report, cancel).await;
        applied.map_err(|err| interrupted(err, provider))?;
    }
    report.result = SetupResult::Done;
    let made = match changes {
        0 => "everything was in place, nothing was changed".to_owned(),
        _ => format!("{} made", counted(changes, "change")),
    };
    Results::beside(args.json).line(format_args!(
        "provider '{provider}' is set up in {scope}: {made}"
    ))
}

/// What the provider says about the time after the setup, and first the file that it calls the
/// configuration file of kleya. Only this program knows which one that is.
fn what_next(cfg: &ParsedConfig, next: &[String]) -> Vec<String> {
    if next.is_empty() {
        return Vec::new();
    }
    let file = quoted(&file_to_edit(cfg.file.as_deref()));
    let option = unusual_file(cfg).map_or_else(String::new, |_| {
        format!(", which other commands read only with --config {file} or KLEYA_CONFIG")
    });
    let named = format!("the configuration file of kleya is {file}{option}");
    std::iter::once(named).chain(next.iter().cloned()).collect()
}

fn counted(count: usize, what: &str) -> String {
    let plural = if count == 1 { "" } else { "s" };
    format!("{count} {what}{plural}")
}

/// Ask before anything is changed.
async fn consent(
    changes: usize,
    scope: &str,
    provider: &PluginName,
    report: &mut SetupReport,
    cancel: &CancellationToken,
) -> Result<()> {
    assert!(changes > 0, "there is nothing to ask about");
    if !can_ask() {
        return Err(refused(
            "nothing was changed: without a terminal nobody can be asked. Look at the plan, and \
             add --yes and --account ID",
        ));
    }
    // An answer to something else is no consent to this.
    discard_typed_ahead()?;
    let changes = counted(changes, "change");
    let question = format!("make {changes} in {scope} with provider '{provider}'?");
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
            Err(interrupted(Error::UserAborted, provider))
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

/// What is there after a step that did not end well, and the command that goes on.
fn way_on(args: &SetupArgs, cli: &Cli, report: &SetupReport) -> String {
    let done = |outcome: &&SetupStepOutcome| outcome.state == SetupStepState::Done;
    let done = report.outcomes.iter().filter(done).count();
    format!(
        "{done} of {} are made, and they stay. To plan again from what exists and go on, run: {}",
        counted(report.outcomes.len(), "change"),
        repeated(args, cli)
    )
}

/// This command once more, for a shell.
fn repeated(args: &SetupArgs, cli: &Cli) -> String {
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
    add("node provider setup", Some(&args.provider));
    for backend in &args.backends {
        add("--backend", Some(backend));
    }
    for space in &args.spaces {
        add("--space", Some(space));
    }
    add("--space-region", args.space_region.as_ref());
    for access in &args.space_access {
        add("--space-access", Some(access));
    }
    add("--account", args.account.as_ref());
    for (flag, given) in [("--yes", args.yes), ("--json", args.json)] {
        if given {
            words.push(flag.to_owned());
        }
    }
    words.join(" ")
}

#[cfg(test)]
#[path = "setup_tests.rs"]
mod tests;
