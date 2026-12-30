//! The wait of `kleya launch` for a Node that has just been started, and what it says meanwhile.

use crate::{
    bindings::BindingStore,
    bus::{resolve_runtime_paths, KleyadBus, RemoteAnswer, LOCAL_REVISION},
    caller::Kleya,
    exit_code::code_for,
    node_session::{mismatch_allowed, open_ready_session, revision_mismatch, NotReady, Refusal},
    output,
};
use kleya_core::{
    limits::{CLOUD_INIT_TIMEOUT_SECONDS, LAUNCH_PROGRESS_SECONDS, REMOTE_REASON_CHARS_MAX},
    util::abridged,
    Error, ParsedConfig, PluginName, Result,
};
use kleya_ipc::{BusErrorCode, CoreFrame, HostBinding, HostBindingState, RemoteCoreOptions};
use std::{fmt, future::Future, time::Duration};
use tokio::time::Instant;

const READY_BUDGET: Duration = Duration::from_secs(CLOUD_INIT_TIMEOUT_SECONDS);
const POLL_MIN: Duration = Duration::from_millis(200);
const POLL_MAX: Duration = Duration::from_secs(2);
const PROGRESS_INTERVAL: Duration = Duration::from_secs(LAUNCH_PROGRESS_SECONDS);

/// Why a launch waits before its first attempt has ended.
const UNANSWERED: &str = "it has not answered yet";
/// What a wait shows as long as nothing has ever connected. That is what a start looks like.
const BOOTING: &str = "the Node is still booting";

/// How often a wait looks whether a line is due.
const TELL_INTERVAL: Duration = Duration::from_secs(1);
const BUDGET_MINUTES: u64 = READY_BUDGET.as_secs() / 60;

const _: () = assert!(POLL_MAX.as_secs() < LAUNCH_PROGRESS_SECONDS);

/// A time since the start of the command.
struct Clock(Duration);

impl fmt::Display for Clock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let seconds = self.0.as_secs();
        write!(f, "{} min {} s", seconds / 60, seconds % 60)
    }
}

/// What is shown of a reason, which can come from another host.
fn shortened(reason: &str) -> String {
    abridged(reason, REMOTE_REASON_CHARS_MAX)
}

/// Decides when a wait gets a line. It takes the time as an argument.
#[derive(Debug, Default)]
struct WaitReport {
    /// The reasons printed in the last [`PROGRESS_INTERVAL`], with their times.
    printed: Vec<(String, Duration)>,
}

impl WaitReport {
    /// The line for `reason` at `elapsed`, or `None` if it had one in the last
    /// [`PROGRESS_INTERVAL`]. So two reasons that alternate cannot fill the screen, and a wait is
    /// never silent for longer than that.
    fn line(&mut self, elapsed: Duration, reason: &str) -> Option<String> {
        let recent = |at: &Duration| elapsed.saturating_sub(*at) < PROGRESS_INTERVAL;
        self.printed.retain(|(_, at)| recent(at));
        if self.printed.iter().any(|(printed, _)| *printed == reason) {
            return None;
        }
        let line = format!("waiting: {}; {reason}", Clock(elapsed));
        self.said(reason, elapsed);
        Some(line)
    }

    /// Note that a line has just given `reason`.
    fn said(&mut self, reason: &str, elapsed: Duration) {
        self.printed.push((reason.to_owned(), elapsed));
    }
}

/// What a launch has printed and how long it may still wait.
pub(crate) struct Progress {
    started: Instant,
    deadline: Instant,
    report: WaitReport,
    /// Why the last attempt failed.
    reason: Option<String>,
    /// Whether `reason` is only that the Node has not come up yet.
    is_booting: bool,
}

impl Progress {
    /// Say that the Node of a command that began at `started` runs, and begin the wait for it.
    pub(crate) fn node_runs(started: Instant) -> Self {
        output::hint(format_args!(
            "running: {}; waiting for the Node to connect, for at most {BUDGET_MINUTES} min",
            Clock(started.elapsed()),
        ));
        let mut progress = Self {
            started,
            deadline: Instant::now() + READY_BUDGET,
            report: WaitReport::default(),
            reason: None,
            is_booting: false,
        };
        progress.begin_stage();
        progress
    }

