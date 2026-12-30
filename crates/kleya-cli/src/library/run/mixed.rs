//! Refuses a server that a harness would mix with another one of the same name.
//!
//! Codex and `OpenCode` merge the settings of two such servers field by field, so that variables of
//! the operator would reach the server of the Library.

use super::{super::here::Machine, invalid};
use kleya_core::Result;
use node_core::library::{
    config::{mixed_server, server_names},
    harness::{merged_files, moving_variable, RenderedRun, RivalFile},
    limits::LIBRARY_CONFIG_BYTES_MAX,
    HarnessId, LibraryServerName,
};
use std::{
    ffi::OsString,
    fs::File,
    io::{ErrorKind, Read as _},
    path::{Path, PathBuf},
};

/// Names one more configuration file of `OpenCode`.
const OPENCODE_FILE: &str = "OPENCODE_CONFIG";
/// Has settings of `OpenCode` itself, which count more than every file.
const OPENCODE_CONTENT: &str = "OPENCODE_CONFIG_CONTENT";
/// Options of Codex that name a profile, which is one more configuration file.
const CODEX_PROFILE: [&str; 2] = ["--profile", "-p"];

/// Where a harness finds settings beside those that it gets for one process.
#[derive(Debug)]
pub(super) struct Others {
    pub harness: HarnessId,
    /// Files that a variable or an argument names, below a directory of the user or as they are.
    named: Vec<PathBuf>,
    /// The value of [`OPENCODE_CONTENT`].
    content: Option<OsString>,
}

impl Others {
    /// Those that `args` of the operator and the environment name.
    pub fn new(
        harness: HarnessId,
        args: &[String],
        variable: impl Fn(&str) -> Option<OsString>,
    ) -> Self {
        let given = |name| variable(name).filter(|value| !value.is_empty());
        let (named, content) = match harness {
            HarnessId::Codex => {
                let profiles = profiles(args).into_iter();
                let files = profiles.map(|name| format!(".codex/{name}.config.toml").into());
                (files.collect(), None)
            }
            HarnessId::Opencode => {
                let file = given(OPENCODE_FILE).map(PathBuf::from);
                (file.into_iter().collect(), given(OPENCODE_CONTENT))
            }
            _ => (Vec::new(), None),
        };
        Self {
            harness,
            named,
            content,
        }
    }

    /// Refuse a server that the harness would mix with another one of the same name, or replace.
    pub fn refuse_mixed(&self, machine: &Machine, rendered: &RenderedRun) -> Result<()> {
        if rendered.merged.is_empty() {
            return Ok(());
        }
        let files = merged_files(self.harness);
        // The two harnesses have the same tables in each of their files.
        let Some(form) = files.user.first() else {
            return Ok(());
        };
        let here = std::env::current_dir()?;
        let user = files.user.iter();
        let user = user.map(|file| (place_of(machine, file.path), file));
        let named = self.named.iter().map(|path| match self.harness {
            HarnessId::Codex => (place_of(machine, &path.to_string_lossy()), form),
            _ => (here.join(path), form),
        });
        let project = here.ancestors().flat_map(|directory| {
            let files = files.project.iter();
            files.map(|file| (directory.join(file.path), file))
        });
        for (path, file) in user.chain(named).chain(project) {
            if let Some(server) = mixed_in(&path, file, rendered)? {
                return Err(invalid(format!(
                    "{} has a server '{server}' in {}, with settings that the one of the Library \
                     lacks, and would mix the two. Rename one of them",
                    self.harness,
                    path.display()
                )));
            }
        }
        self.refuse_replaced(form, rendered)
    }

    fn refuse_replaced(&self, form: &RivalFile, rendered: &RenderedRun) -> Result<()> {
        let Some(content) = &self.content else {
            return Ok(());
        };
        for keys in form.tables {
            let names = server_names(content.as_encoded_bytes(), form.format, keys);
            let names = names.map_err(|_| {
                invalid(format!(
                    "{OPENCODE_CONTENT} cannot be parsed, so nobody can tell whether it has a \
                     server of the same name"
                ))
            })?;
            let mut ours = rendered.merged.keys();
            if let Some(server) = ours.find(|name| names.iter().any(|other| other == name.as_str()))
            {
                return Err(invalid(format!(
                    "{OPENCODE_CONTENT} has a server '{server}' too, and {} would mix the two. \
                     Rename one of them",
                    self.harness
                )));
            }
        }
        Ok(())
    }
}

/// The values of each option for a profile in `args`. One in a question to the model is found too,
/// and does no harm if no profile has that name.
fn profiles(args: &[String]) -> Vec<&str> {
    let mut found = Vec::new();
    for (at, arg) in args.iter().enumerate() {
        if CODEX_PROFILE.contains(&arg.as_str()) {
            found.extend(args.get(at + 1).map(String::as_str));
            continue;
        }
        let long = arg.strip_prefix("--profile=");
        let short = || arg.strip_prefix("-p").filter(|_| !arg.starts_with("--"));
        let value = long.or_else(|| short().map(|name| name.strip_prefix('=').unwrap_or(name)));
        found.extend(value);
    }
    found
}

/// Where a file of the user is, whose directory a variable can move.
fn place_of(machine: &Machine, path: &str) -> PathBuf {
    let moved = moving_variable(path).and_then(|(name, directory)| {
        let to = machine.directory_in(name)?;
        let below = path.strip_prefix(directory)?.trim_start_matches('/');
        Some(to.join(below))
    });
    moved.unwrap_or_else(|| machine.home.join(path))
}

