//! `JJ_CONFIG` for `kleya space exec`, with which `jj` signs commits when it pushes them.
//!
//! `jj` takes no settings from variables, as Git does, but a list of paths of which a later one
//! wins. So the settings of the user stay, and a directory with one file of `kleya` comes last. It
//! is a directory because `jj config set --user` replaces a file in the list whatever its mode is.

use crate::{bus::resolve_runtime_paths, output};
use kleya_ipc::ensure_private_dir;
use nix::unistd::geteuid;
use space_core::{
    limits::{
        EXEC_JJ_TIMEOUT_SECONDS, JJ_SIGN_REVSET_VERSION, JJ_SYSTEM_CONFIG_VERSION, JJ_VERSION_MIN,
    },
    model::{SpaceName, WorkspaceName},
    vcs::parse_jj_version,
};
use std::{
    collections::BTreeMap,
    ffi::OsString,
    fmt::Display,
    fs::{self, File, OpenOptions, Permissions},
    io::{self, Result, Write as _},
    os::unix::{
        ffi::OsStringExt as _,
        fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _},
    },
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::process::Command;

const JJ_CONFIG: &str = "JJ_CONFIG";
/// Directory in the runtime directory that has those of all workspaces.
const DIR: &str = "jj";
const FILE: &str = "kleya.toml";
/// Name of the file until it is complete. `jj` reads only names that end with `.toml`.
const UNFINISHED: &str = "kleya.new";
const LOCK: &str = "lock";
/// Where `jj` has the settings of the system.
const SYSTEM_DIR: &str = "/etc/jj";
/// With it, `jj` cannot put a file of its own into the directory.
const DIR_MODE: u32 = 0o500;
const ASK_TIMEOUT: Duration = Duration::from_secs(EXEC_JJ_TIMEOUT_SECONDS);

type Version = (u32, u32, u32);

const _: () = assert!(JJ_VERSION_MIN.1 < JJ_SYSTEM_CONFIG_VERSION.1);
const _: () = assert!(JJ_SYSTEM_CONFIG_VERSION.1 < JJ_SIGN_REVSET_VERSION.1);

/// The setting that makes `jj` sign at the push.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AtPush {
    /// `revsets.git-sign-on-push`.
    Revset,
    /// `git.sign-on-push`, which newer ones warn of.
    Switch,
}

impl AtPush {
    fn of(version: Version) -> Self {
        if version >= JJ_SIGN_REVSET_VERSION {
            Self::Revset
        } else {
            Self::Switch
        }
    }

    /// Directory for the file. Programs with different versions of `jj` can run at the same time.
    const fn dir(self) -> &'static str {
        match self {
            Self::Revset => "revset",
            Self::Switch => "switch",
        }
    }
}

/// How commits are signed, from the settings that `kleya-spaced` has for Git.
#[derive(Debug, PartialEq, Eq)]
struct Signing {
    key: String,
    program: String,
    allowed_signers: Option<String>,
}

impl Signing {
    /// `None` if commits are not signed in the workspace.
    fn of(variables: &BTreeMap<String, String>) -> Option<Self> {
        let value = |wanted: &str| {
            let at = variables.iter().find_map(|(name, value)| {
                let at = name.strip_prefix("GIT_CONFIG_KEY_")?;
                (value == wanted).then_some(at)
            })?;
            variables.get(&format!("GIT_CONFIG_VALUE_{at}")).cloned()
        };
        let key = value("user.signingkey")?;
        Some(Self {
            // Only Git marks a key that is no path.
            key: key.strip_prefix("key::").unwrap_or(&key).to_owned(),
            program: value("gpg.ssh.program")?,
            allowed_signers: value("gpg.ssh.allowedSignersFile"),
        })
    }

    fn file(&self, at_push: AtPush) -> String {
        let quoted = |text: &str| toml::Value::from(text).to_string();
        let mut file = format!(
            "# Written by `kleya space exec`, which replaces changes.\n\
             [signing]\nbehavior = \"drop\"\nbackend = \"ssh\"\nkey = {}\n\n\
             [signing.backends.ssh]\nprogram = {}\n",
            quoted(&self.key),
            quoted(&self.program),
        );
        if let Some(signers) = &self.allowed_signers {
            file.extend(["allowed-signers = ", &quoted(signers), "\n"]);
        }
        file += "\n[git]\nabandon-unreachable-commits = false\n";
        file += match at_push {
            AtPush::Revset => "\n[revsets]\ngit-sign-on-push = \"~signed() & mine()\"\n",
            AtPush::Switch => "sign-on-push = true\n",
        };
        file
    }
}

