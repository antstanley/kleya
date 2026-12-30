//! `kleya task list`.

use super::unexpected;
use crate::{
    bus::{resolve_runtime_paths, KleyadBus},
    clap_args::Cli,
    envelope::{print_json_list, NodeTasks},
    interrupt::{told_apart, wait_or_cancel},
    library::Nodes,
    output, status,
};
use kleya_core::{
    limits::{
        NODES_ASKED_AT_ONCE, NODES_ASKED_SECONDS, TASKS_KEPT_MAX, TASKS_RUNNING_MAX,
        TASK_PROGRAM_CHARS_SHOWN,
    },
    util::shell_word,
    Error, ParsedConfig, Result,
};
use kleya_ipc::HostBinding;
use node_core::{NodeFrame, NodeRequest, TaskNote, TaskState, TaskStatus};
use std::{collections::BTreeMap, future::Future, io, sync::Arc, time::Duration};
use tokio::{sync::Semaphore, task::JoinSet};
use tokio_util::sync::CancellationToken;

/// Time that each Node has for all of its answers.
const ASKED: Duration = Duration::from_secs(NODES_ASKED_SECONDS);
/// What a Node can have.
const TASKS_MAX: usize = TASKS_RUNNING_MAX + TASKS_KEPT_MAX;
/// What stands in a column that has nothing to say.
const NONE: &str = "-";
/// Exit code if a Node did not answer.
const UNANSWERED: i32 = 74;
const COMMAND: &str = "kleya task list";

/// Print the tasks of the Nodes `handles`, or of all paired ones.
pub(super) async fn run(
    handles: &[String],
    json: bool,
    cli: &Cli,
    cfg: &ParsedConfig,
    cancel: &CancellationToken,
) -> Result<i32> {
    let nodes = if handles.is_empty() {
        Nodes::paired()?
    } else {
        let named = Nodes::named(handles, cli, cfg, cancel).await;
        named.map_err(|e| told_apart(e, COMMAND, cancel))?
    };
    let work = async {
        let nodes = nodes.into_vec();
        if !nodes.is_empty() {
            // Once, or each request would start a daemon of its own.
            drop(KleyadBus::connect_or_start(cfg, &resolve_runtime_paths()?).await?);
        }
        let cfg = cfg.clone();
        ask_all(nodes, move |binding| {
            let cfg = cfg.clone();
            async move { ask(&cfg, &binding).await }
        })
        .await
    };
    let answers = Box::pin(wait_or_cancel(COMMAND, cancel, work)).await?;
    let is_complete = answers.iter().all(|node| node.error.is_none());
    // On a thread of its own, because a reader that does not read on would hold up an interrupt.
    let printed = async {
        let printing = tokio::task::spawn_blocking(move || print(&answers, json));
        printing.await.map_err(|e| Error::Io(io::Error::other(e)))?
    };
    wait_or_cancel(COMMAND, cancel, printed).await?;
    Ok(if is_complete { 0 } else { UNANSWERED })
}

/// Ask every Node, at most [`NODES_ASKED_AT_ONCE`] at a time. The answers are in the order of the
/// Nodes, also of those that gave none.
async fn ask_all<F>(
    nodes: Vec<(String, HostBinding)>,
    ask: impl Fn(HostBinding) -> F,
) -> Result<Vec<NodeTasks>>
where
    F: Future<Output = Result<Vec<TaskStatus>>> + Send + 'static,
{
    let count = nodes.len();
    let places = Arc::new(Semaphore::new(NODES_ASKED_AT_ONCE));
    // They end when this is dropped, and with them their requests.
    let mut requests = JoinSet::new();
    for (index, (node, binding)) in nodes.into_iter().enumerate() {
        let (places, host_id) = (Arc::clone(&places), binding.host_id.clone());
        let asking = ask(binding);
        requests.spawn(async move {
            let _place = places.acquire_owned().await;
            let (tasks, error) = match tokio::time::timeout(ASKED, asking).await {
                Ok(Ok(tasks)) => (Some(tasks), None),
                Ok(Err(error)) => (None, Some(error.to_string())),
                Err(_) => {
                    let late = format!("did not answer within {NODES_ASKED_SECONDS} s");
                    (None, Some(late))
                }
            };
            let answer = NodeTasks {
                node,
                host_id,
                tasks,
                error,
            };
            (index, answer)
        });
    }
    let mut answers = BTreeMap::new();
    while let Some(ended) = requests.join_next().await {
        let (index, answer) = ended.map_err(|e| Error::Io(io::Error::other(e)))?;
        answers.insert(index, answer);
    }
    assert_eq!(answers.len(), count, "a Node is missing");
    Ok(answers.into_values().collect())
}

