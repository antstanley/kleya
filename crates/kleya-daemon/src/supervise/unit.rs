//! One unit: a task that starts its program, watches it, starts it again and stops it.

use super::{account::Account, hook, log::Log};
use kleya_core::limits::{SUPERVISE_RESTART_SECONDS, SUPERVISE_STEADY_SECONDS};
use kleya_ipc::supervise::{RestartPolicy, SuperviseState, SuperviseUnit, UnitName};
use rustix::process::{kill_process, kill_process_group, Pid, Signal};
use std::{
    fmt,
    future::Future,
    process::ExitStatus,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    process::Child,
    sync::{mpsc, oneshot, watch},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

const RESTART_PAUSE: Duration = Duration::from_secs(SUPERVISE_RESTART_SECONDS);
const STEADY: Duration = Duration::from_secs(SUPERVISE_STEADY_SECONDS);
/// Step in which the time that a unit has to stop is counted.
const STOP_STEP: Duration = Duration::from_secs(1);

/// A unit, or one instance of a template.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct UnitId {
    pub(super) name: UnitName,
    pub(super) instance: Option<String>,
}

impl fmt::Display for UnitId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.name)?;
        self.instance
            .iter()
            .try_for_each(|name| write!(f, "@{name}"))
    }
}

type Answer = oneshot::Sender<SuperviseState>;

/// The way to the task of a unit.
pub(super) struct Handle {
    orders: mpsc::UnboundedSender<Answer>,
    state: watch::Receiver<SuperviseState>,
    stop: CancellationToken,
    task: Option<JoinHandle<()>>,
}

impl Handle {
    /// Make a unit that is stopped until the first restart.
    pub(super) fn new(id: UnitId, unit: SuperviseUnit, account: Arc<Account>, log: Log) -> Self {
        let (orders, ordered) = mpsc::unbounded_channel();
        let (state, seen) = watch::channel(SuperviseState::Stopped);
        let stop = CancellationToken::new();
        let runner = Runner {
            id,
            unit,
            account,
            log,
            state,
            orders: ordered,
            stop: stop.clone(),
            failures: 0,
        };
        Self {
            orders,
            state: seen,
            stop,
            task: Some(tokio::spawn(runner.run())),
        }
    }

    pub(super) fn state(&self) -> SuperviseState {
        *self.state.borrow()
    }

    /// Order a restart. The unit answers when it runs again or could not be started.
    pub(super) fn restart(&self) -> oneshot::Receiver<SuperviseState> {
        let (answer, answered) = oneshot::channel();
        // If the unit has stopped for good, the answer is dropped with the order.
        let _ = self.orders.send(answer);
        answered
    }

    /// Begin to stop the unit for good. Returns the wait for its end, but only once.
    pub(super) fn stop(&mut self) -> Option<impl Future<Output = ()> + 'static> {
        self.stop.cancel();
        let task = self.task.take()?;
        Some(async move {
            if let Err(error) = task.await {
                tracing::error!("the task of a unit has failed: {error}");
            }
        })
    }
}

/// Why a program does not run any more.
enum Ended {
    /// The unit stops for good.
    ForGood,
    /// Somebody wants a restart.
    Ordered(Answer),
    /// By itself, with status 0.
    Clean,
    Failed(String),
}

struct Runner {
    id: UnitId,
    unit: SuperviseUnit,
    account: Arc<Account>,
    log: Log,
    state: watch::Sender<SuperviseState>,
    orders: mpsc::UnboundedReceiver<Answer>,
    stop: CancellationToken,
    /// Failures in a row, each after less than [`STEADY`].
    failures: u32,
}

impl Runner {
    async fn run(mut self) {
        let mut answers = Vec::new();
        // Nothing but an order starts the unit while there is no pause.
        let mut pause = None;
        while !self.stop.is_cancelled() {
            if answers.is_empty() {
                tokio::select! {
                    biased;
                    () = self.stop.cancelled() => break,
                    order = self.orders.recv() => answers.extend(order),
                    () = wait(pause) => {}
                }
            }
            // One start answers everybody who has asked for one meanwhile.
            while let Ok(order) = self.orders.try_recv() {
                answers.push(order);
            }
            let begun = Instant::now();
            let ended = match self.start().await {
                Ok(child) => {
                    self.state.send_replace(SuperviseState::Running);
                    tell(&mut answers, SuperviseState::Running);
                    self.watch(child).await
                }
                Err(reason) => {
                    self.state.send_replace(SuperviseState::Waiting);
                    tell(&mut answers, SuperviseState::Failed);
                    Ended::Failed(reason)
                }
            };
            pause = self.settle(ended, begun.elapsed().as_secs(), &mut answers);
        }
        self.state.send_replace(SuperviseState::Stopped);
    }

