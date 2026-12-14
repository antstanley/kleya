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
    /// Manage launch templates
    Template {
        #[command(subcommand)]
        action: TemplateCmd,
    },
    /// Launch one development instance and wait for Running
    Launch(LaunchArgs),
    /// List managed instances
    List(ListArgs),
    /// Open or print an SSH session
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
    pub attachment: crate::attachment::Attachment,
    /// Use or create this launch template (default: default)
    #[arg(long)]
    pub template: Option<String>,
    /// Set the instance name instead of generating one
    #[arg(long)]
    pub name: Option<String>,
    /// Override the template instance type for this launch
    #[arg(long)]
    pub instance_type: Option<String>,
    /// Request Spot capacity. Selecting on-demand leaves the template market unchanged
    #[arg(long, value_enum)]
    pub market: Option<Market>,
    /// Attach via SSH after TCP readiness and, by default, cloud-init completion
    #[arg(long)]
    pub connect: bool,
    /// Wait for cloud-init over SSH even without attachment. Wins over --no-wait-bootstrap
    #[arg(long)]
    pub wait_bootstrap: bool,
    /// With --connect, wait only for TCP port 22 unless --wait-bootstrap is set
    #[arg(long)]
    pub no_wait_bootstrap: bool,
    /// Print the plan without provisioning. May query SSM for the AMI
    #[arg(long)]
    pub dry_run: bool,
    /// Delete and replace an orphaned cloud key when its local private key is missing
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
