//! The account that runs the units.

use super::refuse;
use kleya_core::Result;
use nix::unistd::User;
use rustix::process::geteuid;
use std::{path::PathBuf, process::Stdio};
use tokio::process::Command;

/// The search path that systemd gives a service.
const SERVICE_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// Who runs the units, and where that account is at home.
#[derive(Debug, Clone)]
pub(super) struct Account {
    pub(super) name: String,
    pub(super) uid: u32,
    pub(super) gid: u32,
    pub(super) home: PathBuf,
    shell: PathBuf,
}

impl Account {
    /// Look the account up. It must not be root, and without root it must be the own one.
    pub(super) fn of(name: &str) -> Result<Self> {
        let found = User::from_name(name).map_err(|e| refuse(format!("account {name}: {e}")))?;
        let user = found.ok_or_else(|| refuse(format!("there is no account {name}")))?;
        let account = Self {
            name: user.name,
            uid: user.uid.as_raw(),
            gid: user.gid.as_raw(),
            home: user.dir,
            shell: user.shell,
        };
        account.check(geteuid().as_raw())?;
        Ok(account)
    }

    fn check(&self, own: u32) -> Result<()> {
        let name = &self.name;
        if self.uid == 0 {
            return Err(refuse(format!(
                "the units would run as root, because {name} has the user ID 0"
            )));
        }
        if own != 0 && own != self.uid {
            return Err(refuse(format!(
                "only root can run units as {name}, and this process has the user ID {own}"
            )));
        }
        Ok(())
    }

    /// `program` as this account, with nothing of the environment of the supervisor.
    ///
    /// The standard library also drops the supplementary groups if root sets the user ID. The
    /// process leads a group of its own, so a signal of a terminal does not reach it.
    pub(super) fn command(&self, program: &str) -> Command {
        let mut command = Command::new(program);
        command
            .env_clear()
            .env("HOME", &self.home)
            .env("USER", &self.name)
            .env("LOGNAME", &self.name)
            .env("SHELL", &self.shell)
            .env("PATH", SERVICE_PATH)
            .current_dir(&self.home)
            .stdin(Stdio::null())
            .process_group(0);
        if geteuid().is_root() {
            command.uid(self.uid).gid(self.gid);
        }
        command
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_runs_units_as_others_and_others_as_themselves() {
        let account = |uid| Account {
            name: "dev".into(),
            uid,
            gid: 7,
            home: "/".into(),
            shell: "/bin/sh".into(),
        };
        for (uid, own, allowed) in [
            (1000, 0, true),
            (1000, 1000, true),
            (1000, 1001, false),
            (0, 0, false),
            (0, 1000, false),
        ] {
            assert_eq!(account(uid).check(own).is_ok(), allowed, "{uid} by {own}");
        }
        assert!(Account::of("kleya-no-such-account").is_err());
        assert!(Account::of("root").is_err());
    }
}
