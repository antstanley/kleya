//! Runs Git and `jj` so that neither can wait, ask, fetch or start another program.

use super::invalid;
use kleya_core::Result;
use node_core::library::limits::LIBRARY_HISTORY_ANSWER_BYTES_MAX;
use std::{
    ffi::OsStr,
    io::{self, BufRead as _, BufReader, Read as _},
    os::unix::{fs::PermissionsExt as _, process::CommandExt as _},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc::{channel, Receiver, RecvTimeoutError},
    thread,
    time::{Duration, Instant},
};

/// Time between two looks at whether the operator has interrupted a search.
const LOOK: Duration = Duration::from_millis(20);
/// What a program says about its failure, as far as it is shown.
const COMPLAINT_BYTES_MAX: u64 = 1024;
/// Variables of Git that say where its own files and settings are. Every other one could lead it
/// to another repository, or make it start a program.
const KEPT: [&str; 4] = [
    "GIT_CONFIG_GLOBAL",
    "GIT_CONFIG_NOSYSTEM",
    "GIT_CONFIG_SYSTEM",
    "GIT_EXEC_PATH",
];
/// Git before 2.44 knows only the second one, which allows no way to fetch what a clone lacks.
const SET: [(&str, &str); 5] = [
    ("GIT_NO_LAZY_FETCH", "1"),
    ("GIT_ALLOW_PROTOCOL", ""),
    ("GIT_TERMINAL_PROMPT", "0"),
    ("GIT_OPTIONAL_LOCKS", "0"),
    ("GIT_NO_REPLACE_OBJECTS", "1"),
];

/// How long a program may take, and who can end it earlier.
pub(super) struct Limits<'a> {
    until: Instant,
    allowed: Duration,
    is_cancelled: &'a dyn Fn() -> bool,
}

impl<'a> Limits<'a> {
    pub fn new(allowed: Duration, is_cancelled: &'a dyn Fn() -> bool) -> Self {
        Self {
            until: Instant::now() + allowed,
            allowed,
            is_cancelled,
        }
    }

    fn check(&self) -> io::Result<()> {
        if (self.is_cancelled)() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if Instant::now() >= self.until {
            return Err(io::Error::other(format!(
                "it takes longer than {} seconds",
                self.allowed.as_secs()
            )));
        }
        Ok(())
    }

    /// Wait for what a thread sends.
    fn wait_for<T>(&self, thread: &Receiver<T>) -> io::Result<T> {
        loop {
            match thread.recv_timeout(LOOK) {
                Ok(done) => return Ok(done),
                Err(RecvTimeoutError::Timeout) => self.check()?,
                Err(RecvTimeoutError::Disconnected) => return Err(io::ErrorKind::BrokenPipe.into()),
            }
        }
    }

    fn wait_for_end(&self, child: &mut Child) -> io::Result<std::process::ExitStatus> {
        loop {
            if let Some(status) = child.try_wait()? {
                return Ok(status);
            }
            self.check()?;
            thread::sleep(LOOK);
        }
    }
}

/// A program that is started by its whole path.
pub(super) struct Program {
    name: &'static str,
    path: PathBuf,
}

pub(in crate::library) fn is_program(path: &Path) -> bool {
    let found = path.metadata();
    found.is_ok_and(|found| found.is_file() && found.permissions().mode() & 0o111 != 0)
}

impl Program {
    /// Find `name` in `search_path`, but never in the repository at `top`.
    pub fn find(name: &'static str, search_path: &OsStr, top: &Path) -> Result<Self> {
        let directories = std::env::split_paths(search_path).filter(|path| path.is_absolute());
        let mut paths = directories.map(|directory| directory.join(name));
        let is_usable = |path: &PathBuf| {
            is_program(path) && path.canonicalize().is_ok_and(|real| !real.starts_with(top))
        };
        let Some(path) = paths.find(is_usable) else {
            return Err(invalid(format!(
                "{name} is needed to see what the repository at {} has, and is not in PATH",
                top.display()
            )));
        };
        Ok(Self { name, path })
    }

    fn command(&self) -> Command {
        let mut command = Command::new(&self.path);
        for (name, _) in std::env::vars_os() {
            let is_kept = KEPT.iter().any(|kept| name == *kept);
            if name.as_encoded_bytes().starts_with(b"GIT_") && !is_kept {
                command.env_remove(name);
            }
        }
        command.envs(SET);
        // The keys that interrupt `kleya` must not end the look after its writes.
        command.process_group(0);
        command
    }

