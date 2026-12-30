//! Finds the harness, and refuses one that cannot get a Library for one process.

use super::super::{invalid, repository::is_program};
use kleya_core::{Error, Result};
use node_core::library::{
    limits::{LIBRARY_HARNESS_VERSION_BYTES_MAX, LIBRARY_HARNESS_VERSION_SECONDS},
    HarnessId,
};
use std::{ffi::OsStr, io, path::PathBuf, process::Stdio, time::Duration};
use tokio::{io::AsyncReadExt as _, process::Command, time::timeout};

/// `OpenCode` 1 names one more directory for its settings with this variable.
const OPENCODE_VARIABLE: &str = "OPENCODE_CONFIG_DIR";
/// The only version of `OpenCode` that starts the servers itself.
const OPENCODE_MAJOR: u64 = 1;
const VERSION_WAIT: Duration = Duration::from_secs(LIBRARY_HARNESS_VERSION_SECONDS);

/// A harness on this machine.
#[derive(Debug)]
pub(super) struct Program {
    pub path: PathBuf,
    pub harness: HarnessId,
}

/// Which harness a program is, by its file name.
fn harness_of(file_name: &str) -> Result<HarnessId> {
    Ok(match file_name {
        "agy" => HarnessId::Antigravity,
        "claude" => HarnessId::ClaudeCode,
        "codex" => HarnessId::Codex,
        "grok" => HarnessId::Grok,
        "kiro-cli" => HarnessId::Kiro,
        "omp" => HarnessId::Omp,
        "opencode" => HarnessId::Opencode,
        _ => {
            return Err(invalid(format!(
                "'{file_name}' is no harness that can get a Library for one process. These can: \
                 claude, opencode (version 1) and codex"
            )))
        }
    })
}

impl Program {
    /// Find the program `name`, which is a path if it contains a `/`.
    pub fn find(name: &str, search_path: &OsStr) -> Result<Self> {
        let file_name = name.rsplit('/').next().unwrap_or(name);
        let harness = harness_of(file_name)?;
        let path = if name.contains('/') {
            Some(PathBuf::from(name)).filter(|path| is_program(path))
        } else {
            let directories = std::env::split_paths(search_path);
            // What a relative one has depends on the project.
            let directories = directories.filter(|directory| directory.is_absolute());
            let mut paths = directories.map(|directory| directory.join(name));
            paths.find(|path| is_program(path))
        };
        let path = path.ok_or_else(|| {
            let place = if name.contains('/') {
                "there"
            } else {
                "in PATH"
            };
            invalid(format!("'{name}' is no program {place}"))
        })?;
        Ok(Self { path, harness })
    }

    /// Refuse a harness that would not take what Kleya gives it.
    pub async fn check(&self) -> Result<()> {
        if self.harness != HarnessId::Opencode {
            return Ok(());
        }
        if std::env::var_os(OPENCODE_VARIABLE).is_some_and(|value| !value.is_empty()) {
            return Err(invalid(format!(
                "{OPENCODE_VARIABLE} is set, and opencode takes only one such directory"
            )));
        }
        let answer = match timeout(VERSION_WAIT, self.version()).await {
            Ok(answer) => answer?,
            Err(_) => return Err(self.unknown_version()),
        };
        match major_of(&answer) {
            Some(OPENCODE_MAJOR) => Ok(()),
            Some(major) => Err(invalid(format!(
                "this is version {major} of opencode, and only version {OPENCODE_MAJOR} can get a \
                 Library for one process. Give it one for this machine or for a project with \
                 kleya library use"
            ))),
            None => Err(self.unknown_version()),
        }
    }

    fn unknown_version(&self) -> Error {
        invalid(format!(
            "{} --version does not say which version of opencode it is",
            self.path.display()
        ))
    }

    /// Ask in the current directory, because that can decide which version is started.
    async fn version(&self) -> Result<String> {
        let mut command = Command::new(&self.path);
        command
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut child = command.spawn()?;
        let stdout = child.stdout.take();
        let stdout = stdout.ok_or_else(|| Error::Io(io::ErrorKind::BrokenPipe.into()))?;
        let limit = u64::try_from(LIBRARY_HARNESS_VERSION_BYTES_MAX).unwrap_or(u64::MAX);
        let mut answer = Vec::new();
        stdout.take(limit).read_to_end(&mut answer).await?;
        Ok(String::from_utf8_lossy(&answer).into_owned())
    }
}

/// The first number of the version in an answer such as `1.19.6` or `opencode v2.6.7`.
fn major_of(answer: &str) -> Option<u64> {
    let mut words = answer.split_whitespace();
    let version = words.find_map(|word| {
        let word = word.strip_prefix('v').unwrap_or(word);
        semver::Version::parse(word).ok()
    });
    version.map(|version| version.major)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    #[test]
    fn the_version_is_read_from_every_known_answer() {
        for (answer, major) in [
            ("1.19.6\n", Some(1)),
            ("opencode v2.6.7\n", Some(2)),
            ("0.0.0-beta-17823", Some(0)),
            ("", None),
            ("opencode", None),
            ("version 1", None),
        ] {
            assert_eq!(major_of(answer), major, "{answer}");
        }
    }

    #[test]
    fn a_program_is_found_by_name_or_path_and_known_by_its_file_name() {
        let root = tempfile::tempdir().unwrap();
        for (directory, mode) in [("a", 0o600), ("b", 0o700), ("c", 0o700)] {
            let path = root.path().join(directory).join("claude");
            std::fs::create_dir(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        let directories = ["a", "b", "c"].map(|name| root.path().join(name));
        let search_path = std::env::join_paths(&directories).unwrap();
        let found = Program::find("claude", &search_path).unwrap();
        assert_eq!(found.path, directories[1].join("claude"));
        assert_eq!(found.harness, HarnessId::ClaudeCode);
        let path = directories[2].join("claude");
        let found = Program::find(path.to_str().unwrap(), OsStr::new("")).unwrap();
        assert_eq!(found.path, path);
        let refused = |name: &str, path: &str| {
            let refused = Program::find(name, OsStr::new(path)).unwrap_err();
            assert_eq!(crate::exit_code::code_for(&refused), 2);
            refused.to_string()
        };
        assert!(refused("claude", "relative:").contains("in PATH"));
        let path = directories[0].join("claude");
        assert!(refused(path.to_str().unwrap(), "").contains("no program there"));
        for name in ["claude.sh", "", "sh", "/bin/"] {
            assert!(refused(name, "/bin").contains("is no harness"), "{name}");
        }
    }
}
