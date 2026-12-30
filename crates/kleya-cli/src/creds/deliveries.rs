//! The list of the Nodes that got a stored secret. It has no value of any secret.

use super::{
    files::{self, at, invalid, open_private},
    value::SecretFingerprint,
};
use kleya_core::{
    limits::DELIVERIES_BYTES_MAX, model::primitives::SecretName, secrets::SecretVariable, Error,
    Result,
};
use node_core::library::LibraryVariable;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fmt,
    fs::{self, File, OpenOptions},
    io::{self, BufRead as _, BufReader, Read as _, Write as _},
    os::unix::fs::OpenOptionsExt as _,
    path::{Path, PathBuf},
};

const FILE: &str = "deliveries.jsonl";
/// Longest name of a Node in the list, in characters.
const NODE_CHARS_MAX: usize = 256;
/// Longest host ID in the list, in characters.
const HOST_ID_CHARS_MAX: usize = 128;
/// Longest line of the list that is read. In JSON, a character can take twelve bytes.
const LINE_BYTES_MAX: usize = 8 * 1_024;
const _: () = assert!(12 * (NODE_CHARS_MAX + HOST_ID_CHARS_MAX) + 1_024 < LINE_BYTES_MAX);
/// Lines of one file that are named because they cannot be read. The others are counted.
const BAD_LINES_NAMED_MAX: usize = 5;

/// The environment variable that has a secret on the Node.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DeliveredAs {
    /// For programs.
    Secret(SecretVariable),
    /// For one server of a Library.
    Library(LibraryVariable),
}

impl fmt::Display for DeliveredAs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Secret(variable) => variable.fmt(f),
            Self::Library(variable) => variable.fmt(f),
        }
    }
}

/// One line of the list: a stored secret that went to a Node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecretDelivery {
    /// Unix time.
    pub time: u64,
    /// Name that the command used.
    pub node: String,
    pub host_id: String,
    pub name: SecretName,
    pub variable: DeliveredAs,
    pub fingerprint: SecretFingerprint,
    /// Whether an approval in advance covered it. Otherwise a person was asked.
    pub approved: bool,
    /// Until when a daemon on the Node keeps a copy. Absent for a delivery to one program.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copy_until: Option<u64>,
}

impl SecretDelivery {
    fn is_valid(&self) -> bool {
        let fits = |text: &str, chars_max| (1..=chars_max).contains(&text.chars().count());
        fits(&self.node, NODE_CHARS_MAX) && fits(&self.host_id, HOST_ID_CHARS_MAX)
    }

    /// What makes two deliveries the same: value, variable and machine.
    fn key(&self) -> Key {
        let secret = (self.name.clone(), self.variable.clone());
        (self.host_id.clone(), secret, self.fingerprint.clone())
    }
}

type Key = (String, (SecretName, DeliveredAs), SecretFingerprint);

/// What the list says.
#[derive(Debug, Default)]
pub struct Deliveries {
    /// Newest first. The last delivery of each value in each variable to each host ID, with the
    /// latest end of a copy.
    pub entries: Vec<SecretDelivery>,
    /// Why entries can be missing. Empty if the list is complete.
    pub problems: Vec<String>,
}

fn list_path(root: &Path) -> PathBuf {
    root.join(FILE)
}

/// The command after which the next delivery begins a new file.
fn way_out(now: u64) -> String {
    format!(
        "no stored secret is sent before the list of deliveries can be written; run: mv -n \
         ~/.config/kleya/creds/{FILE} ~/.config/kleya/creds/deliveries-{now}.jsonl"
    )
}

/// Open the list to add to it, or say what helps.
fn open_to_add(root: &Path, now: u64) -> Result<File> {
    files::make_dir(root)?;
    let path = list_path(root);
    let mut options = OpenOptions::new();
    options.append(true).create(true).mode(0o600);
    let refused = |why: &str| invalid(format!("{why}; {}", way_out(now)));
    let file = match open_private(&path, &mut options) {
        Ok(Some(file)) => file,
        Ok(None) => return Err(invalid("the directory of the list has just been removed")),
        Err(Error::ConfigInvalid { reason }) => return Err(refused(&reason)),
        Err(other) => return Err(other),
    };
    let length = file.metadata().map_err(|e| at(&path, "read", &e))?.len();
    if length >= DELIVERIES_BYTES_MAX {
        let shown = path.display();
        return Err(refused(&format!("'{shown}' is full")));
    }
    Ok(file)
}