    /// Git in the working copy `top`, and in none above it.
    pub fn git(&self, top: &Path) -> Command {
        let mut command = self.command();
        let above = top.parent().unwrap_or(top);
        command
            .current_dir(top)
            .env("GIT_CEILING_DIRECTORIES", above);
        command.args(["--no-pager", "-c", "core.fsmonitor=false"]);
        command
    }

    /// Git for the commits in the directory `store`.
    pub fn git_in(&self, store: &Path) -> Command {
        let mut command = self.command();
        command.current_dir(store);
        command.args(["--no-pager", "-c", "core.fsmonitor=false"]);
        command.arg("--git-dir").arg(store);
        command
    }

    /// `jj` in the working copy `top`, without recording what has changed there.
    pub fn jj(&self, top: &Path) -> Command {
        let mut command = self.command();
        command.current_dir(top).arg("-R").arg(top);
        command.args([
            "--ignore-working-copy",
            "--no-pager",
            "--color=never",
            "--quiet",
        ]);
        command
    }

    /// Run `command`, and return what it prints as items that end with a zero.
    pub fn ask(&self, command: Command, limits: &Limits<'_>) -> io::Result<Vec<Vec<u8>>> {
        self.ask_for(command, limits, |_| true)
    }

    /// The same, but keep only the items that `is_wanted` accepts.
    pub fn ask_for(
        &self,
        mut command: Command,
        limits: &Limits<'_>,
        is_wanted: impl Fn(&[u8]) -> bool + Send + 'static,
    ) -> io::Result<Vec<Vec<u8>>> {
        limits.check()?;
        let command = command.stdin(Stdio::null()).stdout(Stdio::piped());
        let mut child = command.stderr(Stdio::piped()).spawn()?;
        let answer = follow(&mut child, limits, is_wanted);
        if answer.is_err() {
            // It can have ended already.
            let _ = child.kill();
            let _ = child.wait();
        }
        answer.map_err(|error| match error.kind() {
            io::ErrorKind::Interrupted => error,
            _ => io::Error::other(format!("{}: {error}", self.name)),
        })
    }
}

fn follow(
    child: &mut Child,
    limits: &Limits<'_>,
    is_wanted: impl Fn(&[u8]) -> bool + Send + 'static,
) -> io::Result<Vec<Vec<u8>>> {
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    let (Some(stdout), Some(mut stderr)) = (stdout, stderr) else {
        return Err(io::ErrorKind::BrokenPipe.into());
    };
    let items = on_thread(move || items_of(stdout, &is_wanted));
    let complaint = on_thread(move || {
        let mut bytes = Vec::new();
        stderr
            .by_ref()
            .take(COMPLAINT_BYTES_MAX)
            .read_to_end(&mut bytes)?;
        // It must not wait because nobody reads the rest.
        io::copy(&mut stderr, &mut io::sink())?;
        Ok::<_, io::Error>(bytes)
    });
    let items = limits.wait_for(&items)??;
    let complaint = limits.wait_for(&complaint)??;
    let status = limits.wait_for_end(child)?;
    if status.success() {
        return Ok(items);
    }
    let complaint = String::from_utf8_lossy(&complaint);
    let why = complaint.lines().find(|line| !line.trim().is_empty());
    Err(io::Error::other(why.map_or_else(
        || format!("it ended with {status}"),
        str::to_owned,
    )))
}

fn on_thread<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Receiver<T> {
    let (done, result) = channel();
    // The receiver is gone if the search was given up.
    thread::spawn(move || drop(done.send(work())));
    result
}