/// The first server of `file` at `path` that would be mixed with one of the Library.
fn mixed_in(
    path: &Path,
    file: &RivalFile,
    rendered: &RenderedRun,
) -> Result<Option<LibraryServerName>> {
    let unreadable = |why: &str| {
        invalid(format!(
            "{} {why}, so nobody can tell whether it has a server of the same name",
            path.display()
        ))
    };
    let bytes = match read(path) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return Ok(None),
        Err(error) => return Err(unreadable(&format!("cannot be read ({error})"))),
    };
    if bytes.len() > LIBRARY_CONFIG_BYTES_MAX {
        return Err(unreadable("is larger than 1 MiB"));
    }
    for keys in file.tables {
        let mixed = mixed_server(&bytes, (file.format, keys), &rendered.merged);
        if let Some(server) = mixed.map_err(|_| unreadable("cannot be parsed"))? {
            return Ok(Some(server));
        }
    }
    Ok(None)
}

/// The start of a file, up to one byte above the limit, or none if there is no file.
fn read(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    match path.metadata() {
        Ok(found) if found.is_file() => {}
        Ok(_) => return Ok(None),
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(None);
        }
        Err(error) => return Err(error),
    }
    let limit = u64::try_from(LIBRARY_CONFIG_BYTES_MAX).unwrap_or(u64::MAX);
    let mut bytes = Vec::new();
    File::open(path)?
        .take(limit.saturating_add(1))
        .read_to_end(&mut bytes)?;
    Ok(Some(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const USER: &str = "[mcp_servers.a]\nurl = \"x\"\n";

    fn look(path: &Path) -> Result<Option<LibraryServerName>> {
        let name = LibraryServerName::new("a").unwrap();
        let rendered = RenderedRun {
            merged: [(name, json!({"command": "y"}))].into(),
            ..RenderedRun::default()
        };
        mixed_in(path, &merged_files(HarnessId::Codex).user[0], &rendered)
    }

    #[test]
    fn a_file_up_to_the_limit_is_looked_at_and_a_larger_one_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("config.toml");
        for (more, is_read) in [(-1, true), (0, true), (1, false)] {
            let size = LIBRARY_CONFIG_BYTES_MAX.checked_add_signed(more).unwrap();
            let comment = "#".repeat(size - USER.len());
            std::fs::write(&path, format!("{USER}{comment}")).unwrap();
            let found = look(&path);
            assert_eq!(found.is_ok(), is_read, "{more}");
            if let Ok(found) = found {
                assert_eq!(found.unwrap().as_str(), "a");
            }
        }
    }

    #[test]
    fn only_what_is_not_there_has_no_server() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("file");
        std::fs::write(&file, "").unwrap();
        // A harness reads no directory either.
        for path in [
            root.path(),
            &root.path().join("absent"),
            &file.join("below"),
        ] {
            assert_eq!(look(path).unwrap(), None, "{path:?}");
        }
        let circle = root.path().join("circle");
        std::os::unix::fs::symlink(&circle, &circle).unwrap();
        let error = look(&circle).unwrap_err().to_string();
        assert!(error.contains("cannot be read"), "{error}");
    }

    #[test]
    fn every_way_to_name_a_profile_of_codex_is_known() {
        for (line, expected) in [
            ("exec hello", vec![]),
            ("--profile a exec", vec!["a"]),
            ("exec -p a", vec!["a"]),
            ("--profile=a -pb -p=c", vec!["a", "b", "c"]),
            ("--profiles a --prompt", vec![]),
            ("exec -p", vec![]),
        ] {
            let args: Vec<_> = line.split(' ').map(str::to_owned).collect();
            assert_eq!(profiles(&args), expected, "{line}");
        }
    }

    #[test]
    fn only_what_the_harness_reads_counts() {
        let args = ["-p".to_owned(), "work".to_owned()];
        let others = |harness, value: &str| {
            Others::new(harness, &args, |name| Some(format!("{name}{value}").into()))
        };
        let codex = others(HarnessId::Codex, "");
        assert_eq!(codex.named, [Path::new(".codex/work.config.toml")]);
        assert_eq!(codex.content, None);
        let opencode = others(HarnessId::Opencode, "");
        assert_eq!(opencode.named, [Path::new(OPENCODE_FILE)]);
        assert_eq!(opencode.content, Some(OPENCODE_CONTENT.into()));
        let claude = others(HarnessId::ClaudeCode, "");
        assert!(claude.named.is_empty() && claude.content.is_none());
        let empty = Others::new(HarnessId::Opencode, &[], |_| Some(OsString::new()));
        assert!(empty.named.is_empty() && empty.content.is_none());
    }

    #[test]
    fn a_file_of_the_whole_machine_is_not_below_the_home_directory() {
        let machine = Machine::new().unwrap();
        let system = "/etc/codex/config.toml";
        let files = merged_files(HarnessId::Codex).user;
        assert!(files.iter().any(|file| file.path == system));
        assert_eq!(place_of(&machine, system), Path::new(system));
        let own = place_of(&machine, ".opencode/opencode.json");
        assert_eq!(own, machine.home.join(".opencode/opencode.json"));
    }
}
