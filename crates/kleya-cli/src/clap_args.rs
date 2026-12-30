//! Unified CLI argument tree for `kleya`.

#![allow(clippy::doc_markdown)]

use clap::{
    ArgMatches, Args, CommandFactory as _, FromArgMatches as _, Parser, Subcommand, ValueEnum,
};
use kleya_core::{remote::MemorySize, Error};
use node_core::{library::HarnessId, BackendName, TaskId, NODE_DISK_GIB_MAX};
use space_core::model::{
    IrohEndpointId, LeaseMark, NamedRootMark, QuarantineName, RemovedMember, SiteLabel,
};
use std::{ffi::OsString, path::PathBuf, str::FromStr};
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

/// A value of `kleya space recover --mark`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoverMark {
    /// Of a lease, for `--ws`.
    Lease(LeaseMark),
    /// Of the root of a shared slice, for `--shared`.
    Root(NamedRootMark),
}

impl FromStr for RecoverMark {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, String> {
        // Only the name of a slice begins with a letter.
        if raw.starts_with(|first: char| first.is_ascii_digit()) {
            let mark = LeaseMark::from_str(raw).map(Self::Lease);
            return mark.map_err(|err| err.to_string());
        }
        let mark = NamedRootMark::from_str(raw).map(Self::Root);
        mark.map_err(|err| err.to_string())
    }
}

/// Parse `ENDPOINT_ID@TIME`, with the time in Unix seconds or as in `2026-12-23T08:00:00Z`.
fn parse_removed(raw: &str) -> Result<RemovedMember, String> {
    let (endpoint, time) = raw
        .split_once('@')
        .ok_or("expected ENDPOINT_ID@TIME, for example <64 hex digits>@2026-12-23T08:00:00Z")?;
    let endpoint_id = IrohEndpointId::from_hex(endpoint).map_err(|e| e.to_string())?;
    let written = || {
        let time = OffsetDateTime::parse(time, &Rfc3339).ok()?;
        u64::try_from(time.unix_timestamp()).ok()
    };
    let revoked_at = time.parse().ok().or_else(written);
    let revoked_at = revoked_at.ok_or("the time is neither Unix seconds nor RFC 3339")?;
    Ok(RemovedMember {
        endpoint_id,
        revoked_at,
    })
}

#[derive(Parser, Debug)]
#[command(
    name = "kleya",
    version,
    about = "Unified human and agent CLI for Kleya Nodes, Spaces, and capabilities"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Cmd,
    /// Load this file instead of searching for configuration
    #[arg(long, global = true, hide_env_values = true, env = "KLEYA_CONFIG")]
    pub config: Option<String>,
    /// Pass-through provider profile forwarded to the active compute plugin
    #[arg(long, global = true, hide_env_values = true, env = "KLEYA_PROFILE")]
    pub profile: Option<String>,
    /// Pass-through provider region forwarded to the active compute plugin
    #[arg(long, global = true, hide_env_values = true, env = "KLEYA_REGION")]
    pub region: Option<String>,
    /// Select the compute provider plugin (e.g. aws, hetzner, gcp)
    #[arg(long, global = true, hide_env_values = true, env = "KLEYA_PROVIDER")]
    pub provider: Option<String>,
    /// Pin the verified provider scope across child harness spawns
    #[arg(
        long,
        global = true,
        hide = true,
        hide_env_values = true,
        env = "KLEYA_EXPECTED_ACCOUNT"
    )]
    pub expected_account: Option<String>,
    /// Increase diagnostics (-v debug, -vv trace)
    #[arg(short = 'v', long = "verbose", action = clap::ArgAction::Count, global = true)]
    pub verbose: u8,
    /// Choose the diagnostic format
    #[arg(
        long,
        global = true,
        value_enum,
        hide_env_values = true,
        env = "KLEYA_LOG_FORMAT",
        default_value_t = LogFormat::Text
    )]
    pub log_format: LogFormat,
}

/// Whether a command has `--yes` and was called without it.
fn lacks_yes(matches: &ArgMatches) -> bool {
    let mut command = matches;
    while let Some((_, subcommand)) = command.subcommand() {
        command = subcommand;
    }
    matches!(command.try_get_one::<bool>("yes"), Ok(Some(false)))
}

impl Cli {
    /// Parse a command line, and tell whether its command [lacks `--yes`](lacks_yes).
    pub fn parse_line(arguments: Vec<OsString>) -> clap::error::Result<(Self, bool)> {
        let mut matches = Self::command().try_get_matches_from(arguments)?;
        let lacks_yes = lacks_yes(&matches);
        let cli = Self::from_arg_matches_mut(&mut matches);
        let cli = cli.map_err(|err| err.format(&mut Self::command()))?;
        Ok((cli, lacks_yes))
    }
}

#[derive(Copy, Clone, Debug, ValueEnum)]
pub enum LogFormat {
    Text,
    Json,
}

#[derive(Subcommand, Debug)]
pub enum Cmd {
    /// Inspect, stop, or print the fingerprint of local kleyad
    Daemon {
        #[command(subcommand)]
        action: DaemonCommand,
    },
    /// Manage Tier 1 capabilities locally or on a paired Node
    Cap {
        #[command(subcommand)]
        action: CapCommand,
    },
    /// Launch a cloud Node via the active compute provider plugin
    Launch(LaunchArgs),
    /// List Kleya-managed Nodes from the active compute provider
    List(ListArgs),
    /// Show how this host and all paired Nodes are, and what needs attention
    ///
    /// Asks the hosts themselves, at the same time, and needs no provider. It changes nothing.
    /// Exits with 0 if all is well, 1 if something needs attention, and 74 if nothing does but
    /// something could not be asked.
    Status(StatusArgs),
    /// Open an interactive shell on a paired Node over kleyad
    Connect(ConnectArgs),
    /// Gracefully release Spaces and terminate a Node
    Terminate(TerminateArgs),
    /// Control paired Nodes and manage compute provider plugins
    Node {
        #[command(subcommand)]
        action: NodeCommand,
    },
    /// List, read, stop and remove programs that were started on Nodes with --detach
    ///
    /// Such a program, a task, goes on without kleya: also if this machine sleeps, or kleyad or
    /// kleya-noded restart on the Node.
    Task {
        #[command(subcommand)]
        action: TaskCommand,
    },
    /// Manage encrypted Spaces, workspaces, artifacts, and commit signing
    Space {
        #[command(subcommand)]
        action: SpaceCommand,
    },
    /// Keep secrets on this machine for programs on Nodes, and list who got them
    Creds {
        #[command(subcommand)]
        action: CredsCommand,
    },
    /// Manage a Library of skills, MCP servers and plugins for coding harnesses
    Library {
        #[command(subcommand)]
        action: LibraryCommand,
    },
    /// Inspect local configuration
    Config {
        #[command(subcommand)]
        action: ConfigCmd,
    },
    /// Print shell completion script for the requested shell
    Completions(CompletionsArgs),
    /// Update kleya, kleyad, and installed capability/provider binaries
    #[command(visible_alias = "upgrade")]
    Update(UpdateArgs),
}