fn items_of(
    from: impl io::Read,
    is_wanted: &(impl Fn(&[u8]) -> bool + ?Sized),
) -> io::Result<Vec<Vec<u8>>> {
    let limit = u64::try_from(LIBRARY_HISTORY_ANSWER_BYTES_MAX).unwrap_or(u64::MAX);
    let (mut from, mut items, mut kept) = (BufReader::new(from), Vec::new(), 0);
    loop {
        let mut item = Vec::new();
        let read = from.by_ref().take(limit).read_until(0, &mut item)?;
        if read == 0 {
            return Ok(items);
        }
        if item.last() == Some(&0) {
            item.pop();
        }
        if item.is_empty() || !is_wanted(&item) {
            continue;
        }
        kept += read;
        if kept >= LIBRARY_HISTORY_ANSWER_BYTES_MAX {
            return Err(io::Error::other("it prints too much"));
        }
        items.push(item);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shell(script: &str) -> (Program, Command) {
        let program = Program {
            name: "sh",
            path: "/bin/sh".into(),
        };
        let mut command = program.command();
        command.args(["-c", script]);
        (program, command)
    }

    fn ask(script: &str, limits: &Limits<'_>) -> std::result::Result<Vec<Vec<u8>>, String> {
        let (program, command) = shell(script);
        let answer = program.ask(command, limits);
        answer.map_err(|error| error.to_string())
    }

    #[test]
    fn an_answer_is_a_list_and_a_failure_says_why() {
        let limits = Limits::new(Duration::from_secs(20), &|| false);
        assert_eq!(
            ask("printf 'a\\0b c\\0'", &limits).unwrap(),
            [&b"a"[..], b"b c"]
        );
        assert_eq!(ask("printf 'a\\nb\\n'", &limits).unwrap(), [b"a\nb\n"]);
        assert_eq!(ask(":", &limits).unwrap(), [b""; 0]);
        let failed = ask(
            "printf a; echo >&2; echo why >&2; echo more >&2; exit 3",
            &limits,
        );
        assert_eq!(failed.unwrap_err(), "sh: why");
        assert!(ask("exit 3", &limits)
            .unwrap_err()
            .contains("exit status: 3"));
        // More on stderr than a pipe holds.
        let much = "head -c 300000 /dev/zero >&2; printf a";
        assert_eq!(ask(much, &limits).unwrap(), [b"a"]);
        let (program, command) = shell("printf 'a\\0b\\0'");
        let kept = program.ask_for(command, &limits, |item| item == b"b");
        assert_eq!(kept.unwrap(), [b"b"]);
    }

    #[test]
    fn an_answer_has_a_limit() {
        let limit = LIBRARY_HISTORY_ANSWER_BYTES_MAX;
        let whole = |size: usize| items_of(io::repeat(1).take(size as u64), &|_: &[u8]| true);
        assert_eq!(whole(limit - 1).unwrap().len(), 1);
        for size in [limit, limit + 1] {
            assert!(whole(size).is_err());
        }
        // What nobody wants does not count.
        let list = b"abc\0".repeat(limit / 4 + 1);
        assert_eq!(items_of(&list[..], &|_: &[u8]| false).unwrap(), [b""; 0]);
    }

    #[test]
    fn a_program_that_does_not_end_is_ended() {
        for script in ["sleep 60", "exec >&- 2>&-; sleep 60"] {
            let begun = Instant::now();
            let late = ask(script, &Limits::new(Duration::from_secs(1), &|| false));
            assert_eq!(late.unwrap_err(), "sh: it takes longer than 1 seconds");
            let limits = Limits::new(Duration::from_secs(60), &|| true);
            let (program, command) = shell(script);
            let stopped = program.ask(command, &limits).unwrap_err();
            assert_eq!(stopped.kind(), io::ErrorKind::Interrupted);
            assert!(begun.elapsed() < Duration::from_secs(20));
        }
    }

    #[test]
    fn a_program_is_never_one_of_the_repository() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let (top, other) = (root.join("top"), root.join("other"));
        for directory in [&top, &other] {
            std::fs::create_dir(directory).unwrap();
            let path = directory.join("tool");
            std::fs::write(&path, "").unwrap();
            let mode = std::fs::Permissions::from_mode(0o700);
            std::fs::set_permissions(path, mode).unwrap();
        }
        let link = root.join("link");
        std::os::unix::fs::symlink(&top, &link).unwrap();
        let find = |paths: &[&Path]| {
            let path = std::env::join_paths(paths).unwrap();
            Program::find("tool", &path, &top).map(|found| found.path)
        };
        // Neither a directory nor a file that cannot be started is a program.
        let (directory, file) = (root.join("directory"), root.join("file"));
        std::fs::create_dir_all(directory.join("tool")).unwrap();
        std::fs::create_dir(&file).unwrap();
        std::fs::write(file.join("tool"), "").unwrap();
        let no_program = std::fs::Permissions::from_mode(0o600);
        std::fs::set_permissions(file.join("tool"), no_program).unwrap();
        let found = find(&[Path::new("."), &directory, &file, &link, &top, &other]);
        assert_eq!(found.unwrap(), other.join("tool"));
        let refused = find(&[Path::new(""), &link, &top]).unwrap_err();
        assert_eq!(crate::exit_code::code_for(&refused), 2);
    }
}
