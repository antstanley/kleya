use clap::{Args, Parser, Subcommand, ValueEnum};

#[derive(Parser, Debug)]
#[command(name = "kleya", version, about = "Bootstrap AWS spot dev boxes")]
pub struct Cli {
    #[command(subcommand)]
    pub command: Cmd,
    /// Load this file instead of searching for configuration
    #[arg(long, global = true, hide_env_values = true, env = "KLEYA_CONFIG")]
    pub config: Option<String>,
    /// Select an AWS profile ahead of `KLEYA_PROFILE`, `AWS_PROFILE` and file defaults. Does not verify identity.
    #[arg(long, global = true, hide_env_values = true, env = "KLEYA_PROFILE")]
    pub profile: Option<String>,
    /// Override the configured AWS region
    #[arg(long, global = true, hide_env_values = true, env = "KLEYA_REGION")]
    pub region: Option<String>,
    /// Select the compute provider (aws only)
    #[arg(long, global = true, hide_env_values = true, env = "KLEYA_PROVIDER")]
    pub provider: Option<String>,
    /// Refuse to run under any other AWS account. Set by local terminal handoff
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

#[derive(Copy, Clone, Debug, ValueEnum)]
pub enum LogFormat {
    Text,
    Json,
}

#[derive(Subcommand, Debug)]
pub enum Cmd {
    /// Inspect or stop the local iroh connection daemon
    Daemon {
        #[command(subcommand)]
        action: DaemonCommand,
    },
    /// Run the Linux development service or print its fingerprint
    Service {
        #[command(subcommand)]
        action: Option<ServiceCommand>,
    },
    /// Control a managed box over authenticated iroh streams
    Remote {
        #[command(subcommand)]
        action: RemoteCommand,
    },
    /// Manage launch templates
    Template {
        #[command(subcommand)]
        action: TemplateCmd,
    },
    /// Launch one development instance and wait for Running
    Launch(LaunchArgs),
    /// List managed instances
    List(ListArgs),
    /// Open a service shell or attach to a legacy SSH box
    Connect(ConnectArgs),
    /// Terminate one instance (confirmation defaults to no)
    Terminate(TerminateArgs),
    /// Inspect local configuration
    Config {
        #[command(subcommand)]
        action: ConfigCmd,
    },
    /// Print shell completion script for the requested shell.
    Completions(CompletionsArgs),
    /// Replace this kleya with the newest release (confirmation defaults to no)
    #[command(visible_alias = "upgrade")]
    Update(UpdateArgs),
}

#[derive(Args, Debug)]
pub struct UpdateArgs {
    /// Report the installed and the newest version and change nothing
    #[arg(long, conflicts_with = "yes")]
    pub check: bool,
    /// Skip confirmation and replace the executable
    #[arg(long, short = 'y')]
    pub yes: bool,
    /// Consider prereleases. A prerelease build always does
    #[arg(long, conflicts_with = "release")]
    pub pre: bool,
    /// Install this release, such as 0.1.0 or v0.1.0-rc.5, even if it is older
    #[arg(long = "version", value_name = "VERSION")]
    pub release: Option<String>,
}

#[derive(Args, Debug)]
pub struct CompletionsArgs {
    /// Target shell (bash, zsh, fish, elvish, powershell).
    #[arg(value_enum)]
    pub shell: clap_complete::Shell,
}

#[derive(Subcommand, Debug)]
pub enum TemplateCmd {
    /// Create a launch template
    Create(TemplateCreateArgs),
    /// Create a version and promote it to default
    Update(TemplateUpdateArgs),
    /// List launch templates
    List(TemplateListArgs),
    /// Delete a template (confirmation defaults to no)
    Delete {
        /// Template name to delete
        name: String,
        /// Skip confirmation and delete immediately
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Args, Debug)]
pub struct TemplateCreateArgs {
    /// Launch template name
    #[arg(long)]
    pub name: String,
    /// AMI ID instead of the configured image
    #[arg(long)]
    pub ami: Option<String>,
    /// Override the configured instance type
    #[arg(long)]
    pub instance_type: Option<String>,
    /// Override the configured EC2 key name
    #[arg(long)]
    pub key_name: Option<String>,
    /// Read a UTF-8 bootstrap script instead of rendering the embedded script
    #[arg(long)]
    pub user_data: Option<String>,
}

#[derive(Args, Debug)]
pub struct TemplateUpdateArgs {
    /// Launch template name
    #[arg(long)]
    pub name: String,
    /// AMI ID instead of the configured image
    #[arg(long)]
    pub ami: Option<String>,
    /// Override the configured instance type
    #[arg(long)]
    pub instance_type: Option<String>,
    /// Override the configured EC2 key name
    #[arg(long)]
    pub key_name: Option<String>,
    /// Read a UTF-8 bootstrap script instead of rendering the embedded script
    #[arg(long)]
    pub user_data: Option<String>,
}

#[derive(Args, Debug, Default)]
pub struct TemplateListArgs {
    /// Print the versioned JSON envelope instead of rows
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
#[allow(clippy::struct_excessive_bools)]
pub struct LaunchArgs {
    #[command(flatten)]
    pub service_options: ServiceOptions,
    #[command(flatten)]
    pub attachment: crate::attachment::Attachment,
    /// Use or create this launch template with --ssh
    #[arg(long)]
    pub template: Option<String>,
    /// Set the instance name instead of generating one
    #[arg(long)]
    pub name: Option<String>,
    /// Override the instance type for this launch
    #[arg(long)]
    pub instance_type: Option<String>,
    /// Select the service market. With --ssh, on-demand leaves the template market unchanged
    #[arg(long, value_enum)]
    pub market: Option<Market>,
    /// Open a terminal after bootstrap (iroh by default, SSH with --ssh)
    #[arg(long)]
    pub connect: bool,
    /// Wait for authenticated bootstrap readiness even without attachment
    #[arg(long)]
    pub wait_bootstrap: bool,
    /// Skip readiness for service launches without work. With --ssh --connect, wait only for TCP port 22 unless --wait-bootstrap is set
    #[arg(long)]
    pub no_wait_bootstrap: bool,
    /// Print the plan without provisioning. May query SSM for the AMI
    #[arg(long)]
    pub dry_run: bool,
    /// With --ssh, delete and replace an orphaned cloud key when its local private key is missing
    #[arg(long)]
    pub regenerate_key: bool,
}

#[derive(Copy, Clone, Debug, ValueEnum)]
pub enum Market {
    Spot,
    OnDemand,
}

#[derive(Args, Debug)]
pub struct ListArgs {
    /// Print the versioned JSON envelope instead of rows
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct ConnectArgs {
    #[command(flatten)]
    pub attachment: crate::attachment::Attachment,
    /// Managed name or instance ID
    pub name: String,
    /// Resolve instance and local key, then print the SSH command without connecting
    #[arg(long)]
    pub print: bool,
    /// Start a shell without tmux
    #[arg(long)]
    pub no_tmux: bool,
    /// Override the tmux session (1–63 lowercase letters, digits, underscores or hyphens)
    #[arg(long)]
    pub tmux_session: Option<String>,
    /// Resolve this instance ID directly instead of looking up the positional target
    #[arg(long, name = "instance-id")]
    pub instance_id: Option<String>,
}

#[derive(Args, Debug)]
pub struct TerminateArgs {
    /// Managed name or direct i- ID (no ownership check for IDs)
    pub name: String,
    /// Skip confirmation and terminate immediately
    #[arg(long)]
    pub yes: bool,
}

#[derive(Subcommand, Debug)]
pub enum ConfigCmd {
    /// Print loaded configuration as TOML before runtime overrides
    Show,
    /// Print the loaded file path or indicate built-in defaults
    Path,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum EnrollmentArg {
    Secret,
    Fingerprint,
}

#[derive(Args, Debug, Default)]
pub struct ServiceOptions {
    /// Use persistent iroh service mode (default). Requires outbound access to relays
    #[arg(long, conflicts_with = "ssh")]
    pub service: bool,
    /// Opt into legacy template provisioning, SSH keys and TCP port 22
    #[arg(long)]
    pub ssh: bool,
    /// Use a single-use secret (default) or independently verify a service fingerprint
    #[arg(long, value_enum, conflicts_with = "ssh")]
    pub enrollment: Option<EnrollmentArg>,
    /// Replace persistent settings on the box from a JSON document
    #[arg(long, conflicts_with = "ssh")]
    pub machine: Option<std::path::PathBuf>,
    /// Run this local job document after machine configuration, before optional attachment
    #[arg(long, conflicts_with = "ssh")]
    pub remote_job: Option<std::path::PathBuf>,
}

#[derive(Subcommand, Debug)]
pub enum DaemonCommand {
    /// Print whether the local daemon is running
    Status,
    /// Close idle connections and exit the local daemon
    Stop,
    /// Run the local daemon in the foreground
    #[command(hide = true)]
    Serve,
}

#[derive(Subcommand, Debug)]
pub enum ServiceCommand {
    /// Print the installed service identity fingerprint
    Fingerprint,
    /// Print the revision this executable is built from
    Revision,
}

#[derive(Subcommand, Debug)]
pub enum RemoteCommand {
    /// Replace the active machine revision from a JSON document
    Configure {
        /// Managed instance name or ID
        handle: String,
        /// Local JSON file
        file: std::path::PathBuf,
    },
    /// Run a snapshot of a job and its optional local Bash script
    Apply {
        /// Managed instance name or ID
        handle: String,
        /// Local JSON file
        file: std::path::PathBuf,
    },
    /// Run one program with separate stdin, stdout and stderr
    Exec {
        /// Managed instance name or ID
        handle: String,
        #[arg(last = true, required = true)]
        /// Remote executable and literal arguments
        argv: Vec<String>,
    },
    /// Supervise a coding harness until it exits or the controller disconnects
    Harness {
        /// Managed instance name or ID
        handle: String,
        #[arg(long)]
        /// Use a PTY with merged output and terminal resize
        pty: bool,
        #[arg(last = true, required = true)]
        /// Remote executable and literal arguments
        argv: Vec<String>,
    },
    /// Create an external terminal session (remote adapter by default)
    Terminal {
        /// Managed instance name or ID
        handle: String,
        #[arg(long)]
        /// Launch in a local terminal using this adapter JSON file
        local_adapter: Option<std::path::PathBuf>,
        #[arg(last = true, required = true)]
        /// Remote executable and literal arguments
        argv: Vec<String>,
    },
    /// Verify an independently obtained SHA-256 fingerprint for a pending launch
    #[command(
        override_usage = "kleya remote enroll [OPTIONS] <HANDLE>\n       --fingerprint <SHA>"
    )]
    Enroll {
        /// Managed instance name or ID
        handle: String,
        #[arg(long, value_name = "SHA")]
        /// Full SHA-256 fingerprint from a trusted channel
        fingerprint: String,
    },
    /// Disable service access on a paired box
    Revoke {
        /// Managed instance name or ID
        handle: String,
    },
    /// Copy one regular file from or to the box, verified by BLAKE3
    Copy {
        /// Managed instance name or ID
        handle: String,
        /// Source file. A leading colon marks a path on the box
        source: String,
        /// Destination file or directory. A leading colon marks a path on the box
        dest: String,
        #[arg(long)]
        /// Replace an existing destination file
        force: bool,
        #[arg(long)]
        /// Keep an interrupted copy from the box as DEST.kleya-part and continue from it
        resume: bool,
    },
    /// Replace the service on a paired box with the one of this kleya's revision
    Update {
        /// Managed instance name or ID
        handle: String,
        #[arg(long, value_name = "FILE")]
        /// Push this Linux executable instead of the release of this version
        binary: Option<std::path::PathBuf>,
    },
}

impl RemoteCommand {
    #[must_use]
    pub fn handle(&self) -> &str {
        match self {
            Self::Configure { handle, .. }
            | Self::Apply { handle, .. }
            | Self::Exec { handle, .. }
            | Self::Harness { handle, .. }
            | Self::Terminal { handle, .. }
            | Self::Enroll { handle, .. }
            | Self::Copy { handle, .. }
            | Self::Update { handle, .. }
            | Self::Revoke { handle } => handle,
        }
    }
}