    /// Forget the last reason. The line of the new stage counts as one, so the first attempt gets
    /// its own only if it takes longer than [`PROGRESS_INTERVAL`].
    fn begin_stage(&mut self) {
        self.reason = None;
        self.is_booting = false;
        self.report.said(UNANSWERED, self.started.elapsed());
    }

    /// Say that the Node is paired, and begin the wait for its bootstrap.
    fn node_is_paired(&mut self) {
        output::hint(format_args!(
            "paired: {}; waiting until the Node is ready",
            Clock(self.started.elapsed())
        ));
        self.begin_stage();
    }

    fn failed(&mut self, reason: &str) {
        self.is_booting = false;
        self.reason = Some(shortened(reason));
        self.tell();
    }

    /// Note that no connection has been there yet. `reason` is what the end of the wait names.
    fn still_boots(&mut self, reason: &str) {
        self.is_booting = true;
        self.reason = Some(shortened(reason));
        self.tell();
    }

    /// Print why the launch still waits, if it is time for that.
    fn tell(&mut self) {
        let reason = if self.is_booting {
            BOOTING
        } else {
            self.reason.as_deref().unwrap_or(UNANSWERED)
        };
        if let Some(line) = self.report.line(self.started.elapsed(), reason) {
            output::hint(line);
        }
    }

    /// Why the launch still waits.
    fn last_reason(&self) -> &str {
        self.reason.as_deref().unwrap_or(UNANSWERED)
    }

    /// Run one attempt, for no longer than the budget lasts. `None` if that is used up.
    async fn attempt<T>(&mut self, attempt: impl Future<Output = T>) -> Option<T> {
        let mut attempt = std::pin::pin!(attempt);
        loop {
            tokio::select! {
                biased;
                () = tokio::time::sleep_until(self.deadline) => return None,
                done = &mut attempt => return Some(done),
                () = tokio::time::sleep(TELL_INTERVAL) => self.tell(),
            }
        }
    }
}

/// The pause between two attempts.
struct Pause(Duration);

impl Pause {
    async fn wait(&mut self) {
        assert!(self.0 >= POLL_MIN && self.0 <= POLL_MAX);
        let pause = self.0;
        self.0 = (pause * 2).min(POLL_MAX);
        tokio::time::sleep(pause).await;
    }
}

/// Why a launch does not wait any longer. The Node keeps running.
#[derive(Debug)]
pub(crate) enum WaitEnd {
    /// This host cannot go on.
    Failed(Error),
    /// Waiting is useless or has taken too long.
    GaveUp {
        error: Error,
        /// Whether `kleya node exec` can reach the Node.
        can_examine: bool,
        /// What else can be the reason, which nobody on this host can find out.
        possible_cause: Option<String>,
    },
}

impl From<Error> for WaitEnd {
    fn from(error: Error) -> Self {
        Self::Failed(error)
    }
}

/// Say why the launch gave up and what can be done, and return the exit code.
pub(crate) fn explain(
    error: &Error,
    (handle, provider): (&str, &PluginName),
    can_examine: bool,
    possible_cause: Option<&str>,
) -> i32 {
    // The reason comes first, so it is not left to `main`.
    tracing::error!(error = %error);
    if let Some(cause) = possible_cause {
        output::hint(cause);
    }
    if can_examine {
        output::hint(format_args!(
            "see its log with: {Kleya} node exec {handle} --ignore-readiness -- \
             sudo tail -n 50 /var/log/cloud-init-output.log"
        ));
    }
    output::hint(format_args!(
        "end it with: {Kleya} terminate {handle} --provider {provider}"
    ));
    let code = code_for(error);
    assert_ne!(code, 0);
    code
}

/// Pair with the Node of `pending`, and wait until it is ready. An interrupt drops this wherever
/// it waits.
pub(crate) async fn pair_and_wait(
    cfg: &ParsedConfig,
    store: &BindingStore,
    pending: HostBinding,
    provider_config: serde_json::Value,
    alias: &str,
    progress: &mut Progress,
) -> std::result::Result<HostBinding, WaitEnd> {
    assert_eq!(pending.state, HostBindingState::Pending);
    let (binding, revision) = pair(cfg, &pending, &provider_config, progress).await?;
    // The name is its own since the launch, or `alias` is its ID.
    store.save(&binding, Some(alias))?;
    if revision != LOCAL_REVISION && !mismatch_allowed() {
        return Err(WaitEnd::GaveUp {
            error: revision_mismatch("kleyad", &binding.host_id, &revision, LOCAL_REVISION),
            can_examine: false,
            possible_cause: None,
        });
    }
    progress.node_is_paired();
    wait_ready(cfg, &binding, progress).await?;
    Ok(binding)
}

