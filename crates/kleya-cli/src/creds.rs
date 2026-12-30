//! `kleya creds`: secrets that the operator keeps on this machine for programs on Nodes, and the
//! list of the Nodes that got one.

mod approvals;
mod approve;
mod deliveries;
mod files;
mod keychain;
mod status;
mod store;
mod value;

pub use approvals::{SecretApproval, ServerDigests, Standing};
pub use deliveries::{DeliveredAs, Deliveries, SecretDelivery};
pub use keychain::Keychain;
pub use store::{SecretInfo, SecretStore};
pub use value::{Salt, SecretFingerprint, SecretValue};

#[cfg(test)]
pub(crate) use {keychain::tests::Fake as KeychainFake, store::tests as store_tests};

use crate::{
    bus::resolve_bin_dir,
    caller::Kleya,
    clap_args::CredsCommand,
    config_loader::shown_file,
    output, plugin, session,
    space::{configured_spaces, load_space_config},
};
use files::invalid;
use kleya_core::{
    model::primitives::SecretName,
    secrets::{is_preset, SecretVariable, AGENT_PRESET, AGENT_VARIABLE_DEFAULT},
    Error, ParsedConfig, Result,
};
use kleya_ipc::{forbid_core_dumps, is_system_runtime_dir, KLEYAD_SOCKET_NAME, SYSTEM_RUNTIME_DIR};
use std::{io, path::Path};
use time::OffsetDateTime;
use tokio::signal::unix::{signal, SignalKind};
use tokio_util::sync::CancellationToken;

/// Run `kleya creds`.
pub async fn run(
    action: CredsCommand,
    cfg: &ParsedConfig,
    cancel: &CancellationToken,
) -> Result<i32> {
    match action {
        CredsCommand::Store { name, variable } => {
            run_store(&name, variable.as_deref(), cfg, cancel).await
        }
        CredsCommand::Remove { name } => run_remove(&name),
        CredsCommand::Approve {
            names,
            hours,
            library,
            end,
        } => {
            if end {
                return approve::end(&names);
            }
            approve::give(&names, library.as_deref(), hours, cfg, cancel).await
        }
        CredsCommand::Status { name, json } => status::run(name.as_deref(), json, cfg),
    }
}

/// The command that stores `name` again.
fn store_command(name: &SecretName, variable: &SecretVariable) -> String {
    if name.as_str() == AGENT_PRESET && variable.as_str() == AGENT_VARIABLE_DEFAULT {
        return format!("{Kleya} creds store {name}");
    }
    format!("{Kleya} creds store {name} --variable {variable}")
}

/// A command that would store `name`, with a variable made of it.
fn store_example(name: &SecretName) -> String {
    if name.as_str() == AGENT_PRESET {
        return format!("{Kleya} creds store {name}");
    }
    let variable = name.as_str().to_ascii_uppercase().replace('-', "_");
    format!("{Kleya} creds store {name} --variable {variable}_TOKEN")
}

/// Whether `kleya creds store` takes `name`: `agent`, and every name that is not a preset.
#[must_use]
pub fn can_be_stored(name: &SecretName) -> bool {
    name.as_str() == AGENT_PRESET || !is_preset(name.as_str())
}

/// The error for a secret that is needed and not stored.
#[must_use]
pub fn missing(name: &SecretName) -> Error {
    let first = if name.as_str() == AGENT_PRESET {
        "Get a token with: claude setup-token, and store it with"
    } else {
        "Store it with"
    };
    invalid(format!(
        "{name} is not stored on this machine. Nothing was sent. {first}: {}",
        store_example(name)
    ))
}

/// One line for each secret: name, variable and fingerprint, one below the other.
pub(crate) fn table<'a>(secrets: impl Iterator<Item = &'a SecretInfo>) -> Vec<String> {
    let secrets: Vec<_> = secrets.collect();
    let widest = |of: fn(&SecretInfo) -> usize| secrets.iter().map(|it| of(it)).max().unwrap_or(0);
    let name_width = widest(|it| it.name.as_str().len());
    let variable_width = widest(|it| it.variable.as_str().len());
    let line = |it: &&SecretInfo| {
        let (name, variable) = (it.name.as_str(), it.variable.as_str());
        format!(
            "  {name:name_width$}  {variable:variable_width$}  {}",
            it.fingerprint
        )
    };
    secrets.iter().map(line).collect()
}

/// Add deliveries to the list, before anything is sent.
pub fn record(store: &SecretStore, entries: &[SecretDelivery], now: u64) -> Result<()> {
    deliveries::record(store.root(), entries, now)
}

