//! Configuration and local socket of `kleyad supervise`, which runs the units of a host without
//! systemd: `/etc/kleya/supervise.json`, and one request and reply of one JSON line each.

use crate::protocol::validate_instance_id;
use kleya_core::{
    limits::{
        SUPERVISE_ARGUMENTS_MAX, SUPERVISE_STOP_SECONDS_MAX, SUPERVISE_TEXT_BYTES_MAX,
        SUPERVISE_UNITS_MAX, SUPERVISE_UNIT_STOP_SECONDS_MAX, SUPERVISE_VARIABLES_MAX,
    },
    Error, Result,
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fmt, path::Path};

/// Version of the configuration, the requests and the replies.
pub const SUPERVISE_VERSION: u32 = 1;
/// Directory of the socket. It belongs to root, so that nobody else can replace what is in it.
pub const SUPERVISE_SOCKET_DIR: &str = "/run/kleya-supervise";
/// Name of the socket in its directory.
pub const SUPERVISE_SOCKET_NAME: &str = "supervise.sock";
/// Where `kleyad serve --supervisor` finds the socket.
pub const SUPERVISE_SOCKET: &str = "/run/kleya-supervise/supervise.sock";
/// Directory of the logs of the units.
pub const SUPERVISE_LOG_DIR: &str = "/var/log/kleya";
/// An argument that stands for the name of the instance and makes a unit a template.
pub const INSTANCE_ARGUMENT: &str = "%i";

/// Every name begins with this, so that a request can never mean another program.
const UNIT_NAME_START: &str = "kleya";
const UNIT_NAME_REST_BYTES_MAX: usize = 31;
const ACCOUNT_BYTES_MAX: usize = 32;
const VARIABLE_BYTES_MAX: usize = 64;

fn invalid(reason: impl Into<String>) -> Error {
    Error::ConfigInvalid {
        reason: reason.into(),
    }
}

/// Name of a unit: `kleya` and up to 31 lowercase letters, digits and hyphens.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct UnitName(String);

impl UnitName {
    /// Check a name.
    pub fn new(name: impl Into<String>) -> Result<Self> {
        let name = name.into();
        let allowed = |c: u8| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-';
        let rest = name.strip_prefix(UNIT_NAME_START);
        if rest.is_some_and(|r| r.len() <= UNIT_NAME_REST_BYTES_MAX && r.bytes().all(allowed)) {
            return Ok(Self(name));
        }
        Err(invalid(format!("{name:?} is no name of a unit")))
    }

    /// The name as text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for UnitName {
    type Error = Error;
    fn try_from(name: String) -> Result<Self> {
        Self::new(name)
    }
}

impl From<UnitName> for String {
    fn from(name: UnitName) -> Self {
        name.0
    }
}

impl fmt::Display for UnitName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// When a unit that has ended starts again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RestartPolicy {
    /// After every end but one with status 0.
    OnFailure,
    /// Only on request.
    Never,
}

/// Where a unit writes what it prints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UnitOutput {
    /// Into its own file in [`SUPERVISE_LOG_DIR`].
    Log,
    /// To the output of the supervisor, which is the log of the container.
    Inherit,
}

/// One program that the supervisor keeps running.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SuperviseUnit {
    /// Name in requests, messages and the log.
    pub name: UnitName,
    /// Program and arguments. With the argument [`INSTANCE_ARGUMENT`] the unit is a template.
    pub argv: Vec<String>,
    /// Variables beside `HOME`, `USER`, `LOGNAME`, `SHELL` and `PATH`. They hold no secret.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub environment: BTreeMap<String, String>,
    /// When it starts again.
    pub restart: RestartPolicy,
    /// Time between `SIGTERM` and `SIGKILL`. With 0 it gets `SIGKILL` at once.
    pub stop_seconds: u64,
    /// Where its output goes.
    pub output: UnitOutput,
    /// Program that has to succeed before each start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pre_start: Option<String>,
    /// Program that runs after the unit has ended by itself. If it fails, so has the unit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post_stop: Option<String>,
}

fn check_text(what: &str, text: &str) -> Result<()> {
    if text.len() > SUPERVISE_TEXT_BYTES_MAX || text.contains('\0') {
        return Err(invalid(format!(
            "{what} is longer than {SUPERVISE_TEXT_BYTES_MAX} bytes or has a zero byte"
        )));
    }
    Ok(())
}

fn check_program(what: &str, path: &str) -> Result<()> {
    check_text(what, path)?;
    if !Path::new(path).is_absolute() {
        return Err(invalid(format!("{what} needs an absolute path")));
    }
    Ok(())
}

