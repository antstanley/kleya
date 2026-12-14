//! Options shared by interactive launch and connect.
use clap::{Args, FromArgMatches};
use kleya_core::{
    commands::connect::ConnectPlan,
    forward::{Direction, PathForward, PortForward},
    Error, ParsedConfig, Result,
};
use std::{os::unix::process::CommandExt as _, path::Path, process::Command, sync::Arc};

#[derive(Args)]
struct Options {
    /// Forward a local listener to a remote endpoint ([bind:]port:host:port or absolute sockets). Repeatable
    #[arg(short = 'L', value_name = "LISTEN:DEST")]
    local: Vec<String>,
    /// Forward a remote listener to a local endpoint. Repeatable
    #[arg(short = 'R', value_name = "LISTEN:DEST")]
    remote: Vec<String>,
    /// Copy directory contents once via rsync before attachment. Repeatable
    #[arg(long, value_name = "LOCAL:REMOTE")]
    forward_path: Vec<String>,
    /// Grant comma-separated session presets (git, github, agent, aws, gcp, azure, cloudflare). Requires attachment. Select via `[ssh.credential_sources]` or override with `KLEYA_SESSION_PROVIDER`
    #[arg(long, value_name = "PRESETS")]
    creds: Vec<String>,
    /// Disable comma-separated session presets for this attachment
    #[arg(long, value_name = "PRESETS")]
    no_creds: Vec<String>,
}

#[derive(Debug, Default)]
pub struct Attachment {
    forwards: Vec<(Direction, String)>,
    paths: Vec<String>,
    creds: Vec<String>,
    no_creds: Vec<String>,
}
impl Args for Attachment {
    fn augment_args(cmd: clap::Command) -> clap::Command {
        Options::augment_args(cmd)
    }
    fn augment_args_for_update(cmd: clap::Command) -> clap::Command {
        Options::augment_args_for_update(cmd)
    }
}
impl FromArgMatches for Attachment {
    fn from_arg_matches(m: &clap::ArgMatches) -> std::result::Result<Self, clap::Error> {
        let opts = Options::from_arg_matches(m)?;
        // Preserve interleaved -L and -R occurrences.
        let mut ordered = vec![];
        for (key, direction, items) in [
            ("local", Direction::Local, opts.local),
            ("remote", Direction::Remote, opts.remote),
        ] {
            for (index, value) in m.indices_of(key).into_iter().flatten().zip(items) {
                ordered.push((index, (direction, value)));
            }
        }
        ordered.sort_by_key(|(i, _)| *i);
        Ok(Self {
            forwards: ordered.into_iter().map(|(_, v)| v).collect(),
            paths: opts.forward_path,
            creds: opts.creds,
            no_creds: opts.no_creds,
        })
    }
    fn update_from_arg_matches(
        &mut self,
        m: &clap::ArgMatches,
    ) -> std::result::Result<(), clap::Error> {
        *self = Self::from_arg_matches(m)?;
        Ok(())
    }
}

impl Attachment {
    pub(crate) fn explicit(&self) -> bool {
        !(self.forwards.is_empty()
            && self.paths.is_empty()
            && self.creds.is_empty()
            && self.no_creds.is_empty())
    }

    pub(crate) fn apply(&self, config: &mut Arc<ParsedConfig>, attach: bool) -> Result<()> {
        if !attach {
            if self.forwards.is_empty()
                && self.paths.is_empty()
                && self.creds.is_empty()
                && self.no_creds.is_empty()
            {
                return Ok(());
            }
            return Err(Error::ConfigInvalid {
                reason: "forwarding and credential options require --connect without --dry-run"
                    .into(),
            });
        }
        let ssh = &mut Arc::make_mut(config).ssh;
        ssh.credentials.select(&self.creds, &self.no_creds)?;
        ssh.credentials.validate(ssh)?;
        for (d, raw) in &self.forwards {
            ssh.forward.port.push(PortForward::parse(*d, raw)?);
        }
        for raw in &self.paths {
            ssh.forward.path.push(PathForward::parse(raw)?);
        }
        ssh.forward.arguments(&ssh.extra_args)?;
        Ok(())
    }

    pub(crate) fn preview(&self, plan: &ConnectPlan) {
        let presets = plan.credentials.names();
        if presets.is_empty() && !self.no_creds.is_empty() {
            eprintln!(
                "credentials=none delivery={}",
                plan.credentials.delivery.name()
            );
        } else if !presets.is_empty() {
            eprintln!(
                "credentials={} delivery={}",
                presets.join(","),
                plan.credentials.delivery.name()
            );
        }
        for path in &plan.paths {
            eprintln!("rsync-push {:?} -> {:?}", path.local, path.remote);
        }
        println!("{}", plan.command.shell_quote());
    }
}

pub(crate) async fn attach(plan: &ConnectPlan) -> Result<()> {
    let session = crate::session::Session::new(plan);
    attach_with(plan, &session, &mut crate::session::consent).await
}

pub(crate) async fn attach_with(
    plan: &ConnectPlan,
    session: &crate::session::Session<'_>,
    ask: &mut impl FnMut(&str) -> bool,
) -> Result<()> {
    let packet = session.prepare(ask)?;
    let mut command = Command::new(&plan.command.program);
    // A copy of --print output must never enable agent forwarding by itself.
    if plan.credentials.git {
        command.arg("-A");
    }
    command.args(&plan.command.args).env_remove("KLEYA_SESSION");
    if let Some(prepared) = &packet {
        command.env("KLEYA_SESSION", &prepared.data);
    }
    let ready = sync(plan, Path::new("rsync")).await.and_then(|()| {
        if let Some(prepared) = &packet {
            prepared.check()?;
        }
        Ok(())
    });
    let failure = match ready {
        Ok(()) => Error::Io(command.exec()),
        Err(err) => err,
    };
    if packet.is_some() {
        session.cleanup()?;
    }
    Err(failure)
}