/// Whether there is something at `path`, or this user may not see whether there is.
fn can_exist(path: &Path) -> bool {
    path.try_exists().unwrap_or(true)
}

/// Whether this machine is a Node, whose disk can go to somebody else.
fn is_node() -> bool {
    // Only looks: to resolve the directory would also make it, which fails where it is missing.
    let chosen = std::env::var_os("KLEYA_RUNTIME_DIR").filter(|dir| !dir.is_empty());
    chosen.map_or_else(
        || can_exist(&Path::new(SYSTEM_RUNTIME_DIR).join(KLEYAD_SOCKET_NAME)),
        |dir| is_system_runtime_dir(Path::new(&dir)),
    )
}

/// Refuse to store a secret on the disk of a Node.
fn refuse_on_node() -> Result<()> {
    if is_node() {
        return Err(invalid(
            "this machine is a Node, and a secret would stay on its disk; store it on your own \
             machine, and send it from there with --preset NAME, for one program with kleya node \
             exec and the commands like it, or for a Space with kleya space creds sync",
        ));
    }
    Ok(())
}

/// The variable for `name`: what the operator says, or that of `claude setup-token`.
fn variable_for(name: &SecretName, asked: Option<&str>) -> Result<SecretVariable> {
    match asked {
        Some(raw) => SecretVariable::new(raw),
        None if name.as_str() == AGENT_PRESET => SecretVariable::new(AGENT_VARIABLE_DEFAULT),
        None => Err(invalid(format!(
            "say in which environment variable programs get {name}, for example: {}",
            store_example(name)
        ))),
    }
}

async fn run_store(
    name: &str,
    variable: Option<&str>,
    cfg: &ParsedConfig,
    cancel: &CancellationToken,
) -> Result<i32> {
    forbid_core_dumps()?;
    let name = SecretName::new(name)?;
    if !can_be_stored(&name) {
        return Err(invalid(format!(
            "{name} has sources of its own and cannot be stored; give a permanent token for it \
             another name, for example: {Kleya} creds store my-{name} --variable VARIABLE"
        )));
    }
    let variable = variable_for(&name, variable)?;
    kleya_core::secrets::check_variable_of(&name, &variable)?;
    refuse_on_node()?;
    let store = SecretStore::open_default()?;
    let value = enter_value(&name, cancel).await?;
    let now = session::now_unix()?;
    let ended = approval_in_force(&store, &name, now);
    let info = store.store(&name, variable, value, now)?;
    if let Some(ended) = ended {
        // Its file does not say which Library it was.
        let servers = ended.servers().map_or("", |_| " --library <LIBRARY>");
        output::hint(format_args!(
            "the approval of {name} has ended, because it was for the value before. To approve \
             this one: {Kleya} creds approve {name}{servers}"
        ));
    }
    output::line(format_args!(
        "stored {name} as {} ({})",
        info.variable, info.fingerprint
    ))?;
    hint_at_other_sources(&name, cfg);
    Ok(0)
}

/// The approval of `name` that counts at `now`. What cannot be read approves nothing.
fn approval_in_force(store: &SecretStore, name: &SecretName, now: u64) -> Option<SecretApproval> {
    let info = store.info(name).ok()??;
    let approval = store.approval(name).ok()??;
    let standing = approval.standing(Some(&info.fingerprint), now);
    (standing == Standing::InForce).then_some(approval)
}

/// Ask for a value, or read it from stdin. An end of the session of the terminal counts as an
/// interrupt, so that the modes of the terminal are always restored.
async fn enter_value(name: &SecretName, cancel: &CancellationToken) -> Result<SecretValue> {
    let is_asked = io::IsTerminal::is_terminal(&io::stdin());
    let question = format!("value of {name}, which is not shown: ");
    let stop = cancel.child_token();
    let _stops_reader = stop.clone().drop_guard();
    let mut terminated = signal(SignalKind::terminate())?;
    let mut hung_up = signal(SignalKind::hangup())?;
    let reader = stop.clone();
    let mut reading = tokio::task::spawn_blocking(move || {
        value::read_value(|| output::prompt(question), &reader)
    });
    let read = loop {
        tokio::select! {
            read = &mut reading => break read,
            _ = terminated.recv() => stop.cancel(),
            _ = hung_up.recv() => stop.cancel(),
        }
    };
    if is_asked {
        output::hint("");
    }
    read.map_err(|error| Error::Io(io::Error::other(error)))?
}

fn run_remove(name: &str) -> Result<i32> {
    let name = SecretName::new(name)?;
    SecretStore::open_default()?.remove(&name)?;
    output::line(format_args!("{name} is no longer stored on this machine"))?;
    output::hint(format_args!(
        "Nodes that got it can still use it: {Kleya} creds status names them, and only its issuer \
         can end it"
    ));
    Ok(0)
}