/// A connection to the local `kleyad` for a wait that says itself what it waits for.
async fn quiet_bus(cfg: &ParsedConfig) -> Result<KleyadBus> {
    let mut bus = KleyadBus::connect_or_start(cfg, &resolve_runtime_paths()?).await?;
    bus.announces_waits = false;
    Ok(bus)
}

/// Repeat the enrollment until it succeeds. Return the paired binding and the revision of the
/// `kleyad` on the Node.
async fn pair(
    cfg: &ParsedConfig,
    pending: &HostBinding,
    provider_config: &serde_json::Value,
    progress: &mut Progress,
) -> std::result::Result<(HostBinding, String), WaitEnd> {
    let mut pause = Pause(POLL_MIN);
    let mut was_connected = false;
    loop {
        let Some(bus) = progress.attempt(quiet_bus(cfg)).await else {
            return Err(never_connected(progress.last_reason(), provider_config));
        };
        let mut bus = bus?;
        let options = RemoteCoreOptions {
            provider_config: Some(provider_config.clone()),
            // `kleya node update` needs a paired Node.
            allow_revision_mismatch: true,
            ..RemoteCoreOptions::default()
        };
        let asked = bus.try_remote_core(pending.clone(), CoreFrame::Park, options);
        let Some(answer) = progress.attempt(asked).await else {
            return Err(never_connected(progress.last_reason(), provider_config));
        };
        match answer {
            Ok(Ok(answer)) => match paired(answer) {
                Ok(paired) => return Ok(paired),
                Err(reason) => {
                    was_connected = true;
                    progress.failed(&reason);
                }
            },
            Ok(Err(failure)) if failure.code == BusErrorCode::NoAnswer && !was_connected => {
                progress.still_boots(&failure.reason);
            }
            Ok(Err(failure)) => {
                // Only a Node that was reached can leave a request without its answer.
                was_connected |= failure.code == BusErrorCode::Stale;
                progress.failed(&failure.reason);
            }
            Err(error) => progress.failed(&error.to_string()),
        }
        pause.wait().await;
    }
}

/// The binding and the revision in the answer of a Node that is now paired, or why it is not.
fn paired(answer: RemoteAnswer) -> std::result::Result<(HostBinding, String), String> {
    match (answer.binding, answer.frame) {
        (Some(binding), _) if binding.state == HostBindingState::Paired => {
            Ok((binding, answer.node_revision))
        }
        (_, CoreFrame::Error { reason, .. }) => Err(reason),
        _ => Err("the Node answered, but it is not paired yet".into()),
    }
}

fn never_connected(last: &str, provider_config: &serde_json::Value) -> WaitEnd {
    let status = format!("the Node did not connect within {BUDGET_MINUTES} min: {last}");
    WaitEnd::GaveUp {
        error: Error::CloudInitFailed { status },
        can_examine: false,
        possible_cause: program_in_s3(provider_config).map(unreadable_programs),
    }
}

/// A program that the Node downloads from a bucket with its own rights, before it can connect.
fn program_in_s3(provider_config: &serde_json::Value) -> Option<&str> {
    let systems = provider_config.get("artifacts")?.as_object()?;
    let programs = systems.values().filter_map(serde_json::Value::as_object);
    let mut urls = programs.flat_map(|it| it.values().filter_map(|pin| pin.get("url")?.as_str()));
    urls.find(|url| url.starts_with("s3://"))
}

/// The Node cannot say this, because its `kleyad` is one of these programs. This host would need
/// more rights to know it. It does not know the architecture of the Node either, and `url` can be
/// for the other one.
fn unreadable_programs(url: &str) -> String {
    format!(
        "the configuration names programs in S3, such as {url}. If this Node needs one that the \
         role of its instance profile may not read (s3:GetObject), its bootstrap has failed. The \
         console output of the instance shows the error"
    )
}