fn is_variable(name: &str) -> bool {
    let allowed = |c: u8| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'_';
    name.len() <= VARIABLE_BYTES_MAX
        && name.bytes().all(allowed)
        && name.bytes().next().is_some_and(|c| !c.is_ascii_digit())
}

impl SuperviseUnit {
    /// Whether the unit runs once for each instance that a request names, and not by itself.
    #[must_use]
    pub fn is_template(&self) -> bool {
        self.argv.iter().any(|arg| arg == INSTANCE_ARGUMENT)
    }

    /// Program and arguments for `instance`.
    #[must_use]
    pub fn argv_for(&self, instance: Option<&str>) -> Vec<String> {
        assert_eq!(self.is_template(), instance.is_some());
        let fill = |arg: &String| match instance {
            Some(instance) if arg == INSTANCE_ARGUMENT => instance.to_owned(),
            _ => arg.clone(),
        };
        self.argv.iter().map(fill).collect()
    }

    fn validate(&self) -> Result<()> {
        let name = &self.name;
        if self.argv.is_empty() || self.argv.len() > SUPERVISE_ARGUMENTS_MAX {
            return Err(invalid(format!(
                "{name} needs 1 to {SUPERVISE_ARGUMENTS_MAX} arguments with its program"
            )));
        }
        check_program(&format!("the program of {name}"), &self.argv[0])?;
        for arg in &self.argv {
            check_text(&format!("an argument of {name}"), arg)?;
        }
        for hook in [&self.pre_start, &self.post_stop].into_iter().flatten() {
            check_program(&format!("a hook of {name}"), hook)?;
        }
        if self.environment.len() > SUPERVISE_VARIABLES_MAX {
            return Err(invalid(format!(
                "{name} sets more than {SUPERVISE_VARIABLES_MAX} variables"
            )));
        }
        for (variable, value) in &self.environment {
            if !is_variable(variable) {
                return Err(invalid(format!("{name} sets {variable:?}, not a variable")));
            }
            check_text(&format!("{variable} of {name}"), value)?;
        }
        if self.stop_seconds > SUPERVISE_UNIT_STOP_SECONDS_MAX {
            return Err(invalid(format!(
                "stop_seconds of {name} is more than {SUPERVISE_UNIT_STOP_SECONDS_MAX}"
            )));
        }
        Ok(())
    }
}

/// `/etc/kleya/supervise.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SuperviseConfig {
    /// [`SUPERVISE_VERSION`].
    pub version: u32,
    /// Account that runs every unit and may use the socket. Never root.
    pub user: String,
    /// Units in the order of their start. They stop in the opposite order.
    pub units: Vec<SuperviseUnit>,
}

fn is_account(name: &str) -> bool {
    let begins = |c: u8| c.is_ascii_lowercase() || c == b'_';
    let allowed = |c: u8| begins(c) || c.is_ascii_digit() || c == b'-';
    name.len() <= ACCOUNT_BYTES_MAX
        && name.bytes().next().is_some_and(begins)
        && name.bytes().all(allowed)
}

impl SuperviseConfig {
    /// Parse and check a configuration.
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let config: Self = serde_json::from_slice(bytes).map_err(|e| invalid(e.to_string()))?;
        config.validate()?;
        Ok(config)
    }

    /// Check what the types do not.
    pub fn validate(&self) -> Result<()> {
        if self.version != SUPERVISE_VERSION {
            return Err(invalid(format!("version is not {SUPERVISE_VERSION}")));
        }
        if !is_account(&self.user) {
            return Err(invalid(format!("{:?} is no name of an account", self.user)));
        }
        if self.units.is_empty() || self.units.len() > SUPERVISE_UNITS_MAX {
            return Err(invalid(format!("1 to {SUPERVISE_UNITS_MAX} units needed")));
        }
        for (at, unit) in self.units.iter().enumerate() {
            unit.validate()?;
            if self.units[..at].iter().any(|other| other.name == unit.name) {
                return Err(invalid(format!("{} is there twice", unit.name)));
            }
        }
        let stopping: u64 = self.units.iter().map(|unit| unit.stop_seconds).sum();
        if stopping > SUPERVISE_STOP_SECONDS_MAX {
            return Err(invalid(format!(
                "the units may take {stopping} s to stop, and {SUPERVISE_STOP_SECONDS_MAX} s is \
                 the limit for all"
            )));
        }
        Ok(())
    }
}

/// What a client asks of a unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SuperviseAction {
    /// Tell its state.
    State,
    /// Stop it if it runs, and start it.
    Restart,
}