/// What was typed is only checked by the command, because clap would repeat it in its errors, and
/// it can be the secret itself.
#[derive(Subcommand, Debug)]
pub enum CredsCommand {
    /// Store a secret, asked for on the terminal or read from stdin. Never pass it as an argument
    Store {
        /// Name to use with --preset, such as agent or npm
        name: String,
        /// Environment variable that has the value, such as NPM_TOKEN
        #[arg(long)]
        variable: Option<String>,
    },
    /// Delete a stored secret from this machine. Nodes that got it keep it
    Remove {
        /// Name of the secret
        name: String,
    },
    /// Send stored secrets without a question to Nodes that this machine launches, for some hours
    ///
    /// Asks at the terminal, and no option answers that. Covers the Nodes that this machine has
    /// launched already too, but none that was enrolled by hand. Any program that runs as you on
    /// this machine can use the approval. It is for programs, or with --library for the MCP servers
    /// that the Library has now, and a new one replaces the one before.
    Approve {
        /// Names of the stored secrets
        #[arg(required_unless_present = "end")]
        names: Vec<String>,
        /// Hours until Kleya asks again, 1 to 168 [default: 12]
        #[arg(long, value_name = "HOURS")]
        hours: Option<u64>,
        /// Only for the MCP servers of this Library, as they are now: its name, or a path that
        /// contains a '/'
        #[arg(long, value_name = "LIBRARY")]
        library: Option<String>,
        /// End the approvals of these secrets, or all without a name. Nodes keep what they got
        #[arg(long, conflicts_with_all = ["hours", "library"])]
        end: bool,
    },
    /// List the stored secrets and the Nodes that got one, without any value
    Status {
        /// Only this secret, also if it is not stored any more
        name: Option<String>,
        /// Print a versioned JSON envelope instead of text
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum LibraryCommand {
    /// Validate a Library and print what it contains. Contacts no other host
    Check {
        /// Name below ~/.config/kleya/libraries, or a path that contains a '/'
        library: String,
        /// Print a versioned JSON envelope instead of text
        #[arg(long)]
        json: bool,
    },
    /// Give a Library to the coding harnesses on this machine, or remove it
    #[command(
        override_usage = "kleya library use [OPTIONS] <LIBRARY>\n       kleya library use --none [OPTIONS]"
    )]
    Use(LibraryUseArgs),
    /// Start a coding harness with a Library that only this process gets
    ///
    /// Writes no file into the project or the settings of the harness. For claude, opencode
    /// (version 1), and codex, which gets the servers only.
    #[command(
        override_usage = "kleya library run [OPTIONS] <LIBRARY>\n       -- <HARNESS> [ARG]..."
    )]
    Run {
        /// Name below ~/.config/kleya/libraries, or a path that contains a '/'
        library: String,
        /// Leave the skills out. Needed for codex, which cannot get them this way
        #[arg(long)]
        without_skills: bool,
        /// The harness, by its name in PATH or by its path, and its arguments
        #[arg(last = true, required = true, value_name = "HARNESS")]
        command: Vec<String>,
    },
    /// Become an MCP server that gets a stored secret. For the entries that `use` and `run` write
    #[command(hide = true)]
    StartServer {
        /// `user`, or the name of the set of a project or of a run
        set: String,
        /// Name of the server
        server: String,
    },
    /// Install or update a Library on paired Nodes
    #[command(
        override_usage = "kleya library attach [OPTIONS] <LIBRARY>\n       --node <HANDLE>..."
    )]
    Attach {
        /// Name below ~/.config/kleya/libraries, or a path that contains a '/'
        library: String,
        #[command(flatten)]
        change: LibraryChangeArgs,
    },
    /// Remove the Library from paired Nodes
    #[command(override_usage = "kleya library detach [OPTIONS] --node <HANDLE>...")]
    Detach {
        #[command(flatten)]
        change: LibraryChangeArgs,
    },
    /// Send credentials to the MCP servers of an attached Library, or wipe them
    #[command(subcommand)]
    Creds(LibraryCredsCommand),
    /// Compare the Library in use here and on each Node with its files and with its source
    Status {
        /// Library to compare with. Default: the one that was used here, and for a Node the one
        /// here that has the name the Node reports
        library: Option<String>,
        /// Only this machine, with every project. Asks no Node and starts no daemon
        #[arg(long, conflicts_with = "nodes")]
        here: bool,
        /// Only this Node, repeatable. Default: this machine, the project here and every paired Node
        #[arg(long = "node", value_name = "HANDLE")]
        nodes: Vec<String>,
        /// Print a versioned JSON envelope instead of text
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum LibraryCredsCommand {
    /// Send the credentials that the servers of a Library name, after a question
    ///
    /// `kleya creds approve --library` answers it in advance for stored secrets.
    /// The Node keeps them in memory only, and gives them to programs of `kleya node harness`,
    /// `kleya node terminal` and `kleya connect`.
    #[command(
        override_usage = "kleya library creds sync [OPTIONS] <LIBRARY>\n       --node <HANDLE>"
    )]
    Sync(LibraryCredsSyncArgs),
    /// Wipe the credentials on a Node. Programs that run keep what they got
    Revoke {
        /// Node whose credentials are wiped
        #[arg(long, value_name = "HANDLE")]
        node: String,
    },
}

#[derive(Args, Debug)]
pub struct LibraryCredsSyncArgs {
    /// Name below ~/.config/kleya/libraries, or a path that contains a '/'
    pub library: String,
    /// Node that has this Library
    #[arg(long, value_name = "HANDLE")]
    pub node: String,
    /// Hours until the Node wipes its copy, 1 to 168 [default: when the source ends, and 24 for a
    /// stored secret]
    #[arg(long, value_name = "HOURS")]
    pub ttl_hours: Option<u64>,
}

#[derive(Args, Debug)]
#[allow(clippy::struct_excessive_bools)] // Each is a flag of its own.
pub struct LibraryUseArgs {
    /// Name below ~/.config/kleya/libraries, or a path that contains a '/'
    #[arg(required_unless_present = "none", conflicts_with = "none")]
    pub library: Option<String>,
    /// Remove the Library in use and bring back what was there before
    #[arg(long)]
    pub none: bool,
    /// For one project only: the one that DIR is in. Default: the current directory
    #[arg(long, value_name = "DIR", num_args = 0..=1, require_equals = true)]
    #[arg(default_missing_value = ".", conflicts_with = "follow_links")]
    pub project: Option<PathBuf>,
    /// Only for this harness of the Library, repeatable. Default: all of them
    #[arg(long = "harness", value_name = "NAME", conflicts_with = "none", value_parser = harness)]
    pub harnesses: Vec<HarnessId>,
    /// Follow your own symlinks, for example from ~/.codex into a repository
    #[arg(long, conflicts_with = "none")]
    pub follow_links: bool,
    /// Print what would change, and change nothing
    #[arg(long)]
    pub dry_run: bool,
    /// Also overwrite or remove what was changed since Kleya wrote it
    #[arg(long)]
    pub force: bool,
    /// Print a versioned JSON envelope instead of text
    #[arg(long)]
    pub json: bool,
}