async fn ask(cfg: &ParsedConfig, binding: &HostBinding) -> Result<Vec<TaskStatus>> {
    let request = NodeRequest::TaskList {};
    let (mut bus, session_id, mut ctrl) = super::open(cfg, binding, request).await?;
    let mut tasks = Vec::new();
    loop {
        match ctrl.receive().await? {
            NodeFrame::Task { task } if tasks.len() < TASKS_MAX => tasks.push(task),
            NodeFrame::Task { .. } => {
                return Err(super::invalid(&format!("more than {TASKS_MAX} tasks")))
            }
            NodeFrame::Finished { .. } => break,
            other => return Err(unexpected(&other)),
        }
    }
    assert!(tasks.len() <= TASKS_MAX);
    let _ = bus.close_session(&session_id).await;
    Ok(tasks)
}

/// Print what the Nodes said, and on stderr which ones did not answer.
fn print(nodes: &[NodeTasks], json: bool) -> Result<()> {
    let shown = if json {
        print_json_list(nodes)
    } else {
        nodes.iter().try_for_each(print_tasks)
    };
    for node in nodes {
        if let Some(error) = &node.error {
            output::hint(format_args!("{}: {error}", node.node));
        }
    }
    shown
}

fn print_tasks(node: &NodeTasks) -> Result<()> {
    for task in node.tasks.iter().flatten() {
        let columns = columns(task);
        let [state, started, written, workspace, program] = &columns;
        output::row(&[
            &node.node, &task.id, state, started, written, workspace, program,
        ])?;
    }
    Ok(())
}

/// State, age, age of the last output, workspace and program.
fn columns(task: &TaskStatus) -> [String; 5] {
    let state = match (task.state, task.status) {
        (TaskState::Running, _) => "running".to_owned(),
        (TaskState::Ended, Some(status)) => format!("ended {status}"),
        (TaskState::Ended, None) => "ended".to_owned(),
        (TaskState::Lost, _) => "lost".to_owned(),
        (TaskState::Unknown, _) => "unknown".to_owned(),
    };
    let ago = |what: &str, seconds: Option<u64>| {
        seconds.map_or_else(|| NONE.to_owned(), |it| format!("{what} {} ago", age(it)))
    };
    let note = task.note.as_ref();
    [
        state,
        ago("started", task.started_seconds_ago),
        ago("output", task.output_seconds_ago),
        note.and_then(workspace).unwrap_or_else(|| NONE.to_owned()),
        note.map_or_else(|| NONE.to_owned(), program),
    ]
}

/// The largest unit of a time, such as `2h`.
fn age(seconds: u64) -> String {
    let whole = status::duration(seconds);
    let largest = whole.split(' ').next();
    largest.unwrap_or(&whole).to_owned()
}

fn workspace(note: &TaskNote) -> Option<String> {
    Some(format!("{}/{}", note.space.as_ref()?, note.ws.as_ref()?))
}

/// The program as it can be typed, with an ellipsis in place of what is too long.
fn program(note: &TaskNote) -> String {
    let words: Vec<String> = note
        .argv
        .as_slice()
        .iter()
        .map(|it| shell_word(it))
        .collect();
    let whole = words.join(" ");
    if whole.chars().count() <= TASK_PROGRAM_CHARS_SHOWN {
        return whole;
    }
    let kept = whole.chars().take(TASK_PROGRAM_CHARS_SHOWN - 1);
    let cut: String = kept.chain(['…']).collect();
    assert_eq!(cut.chars().count(), TASK_PROGRAM_CHARS_SHOWN);
    cut
}