    /// Decide what follows the end of the program. Returns the pause before the next start, if
    /// one follows without an order.
    fn settle(&mut self, ended: Ended, ran: u64, answers: &mut Vec<Answer>) -> Option<Duration> {
        let (state, pause) = match ended {
            Ended::ForGood => (SuperviseState::Stopped, None),
            Ended::Ordered(answer) => {
                answers.push(answer);
                self.failures = 0;
                (SuperviseState::Waiting, None)
            }
            Ended::Clean => {
                self.failures = 0;
                self.say(&format!("{} has ended and stays so", self.id));
                (SuperviseState::Stopped, None)
            }
            Ended::Failed(reason) => {
                self.failures = self.failures.saturating_add(1);
                let again = self.unit.restart == RestartPolicy::OnFailure;
                self.report(&reason, ran, again);
                if again {
                    (SuperviseState::Waiting, Some(RESTART_PAUSE))
                } else {
                    (SuperviseState::Stopped, None)
                }
            }
        };
        self.state.send_replace(state);
        pause
    }

    /// Say why the unit has failed. A unit that fails again and again would fill the log of the
    /// container, so that one has the 1st, 2nd, 4th, 8th failure in a row, and so on.
    fn report(&self, reason: &str, ran: u64, again: bool) {
        let next = if again {
            format!("it starts again in {} s", RESTART_PAUSE.as_secs())
        } else {
            "it stays stopped".to_owned()
        };
        self.log.note(&format!("{reason} after {ran} s; {next}"));
        if self.failures.is_power_of_two() {
            let (id, count, place) = (&self.id, self.failures, self.log.place());
            tracing::warn!(
                "{id} has failed after {ran} s: {reason}; failures in a row: {count}; {next}; \
                 {place}"
            );
        }
    }

    fn say(&self, text: &str) {
        self.log.note(text);
        tracing::info!("{text}");
    }

    /// Start the program, after the hook that prepares it.
    async fn start(&self) -> Result<Child, String> {
        if let Some(hook) = &self.unit.pre_start {
            tokio::select! {
                biased;
                () = self.stop.cancelled() => return Err("the supervisor stops".into()),
                done = hook::run(hook, &self.account, &self.log) => done?,
            }
        }
        let argv = self.unit.argv_for(self.id.instance.as_deref());
        let cannot = |e| {
            let home = self.account.home.display();
            format!("{} cannot be started in {home}: {e}", argv[0])
        };
        let mut command = self.account.command(&argv[0]);
        let (stdout, stderr) = self.log.streams().map_err(cannot)?;
        command
            .args(&argv[1..])
            .envs(&self.unit.environment)
            .stdout(stdout)
            .stderr(stderr);
        let child = command.spawn().map_err(cannot)?;
        if self.failures == 0 {
            let process = child.id().unwrap_or_default();
            self.say(&format!("{} has started as process {process}", self.id));
        }
        Ok(child)
    }

    /// Wait for the end of the program, whoever causes it.
    async fn watch(&mut self, mut child: Child) -> Ended {
        loop {
            let recovers = (self.failures > 0).then_some(STEADY);
            tokio::select! {
                biased;
                status = child.wait() => return self.judge(status).await,
                () = self.stop.cancelled() => {
                    self.state.send_replace(SuperviseState::Stopped);
                    self.end(&mut child).await;
                    return Ended::ForGood;
                }
                Some(order) = self.orders.recv() => {
                    self.state.send_replace(SuperviseState::Waiting);
                    self.end(&mut child).await;
                    return Ended::Ordered(order);
                }
                () = wait(recovers) => {
                    self.failures = 0;
                    self.say(&format!("{} runs again for {} s", self.id, STEADY.as_secs()));
                }
            }
        }
    }