fn harness(name: &str) -> Result<HarnessId, String> {
    let known = HarnessId::ALL.into_iter().find(|id| id.as_str() == name);
    known.ok_or_else(|| {
        let names = HarnessId::ALL.map(HarnessId::as_str).join(", ");
        format!("not one of {names}")
    })
}

#[derive(Args, Debug)]
pub struct LibraryChangeArgs {
    /// Node to change, repeatable
    #[arg(long = "node", value_name = "HANDLE", required = true)]
    pub nodes: Vec<String>,
    /// Print what would change, and change nothing
    #[arg(long)]
    pub dry_run: bool,
    /// Also overwrite or remove what was changed on the Node since Kleya wrote it
    #[arg(long)]
    pub force: bool,
    /// Print a versioned JSON envelope instead of text
    #[arg(long)]
    pub json: bool,
}

#[derive(Subcommand, Debug)]
pub enum DaemonCommand {
    /// Print whether local kleyad is running and its registered capabilities
    Status,
    /// Stop the local kleyad daemon cleanly
    Stop,
    /// Print the durable composite BLAKE3 host fingerprint
    Fingerprint,
}

#[derive(Subcommand, Debug)]
pub enum CapCommand {
    /// List installed and running capabilities locally or on a Node
    List {
        /// Query a paired remote Node instead of the local host
        #[arg(long)]
        node: Option<String>,
        /// Print a versioned JSON envelope instead of a table
        #[arg(long)]
        json: bool,
    },
    /// Install and enable a Tier 1 capability (e.g. nodes, spaces)
    Enable {
        /// Capability name to enable
        capability: String,
        /// Target a paired remote Node instead of the local host
        #[arg(long)]
        node: Option<String>,
    },
    /// Stop and disable a Tier 1 capability without deleting user data
    Disable {
        /// Capability name to disable
        capability: String,
        /// Target a paired remote Node instead of the local host
        #[arg(long)]
        node: Option<String>,
        /// Force stop even if active Space leases cannot flush
        #[arg(long)]
        force: bool,
    },
    /// Update one or all enabled capability binaries
    Update {
        /// Optional capability name (updates all enabled if omitted)
        capability: Option<String>,
        /// Target a paired remote Node instead of the local host
        #[arg(long)]
        node: Option<String>,
    },
}

#[derive(Args, Debug)]
#[allow(clippy::struct_excessive_bools)]
pub struct LaunchArgs {
    /// Set the Node name instead of generating one
    #[arg(long)]
    pub name: Option<String>,
    /// Way of the provider to run the Node, as `kleya node provider list` names it [default: set
    /// by the provider, ec2 on AWS]
    #[arg(long, value_name = "NAME", value_parser = BackendName::from_str)]
    pub backend: Option<BackendName>,
    /// Override the compute instance type for this launch
    #[arg(long)]
    pub instance_type: Option<String>,
    /// Size of the root disk in GiB [default: set by the provider, 100 on AWS]
    #[arg(
        long,
        value_name = "GIB",
        value_parser = clap::value_parser!(u32).range(1..=i64::from(NODE_DISK_GIB_MAX))
    )]
    pub disk: Option<u32>,
    /// Select the compute market (spot or on-demand)
    #[arg(long, value_enum)]
    pub market: Option<Market>,
    /// Open an interactive shell after bootstrap completes
    #[arg(long)]
    pub connect: bool,
    /// Wait until the Node is ready. Changes nothing: a launch with --enrollment secret waits
    /// anyway, and one with fingerprint never does
    #[arg(long)]
    pub wait_bootstrap: bool,
    /// Skip readiness wait when launching without --connect or work
    #[arg(long)]
    pub no_wait_bootstrap: bool,
    /// Print the provider launch plan without provisioning
    #[arg(long)]
    pub dry_run: bool,
    /// Enrollment ceremony: workload secret or out-of-band fingerprint [default: set by the
    /// backend, secret on AWS]
    #[arg(long, value_enum)]
    pub enrollment: Option<EnrollmentArg>,
    /// Apply persistent machine settings from a JSON document
    #[arg(long)]
    pub machine: Option<PathBuf>,
    /// Attach this Library: a name below ~/.config/kleya/libraries, or a path that contains a '/'
    /// [default: default_library in the configuration]
    #[arg(long, value_name = "LIBRARY", conflicts_with = "no_library")]
    pub library: Option<String>,
    /// Attach no Library, whatever the configuration has as default_library
    #[arg(long)]
    pub no_library: bool,
    /// Run a local job document after machine configuration
    #[arg(long)]
    pub remote_job: Option<PathBuf>,
    /// Attach this Space to the launched Node in a single pass
    #[arg(long)]
    pub space: Option<String>,
    /// Workspace to attach when --space is specified [default: main]
    #[arg(long, requires = "space")]
    pub ws: Option<String>,
    /// Let the Node change the whole Space, including the branches, artifacts and shared/ of all
    /// hosts, and not only workspaces that you name
    #[arg(long, requires = "space")]
    pub shared_write: bool,
    /// What happens to the workspace while the Node cannot check its lease [default: strict]
    #[arg(long, value_enum, requires = "space")]
    pub lease_mode: Option<LeaseModeArg>,
    /// Network location of the Node, for the hydration rules of the Space
    #[arg(
        long,
        requires = "space",
        value_name = "LABEL",
        value_parser = SiteLabel::from_str
    )]
    pub site: Option<SiteLabel>,
    #[command(flatten)]
    pub secrets: ProgramSecrets,
}