/// Add `entries`, which are on the disk when this returns. Nothing may be sent before that.
pub fn record(root: &Path, entries: &[SecretDelivery], now: u64) -> Result<()> {
    if entries.is_empty() {
        return Ok(());
    }
    if !entries.iter().all(SecretDelivery::is_valid) {
        return Err(invalid(format!(
            "the name of a Node has at most {NODE_CHARS_MAX} characters"
        )));
    }
    let mut lines = Vec::with_capacity(LINE_BYTES_MAX);
    for entry in entries {
        // Before each one, because a command that was killed can have left half a line.
        lines.push(b'\n');
        let begin = lines.len();
        serde_json::to_writer(&mut lines, entry).map_err(io::Error::other)?;
        let line = &lines[begin..];
        assert!(line.len() < LINE_BYTES_MAX && !line.contains(&b'\n'));
    }
    lines.push(b'\n');
    let path = list_path(root);
    let mut file = open_to_add(root, now)?;
    // One write, so that two commands at once do not mix their lines.
    let written = file.write(&lines).map_err(|e| at(&path, "add to", &e))?;
    if written != lines.len() {
        let short = io::Error::other("only a part could be written");
        return Err(at(&path, "add to", &short));
    }
    file.sync_all().map_err(|e| at(&path, "store", &e))?;
    files::sync_dir(root)
}

/// Read every file of the list, also those that were moved aside.
pub fn read(root: &Path) -> Result<Deliveries> {
    let mut found = Found::default();
    if files::has_dir(root)? {
        let entries = fs::read_dir(root).map_err(|e| at(root, "read", &e))?;
        for entry in entries {
            let entry = entry.map_err(|e| at(root, "read", &e))?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with("deliveries") && name.ends_with(".jsonl") {
                found.read_file(&entry.path());
            }
        }
    }
    Ok(found.finish())
}

#[derive(Default)]
struct Found {
    last: BTreeMap<Key, SecretDelivery>,
    problems: Vec<String>,
}

impl Found {
    fn read_file(&mut self, path: &Path) {
        let mut options = OpenOptions::new();
        let file = match open_private(path, options.read(true)) {
            Ok(None) => return,
            Ok(Some(file)) => Ok(file),
            // Its entries can be real, so they are shown, and the list does not count as complete.
            Err(error) => {
                self.problems.push(error.to_string());
                open_regular(path)
            }
        };
        let read = file.and_then(|file| self.read_lines(path, BufReader::new(file)));
        if let Err(error) = read {
            let error = at(path, "read", &error);
            self.problems.push(error.to_string());
        }
    }

    fn read_lines(&mut self, path: &Path, mut from: impl io::BufRead) -> io::Result<()> {
        let mut line = Vec::new();
        let mut bad = Vec::new();
        let mut bad_count = 0_usize;
        for number in 1_u64.. {
            line.clear();
            let limit = LINE_BYTES_MAX as u64 + 1;
            if from.by_ref().take(limit).read_until(b'\n', &mut line)? == 0 {
                break;
            }
            let is_whole = line.last() == Some(&b'\n');
            if !is_whole && line.len() > LINE_BYTES_MAX {
                from.skip_until(b'\n')?;
            }
            let text = line.trim_ascii();
            if text.is_empty() {
                continue;
            }
            let entry: Option<SecretDelivery> = serde_json::from_slice(text).ok();
            if let Some(entry) = entry.filter(SecretDelivery::is_valid) {
                self.add(entry);
                continue;
            }
            bad_count += 1;
            if bad.len() < BAD_LINES_NAMED_MAX {
                bad.push(number.to_string());
            }
        }
        if bad_count > 0 {
            let more = match bad_count - bad.len() {
                0 => String::new(),
                more => format!(" and {more} more"),
            };
            let (path, lines) = (path.display(), bad.join(", "));
            self.problems.push(format!(
                "'{path}' has lines that cannot be read: {lines}{more}"
            ));
        }
        Ok(())
    }

    fn add(&mut self, entry: SecretDelivery) {
        let known = self
            .last
            .entry(entry.key())
            .or_insert_with(|| entry.clone());
        let copy_until = known.copy_until.max(entry.copy_until);
        if entry.time >= known.time {
            *known = entry;
        }
        known.copy_until = copy_until;
    }

    fn finish(self) -> Deliveries {
        let mut entries: Vec<_> = self.last.into_values().collect();
        entries.sort_by_key(|entry| std::cmp::Reverse(entry.time));
        Deliveries {
            entries,
            problems: self.problems,
        }
    }
}