/// Give `program` a `JJ_CONFIG` with which `jj` signs, if the Space signs commits and `jj` is
/// installed. `of_space` has the variables of the Space. Nothing else depends on whether it works.
pub(super) async fn set(
    program: &mut Command,
    of_space: &BTreeMap<String, String>,
    (space, workspace): (&SpaceName, &WorkspaceName),
) {
    let dir = match resolve_runtime_paths() {
        Ok(paths) => paths.runtime_dir.join(DIR),
        Err(error) => return not_signed(&error),
    };
    // Like `jj`, take one that is not UTF-8 for none.
    let set = std::env::var(JJ_CONFIG).ok();
    let callers = set.as_deref().map(|set| callers_paths(set, &dir));
    if let Some((callers, true)) = &callers {
        take_back(program, callers);
    }
    let callers = callers.map(|(callers, _)| callers);
    let Some(signing) = Signing::of(of_space) else {
        return;
    };
    let dir = dir.join(space.as_str()).join(workspace.as_str());
    match list(program, callers, &signing, &dir).await {
        Ok(Some(list)) => {
            program.env(JJ_CONFIG, list);
        }
        Ok(None) => {}
        Err(error) => not_signed(&error),
    }
}

/// Leave `program` only the paths of the caller. That of an outer `exec` can be of another Space,
/// and is not to stay if this one does not sign.
fn take_back(program: &mut Command, callers: &[PathBuf]) {
    match std::env::join_paths(callers) {
        Ok(callers) => program.env(JJ_CONFIG, callers),
        Err(_) => program.env_remove(JJ_CONFIG),
    };
}

fn not_signed(why: &dyn Display) {
    output::hint(format_args!(
        "jj does not sign commits in this command: {why}"
    ));
}

/// The paths in `set`, the `JJ_CONFIG` of the caller, without those of an outer `exec` in `dir`, and
/// whether it had such ones. No path at all is a choice too: `jj` is to read no settings.
fn callers_paths(set: &str, dir: &Path) -> (Vec<PathBuf>, bool) {
    let paths = std::env::split_paths(set).filter(|path| !path.as_os_str().is_empty());
    let (own, callers): (Vec<_>, Vec<_>) = paths.partition(|path| path.starts_with(dir));
    (callers, !own.is_empty())
}

/// The value of `JJ_CONFIG`, or `None` without `jj`. `callers` are the paths that the caller has
/// chosen.
async fn list(
    program: &Command,
    callers: Option<Vec<PathBuf>>,
    signing: &Signing,
    dir: &Path,
) -> Result<Option<OsString>> {
    let Some(printed) = ask(program, &["--version"]).await? else {
        return Ok(None);
    };
    let version = supported(&String::from_utf8_lossy(&printed))?;
    let mut paths = if let Some(callers) = callers {
        callers
    } else {
        let printed = ask(program, &["config", "path", "--user"]).await?;
        let users = printed_paths(&printed.unwrap_or_default());
        make_file_of_root(geteuid().is_root(), &users);
        around(system_paths(version, Path::new(SYSTEM_DIR)), users)
    };
    let at_push = AtPush::of(version);
    let own = dir.join(at_push.dir());
    write(&own, &signing.file(at_push))?;
    paths.push(own);
    let list = std::env::join_paths(paths).map_err(io::Error::other)?;
    // `jj` would read no settings at all.
    if list.to_str().is_none() {
        return Err(io::Error::other(
            "a path of its settings is not valid UTF-8",
        ));
    }
    Ok(Some(list))
}

/// What `jj` prints with the environment of `program`, or `None` if it is not installed.
async fn ask(program: &Command, arguments: &[&str]) -> Result<Option<Vec<u8>>> {
    let mut jj = Command::new("jj");
    for (name, value) in program.as_std().get_envs() {
        match value {
            Some(value) => jj.env(name, value),
            None => jj.env_remove(name),
        };
    }
    // Not in the workspace, whose repository would be read first.
    jj.args(arguments).current_dir("/").env("PWD", "/");
    jj.stdin(Stdio::null()).kill_on_drop(true);
    let Ok(ended) = tokio::time::timeout(ASK_TIMEOUT, jj.output()).await else {
        let reason = format!("it has not answered within {EXEC_JJ_TIMEOUT_SECONDS} seconds");
        return Err(io::Error::other(reason));
    };
    let output = match ended {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        ended => ended?,
    };
    if output.status.success() {
        return Ok(Some(output.stdout));
    }
    let printed = String::from_utf8_lossy(&output.stderr);
    let reason = printed.lines().next().unwrap_or("it has failed").to_owned();
    Err(io::Error::other(reason))
}

