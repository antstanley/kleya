//! `kleya-noded` binary entry point.
//!
//! Closes inherited descriptors above stderr before constructing the Tokio runtime.

use clap::{Parser, Subcommand, ValueEnum};
use kleya_core::display_text::{escape_panics, EscapedWriter};
use node_core::{NodeDaemonConfig, NodeReadinessProbe, TaskId};
use node_daemon::{
    bus::{run_node_daemon, NodeDaemonOptions},
    programs,
    storage::read_bounded,
    task::{supervise, SupervisorOptions},
    tasks::launch::{TaskStarter, TASK_COMMAND},
    LOCAL_REVISION,
};
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};
use tokio::{
    runtime::{Builder, Runtime},
    signal::unix::{signal, SignalKind},
};
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(
    name = "kleya-noded",
    version,
    about = "Kleya remote compute execution capability daemon"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum ReadinessArg {
    CloudInit,
    Immediate,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Connect to local `kleyad` and serve `kleya/node/1` sessions.
    Serve {
        /// Optional JSON `NodeDaemonConfig` path (e.g. `/etc/kleya/noded.json`).
        #[arg(long)]
        config: Option<PathBuf>,
        /// Override private state directory.
        #[arg(long)]
        state_dir: Option<PathBuf>,
        /// Override `kleyad` runtime socket directory.
        #[arg(long)]
        run_dir: Option<PathBuf>,
        /// Override explicit `kleyad.sock` path.
        #[arg(long)]
        kleyad_socket: Option<PathBuf>,
        /// Override development user home directory.
        #[arg(long)]
        home_dir: Option<PathBuf>,
        /// Override readiness probe mode (`cloud-init` or `immediate`).
        #[arg(long, value_enum)]
        readiness: Option<ReadinessArg>,
        /// Use Linux system Node socket defaults (`/run/kleya`).
        #[arg(long)]
        system_node: bool,
    },
    /// Print the running `kleya-noded` revision and exit.
    Revision,
    /// Supervise one task. Only `kleya-noded` starts this, or systemd for it.
    #[command(name = TASK_COMMAND, hide = true)]
    Task {
        /// Runtime directory of `kleya-noded`.
        #[arg(long)]
        run_dir: Option<PathBuf>,
        /// Use Linux system Node socket defaults (`/run/kleya`).
        #[arg(long)]
        system_node: bool,
        /// The task, which `kleya-noded` has to have announced.
        id: TaskId,
    },
    /// Start a program of a session. Only `kleya-noded` itself calls this.
    #[command(name = programs::ENTER_COMMAND, hide = true)]
    Enter {
        /// Control group to enter first.
        #[arg(long)]
        group: Option<PathBuf>,
        /// File that gets the error if the program cannot be started.
        #[arg(long)]
        report: Option<PathBuf>,
        /// The program and its arguments.
        #[arg(last = true, required = true)]
        argv: Vec<OsString>,
    },
}

/// The running executable, also after an update has replaced its file.
const OWN_EXECUTABLE: &str = "/proc/self/exe";

/// The executable through which programs are started, or `None` where that has no use.
fn helper() -> Option<PathBuf> {
    let own = PathBuf::from(OWN_EXECUTABLE);
    (cfg!(target_os = "linux") && own.exists()).then_some(own)
}

/// The executable that supervises tasks. Elsewhere than on Linux it is the installed file.
fn own_executable() -> PathBuf {
    helper()
        .or_else(|| std::env::current_exe().ok())
        .unwrap_or_else(|| "kleya-noded".into())
}

fn default_home() -> PathBuf {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map_or_else(|| PathBuf::from("/home/ec2-user"), PathBuf::from)
}

struct ServeArgs {
    config: Option<PathBuf>,
    state_dir: Option<PathBuf>,
    run_dir: Option<PathBuf>,
    kleyad_socket: Option<PathBuf>,
    home_dir: Option<PathBuf>,
    readiness: Option<ReadinessArg>,
    system_node: bool,
}

fn build_options(args: ServeArgs) -> kleya_core::Result<NodeDaemonOptions> {
    let file_cfg = match args.config {
        Some(path) => {
            let bytes = read_bounded(&path, node_core::FRAME_MAX)?;
            Some(NodeDaemonConfig::parse(&bytes)?)
        }
        None => None,
    };
    let readiness = match args.readiness {
        Some(ReadinessArg::CloudInit) => NodeReadinessProbe::CloudInit,
        Some(ReadinessArg::Immediate) => NodeReadinessProbe::Immediate,
        None => file_cfg
            .as_ref()
            .map_or(NodeReadinessProbe::Immediate, |c| c.readiness.clone()),
    };
    let state_dir = args.state_dir.unwrap_or_else(|| {
        file_cfg.as_ref().map_or_else(
            || PathBuf::from("/var/lib/kleya/nodes"),
            |c| PathBuf::from(&c.state_dir),
        )
    });
    let kleyad_socket = args.kleyad_socket.or_else(|| {
        file_cfg
            .as_ref()
            .and_then(|c| c.kleyad_socket.as_ref())
            .map(PathBuf::from)
    });
    Ok(NodeDaemonOptions {
        readiness,
        state_dir,
        home_dir: args.home_dir.unwrap_or_else(default_home),
        kleyad_socket,
        run_dir: args.run_dir,
        system_node: args.system_node,
        helper: helper(),
        task_starter: TaskStarter::detect(own_executable()),
    })
}

/// The log on stderr. An event can quote another host, so each is written as one escaped line.
#[allow(clippy::disallowed_methods)] // The writer escapes what reaches stderr.
fn log_writer() -> EscapedWriter<std::io::Stderr> {
    EscapedWriter::new(std::io::stderr())
}

/// Print the revision that is part of this program.
#[allow(clippy::print_stdout)] // It holds nothing that needs an escape.
fn print_revision() {
    println!("{LOCAL_REVISION}");
}

/// Keep out what comes from the parent and keep in what is secret, and start the log. Comes before
/// the async runtime is built.
fn seal_process() -> kleya_core::Result<()> {
    kleya_ipc::close_inherited_fds();
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_writer(log_writer)
        .log_internal_errors(false)
        .with_env_filter(filter)
        .json()
        .init();
    // Secrets wait here for their run, and the programs of other runs have the same user.
    kleya_ipc::hide_memory()
}

fn main() -> std::process::ExitCode {
    escape_panics(log_writer);
    let cli = Cli::parse();
    // First, because it becomes a program that must not notice anything of this one.
    if let Command::Enter {
        group,
        report,
        argv,
    } = &cli.command
    {
        return programs::enter(group.as_deref(), report.as_deref(), argv);
    }
    if matches!(cli.command, Command::Revision) {
        print_revision();
        return std::process::ExitCode::SUCCESS;
    }

    if let Err(err) = seal_process() {
        tracing::error!(error = %err, "cannot hide the memory of kleya-noded");
        return std::process::ExitCode::FAILURE;
    }

    match cli.command {
        Command::Serve {
            config,
            state_dir,
            run_dir,
            kleyad_socket,
            home_dir,
            readiness,
            system_node,
        } => serve(ServeArgs {
            config,
            state_dir,
            run_dir,
            kleyad_socket,
            home_dir,
            readiness,
            system_node,
        }),
        Command::Task {
            run_dir,
            system_node,
            id,
        } => run_task(run_dir.as_deref(), system_node, id),
        Command::Revision | Command::Enter { .. } => std::process::ExitCode::SUCCESS,
    }
}

/// Cancel the token that is returned at `SIGTERM` or Ctrl-C.
fn told_to_end(runtime: &Runtime) -> CancellationToken {
    let cancel = CancellationToken::new();
    let told = cancel.clone();
    let _in_runtime = runtime.enter();
    // At once, so that a signal which comes early is not missed.
    let mut term = signal(SignalKind::terminate()).ok();
    runtime.spawn(async move {
        let terminated = async {
            match &mut term {
                Some(term) => term.recv().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = terminated => {}
        }
        told.cancel();
    });
    cancel
}

/// Turn the end of a program of this binary into its status.
fn exit_code(outcome: kleya_core::Result<()>, what: &str) -> std::process::ExitCode {
    match outcome {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!(%error, "{what}");
            std::process::ExitCode::FAILURE
        }
    }
}

fn serve(args: ServeArgs) -> std::process::ExitCode {
    let opts = match build_options(args) {
        Ok(opts) => opts,
        Err(error) => return exit_code(Err(error), "invalid node daemon config"),
    };
    let built = Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build();
    let runtime = match built {
        Ok(runtime) => runtime,
        Err(error) => return exit_code(Err(error.into()), "failed to construct Tokio runtime"),
    };
    let cancel = told_to_end(&runtime);
    let outcome = runtime.block_on(run_node_daemon(opts, cancel));
    let _ = node_daemon::process::settle(std::time::Duration::from_secs(6));
    exit_code(outcome, "kleya-noded exited with error")
}

/// Supervise one task, with one thread.
fn run_task(run_dir: Option<&Path>, system_node: bool, id: TaskId) -> std::process::ExitCode {
    let outcome = kleya_ipc::resolve_runtime_dir(run_dir, system_node).and_then(|run_dir| {
        let runtime = Builder::new_current_thread().enable_all().build()?;
        let options = SupervisorOptions {
            id,
            run_dir,
            helper: helper(),
        };
        let cancel = told_to_end(&runtime);
        let outcome = runtime.block_on(supervise(options, cancel));
        // Nothing that waits for a file may hold up the end.
        runtime.shutdown_background();
        outcome
    });
    exit_code(outcome, "the task did not start or cannot be recorded")
}