/// What supplies a secret in place of the stored one.
pub(crate) struct OtherSource {
    /// It, and the name that it is used for.
    what: String,
    /// What the operator does to have the stored secret used.
    way_out: String,
}

/// What is used for `name` in place of the stored secret, wherever that is sent to.
pub(crate) fn other_source(name: &SecretName, cfg: &ParsedConfig) -> Result<Option<OtherSource>> {
    let used = format!("is used for {name} in place of the stored secret");
    if let Some(program) = std::env::var_os("KLEYA_SESSION_PROVIDER") {
        let program = program.to_string_lossy();
        return Ok(Some(OtherSource {
            what: format!("the program '{program}' of KLEYA_SESSION_PROVIDER {used}"),
            way_out: "unset KLEYA_SESSION_PROVIDER".into(),
        }));
    }
    let bin_dir = resolve_bin_dir(cfg)?;
    if let Some(path) = plugin::discover_auth_plugin(&bin_dir, name.as_str())? {
        return Ok(Some(OtherSource {
            what: format!("the plugin '{}' {used}", path.display()),
            way_out: format!(
                "move that program out of the directory '{}'",
                bin_dir.display()
            ),
        }));
    }
    let is_bound = cfg.credentials.contains_key(name.as_str());
    Ok(is_bound.then(|| OtherSource {
        what: format!(
            "credentials.{name} of the configuration is used in place of the stored secret"
        ),
        way_out: format!("remove credentials.{name} from {}", shown_file(cfg)),
    }))
}

/// The secret `name`, if a server on this machine can get it at each start without a person. If
/// not, why, and what helps.
pub(crate) fn for_each_start(
    store: &SecretStore,
    name: &SecretName,
    cfg: &ParsedConfig,
) -> std::result::Result<SecretInfo, String> {
    if !can_be_stored(name) {
        return Err(format!(
            "{name} is issued anew each time, which needs a person at each start"
        ));
    }
    let other = other_source(name, cfg).map_err(|error| error.to_string())?;
    if let Some(OtherSource { what, way_out }) = other {
        return Err(format!(
            "{what}, and could need a person at each start. To use the stored one, {way_out}"
        ));
    }
    match store.info(name) {
        Ok(Some(info)) => Ok(info),
        Ok(None) if is_node() => Err(format!(
            "{name} is not stored here, because this machine is a Node, which keeps no secrets"
        )),
        Ok(None) => Err(format!(
            "{name} is not stored on this machine. Store it with: {}",
            store_example(name)
        )),
        Err(error) => Err(error.to_string()),
    }
}

/// Say on stderr if something else is used in place of the stored secret.
fn hint_at_other_sources(name: &SecretName, cfg: &ParsedConfig) {
    match other_source(name, cfg) {
        Ok(None) => {}
        Ok(Some(OtherSource { what, way_out })) => {
            return output::hint(format_args!("{what}. To use the stored one, {way_out}"));
        }
        Err(error) => output::hint(format_args!(
            "cannot see whether a plugin is used for {name}: {error}"
        )),
    }
    hint_at_sources_of_spaces(name);
}

fn hint_at_sources_of_spaces(name: &SecretName) {
    for space in configured_spaces().unwrap_or_default() {
        let config = load_space_config(space.as_str());
        if config.is_ok_and(|config| config.credential_sources.contains_key(name.as_str())) {
            output::hint(format_args!(
                "in space '{space}', its own source of {name} is used in place of the stored \
                 secret"
            ));
        }
    }
}

/// Why the operator reads what a Node got.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Parting {
    Revoked,
    /// Nobody can use its memory and disk any more, as far as Kleya knows.
    Terminated,
}

/// Say which stored secrets the machine with one of `host_ids` got. Nothing if it got none.
pub(crate) fn warn_of_deliveries(node: &str, host_ids: &[String], parting: Parting) {
    let read = files::default_root().and_then(|root| deliveries::read(&root));
    let list = read.unwrap_or_else(|error| Deliveries {
        entries: Vec::new(),
        problems: vec![error.to_string()],
    });
    for line in warning(node, host_ids, &list, parting) {
        output::hint(line);
    }
}