fn supported(printed: &str) -> Result<Version> {
    let version = parse_jj_version(printed).filter(|version| *version >= JJ_VERSION_MIN);
    version.ok_or_else(|| {
        let (major, minor, patch) = JJ_VERSION_MIN;
        let found = printed.trim();
        let reason = format!("'{found}' is not jj {major}.{minor}.{patch} or newer");
        io::Error::other(reason)
    })
}

/// The settings of the system, which `jj` itself reads only while `JJ_CONFIG` is not set.
fn system_paths(version: Version, dir: &Path) -> Vec<PathBuf> {
    if version < JJ_SYSTEM_CONFIG_VERSION {
        return Vec::new();
    }
    let paths = ["config.toml", "conf.d"].map(|name| dir.join(name));
    paths.into_iter().filter(|path| path.exists()).collect()
}

/// Make the settings file of root if it is missing, as `jj config set --user` does without a
/// `JJ_CONFIG`. No mode keeps root from writing to the file of `kleya` or that of the system
/// instead, where the setting would be lost, or count for everyone.
fn make_file_of_root(is_root: bool, users: &[PathBuf]) {
    let Some(file) = users.first().filter(|_| is_root) else {
        return;
    };
    // If it cannot be made, `jj` alone could not write it either.
    if let Some(dir) = file.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let _ = File::options().write(true).create_new(true).open(file);
}

/// `system` with the paths of the user behind it, so that these win, and also before it. For `jj`
/// all of them are files of the user, and `jj config set --user` writes to the first one that
/// exists. That must not be one of the system.
fn around(system: Vec<PathBuf>, users: Vec<PathBuf>) -> Vec<PathBuf> {
    if system.is_empty() {
        return users;
    }
    [users.clone(), system, users].concat()
}

/// The paths that `jj config path --user` has printed, one in each line.
fn printed_paths(printed: &[u8]) -> Vec<PathBuf> {
    let lines = printed.split(|byte| *byte == b'\n');
    let lines = lines.filter(|line| !line.is_empty());
    lines
        .map(|line| OsString::from_vec(line.to_vec()).into())
        .collect()
}

/// Whether `dir` has the file as it is to be, and cannot be written to.
fn is_written(dir: &Path, text: &str) -> bool {
    let is_closed = fs::symlink_metadata(dir)
        .is_ok_and(|meta| meta.is_dir() && meta.permissions().mode() & 0o777 == DIR_MODE);
    is_closed && fs::read(dir.join(FILE)).is_ok_and(|found| found == text.as_bytes())
}

/// Have `text` in the only file of `dir`. A program that reads it meanwhile gets the old or the new
/// one as a whole.
fn write(dir: &Path, text: &str) -> Result<()> {
    if is_written(dir, text) {
        return Ok(());
    }
    let parent = dir.parent().ok_or_else(|| io::Error::other("no parent"))?;
    ensure_private_dir(parent).map_err(io::Error::other)?;
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(parent.join(LOCK))?;
    lock.lock()?;
    // Another `exec` may have been faster.
    if is_written(dir, text) {
        return Ok(());
    }
    match fs::DirBuilder::new().mode(0o700).create(dir) {
        Err(error) if error.kind() != io::ErrorKind::AlreadyExists => return Err(error),
        _ => fs::set_permissions(dir, Permissions::from_mode(0o700))?,
    }
    let replaced = replace_file(dir, text);
    fs::set_permissions(dir, Permissions::from_mode(DIR_MODE))?;
    replaced?;
    if is_written(dir, text) {
        return Ok(());
    }
    Err(io::Error::other(format!(
        "'{}' does not keep its file",
        dir.display()
    )))
}

fn replace_file(dir: &Path, text: &str) -> io::Result<()> {
    let unfinished = dir.join(UNFINISHED);
    match fs::remove_file(&unfinished) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let mut options = OpenOptions::new();
    let mut file = options
        .write(true)
        .create_new(true)
        .mode(0o400)
        .open(&unfinished)?;
    file.write_all(text.as_bytes())?;
    fs::rename(unfinished, dir.join(FILE))
}

#[cfg(test)]
mod tests;