/// Ask the paired Node until it is ready.
async fn wait_ready(
    cfg: &ParsedConfig,
    binding: &HostBinding,
    progress: &mut Progress,
) -> std::result::Result<(), WaitEnd> {
    assert_eq!(binding.state, HostBindingState::Paired);
    let mut pause = Pause(POLL_MIN);
    loop {
        let opened = async {
            let bus = quiet_bus(cfg).await.map_err(WaitEnd::Failed)?;
            Ok(Box::pin(open_ready_session(bus, binding)).await)
        };
        let opened: Option<std::result::Result<_, WaitEnd>> = progress.attempt(opened).await;
        let refusal = match opened.transpose()? {
            Some(Ok((mut bus, session_id, _ctrl))) => {
                let _ = bus.close_session(&session_id).await;
                return Ok(());
            }
            Some(Err(refusal)) => refusal,
            None => return Err(never_ready(progress.last_reason().to_owned())),
        };
        let reason = keep_waiting(refusal)?;
        progress.failed(&reason);
        pause.wait().await;
    }
}

/// Why the Node has to be asked again, or the end of the wait if that is useless.
fn keep_waiting(refusal: Refusal) -> std::result::Result<String, WaitEnd> {
    match refusal {
        Refusal::NotReady(refusal) if refusal.is_final => Err(never_ready(refusal.reason)),
        Refusal::NotReady(refusal) => Ok(refusal.reason),
        Refusal::Failed(error @ Error::RevisionMismatch { .. }) => Err(WaitEnd::GaveUp {
            error,
            can_examine: false,
            possible_cause: None,
        }),
        Refusal::Failed(error) => Ok(error.to_string()),
    }
}