    /// Whether a program that has ended by itself has failed. Its hook may say so too.
    async fn judge(&self, status: std::io::Result<ExitStatus>) -> Ended {
        self.state.send_replace(SuperviseState::Waiting);
        let hook = match &self.unit.post_stop {
            Some(hook) => tokio::select! {
                biased;
                () = self.stop.cancelled() => return Ended::ForGood,
                done = hook::run(hook, &self.account, &self.log) => done,
            },
            None => Ok(()),
        };
        match status {
            Ok(status) if !status.success() => Ended::Failed(format!("it ended with {status}")),
            Err(error) => Ended::Failed(format!("its end is unknown: {error}")),
            Ok(_) => hook.map_or_else(Ended::Failed, |()| Ended::Clean),
        }
    }

    /// End the program with `SIGTERM`, and with `SIGKILL` when its time is over.
    async fn end(&self, child: &mut Child) {
        let Some(process) = process_of(child) else {
            return;
        };
        let seconds = self.unit.stop_seconds;
        if seconds > 0 {
            self.signal_failed("SIGTERM", kill_process(process, Signal::TERM));
            let status = counted_wait(seconds, child.wait()).await;
            if let Some(status) = status {
                let how = status.map_or_else(|e| e.to_string(), |status| status.to_string());
                self.say(&format!("{} has stopped with {how}", self.id));
                return;
            }
            let id = &self.id;
            self.log
                .note("it is killed, because its time to stop is over");
            tracing::warn!("{id} is killed: it did not stop within {seconds} s");
        }
        // It has not been waited for, so its number still belongs to it and to its group.
        self.signal_failed("SIGKILL", kill_process_group(process, Signal::KILL));
        if counted_wait(1, child.wait()).await.is_none() {
            tracing::error!("{} is still there after SIGKILL", self.id);
        }
    }

    fn signal_failed(&self, signal: &str, sent: rustix::io::Result<()>) {
        if let Err(error) = sent {
            tracing::error!("cannot send {signal} to {}: {error}", self.id);
        }
    }
}

fn process_of(child: &Child) -> Option<Pid> {
    let id = i32::try_from(child.id()?).ok()?;
    Pid::from_raw(id)
}

fn tell(answers: &mut Vec<Answer>, state: SuperviseState) {
    for answer in answers.drain(..) {
        // Whoever asked may have gone.
        let _ = answer.send(state);
    }
}

async fn wait(pause: Option<Duration>) {
    match pause {
        Some(pause) => tokio::time::sleep(pause).await,
        None => std::future::pending().await,
    }
}

/// Give `work` as many seconds as it can really use.
///
/// A container can be paused for hours. The clock goes on meanwhile, and a single deadline would
/// be over when it continues, so that a Space would be killed before it has stored anything.
/// Counted in steps, a pause costs one step at most.
async fn counted_wait<T>(seconds: u64, work: impl Future<Output = T>) -> Option<T> {
    assert!(seconds > 0);
    let mut work = std::pin::pin!(work);
    for _ in 0..seconds {
        tokio::select! {
            biased;
            done = &mut work => return Some(done),
            () = tokio::time::sleep(STOP_STEP) => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn the_time_to_stop_is_exact() {
        for (takes, done) in [(8_999, true), (9_999, true), (10_001, false)] {
            let work = tokio::time::sleep(Duration::from_millis(takes));
            assert_eq!(counted_wait(10, work).await.is_some(), done, "{takes} ms");
        }
    }

    /// The clock jumps by an hour, as in a container that was paused.
    #[tokio::test(start_paused = true)]
    async fn a_pause_costs_one_second_of_the_time_to_stop() {
        let begun = tokio::time::Instant::now();
        let work = async {
            tokio::time::sleep(Duration::from_millis(1_500)).await;
            tokio::time::advance(Duration::from_hours(1)).await;
            // What is left to do after the pause.
            tokio::time::sleep(Duration::from_secs(7)).await;
        };
        assert!(counted_wait(10, work).await.is_some());
        assert!(begun.elapsed() > Duration::from_hours(1));
    }

    #[test]
    fn instances_have_names_of_their_own() {
        let name = UnitName::new("kleya-spaced").unwrap();
        let id = |instance: Option<&str>| UnitId {
            name: name.clone(),
            instance: instance.map(Into::into),
        };
        assert_eq!(id(None).to_string(), "kleya-spaced");
        assert_eq!(id(Some("work")).to_string(), "kleya-spaced@work");
    }
}