/// One line from a client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SuperviseRequest {
    /// [`SUPERVISE_VERSION`].
    pub version: u32,
    /// What to do.
    pub action: SuperviseAction,
    /// The unit, as the configuration names it.
    pub unit: UnitName,
    /// The instance of a template: the name of a Space.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance: Option<String>,
}

impl SuperviseRequest {
    /// Parse and check a line, with or without its line feed.
    pub fn parse(line: &[u8]) -> Result<Self> {
        let request: Self = serde_json::from_slice(line).map_err(|e| invalid(e.to_string()))?;
        if request.version != SUPERVISE_VERSION {
            return Err(invalid(format!("version is not {SUPERVISE_VERSION}")));
        }
        if let Some(instance) = &request.instance {
            validate_instance_id(instance)?;
        }
        Ok(request)
    }
}

/// State of a unit in a reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SuperviseState {
    /// Its process runs.
    Running,
    /// It starts again soon: after a failure, or because a restart is under way.
    Waiting,
    /// It does not run, and nothing but a request starts it.
    Stopped,
    /// The configuration has no such unit, or it needs an instance or takes none.
    UnknownUnit,
    /// The restart did not succeed.
    Failed,
}

/// One line to a client.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SuperviseReply {
    /// [`SUPERVISE_VERSION`].
    pub version: u32,
    /// The state after the action.
    pub state: SuperviseState,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn unit(name: &str, stop_seconds: u64) -> Value {
        json!({
            "name": name, "argv": ["/bin/true"], "restart": "on-failure",
            "stop_seconds": stop_seconds, "output": "log",
        })
    }

    fn parse(units: &[Value]) -> Result<SuperviseConfig> {
        let config = json!({"version": 1, "user": "ec2-user", "units": units});
        SuperviseConfig::parse(config.to_string().as_bytes())
    }

    /// One valid unit after `change`.
    fn changed(change: impl Fn(&mut Value)) -> Result<SuperviseConfig> {
        let mut value = unit("kleyad", 10);
        change(&mut value);
        parse(&[value])
    }

    #[test]
    fn the_socket_is_in_its_directory() {
        let path = Path::new(SUPERVISE_SOCKET_DIR).join(SUPERVISE_SOCKET_NAME);
        assert_eq!(path, Path::new(SUPERVISE_SOCKET));
    }

    #[test]
    fn names_begin_with_kleya_and_have_a_limit() {
        for (rest, valid) in [(30, true), (31, true), (32, false)] {
            let name = format!("kleya{}", "a".repeat(rest));
            assert_eq!(UnitName::new(name).is_ok(), valid, "{rest}");
        }
        for name in ["kleya", "kleya-spaced9"] {
            assert_eq!(UnitName::new(name).unwrap().as_str(), name);
        }
        for name in [
            "", "kley", "sshd", "Kleyad", "kleya_d", "kleya/d", "kleyad@a", "xkleyad",
        ] {
            assert!(UnitName::new(name).is_err(), "{name}");
        }
    }

    #[test]
    fn stop_times_have_a_limit_for_one_and_for_all() {
        for (one, valid) in [(0, true), (89, true), (90, true), (91, false)] {
            assert_eq!(parse(&[unit("kleyad", one)]).is_ok(), valid, "{one}");
        }
        for (last, valid) in [(9, true), (10, true), (11, false)] {
            let units = [
                unit("kleyad", 10),
                unit("kleya-spaced", 90),
                unit("kleya-noded", last),
            ];
            let parsed = parse(&units);
            assert_eq!(parsed.is_ok(), valid, "{last}: {parsed:?}");
        }
    }

    #[test]
    fn units_have_a_number_and_names_of_their_own() {
        for (count, valid) in [(0, false), (1, true), (15, true), (16, true), (17, false)] {
            let units: Vec<_> = (0..count).map(|n| unit(&format!("kleya-{n}"), 1)).collect();
            assert_eq!(parse(&units).is_ok(), valid, "{count}");
        }
        let twice = parse(&[unit("kleyad", 1), unit("kleyad", 1)]).unwrap_err();
        assert!(twice.to_string().contains("kleyad is there twice"));
    }

    #[test]
    fn each_bound_of_a_unit_is_checked() {
        for (extra, valid) in [(30, true), (31, true), (32, false)] {
            let argv = vec!["/bin/true"; extra + 1];
            assert_eq!(changed(|u| u["argv"] = json!(argv)).is_ok(), valid);
        }
        for (count, valid) in [(15, true), (16, true), (17, false)] {
            let variables: BTreeMap<String, &str> =
                (0..count).map(|n| (format!("V{n}"), "x")).collect();
            let config = changed(|u| u["environment"] = json!(variables));
            assert_eq!(config.is_ok(), valid, "{count}");
        }
        for (length, valid) in [(4_095, true), (4_096, true), (4_097, false)] {
            let text = "/".repeat(length);
            for change in [
                changed(|u| u["argv"] = json!([text])),
                changed(|u| u["argv"] = json!(["/bin/true", text])),
                changed(|u| u["pre_start"] = json!(text)),
                changed(|u| u["environment"] = json!({"A": text})),
            ] {
                assert_eq!(change.is_ok(), valid, "{length}");
            }
        }
    }

    #[test]
    fn programs_have_absolute_paths_and_variables_have_names() {
        for (field, value) in [
            ("argv", json!([])),
            ("argv", json!(["true"])),
            ("argv", json!(["%i"])),
            ("argv", json!(["/bin/true", "a\0b"])),
            ("pre_start", json!("bin/true")),
            ("post_stop", json!("")),
            ("environment", json!({"": "x"})),
            ("environment", json!({"1A": "x"})),
            ("environment", json!({"a": "x"})),
            ("environment", json!({"A=B": "x"})),
            ("restart", json!("always")),
            ("output", json!("none")),
            ("stop_seconds", json!(-1)),
            ("secret", json!("x")),
        ] {
            assert!(
                changed(|u| u[field] = value.clone()).is_err(),
                "{field} {value}"
            );
        }
        for hook in ["pre_start", "post_stop"] {
            assert!(changed(|u| u[hook] = json!("/bin/true")).is_ok());
        }
    }

    #[test]
    fn the_account_and_the_version_are_checked() {
        for (user, valid) in [
            ("ec2-user", true),
            ("_a1", true),
            (&"a".repeat(32), true),
            (&"a".repeat(33), false),
            ("", false),
            ("1a", false),
            ("-a", false),
            ("A", false),
            ("a:b", false),
        ] {
            let config = json!({"version": 1, "user": user, "units": [unit("kleyad", 1)]});
            let parsed = SuperviseConfig::parse(config.to_string().as_bytes());
            assert_eq!(parsed.is_ok(), valid, "{user}");
        }
        for version in [0, 2] {
            let config = json!({"version": version, "user": "a", "units": [unit("kleyad", 1)]});
            assert!(SuperviseConfig::parse(config.to_string().as_bytes()).is_err());
        }
    }

    #[test]
    fn a_template_gets_the_name_of_its_instance_as_one_argument() {
        let argv = json!(["/bin/spaced", "--space", "%i", "%in"]);
        let config = changed(|u| u["argv"] = argv.clone()).unwrap();
        let template = &config.units[0];
        assert!(template.is_template());
        let filled = template.argv_for(Some("work"));
        assert_eq!(filled, ["/bin/spaced", "--space", "work", "%in"]);
        let plain = changed(|_| ()).unwrap();
        assert!(!plain.units[0].is_template());
        assert_eq!(plain.units[0].argv_for(None), ["/bin/true"]);
    }

    #[test]
    fn requests_name_units_and_instances_only() {
        let line = br#"{"version":1,"action":"restart","unit":"kleya-spaced","instance":"work"}"#;
        let request = SuperviseRequest::parse(line).unwrap();
        assert_eq!(request.action, SuperviseAction::Restart);
        assert_eq!(serde_json::to_vec(&request).unwrap(), line);
        let state = SuperviseRequest::parse(br#"{"version":1,"action":"state","unit":"kleyad"}"#);
        assert_eq!(state.unwrap().instance, None);
        for refused in [
            r#"{"version":2,"action":"state","unit":"kleyad"}"#,
            r#"{"version":1,"action":"stop","unit":"kleyad"}"#,
            r#"{"version":1,"action":"state","unit":"sshd"}"#,
            r#"{"version":1,"action":"state","unit":"kleyad","argv":["/bin/sh"]}"#,
            r#"{"version":1,"action":"restart","unit":"kleya-spaced","instance":"../x"}"#,
            r#"{"version":1,"action":"restart","unit":"kleya-spaced","instance":"--help"}"#,
            "{}",
            "",
        ] {
            assert!(
                SuperviseRequest::parse(refused.as_bytes()).is_err(),
                "{refused}"
            );
        }
        let reply = SuperviseReply {
            version: 1,
            state: SuperviseState::UnknownUnit,
        };
        let text = serde_json::to_string(&reply).unwrap();
        assert_eq!(text, r#"{"version":1,"state":"unknown-unit"}"#);
    }
}