fn never_ready(reason: String) -> WaitEnd {
    let refusal = NotReady {
        reason,
        is_final: true,
    };
    WaitEnd::GaveUp {
        error: Refusal::NotReady(refusal).into(),
        can_examine: true,
        possible_cause: None,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    const fn at(seconds: u64) -> Duration {
        Duration::from_secs(seconds)
    }

    #[test]
    fn a_reason_is_repeated_after_a_minute() {
        assert_eq!(LAUNCH_PROGRESS_SECONDS, 60);
        for (seconds, repeated) in [(59, false), (60, true), (61, true)] {
            let mut report = WaitReport::default();
            let first = report.line(at(101), "stage 'init'");
            assert_eq!(first.unwrap(), "waiting: 1 min 41 s; stage 'init'");
            let second = report.line(at(101 + seconds), "stage 'init'");
            assert_eq!(second.is_some(), repeated, "{seconds} s");
        }
    }

    #[test]
    fn a_new_reason_is_printed_at_once_and_alternating_ones_are_not_repeated() {
        let mut report = WaitReport::default();
        let mut lines = Vec::new();
        for second in 0..120 {
            let reason = if second % 2 == 0 { "even" } else { "odd" };
            lines.extend(report.line(at(second), reason));
        }
        let expected = [
            "waiting: 0 min 0 s; even",
            "waiting: 0 min 1 s; odd",
            "waiting: 1 min 0 s; even",
            "waiting: 1 min 1 s; odd",
        ];
        assert_eq!(lines, expected);
        assert_eq!(report.printed.len(), 2);
    }

    #[test]
    fn a_reason_is_cut_at_its_limit() {
        for (chars, shown) in [(199, 199), (200, 200), (201, 200)] {
            assert_eq!(shortened(&"é".repeat(chars)).chars().count(), shown);
        }
    }

    fn progress() -> Progress {
        Progress {
            started: Instant::now(),
            deadline: Instant::now() + READY_BUDGET,
            report: WaitReport::default(),
            reason: None,
            is_booting: false,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_node_that_boots_is_no_error_until_the_wait_ends() {
        let shown = |progress: &Progress| progress.report.printed.last().unwrap().0.clone();
        let mut progress = progress();
        progress.still_boots("no connection");
        assert_eq!(shown(&progress), BOOTING);
        assert_eq!(progress.last_reason(), "no connection");
        progress.failed("no route");
        assert_eq!(shown(&progress), "no route");
        progress.still_boots("no connection");
        progress.node_is_paired();
        assert_eq!(shown(&progress), UNANSWERED);
        assert_eq!(progress.last_reason(), UNANSWERED);
    }

    #[tokio::test(start_paused = true)]
    async fn a_node_cannot_hold_an_attempt_beyond_the_budget() {
        for (seconds, ends) in [(899, true), (900, false), (901, false)] {
            let mut progress = progress();
            let answer = tokio::time::sleep(at(seconds));
            let answered = progress.attempt(answer).await;
            assert_eq!(answered.is_some(), ends, "{seconds} s");
            assert!(progress.started.elapsed() <= at(900));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_long_attempt_does_not_silence_the_wait() {
        let mut progress = progress();
        progress.failed("no answer");
        let long = tokio::time::sleep(at(90));
        assert!(progress.attempt(long).await.is_some());
        let last = progress.report.printed.last().unwrap();
        assert!(last.1 >= at(60) && last.1 < at(62), "{last:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_node_that_never_answers_does_not_silence_the_wait() {
        let mut progress = Progress::node_runs(Instant::now());
        for paired in [false, true] {
            if paired {
                progress.node_is_paired();
            }
            let began = progress.started.elapsed();
            for (seconds, lines) in [(58, 0), (4, 1)] {
                let slow = tokio::time::sleep(at(seconds));
                assert!(progress.attempt(slow).await.is_some());
                let printed = progress.report.printed.iter();
                let later = printed.filter(|(_, time)| *time > began).count();
                assert_eq!(later, lines, "{paired} {seconds}");
            }
        }
    }

    #[test]
    fn only_a_final_refusal_or_another_version_ends_the_wait() {
        let not_ready = |is_final| {
            let reason = "stage 'final'".to_owned();
            keep_waiting(Refusal::NotReady(NotReady { reason, is_final }))
        };
        assert_eq!(not_ready(false).unwrap(), "stage 'final'");
        let gave_up = |end| match end {
            WaitEnd::GaveUp {
                error, can_examine, ..
            } => (error.to_string(), code_for(&error), can_examine),
            WaitEnd::Failed(error) => panic!("{error}"),
        };
        let text = "the Node is not ready: stage 'final'".to_owned();
        assert_eq!(gave_up(not_ready(true).unwrap_err()), (text, 8, true));
        let mismatch = revision_mismatch("kleya-noded", "box-1", "a", "b");
        let ended = keep_waiting(Refusal::Failed(mismatch)).unwrap_err();
        let (_, code, can_examine) = gave_up(ended);
        assert_eq!((code, can_examine), (74, false));
        let lost = Error::Io(std::io::Error::other("lost"));
        assert!(keep_waiting(Refusal::Failed(lost))
            .unwrap()
            .contains("lost"));
        let text = "the Node did not connect within 15 min: no route".to_owned();
        let ended = never_connected("no route", &serde_json::json!({}));
        assert_eq!(gave_up(ended), (text, 8, false));
    }

    #[test]
    fn a_node_that_never_connects_may_not_have_been_able_to_read_its_programs() {
        let cause = |config: serde_json::Value| match never_connected("no route", &config) {
            WaitEnd::GaveUp { possible_cause, .. } => possible_cause,
            WaitEnd::Failed(error) => panic!("{error}"),
        };
        let pins = |kleyad: &str, kleya: &str| {
            let pin = |url: &str| serde_json::json!({ "url": url, "sha256": "00" });
            let programs = serde_json::json!({ "kleyad": pin(kleyad), "kleya": pin(kleya) });
            serde_json::json!({ "artifacts": { "arm64": programs } })
        };
        let (public, private) = ("https://host/kleya", "s3://bucket/kleya");
        for (kleyad, kleya) in [(private, private), (private, public), (public, private)] {
            let said = cause(pins(kleyad, kleya)).unwrap();
            assert!(said.contains(private), "{said}");
            assert!(said.contains("s3:GetObject") && said.contains("console output"));
            assert!(said.contains("If this Node needs one"), "{said}");
        }
        for config in [
            pins(public, public),
            serde_json::json!({}),
            serde_json::json!({ "artifacts": {} }),
            serde_json::json!({ "artifacts": "s3://bucket", "region": "s3://bucket" }),
            serde_json::json!({ "artifacts": { "arm64": { "kleyad": { "url": 1 } } } }),
            serde_json::Value::Null,
        ] {
            assert_eq!(cause(config.clone()), None, "{config}");
        }
    }
}