#[derive(Copy, Clone, Debug, ValueEnum)]
pub enum Market {
    Spot,
    OnDemand,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum EnrollmentArg {
    Secret,
    Fingerprint,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum LeaseModeArg {
    /// Make the workspace read-only after two minutes, until a check succeeds
    Strict,
    /// Keep the workspace writable
    Optimistic,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum NodeKindArg {
    AwsEc2,
    BareMetal,
    Macos,
    Container,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum KeyStoreArg {
    MacosKeychain,
    WindowsCredentialManager,
    Op,
    File,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum VcsModeArg {
    Git,
    Jj,
    Both,
}

#[derive(Args, Debug)]
pub struct StatusArgs {
    /// Paired Nodes to show [default: this host and every paired Node]
    #[arg(value_name = "HANDLE")]
    pub handles: Vec<String>,
    /// Print a versioned JSON envelope instead of rows
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct ListArgs {
    /// Print a versioned JSON envelope instead of rows
    #[arg(long)]
    pub json: bool,
}

/// Names one task.
#[derive(Args, Debug)]
pub struct TaskName {
    /// Paired Node name or host ID
    pub handle: String,
    /// ID of the task, as --detach and kleya task list print it
    #[arg(value_name = "ID", value_parser = parse_task)]
    pub id: TaskId,
}

#[derive(Subcommand, Debug)]
pub enum TaskCommand {
    /// Show the tasks of Nodes, also those that have ended
    ///
    /// Exits with 74 if a Node could not be asked. The others are shown all the same.
    List {
        /// Paired Node names or host IDs [default: all paired Nodes]
        #[arg(value_name = "HANDLE")]
        handles: Vec<String>,
        /// Print a versioned JSON envelope instead of rows
        #[arg(long)]
        json: bool,
    },
    /// Write the output of a task to stdout and stderr, as its program wrote it
    ///
    /// Of long output, the Node keeps the beginning and the end. Ctrl-C ends this command and not
    /// the task.
    Log {
        #[command(flatten)]
        node: TaskName,
        /// Go on until the task ends, and then say how it ended
        #[arg(long)]
        follow: bool,
    },
    /// End a task with everything that it started: SIGTERM, and SIGKILL after 10 seconds
    Stop {
        #[command(flatten)]
        node: TaskName,
    },
    /// Delete the output and the record of a task that has ended
    Remove {
        #[command(flatten)]
        node: TaskName,
    },
}

fn parse_task(text: &str) -> Result<TaskId, String> {
    text.parse().map_err(reason_of)
}

/// Limit of one session on a Node.
#[derive(Args, Debug)]
pub struct SessionLimit {
    /// Memory that this session may use, for example 8GiB or 512MiB, in place of the usual part
    #[arg(long, value_name = "SIZE", value_parser = parse_memory)]
    pub memory: Option<MemorySize>,
}

/// Secrets for the programs that a command starts on a Node.
#[derive(Args, Debug, Default)]
pub struct ProgramSecrets {
    /// Secret for the program as an environment variable, sent after a question: a preset (aws,
    /// github, agent, gcp, azure, cloudflare, git) or a name stored with kleya creds; repeatable
    #[arg(long = "preset", value_name = "NAME[=VARIABLE]")]
    pub presets: Vec<String>,
}

fn parse_memory(text: &str) -> Result<MemorySize, String> {
    text.parse().map_err(reason_of)
}

fn reason_of(error: Error) -> String {
    match error {
        Error::ConfigInvalid { reason } => reason,
        other => other.to_string(),
    }
}

#[derive(Args, Debug)]
pub struct ConnectArgs {
    /// Managed Node name or provider ID
    pub handle: String,
    #[command(flatten)]
    pub limit: SessionLimit,
    #[command(flatten)]
    pub secrets: ProgramSecrets,
    /// Open the shell although the Node is not ready, to examine a failed or unfinished bootstrap
    #[arg(long)]
    pub ignore_readiness: bool,
}

#[derive(Args, Debug)]
pub struct TerminateArgs {
    /// Managed Node name or provider ID
    pub handle: String,
    /// Skip the confirmation. Does not accept the loss of edits in Spaces
    #[arg(long)]
    pub yes: bool,
    /// Terminate although edits in Spaces on the Node may not be stored
    #[arg(long)]
    pub discard_unflushed: bool,
}

#[derive(Subcommand, Debug)]
pub enum NodeCommand {
    /// Manage out-of-process compute provider plugins (kleya-node-<provider>)
    Provider {
        #[command(subcommand)]
        action: ProviderCommand,
    },
    /// Replace persistent machine configuration from a JSON document
    Configure {
        /// Paired Node name or host ID
        handle: String,
        /// Local RemoteMachine JSON file
        file: PathBuf,
    },
    /// Run a job snapshot and its optional local Bash script
    Apply {
        /// Paired Node name or host ID
        handle: String,
        /// Local RemoteJob JSON file
        file: PathBuf,
        #[command(flatten)]
        limit: SessionLimit,
        #[command(flatten)]
        secrets: ProgramSecrets,
    },
    /// Run one program on a Node with separate stdin, stdout, and stderr
    Exec {
        /// Paired Node name or host ID
        handle: String,
        #[command(flatten)]
        limit: SessionLimit,
        #[command(flatten)]
        secrets: ProgramSecrets,
        /// Run it although the Node is not ready, to examine a failed or unfinished bootstrap
        #[arg(long)]
        ignore_readiness: bool,
        /// Let it go on without kleya as a task: send stdin, print the ID of the task and return
        #[arg(long, conflicts_with = "ignore_readiness")]
        detach: bool,
        /// Remote executable and literal arguments
        #[arg(last = true, required = true)]
        argv: Vec<String>,
    },
    /// Supervise a coding harness on a Node until it exits or disconnects
    Harness {
        /// Paired Node name or host ID
        handle: String,
        /// Allocate a PTY with merged output and terminal resize
        #[arg(long)]
        pty: bool,
        #[command(flatten)]
        limit: SessionLimit,
        #[command(flatten)]
        secrets: ProgramSecrets,
        /// Optional Space name to enter before starting the harness
        #[arg(long)]
        space: Option<String>,
        /// Workspace inside --space [default: main]
        #[arg(long, requires = "space")]
        ws: Option<String>,
        /// Let the Node change the whole Space, including the branches, artifacts and shared/ of all
        /// hosts, and not only workspaces that you name
        #[arg(long, requires = "space")]
        shared_write: bool,
        /// Network location of the Node, for the hydration rules of the Space
        #[arg(
            long,
            requires = "space",
            value_name = "LABEL",
            value_parser = SiteLabel::from_str
        )]
        site: Option<SiteLabel>,
        /// Let it go on without kleya as a task: send stdin, print the ID of the task and return
        #[arg(long, conflicts_with_all = ["pty", "space"])]
        detach: bool,
        /// Remote executable and literal arguments
        #[arg(last = true, required = true)]
        argv: Vec<String>,
    },
    /// Launch a remote or local external terminal adapter session
    Terminal {
        /// Paired Node name or host ID
        handle: String,
        /// Launch in a local terminal using this adapter JSON file
        #[arg(long)]
        local_adapter: Option<PathBuf>,
        #[command(flatten)]
        secrets: ProgramSecrets,
        /// Remote executable and literal arguments
        #[arg(last = true, required = true)]
        argv: Vec<String>,
    },
    /// Pair a Node by out-of-band BLAKE3 fingerprint (cloud or bare-metal)
    #[command(override_usage = "kleya node enroll [OPTIONS] <HANDLE>\n       --fingerprint <HEX>")]
    Enroll {
        /// Node name or host ID
        handle: String,
        /// Full 64-hex BLAKE3 host fingerprint obtained out-of-band
        #[arg(long, value_name = "HEX")]
        fingerprint: String,
        /// Explicit 64-hex iroh EndpointId (for bare-metal/macOS Nodes)
        #[arg(long, value_name = "HEX")]
        endpoint: Option<String>,
        /// Node environment class for manual enrollments
        #[arg(long, value_enum, default_value_t = NodeKindArg::BareMetal)]
        node_kind: NodeKindArg,
    },
    /// Stop trusting a Node on this host, then tell the Node (which may be offline)
    Revoke {
        /// Paired or already revoked Node name or host ID
        handle: String,
        /// Also end its access to every Space configured on this host, and change the keys of
        /// those Spaces, without asking
        #[arg(long)]
        spaces: bool,
        /// Print one JSON object
        #[arg(long)]
        json: bool,
    },
    /// Copy one regular file between local host and Node, verified by BLAKE3
    Copy {
        /// Paired Node name or host ID
        handle: String,
        /// Source file (prefix with ':' for a path on the Node)
        source: String,
        /// Destination path (prefix with ':' for a path on the Node)
        dest: String,
        /// Overwrite an existing destination file
        #[arg(long)]
        force: bool,
        /// Resume an interrupted download from DEST.kleya-part
        #[arg(long)]
        resume: bool,
    },
    /// Update kleyad, then kleya-noded, on a paired Node to the revision of this kleya
    Update {
        /// Paired Node name or host ID
        handle: String,
        /// Push this kleyad, built for the Node, instead of the one in bin_dir
        #[arg(long, value_name = "FILE")]
        core_binary: Option<PathBuf>,
        /// Push this kleya-noded, built for the Node, instead of the one in bin_dir
        #[arg(long, value_name = "FILE")]
        binary: Option<PathBuf>,
    },
}

#[derive(Subcommand, Debug)]
pub enum ProviderCommand {
    /// List installed compute provider plugins discovered in bin_dir
    List {
        /// Print a versioned JSON envelope instead of rows
        #[arg(long)]
        json: bool,
    },
    /// Download and verify (or validate) a compute provider plugin
    Enable {
        /// Provider plugin name (e.g. aws)
        provider: String,
    },
    /// Disable a compute provider plugin without deleting cloud state
    Disable {
        /// Provider plugin name
        provider: String,
    },
    /// Update one or all installed compute provider plugins
    Update {
        /// Optional provider plugin name (updates all if omitted)
        provider: Option<String>,
    },
    /// Create what Nodes need in your cloud account, after showing the plan and asking
    Setup(SetupArgs),
    /// Remove what a setup created, after showing the plan and asking
    ///
    /// The bucket for Spaces and the enrollment key stay unless their options name them.
    Teardown(TeardownArgs),
}

#[derive(Args, Debug)]
pub struct SetupArgs {
    /// Provider plugin name (e.g. aws)
    pub provider: String,
    /// Set up this compute backend instead of the provider's default (repeat for several)
    #[arg(long = "backend", value_name = "NAME")]
    pub backends: Vec<String>,
    /// Make the bucket for Spaces if it is missing, and give every Node access to this Space in
    /// it (repeat for several)
    #[arg(long = "space", value_name = "NAME")]
    pub spaces: Vec<String>,
    /// Region of that bucket, if it is not to be the one of the Nodes
    #[arg(long, value_name = "REGION")]
    pub space_region: Option<String>,
    /// Give every Node access to a prefix of a bucket that exists already (repeat for several)
    #[arg(long, value_name = "BUCKET/PREFIX")]
    pub space_access: Vec<String>,
    /// Refuse to work in any other cloud account than this one
    #[arg(long, value_name = "ID")]
    pub account: Option<String>,
    /// Print the plan and change nothing
    #[arg(long)]
    pub dry_run: bool,
    /// Apply the plan without asking. Needs --account, or account_id in the configuration
    #[arg(long)]
    pub yes: bool,
    /// Print a versioned JSON envelope with the plan and the outcome of each step
    #[arg(long)]
    pub json: bool,
}

/// Options of `kleya node provider teardown`.
#[derive(Args, Debug)]
#[allow(clippy::struct_excessive_bools)] // Each is a flag of its own.
pub struct TeardownArgs {
    /// Provider plugin name (e.g. aws)
    pub provider: String,
    /// Take only this access to a Space from every Node, also while Nodes run, and remove nothing
    /// else (repeat for several)
    #[arg(long, value_name = "BUCKET/PREFIX")]
    pub space_access: Vec<String>,
    /// Also delete the bucket for Spaces, which must be empty
    #[arg(long, value_name = "NAME", conflicts_with = "space_access")]
    pub delete_space_bucket: Option<String>,
    /// Also schedule the deletion of the enrollment key
    #[arg(long, conflicts_with = "space_access")]
    pub delete_enrollment_key: bool,
    /// Refuse to work in any other cloud account than this one
    #[arg(long, value_name = "ID")]
    pub account: Option<String>,
    /// Print the plan and change nothing
    #[arg(long)]
    pub dry_run: bool,
    /// Apply the plan without asking. Needs --account, or account_id in the configuration
    #[arg(long)]
    pub yes: bool,
    /// Print a versioned JSON envelope with the plan and the outcome of each step
    #[arg(long)]
    pub json: bool,
}

/// Options of `kleya space init`.
#[derive(Args, Debug)]
pub struct SpaceInitArgs {
    /// Local Space handle
    pub name: String,
    /// S3 bucket name
    #[arg(long)]
    pub bucket: String,
    /// Optional key prefix within the bucket. Nothing of another Space may be there
    #[arg(long)]
    pub prefix: Option<String>,
    /// Optional custom S3-compatible endpoint URL
    #[arg(long)]
    pub endpoint_url: Option<String>,
    /// Optional S3 region name
    #[arg(long)]
    pub region: Option<String>,
    /// Where the root key goes: `file`, or `macos-keychain` on a Mac. `init` refuses `op` and
    /// `windows-credential-manager`, which need the key to be imported by hand [default: file]
    #[arg(long, value_enum)]
    pub key_store: Option<KeyStoreArg>,
    /// Selector of the key in 1Password. `init` refuses `op`, so set `key_selector` in
    /// `<NAME>.json` instead, once the key is imported
    #[arg(long)]
    pub key_selector: Option<String>,
    /// Enabled VCS mode for this Space [default: both]
    #[arg(long, value_enum)]
    pub vcs: Option<VcsModeArg>,
    /// Local NVMe cache LRU budget in GiB [default: 20]
    #[arg(long)]
    pub cache_max_gib: Option<u32>,
    /// Disable unattended per-(workspace, epoch) commit signing
    #[arg(long)]
    pub no_commit_signing: bool,
    /// Default commit author name
    #[arg(long)]
    pub author_name: Option<String>,
    /// Default commit author email
    #[arg(long)]
    pub author_email: Option<String>,
}

impl SpaceCommand {
    /// Whether the daemon that the command asks is that of a Node.
    #[must_use]
    pub fn is_for_node(&self) -> bool {
        match self {
            Self::Attach { .. } => true,
            Self::Creds { action } => match action {
                SpaceCredsCommand::Sync(args) => args.node.is_some(),
                SpaceCredsCommand::Revoke { node, .. } => node.is_some(),
            },
            _ => false,
        }
    }

    /// The Space that the command is about, if a daemon of this host could know it.
    #[must_use]
    pub fn space(&self) -> Option<&str> {
        match self {
            Self::Init(_) | Self::SignCommit(_) => None,
            Self::Mount { name, .. }
            | Self::Unmount { name, .. }
            | Self::Status { name, .. }
            | Self::Attach { name, .. }
            | Self::VerifyCommit { name, .. }
            | Self::Exec { name, .. }
            | Self::Gc { name, .. }
            | Self::Recover { name, .. }
            | Self::Members { name, .. }
            | Self::Revoke { name, .. }
            | Self::RotateKeys { name, .. }
            | Self::Store {
                action: SpaceStoreCommand::Move { name, .. },
            } => Some(name),
            Self::Ws { action } => match action {
                SpaceWsCommand::Attach { name, .. }
                | SpaceWsCommand::Flush { name, .. }
                | SpaceWsCommand::Release { name, .. }
                | SpaceWsCommand::List { name, .. } => Some(name),
            },
            Self::Quarantine { action } => match action {
                SpaceQuarantineCommand::List { name, .. }
                | SpaceQuarantineCommand::Restore { name, .. }
                | SpaceQuarantineCommand::Delete { name, .. } => Some(name),
            },
            Self::Scratch { action } => match action {
                SpaceScratchCommand::Path { name } | SpaceScratchCommand::Clean { name, .. } => {
                    Some(name)
                }
            },
            Self::Artifact { action } => match action {
                SpaceArtifactCommand::Publish { name, .. }
                | SpaceArtifactCommand::List { name, .. }
                | SpaceArtifactCommand::Get { name, .. } => Some(name),
            },
            Self::Creds { action } => match action {
                SpaceCredsCommand::Sync(args) => Some(&args.name),
                SpaceCredsCommand::Revoke { name, .. } => Some(name),
            },
            Self::Daemon { action } => match action {
                SpaceDaemonCommand::Status { name } | SpaceDaemonCommand::Stop { name, .. } => {
                    Some(name)
                }
            },
        }
    }
}

#[derive(Subcommand, Debug)]
pub enum SpaceCommand {
    /// Initialize a new encrypted Space and store its root KeyEnvelope
    ///
    /// To keep its local store on another disk, set `store_dir` under `[spaces]` in the
    /// configuration before the first mount.
    Init(SpaceInitArgs),
    /// Mount a Space locally via kleya-spaced and loopback NFSv3
    ///
    /// The local store of the Space has its cache and the edits that are not in the bucket yet. It
    /// is in ~/.config/kleya/spaces/ unless `store_dir` under `[spaces]` in the configuration
    /// names a directory on another disk.
    Mount {
        /// Space handle
        name: String,
        /// Target local mountpoint directory
        #[arg(long)]
        mountpoint: Option<PathBuf>,
        /// Optional workspace to attach immediately on mount
        #[arg(long)]
        ws: Option<String>,
        /// Copy the workspace in `--ws` to the directory instead of mounting the Space. The files
        /// there are not encrypted
        #[arg(long, requires = "ws", hide = true)]
        copy: bool,
        /// What happens to workspaces while this host cannot check their leases [default:
        /// optimistic]
        #[arg(long, value_enum)]
        lease_mode: Option<LeaseModeArg>,
        /// Network location of this host, instead of hydration.local_site in the configuration
        #[arg(long, value_name = "LABEL", value_parser = SiteLabel::from_str)]
        site: Option<SiteLabel>,
    },
    /// Store the last edits, release the leases, and unmount a local Space
    ///
    /// Edits that cannot be stored stay in an encrypted local store, and the next mount goes on
    /// with them.
    Unmount {
        /// Space handle
        name: String,
        /// Unmount even if the mountpoint is busy or edits cannot be stored
        #[arg(long)]
        force: bool,
        /// Store and release nothing, for a host without a connection
        #[arg(long)]
        offline: bool,
        /// Delete the local store too, with edits that are stored nowhere else
        #[arg(long)]
        discard: bool,
        /// Skip the confirmation of `--discard`
        #[arg(long, requires = "discard")]
        yes: bool,
    },
    /// Show mount, lease, and peer status for a Space
    Status {
        /// Space handle
        name: String,
        /// Print a versioned JSON envelope instead of text
        #[arg(long)]
        json: bool,
    },
    /// Move the local store of a Space on this host
    Store {
        #[command(subcommand)]
        action: SpaceStoreCommand,
    },
    /// Manage Space workspaces and exclusive leases
    Ws {
        #[command(subcommand)]
        action: SpaceWsCommand,
    },
    /// Mint a SpaceGrant and attach a Space to a paired remote Node
    ///
    /// The grant replaces the last one of the Node. It is limited to the workspaces named with
    /// `--ws`, unless `--shared-write` is given. One of the two is required.
    Attach {
        /// Space handle
        name: String,
        /// Paired Node name or host ID
        #[arg(long)]
        node: String,
        /// Workspace that the Node may change. Repeat it for more; the first one is attached
        #[arg(long)]
        ws: Vec<String>,
        /// Let the Node change the whole Space, including the branches, artifacts and shared/ of all
        /// hosts, and not only workspaces that you name
        #[arg(long)]
        shared_write: bool,
        /// Absolute path on the Node at which to mount the Space [default: where it was mounted
        /// there before, or else ~/space/<NAME>]
        #[arg(long)]
        mountpoint: Option<String>,
        /// Attach the Space without mounting it
        #[arg(long, conflicts_with = "mountpoint")]
        no_mount: bool,
        /// Copy the workspaces to the directory instead of mounting the Space. The files there are
        /// not encrypted
        #[arg(long, conflicts_with_all = ["no_mount", "shared_write"], hide = true)]
        copy: bool,
        /// What happens to workspaces while the Node cannot check their leases
        #[arg(long, value_enum, default_value_t = LeaseModeArg::Strict)]
        lease_mode: LeaseModeArg,
        /// Grant validity window in hours
        #[arg(long, default_value_t = 24)]
        grant_ttl_hours: u64,
        /// Network location of the Node, for the hydration rules of the Space
        #[arg(long, value_name = "LABEL", value_parser = SiteLabel::from_str)]
        site: Option<SiteLabel>,
    },
    /// List, restore, or delete edits that this or another host made to a workspace it had lost
    ///
    /// If another host takes over a workspace while this one has edits that are not stored, they go
    /// to a quarantine, which is named `<WS>@epoch-<E>`. It stays until somebody deletes it.
    Quarantine {
        #[command(subcommand)]
        action: SpaceQuarantineCommand,
    },
    /// Manage host-local scratch directories inside a Space
    Scratch {
        #[command(subcommand)]
        action: SpaceScratchCommand,
    },
    /// Publish, list, or fetch content-addressed artifacts in a Space
    Artifact {
        #[command(subcommand)]
        action: SpaceArtifactCommand,
    },
    /// Sync or revoke memory-only session credentials inside a Space
    Creds {
        #[command(subcommand)]
        action: SpaceCredsCommand,
    },
    /// Verify a commit's hybrid PQ attestation and OpenSSH SSHSIG chain
    VerifyCommit {
        /// Space handle
        name: String,
        /// Git or Jujutsu revision specifier
        rev: String,
        /// Print a versioned JSON envelope instead of text
        #[arg(long)]
        json: bool,
    },
    /// OpenSSH ssh-keygen -Y compatible commit signing shim for git and jj
    SignCommit(SignCommitArgs),
    /// Run a program in a workspace, with the credentials and the author of the Space
    ///
    /// The program starts in the directory of the workspace, or in the current one if that is
    /// inside it.
    #[command(
        override_usage = "kleya space exec [OPTIONS] --ws <WS> <NAME>\n       [-- <ARGV>...]"
    )]
    Exec {
        /// Space handle
        name: String,
        /// Target leased workspace
        #[arg(long)]
        ws: String,
        /// Let the program go on if this host loses the workspace. Its writes then fail
        #[arg(long)]
        no_watch: bool,
        /// Keep this variable of the caller, also if the Space has one of that name; repeatable
        #[arg(long = "own-variable", value_name = "VARIABLE", hide = true)]
        own_variables: Vec<String>,
        /// Keep packages and build files in the mount, as pnpm, uv and Cargo do without Kleya
        #[arg(long)]
        no_host_files: bool,
        /// Executable and literal arguments [default: your login shell]
        #[arg(last = true)]
        argv: Vec<String>,
    },
    /// Garbage-collect unreachable Space snapshots and packlets
    Gc {
        /// Space handle
        name: String,
        /// Report reclaimable objects without deleting them
        #[arg(long)]
        dry_run: bool,
    },
    /// Check stored Space records, and repair a copied bucket, a refused lease or shared data
    Recover {
        /// Space handle
        name: String,
        /// Accept a bucket whose objects were copied from another bucket
        #[arg(long, conflicts_with_all = ["ws", "shared", "lost_record"])]
        copied: bool,
        /// Publish a new lease for this workspace if the stored one is refused
        #[arg(long, group = "repaired")]
        ws: Option<String>,
        /// Publish new roots for repo/, artifacts/ and shared/ if a stored one is refused
        #[arg(long, group = "repaired")]
        shared: bool,
        /// Mark, copied from the message of the host that refused the lease or the root. With
        /// --ws it is EPOCH:UPDATED_AT:ROOT_SNAPSHOT. With --shared the name of the slice comes
        /// first, and it can be given for each one
        #[arg(
            long,
            requires = "repaired",
            conflicts_with = "copied",
            value_name = "[SLICE:]NUMBER:UPDATED_AT:ROOT_SNAPSHOT",
            value_parser = RecoverMark::from_str
        )]
        mark: Vec<RecoverMark>,
        /// Restore the first readable snapshot without the files it has lost, or nothing if none
        /// can be read
        #[arg(long, requires = "repaired", conflicts_with = "copied")]
        accept_loss: bool,
        /// Replace an access record that the bucket and every machine and host have lost. Ends
        /// the access of every host
        #[arg(long, conflicts_with = "repaired")]
        lost_record: bool,
        /// Report what is lost without changing anything
        #[arg(long, requires = "lost_record")]
        dry_run: bool,
        /// Member that had lost access before, and when. What it stored later does not count.
        /// Repeat for each one
        #[arg(
            long,
            requires = "lost_record",
            value_name = "ENDPOINT_ID@TIME",
            value_parser = parse_removed
        )]
        revoked: Vec<RemovedMember>,
        /// Host that had access whenever it stored something, so that all of it counts. Repeat
        /// for each one that the command asks about
        #[arg(
            long,
            requires = "lost_record",
            value_name = "ENDPOINT_ID",
            value_parser = |raw: &str| IrohEndpointId::from_hex(raw).map_err(|e| e.to_string())
        )]
        keep: Vec<IrohEndpointId>,
    },
    /// List the hosts that have access to a Space now
    Members {
        /// Space handle
        name: String,
        /// Print a versioned JSON envelope instead of text
        #[arg(long)]
        json: bool,
    },
    /// End a host's access to a Space and change the Space's keys
    #[command(
        group = clap::ArgGroup::new("target").required(true),
        override_usage = "kleya space revoke [OPTIONS] <NAME>\n       \
                          --node <NODE> | --member <ENDPOINT_ID>"
    )]
    Revoke {
        /// Space handle
        name: String,
        /// Node name or host ID, also of a Node that was revoked
        #[arg(long, group = "target")]
        node: Option<String>,
        /// Endpoint ID, as listed by `kleya space members`
        #[arg(long, group = "target", value_name = "ENDPOINT_ID")]
        member: Option<String>,
        #[command(flatten)]
        publish: SpacePublishArgs,
    },
    /// Change the keys of a Space without revoking a host
    RotateKeys {
        /// Space handle
        name: String,
        #[command(flatten)]
        publish: SpacePublishArgs,
    },
    /// Inspect or stop a Space's local kleya-spaced daemon
    Daemon {
        #[command(subcommand)]
        action: SpaceDaemonCommand,
    },
}