fn warning(node: &str, host_ids: &[String], list: &Deliveries, parting: Parting) -> Vec<String> {
    let got = list
        .entries
        .iter()
        .filter(|it| host_ids.contains(&it.host_id));
    let mut got: Vec<String> = got
        .map(|it| format!("{} ({}, {})", it.name, it.variable, it.fingerprint))
        .collect();
    got.sort();
    let mut lines = Vec::new();
    if !got.is_empty() {
        let got = got.join(", ");
        lines.push(match parting {
            Parting::Revoked => format!(
                "node '{node}' got stored secrets and can use each until its issuer ends it: \
                 {got}. If the Node is not trusted any more, end them there"
            ),
            Parting::Terminated => format!(
                "node '{node}' had got stored secrets, and each works until its issuer ends it: \
                 {got}. If a program there can have passed them on, end them there"
            ),
        });
    }
    if !list.problems.is_empty() {
        lines.extend(list.problems.iter().cloned());
        lines.push(format!(
            "the list of deliveries is not complete, so node '{node}' can have got other stored \
             secrets too"
        ));
    }
    lines
}

/// A time as in `2026-12-26 19:12 UTC`, without its seconds.
pub(crate) fn utc_minutes(unix: u64) -> String {
    let time = i64::try_from(unix)
        .ok()
        .and_then(|seconds| OffsetDateTime::from_unix_timestamp(seconds).ok());
    time.map_or_else(
        || unix.to_string(),
        |t| {
            let (year, month, day) = (t.year(), u8::from(t.month()), t.day());
            let (hour, minute) = (t.hour(), t.minute());
            format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02} UTC")
        },
    )
}

#[cfg(test)]
mod tests {
    use super::{store_tests::name, *};

    #[test]
    fn an_example_can_be_used_as_it_is() {
        for (raw, command) in [
            ("agent", "kleya creds store agent"),
            ("npm", "kleya creds store npm --variable NPM_TOKEN"),
            (
                "mcp-docs",
                "kleya creds store mcp-docs --variable MCP_DOCS_TOKEN",
            ),
        ] {
            let example = store_example(&name(raw));
            assert_eq!(example, command);
            let variable = example.split(' ').nth(5);
            assert!(variable_for(&name(raw), variable).is_ok(), "{raw}");
            assert!(missing(&name(raw)).to_string().ends_with(command));
        }
        let refusal = variable_for(&name("npm"), None).unwrap_err().to_string();
        assert!(refusal.ends_with("kleya creds store npm --variable NPM_TOKEN"));
    }

    #[test]
    fn presets_other_than_agent_are_not_stored() {
        for preset in ["aws", "azure", "cloudflare", "gcp", "git", "github"] {
            assert!(!can_be_stored(&name(preset)), "{preset}");
        }
        for other in ["agent", "npm", "codex", "mcp-docs"] {
            assert!(can_be_stored(&name(other)), "{other}");
        }
    }

    #[test]
    fn a_daemon_that_another_user_hides_can_exist() {
        use std::{fs, os::unix::fs::PermissionsExt as _};
        let tmp = tempfile::tempdir().unwrap();
        let (hidden, socket) = (tmp.path().join("run"), tmp.path().join("run/kleyad.sock"));
        assert!(!can_exist(&socket));
        fs::create_dir(&hidden).unwrap();
        assert!(!can_exist(&socket));
        if !rustix::process::geteuid().is_root() {
            fs::set_permissions(&hidden, fs::Permissions::from_mode(0o000)).unwrap();
            assert!(can_exist(&socket));
            fs::set_permissions(&hidden, fs::Permissions::from_mode(0o700)).unwrap();
        }
    }

    #[test]
    fn a_time_has_no_seconds() {
        assert_eq!(utc_minutes(1_798_312_379), "2026-12-26 19:12 UTC");
        assert_eq!(utc_minutes(u64::MAX), u64::MAX.to_string());
    }

    #[test]
    fn a_node_that_got_nothing_is_not_warned_of() {
        let entry = SecretDelivery {
            time: 1,
            node: "dev".into(),
            host_id: "box".into(),
            name: name("npm"),
            variable: DeliveredAs::Secret(store_tests::variable("NPM_TOKEN")),
            fingerprint: SecretFingerprint::try_from("0".repeat(16)).unwrap(),
            approved: false,
            copy_until: None,
        };
        let mut list = Deliveries {
            entries: vec![entry],
            problems: Vec::new(),
        };
        let of = |host: &str, list: &Deliveries| {
            warning("dev", &[host.to_owned()], list, Parting::Revoked)
        };
        assert_eq!(of("other", &list).len(), 0);
        let lines = of("box", &list);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("npm (NPM_TOKEN, 0000000000000000)"));
        list.problems.push("line 3".into());
        assert_eq!(of("box", &list).len(), 3);
        assert!(of("other", &list)[1].contains("not complete"));
    }
}
