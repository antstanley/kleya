//! Validated SSH forwarding and one-shot copy plans.
#![allow(missing_docs)]
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    net::{Ipv4Addr, Ipv6Addr},
    path::Path,
};

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct SshForwardCfg {
    pub port: Vec<PortForward>,
    pub path: Vec<PathForward>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PortForward {
    pub direction: Direction,
    pub listen: String,
    pub connect: String,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    Local,
    Remote,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PathForward {
    pub local: String,
    pub remote: String,
    #[serde(default)]
    pub mode: Mode,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    #[default]
    RsyncPush,
}

fn invalid(reason: &str) -> Error {
    Error::ConfigInvalid {
        reason: reason.into(),
    }
}

impl PortForward {
    pub fn parse(direction: Direction, raw: &str) -> Result<Self> {
        // Only a split outside a bracketed IPv6 address can yield two valid endpoints.
        for (i, _) in raw.match_indices(':') {
            if let (Ok(listen), Ok(connect)) =
                (endpoint(&raw[..i], true), endpoint(&raw[i + 1..], false))
            {
                return Ok(Self {
                    direction,
                    listen,
                    connect,
                });
            }
        }
        Err(invalid(
            "expected [bind:]port:host:port or absolute socket endpoints",
        ))
    }
}

fn endpoint(raw: &str, listener: bool) -> Result<String> {
    let bad = || {
        invalid("invalid SSH endpoint (use decimal ports, bracketed IPv6 or absolute socket paths)")
    };
    if raw.starts_with('/') {
        if raw.contains(':')
            || raw.chars().any(char::is_control)
            || raw.ends_with('/')
            || raw.ends_with("/.")
            || raw.ends_with("/..")
        {
            return Err(bad());
        }
        return Ok(Path::new(raw)
            .components()
            .collect::<std::path::PathBuf>()
            .to_string_lossy()
            .into_owned());
    }
    let (host, port) = match raw.rsplit_once(':') {
        Some(pair) => pair,
        None if listener => ("127.0.0.1", raw),
        _ => return Err(bad()),
    };
    let port = port
        .parse::<u16>()
        .ok()
        .filter(|p| *p > 0 && !port.starts_with('+'))
        .ok_or_else(bad)?;
    let name = if let Some(ip) = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        format!("[{}]", ip.parse::<Ipv6Addr>().map_err(|_| bad())?)
    } else if host.bytes().all(|c| c.is_ascii_digit() || c == b'.') {
        host.parse::<Ipv4Addr>().map_err(|_| bad())?.to_string()
    } else {
        let host = host.strip_suffix('.').unwrap_or(host);
        if host.len() > 253
            || host.split('.').any(|label| {
                label.is_empty()
                    || label.len() > 63
                    || label.starts_with('-')
                    || label.ends_with('-')
                    || !label
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            })
        {
            return Err(bad());
        }
        host.to_ascii_lowercase()
    };
    Ok(format!("{name}:{port}"))
}

impl PathForward {
    pub fn parse(raw: &str) -> Result<Self> {
        let (local, remote) = raw
            .split_once(':')
            .filter(|(l, r)| !l.is_empty() && !r.is_empty() && !r.contains(':'))
            .ok_or_else(|| invalid("expected local:remote directories, use config for colons"))?;
        Ok(Self {
            local: local.into(),
            remote: remote.into(),
            mode: Mode::RsyncPush,
        })
    }
    #[must_use]
    pub fn destination(&self) -> &str {
        if self.remote == "~" || self.remote == "~/" {
            "."
        } else {
            self.remote.strip_prefix("~/").unwrap_or(&self.remote)
        }
    }
}

#[must_use]
pub fn raw_forward(arg: &str) -> bool {
    // ssh accepts combined flags, including -NL... and -voLocalForward=...
    // Stop at options taking a value so -iLocalKey is not a false positive.
    let option = if let Some(flags) = arg.strip_prefix('-') {
        let flags = flags.trim_start_matches(|c: char| "46aCfGkKNnqsTtVvxyZ".contains(c));
        if flags.starts_with(['L', 'R', 'D', 'W', 'w', 'g', 'A', 'X', 'Y', 'M', 'S', 'O']) {
            return true;
        }
        let Some(option) = flags.strip_prefix('o') else {
            return false;
        };
        option
    } else {
        // Separate value following -o.
        arg
    };
    let option = option
        .trim_start()
        .split(['=', ' ', '\t'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    matches!(
        option.as_str(),
        "localforward"
            | "remoteforward"
            | "dynamicforward"
            | "clearallforwardings"
            | "exitonforwardfailure"
            | "gatewayports"
            | "controlmaster"
            | "controlpath"
            | "controlpersist"
            | "tunnel"
            | "tunneldevice"
            | "streamlocalbindmask"
            | "streamlocalbindunlink"
            | "forwardagent"
            | "forwardx11"
    )
}

impl SshForwardCfg {
    pub fn arguments(&self, extra: &[String]) -> Result<Vec<String>> {
        if self.port.is_empty() && self.path.is_empty() {
            return Ok(vec![]);
        }
        if extra.iter().any(|a| raw_forward(a)) {
            return Err(invalid("raw forwarding conflicts with typed forwards"));
        }
        let mut destinations = HashSet::new();
        for path in &self.path {
            for dir in [&path.local, &path.remote] {
                if dir.is_empty()
                    || dir.chars().any(char::is_control)
                    || (dir.starts_with('~') && dir != "~" && !dir.starts_with("~/"))
                    || dir.starts_with("~//")
                {
                    return Err(invalid("invalid directory for rsync-push"));
                }
            }
            let dest = Path::new(path.destination())
                .components()
                .filter(|c| *c != std::path::Component::CurDir)
                .collect::<std::path::PathBuf>();
            if !destinations.insert(dest) {
                return Err(invalid("duplicate sync destination"));
            }
        }
        let mut args = vec![];
        if !self.port.is_empty() {
            args.extend([
                "-o".into(),
                "ExitOnForwardFailure=yes".into(),
                "-o".into(),
                "ControlMaster=no".into(),
                "-o".into(),
                "ControlPath=none".into(),
            ]);
        }
        let mut listeners = HashSet::new();
        for item in &self.port {
            let listen = endpoint(&item.listen, true)?;
            let connect = endpoint(&item.connect, false)?;
            if !listeners.insert((item.direction, listen.clone())) {
                return Err(invalid("duplicate SSH listener"));
            }
            args.push(
                match item.direction {
                    Direction::Local => "-L",
                    Direction::Remote => "-R",
                }
                .into(),
            );
            // OpenSSH consumes backslashes as escapes in -L and -R.
            args.push(format!("{listen}:{connect}").replace('\\', "\\\\"));
        }
        Ok(args)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn grammar() {
        for direction in [Direction::Local, Direction::Remote] {
            for a in ["1", "localhost:65535", "[::1]:80", "/tmp/a"] {
                for b in ["server:22", "[2001:db8::1]:443", "/tmp/b"] {
                    let p = PortForward::parse(direction, &format!("{a}:{b}")).unwrap();
                    if a == "1" {
                        assert_eq!(p.listen, "127.0.0.1:1");
                    }
                }
            }
            for bad in [
                "0:h:1",
                "65536:h:1",
                "2:host:0",
                "2:host:65536",
                "::1:4:h:1",
                "2::22",
                "[bad]:2:h:4",
                "2:relative/s",
                "2:/tmp/a:b",
                "2:/tmp/.",
                "/tmp/..:h:2",
                "2:999.2.2.1:22",
                "2:1",
                "2:-x:1",
            ] {
                assert!(PortForward::parse(direction, bad).is_err(), "{bad}");
            }
        }
    }
    #[test]
    fn socket_names_survive_ssh_escaping() {
        let port = PortForward::parse(Direction::Local, r"/a\b:/c[d]").unwrap();
        let cfg = SshForwardCfg {
            port: vec![port],
            path: vec![],
        };
        assert_eq!(cfg.arguments(&[]).unwrap().last().unwrap(), r"/a\\b:/c[d]");
    }
    #[test]
    fn duplicates_and_raw() {
        let mut cfg = SshForwardCfg::default();
        cfg.port
            .push(PortForward::parse(Direction::Local, "22:h:1").unwrap());
        for option in [
            "-L1:x:1",
            "-R",
            "-D",
            "-oLocalForward=1 h:2",
            "RemoteForward 1 h:2",
            "-oExitOnForwardFailure=no",
            "-NL1:x:1",
            "-voLocalForward=1 h:2",
            "-S/tmp/control",
            "-oControlPath=/tmp/control",
            "-oTunnel=yes",
        ] {
            assert!(cfg.arguments(&[option.into()]).is_err());
        }
        assert!(cfg.arguments(&["-iLocalKey".into(), "-vvC".into()]).is_ok());
        cfg.port
            .push(PortForward::parse(Direction::Remote, "127.0.0.1:022:h:2").unwrap());
        assert!(cfg.arguments(&[]).is_ok());
        cfg.port[1].direction = Direction::Local;
        assert!(cfg.arguments(&[]).is_err());
        cfg.port.clear();
        cfg.path.push(PathForward::parse("one:~/dir/").unwrap());
        cfg.path.push(PathForward::parse("two:./dir").unwrap());
        assert!(cfg.arguments(&[]).is_err());
    }
}