/// Options of the commands that change the keys of a Space.
#[derive(Args, Debug, Clone, Copy)]
pub struct SpacePublishArgs {
    /// Go on although some hosts with access cannot get the new keys. They must be attached again
    #[arg(long)]
    pub allow_undelivered: bool,
    /// Do not ask for confirmation
    #[arg(long)]
    pub yes: bool,
}

#[derive(Subcommand, Debug)]
pub enum SpaceWsCommand {
    /// Create or attach a workspace inside a mounted Space
    Attach {
        /// Space handle
        name: String,
        /// Workspace handle
        ws: String,
        /// What happens to the workspace while this host cannot check its lease [default: the mode
        /// with which the Space was last mounted or attached here]
        #[arg(long, value_enum)]
        lease_mode: Option<LeaseModeArg>,
        /// Explicitly take over an existing lease from another host
        #[arg(long)]
        takeover: bool,
        /// Check out this branch or commit in the workspace, which must be empty: a Git worktree,
        /// and `jj` in it unless the Space was made for `git`
        #[arg(long, value_name = "REVISION", allow_hyphen_values = true)]
        from: Option<String>,
    },
    /// Store every edit made in a leased workspace now, and wait until that is confirmed
    Flush {
        /// Space handle
        name: String,
        /// Workspace handle
        ws: String,
    },
    /// Gracefully flush and release a leased workspace
    Release {
        /// Space handle
        name: String,
        /// Workspace handle
        ws: String,
    },
    /// List workspaces currently leased on this host
    List {
        /// Space handle
        name: String,
        /// Print a versioned JSON envelope instead of rows
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum SpaceQuarantineCommand {
    /// List the quarantines of all hosts, with what is in them and where they are
    List {
        /// Space handle
        name: String,
        /// Print a versioned JSON envelope instead of rows
        #[arg(long)]
        json: bool,
    },
    /// Bring the edits of a quarantine back to a workspace that this host holds
    ///
    /// Only files that were edited are restored. Where the workspace has a newer version, that one
    /// stays, and the restored file is put beside it as `<FILE>.conflict-<HOST>`. Nothing is
    /// deleted, and the quarantine stays.
    #[command(
        override_usage = "kleya space quarantine restore [OPTIONS] <NAME>\n       <QUARANTINE>"
    )]
    Restore {
        /// Space handle
        name: String,
        /// Name of the quarantine, `<WS>@epoch-<E>`
        quarantine: QuarantineName,
        /// Host that made the edits, by its ID or the first 8 or more characters of it [default:
        /// this host, or else the only one that has a quarantine of this name]
        #[arg(long)]
        host: Option<String>,
        /// Workspace that gets the files [default: that of the quarantine]
        #[arg(long)]
        ws: Option<String>,
        /// Say what would happen to each file, and change nothing
        #[arg(long)]
        dry_run: bool,
        /// Print a versioned JSON envelope instead of rows
        #[arg(long)]
        json: bool,
    },
    /// Delete one quarantine, here and in the bucket
    #[command(
        override_usage = "kleya space quarantine delete [OPTIONS] <NAME>\n       <QUARANTINE>"
    )]
    Delete {
        /// Space handle
        name: String,
        /// Name of the quarantine, `<WS>@epoch-<E>`
        quarantine: QuarantineName,
        /// Host that made the edits, by its ID or the first 8 or more characters of it. That of
        /// another host needs a grant for the whole Space [default: this host]
        #[arg(long)]
        host: Option<String>,
        /// Skip the confirmation. Commits, branches and artifacts that this host has nowhere else
        /// then prevent the deletion
        #[arg(long)]
        yes: bool,
        /// Delete those as well
        #[arg(long)]
        discard_commits: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum SpaceStoreCommand {
    /// Move the local store to the place that the configuration names
    ///
    /// The place is `store_dir` under `[spaces]` or `[spaces.<name>]`. The Space must not be
    /// mounted: `kleya space unmount <name> --offline` keeps every edit in the store. The old
    /// store is deleted once the new one is complete, compared and in use.
    Move {
        /// Space handle
        name: String,
        /// Print a versioned JSON envelope instead of text
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum SpaceScratchCommand {
    /// Print the host-local scratch path for a mounted Space
    Path {
        /// Space handle
        name: String,
    },
    /// Remove files under the host-local scratch directory
    Clean {
        /// Space handle
        name: String,
        /// Delete what tools keep outside the mount instead, for every workspace on this host
        #[arg(long)]
        host_files: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum SpaceArtifactCommand {
    /// Copy a local file into artifacts/, where it appears once it is complete
    Publish {
        /// Space handle
        name: String,
        /// Source file path on disk
        file: PathBuf,
        /// Path within artifacts/, which may contain directories [default: basename of FILE]
        #[arg(long)]
        key: Option<String>,
    },
    /// List artifacts published in a mounted Space
    List {
        /// Space handle
        name: String,
        /// Print a versioned JSON envelope instead of rows
        #[arg(long)]
        json: bool,
    },
    /// Copy a published artifact out of a mounted Space
    #[command(override_usage = "kleya space artifact get [OPTIONS] <NAME> <KEY>\n       <DEST>")]
    Get {
        /// Space handle
        name: String,
        /// Artifact relative path inside artifacts/
        key: String,
        /// Destination local file path
        dest: PathBuf,
    },
}

#[derive(Subcommand, Debug)]
pub enum SpaceCredsCommand {
    /// Authorize credentials and install a root-signed SealedCredentials packet
    #[command(
        override_usage = "kleya space creds sync [OPTIONS] <NAME>\n       --preset <NAME[=VARIABLE]>"
    )]
    Sync(SpaceCredsSyncArgs),
    /// Zeroize cached credentials inside kleya-spaced and revoke them
    Revoke {
        /// Space handle
        name: String,
        /// Revoke on a paired remote Node instead of local kleya-spaced
        #[arg(long)]
        node: Option<String>,
    },
}

#[derive(Args, Debug)]
pub struct SpaceCredsSyncArgs {
    /// Space handle
    pub name: String,
    /// Secret for the programs in the Space: a preset (aws, github, agent, gcp, azure,
    /// cloudflare, git) or the name of a stored secret, and perhaps another variable for it
    #[arg(long = "preset", required = true, value_name = "NAME[=VARIABLE]")]
    pub presets: Vec<String>,
    /// Hours until kleya-spaced wipes its copy, 1 to 168 [default: when the source ends, and 24
    /// for a stored secret]
    #[arg(long, value_name = "HOURS")]
    pub ttl_hours: Option<u64>,
    /// Also persist grants/current.sealed to S3. Not with a stored secret
    #[arg(long)]
    pub persist_s3: bool,
    /// Deliver credentials to a paired remote Node instead of local kleya-spaced
    #[arg(long)]
    pub node: Option<String>,
}

#[derive(Subcommand, Debug)]
pub enum SpaceDaemonCommand {
    /// Print status of a Space's local kleya-spaced daemon
    Status {
        /// Space handle
        name: String,
    },
    /// Stop a Space's local kleya-spaced daemon
    Stop {
        /// Space handle
        name: String,
        /// Force stop without flushing
        #[arg(long)]
        force: bool,
    },
}

#[derive(Args, Debug)]
pub struct SignCommitArgs {
    /// OpenSSH ssh-keygen -Y operation (sign, verify, check-novalidate, find-principals)
    #[arg(short = 'Y', value_name = "OP")]
    pub operation: String,
    /// Signing key marker or allowed_signers file path
    #[arg(short = 'f', value_name = "FILE")]
    pub key_file: Option<PathBuf>,
    /// OpenSSH signature namespace (e.g. git)
    #[arg(short = 'n', value_name = "NAMESPACE", default_value = "git")]
    pub namespace: String,
    /// Signature file path (for verify / check-novalidate / find-principals)
    #[arg(short = 's', value_name = "SIGFILE")]
    pub sig_file: Option<PathBuf>,
    /// Signer principal identity (for verify)
    #[arg(short = 'I', value_name = "PRINCIPAL")]
    pub principal: Option<String>,
    /// The signing key is in an agent (for sign, where it has no effect)
    #[arg(short = 'U')]
    pub agent_key: bool,
    /// Option for ssh-keygen, such as verify-time (not for sign)
    #[arg(short = 'O', value_name = "OPTION")]
    pub options: Vec<String>,
    /// File with revoked keys (not for sign)
    #[arg(short = 'r', value_name = "FILE")]
    pub revocation_file: Option<PathBuf>,
    /// Target Space handle override (also read from KLEYA_SPACE)
    #[arg(long, env = "KLEYA_SPACE", hide_env_values = true)]
    pub space: Option<String>,
    /// Target workspace override (also read from KLEYA_SPACE_WS)
    #[arg(long, env = "KLEYA_SPACE_WS", hide_env_values = true)]
    pub ws: Option<String>,
    /// Payload file path (reads stdin when omitted)
    pub files: Vec<PathBuf>,
}

#[derive(Subcommand, Debug)]
pub enum ConfigCmd {
    /// Print loaded configuration as TOML before runtime overrides
    Show,
    /// Print the loaded file path or indicate built-in defaults
    Path,
}

#[derive(Args, Debug)]
pub struct CompletionsArgs {
    /// Target shell (bash, zsh, fish, elvish, powershell)
    #[arg(value_enum)]
    pub shell: clap_complete::Shell,
}

#[derive(Args, Debug)]
#[allow(clippy::struct_excessive_bools)]
pub struct UpdateArgs {
    /// Report the update plan without downloading or replacing files
    #[arg(long, conflicts_with = "yes")]
    pub check: bool,
    /// Skip confirmation and replace binaries
    #[arg(long, short = 'y')]
    pub yes: bool,
    /// Consider prereleases even from a stable build
    #[arg(long, conflicts_with = "release")]
    pub pre: bool,
    /// Install a specific release version (e.g. 0.1.0 or v0.1.0-rc.7)
    #[arg(long = "version", value_name = "VERSION")]
    pub release: Option<String>,
    /// Print the UpdatePlan as a versioned JSON envelope
    #[arg(long)]
    pub json: bool,
}