/// Open a file of the list that is not private. Whatever is no file is not waited for.
fn open_regular(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NONBLOCK | nix::libc::O_NOCTTY)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("it is no file"));
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::{super::files::tests::set_mode, *};
    use std::os::unix::fs::{symlink, MetadataExt as _};

    fn entry(host_id: &str, time: u64) -> SecretDelivery {
        SecretDelivery {
            time,
            node: "dev".into(),
            host_id: host_id.into(),
            name: SecretName::new("npm").unwrap(),
            variable: DeliveredAs::Secret(SecretVariable::new("NPM_TOKEN").unwrap()),
            fingerprint: SecretFingerprint::try_from("0123456789abcdef".to_owned()).unwrap(),
            approved: false,
            copy_until: Some(time + 10),
        }
    }

    fn root() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("creds");
        (tmp, root)
    }

    fn hosts(root: &Path) -> Vec<String> {
        let read = read(root).unwrap();
        read.entries.into_iter().map(|it| it.host_id).collect()
    }

    fn reason(outcome: Result<()>) -> String {
        let Err(Error::ConfigInvalid { reason }) = outcome else {
            panic!("{outcome:?}");
        };
        reason
    }

    #[test]
    fn entries_are_added_and_read_newest_first() {
        let (_tmp, root) = root();
        assert_eq!(read(&root).unwrap().entries.len(), 0);
        record(&root, &[], 1).unwrap();
        assert!(!root.exists(), "reading and nothing to add create nothing");
        record(&root, &[entry("a", 1), entry("b", 3)], 3).unwrap();
        record(&root, &[entry("c", 2)], 3).unwrap();
        assert_eq!(hosts(&root), ["b", "c", "a"]);
        assert_eq!(read(&root).unwrap().problems.len(), 0);
        let mode = fs::metadata(list_path(&root)).unwrap().mode();
        assert_eq!(mode & 0o777, 0o600);
        let text = fs::read_to_string(list_path(&root)).unwrap();
        assert!(text.starts_with("\n{") && text.ends_with("}\n"));

        for other in ["other.jsonl", "deliveries.txt"] {
            fs::write(root.join(other), "not a part of the list").unwrap();
        }
        assert_eq!(read(&root).unwrap().problems.len(), 0);
    }

    #[test]
    fn a_secret_for_two_servers_has_two_entries() {
        let (_tmp, root) = root();
        let of = |name: &str| SecretDelivery {
            variable: DeliveredAs::Library(LibraryVariable::new(name).unwrap()),
            ..entry("a", 1)
        };
        let both = ["KLEYA_MCP_DOCS__AUTHORIZATION", "KLEYA_MCP_ISSUES__TOKEN"].map(of);
        record(&root, &both, 1).unwrap();
        record(&root, &[entry("a", 1)], 1).unwrap();
        let found = read(&root).unwrap();
        assert_eq!((found.entries.len(), found.problems.len()), (3, 0));
        assert!(both.iter().all(|it| found.entries.contains(it)));
    }

    #[test]
    fn repeated_deliveries_are_one_with_the_latest_end_of_a_copy() {
        let (_tmp, root) = root();
        let mut long = entry("a", 1);
        long.copy_until = Some(100);
        let mut last = entry("a", 5);
        last.node = "dev-2".into();
        let mut program = entry("a", 4);
        program.copy_until = None;
        record(&root, &[long, last.clone(), program], 5).unwrap();
        let found = read(&root).unwrap().entries;
        last.copy_until = Some(100);
        assert_eq!(found, [last]);
        let mut other = entry("a", 6);
        other.fingerprint = SecretFingerprint::try_from("f".repeat(16)).unwrap();
        record(&root, &[other], 6).unwrap();
        assert_eq!(read(&root).unwrap().entries.len(), 2);
    }

    #[test]
    fn a_bad_line_harms_no_other_and_is_named() {
        let (_tmp, root) = root();
        record(&root, &[entry("a", 1)], 1).unwrap();
        let path = list_path(&root);
        let good = fs::read(&path).unwrap();
        // Half a line without its end, as after a power failure.
        fs::write(&path, [&good[..], b"{\"time\":1,\"no"].concat()).unwrap();
        record(&root, &[entry("b", 2)], 2).unwrap();
        assert_eq!(hosts(&root), ["b", "a"]);
        let problems = read(&root).unwrap().problems;
        assert!(problems[0].contains("read: 3") && problems.len() == 1);
        for bad in [
            "{}".to_owned(),
            "x".repeat(3 * LINE_BYTES_MAX),
            String::from_utf8_lossy(&good).replace("npm", "NPM"),
            String::from_utf8_lossy(&good).replace("\"dev\"", "\"\""),
            String::from_utf8_lossy(&good).replace("\"a\"", &format!("\"{}\"", "a".repeat(129))),
        ] {
            fs::write(&path, format!("{bad}\n").repeat(7)).unwrap();
            record(&root, &[entry("b", 2)], 2).unwrap();
            assert_eq!(hosts(&root), ["b"]);
            let problems = read(&root).unwrap().problems;
            assert!(problems[0].ends_with("and 2 more"), "{problems:?}");
        }
    }

    #[test]
    fn a_list_that_is_not_used_stops_the_delivery_and_the_command_helps() {
        let (tmp, root) = root();
        let path = list_path(&root);
        let elsewhere = tmp.path().join("elsewhere");
        for (time, case) in ["mode", "link", "full"].into_iter().enumerate() {
            let time = time as u64 + 1;
            record(&root, &[entry(case, time)], time).unwrap();
            match case {
                "mode" => set_mode(&path, 0o644),
                "link" => {
                    fs::rename(&path, &elsewhere).unwrap();
                    symlink(&elsewhere, &path).unwrap();
                }
                _ => {
                    let file = OpenOptions::new().append(true).open(&path).unwrap();
                    file.set_len(DELIVERIES_BYTES_MAX).unwrap();
                }
            }
            let text = reason(record(&root, &[entry("no", 9)], time));
            let aside = format!("deliveries-{time}.jsonl");
            assert!(text.contains(&format!("run: mv -n ~/.config/kleya/creds/{FILE} ")));
            assert!(text.ends_with(&format!("/creds/{aside}")), "{text}");
            fs::rename(&path, root.join(aside)).unwrap();
        }
        record(&root, &[entry("new", 9)], 9).unwrap();
        assert_eq!(hosts(&root), ["new", "full", "link", "mode"]);
        assert_eq!(read(&root).unwrap().problems.len(), 3);
    }

    #[test]
    fn the_list_is_full_at_its_limit() {
        let (_tmp, root) = root();
        record(&root, &[entry("a", 1)], 1).unwrap();
        for (length, fits) in [
            (DELIVERIES_BYTES_MAX - 1, true),
            (DELIVERIES_BYTES_MAX, false),
            (DELIVERIES_BYTES_MAX + 1, false),
        ] {
            let file = OpenOptions::new().append(true).open(list_path(&root));
            file.unwrap().set_len(length).unwrap();
            assert_eq!(record(&root, &[entry("b", 2)], 2).is_ok(), fits);
        }
    }

    #[test]
    fn a_name_that_is_too_long_is_refused_before_it_is_written() {
        let (_tmp, root) = root();
        let named = |chars: usize| {
            let mut entry = entry("a", 1);
            entry.node = "\u{1}".repeat(chars);
            entry
        };
        for (chars, fits) in [
            (0, false),
            (1, true),
            (255, true),
            (256, true),
            (257, false),
        ] {
            assert_eq!(record(&root, &[named(chars)], 1).is_ok(), fits, "{chars}");
        }
        assert_eq!(read(&root).unwrap().problems.len(), 0);
    }

    #[test]
    fn many_at_once_leave_whole_lines() {
        let (_tmp, root) = root();
        std::thread::scope(|scope| {
            for at in 0..16_u64 {
                let root = &root;
                scope.spawn(move || {
                    let of = |part: &str| entry(&format!("{part}{at}"), at);
                    record(root, &[of("x"), of("y")], at).unwrap();
                });
            }
        });
        let found = read(&root).unwrap();
        assert_eq!(found.entries.len(), 32);
        assert!(found.problems.is_empty(), "{:?}", found.problems);
    }

    #[test]
    fn a_pipe_in_place_of_a_list_stops_nobody() {
        let (_tmp, root) = root();
        record(&root, &[entry("a", 1)], 1).unwrap();
        let pipe = root.join("deliveries-1.jsonl");
        nix::unistd::mkfifo(&pipe, nix::sys::stat::Mode::S_IRWXU).unwrap();
        assert_eq!(hosts(&root), ["a"]);
        assert_eq!(read(&root).unwrap().problems.len(), 2);
    }
}