async fn sync(plan: &ConnectPlan, rsync: &Path) -> Result<()> {
    if plan.paths.is_empty() {
        return Ok(());
    }
    // rsync parses -e itself. Inside single quotes a doubled quote is literal.
    let key = plan
        .key_path
        .to_str()
        .ok_or_else(|| Error::ConfigInvalid {
            reason: "invalid key path for rsync".into(),
        })?
        .replace('\'', "''");
    let options = if plan.credentials.names().is_empty() {
        ""
    } else {
        "-F /dev/null -o IdentitiesOnly=yes "
    };
    let ssh = format!(
        "ssh {options}-i '{key}' -o StrictHostKeyChecking=accept-new -o ConnectTimeout=10 \
         -o ClearAllForwardings=yes -o ForwardAgent=no -o ControlPath=none"
    );
    let failed = |i: usize, why: &str| {
        Error::Io(std::io::Error::other(format!(
            "rsync-push entry {}: {why}",
            i + 1
        )))
    };
    let mut sources = vec![];
    for (i, path) in plan.paths.iter().enumerate() {
        let local = shellexpand::tilde(&path.local);
        let dir = std::path::absolute(local.as_ref()).map_err(|_| failed(i, "invalid source"))?;
        if !dir.is_dir() {
            return Err(failed(i, "source directory unavailable"));
        }
        sources.push(dir);
    }
    for (i, (path, dir)) in plan.paths.iter().zip(sources).enumerate() {
        let remote = path.destination();
        // A double colon selects rsync daemon mode. Keep leading colons in
        // configured directory names literal, including after ~/ expansion.
        let prefix = if remote.starts_with(':') { "./" } else { "" };
        let status = tokio::process::Command::new(rsync)
            .env_remove("KLEYA_SESSION")
            .args(["-a", "-s", "-e", &ssh, "--"])
            .arg(dir.join(""))
            .arg(format!("{}:{prefix}{remote}/", plan.target))
            .kill_on_drop(true)
            .status()
            .await
            .map_err(|_| failed(i, "cannot start rsync"))?;
        if !status.success() {
            return Err(failed(i, "transfer failed"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clap_args::{Cli, Cmd};
    use clap::Parser as _;
    use kleya_core::{commands::connect::SshCommand, model::instance::InstanceId};
    use std::{fs, os::unix::fs::PermissionsExt as _};

    #[test]
    fn merge_and_gate() {
        let mut config = Arc::new(kleya_core::Config::default().parse().unwrap());
        Arc::make_mut(&mut config)
            .ssh
            .forward
            .port
            .push(PortForward::parse(Direction::Local, "2:h:3").unwrap());
        let Cmd::Launch(a) =
            Cli::parse_from(["kleya", "launch", "-R1:h:1", "-L3:h:2", "-R4:h:3"]).command
        else {
            unreachable!()
        };
        assert!(a.attachment.apply(&mut config, false).is_err());
        a.attachment.apply(&mut config, true).unwrap();
        let args = config.ssh.forward.arguments(&[]).unwrap();
        assert_eq!(
            &args[args.len() - 8..],
            [
                "-L",
                "127.0.0.1:2:h:3",
                "-R",
                "127.0.0.1:1:h:1",
                "-L",
                "127.0.0.1:3:h:2",
                "-R",
                "127.0.0.1:4:h:3"
            ]
        );
    }

    #[tokio::test]
    async fn ordered_transfers_stop_on_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("a b");
        fs::create_dir(&dir).unwrap();
        let rsync = tmp.path().join("rsync");
        let log = tmp.path().join("log");
        let mut plan = ConnectPlan {
            command: SshCommand {
                program: "ssh".into(),
                args: vec![],
            },
            paths: ["~/first copy", "/second", "/third"]
                .map(|r| PathForward::parse(&format!("{}:{r}", dir.display())).unwrap())
                .into(),
            target: "user@host".into(),
            endpoint: "host".into(),
            instance_id: InstanceId::new("i-deadbeef").unwrap(),
            key_path: "/a b's".into(),
            credential_sources: std::collections::BTreeMap::new(),
            credentials: kleya_core::credentials::SshCredentialsCfg::default(),
        };
        assert!(sync(&plan, &rsync).await.is_err());
        fs::write(&rsync,"#!/bin/sh\nprintf '<%s>\\n' \"$@\" >> \"${0%/*}/log\"\n[ \"$7\" != user@host:/second/ ]\n").unwrap();
        fs::set_permissions(&rsync, fs::Permissions::from_mode(0o700)).unwrap();
        let failure = sync(&plan, &rsync).await.unwrap_err();
        assert!(failure.to_string().contains("entry 2"));
        let args = fs::read_to_string(&log).unwrap();
        assert!(
            args.contains("a b/>")
                && args.contains("<user@host:first copy/>")
                && args.contains("ssh -i '/a b''s'")
        );
        assert!(!args.contains("third"));
        plan.paths.truncate(1);
        plan.paths[0].remote = "~/:directory".into();
        sync(&plan, &rsync).await.unwrap();
        assert!(fs::read_to_string(&log)
            .unwrap()
            .contains("<user@host:./:directory/>"));
    }
}
