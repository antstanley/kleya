//! Version-control coordination helpers:
//! - Git relative-path worktree normalizer and managed `repo/.git/config` guardrails

use crate::model::WorkspaceName;

/// Relative pointer stored in `ws/<ws>/.jj/repo` pointing to `repo/.jj/repo`.
pub const JJ_WORKSPACE_REPO_POINTER: &str = "../../../repo/.jj/repo";
/// Relative pointer stored in `repo/.jj/repo/store/git_target` pointing to `repo/.git`.
pub const JJ_GIT_TARGET_POINTER: &str = "../../../.git";

/// Major, minor and patch in what `jj --version` prints.
#[must_use]
pub fn parse_jj_version(printed: &str) -> Option<(u32, u32, u32)> {
    let version = printed.trim().strip_prefix("jj ")?;
    let end = version.find(|c: char| !c.is_ascii_digit() && c != '.');
    let mut parts = version[..end.unwrap_or(version.len())].split('.');
    let mut number = || parts.next()?.parse().ok();
    Some((number()?, number()?, number()?))
}

/// Relative workspace store path registered in `repo/.jj/repo/workspace_store/`.
#[must_use]
pub fn jj_workspace_store_path(workspace: &WorkspaceName) -> String {
    format!("../../../ws/{workspace}")
}

/// Canonical relative `gitdir` pointer stored inside `ws/<ws>/.git`.
#[must_use]
pub fn canonical_ws_gitfile(workspace: &WorkspaceName) -> String {
    format!("gitdir: ../../repo/.git/worktrees/{workspace}\n")
}

/// Canonical relative backpointer stored inside `repo/.git/worktrees/<ws>/gitdir`.
#[must_use]
pub fn canonical_worktree_backpointer(workspace: &WorkspaceName) -> String {
    format!("../../../../ws/{workspace}/.git\n")
}

/// Canonical `commondir` content stored inside `repo/.git/worktrees/<ws>/commondir`.
pub const CANONICAL_WORKTREE_COMMONDIR: &str = "../..\n";

/// Where `jj` looks for ignored names in the directory `repo/.git/worktrees/<ws>/`, if its
/// repository points to the worktree. Git reads the file of the repository in every worktree.
pub const WORKTREE_EXCLUDE: &str = "info/exclude";
/// Target of the link that every host makes there: `info/exclude` of the repository.
pub const WORKTREE_EXCLUDE_TARGET: &str = "../../../info/exclude";

/// Whether a link to `target` at `path` in the Space is the one that every host makes itself.
#[must_use]
pub fn is_worktree_exclude_link(path: &str, target: &str) -> bool {
    let below = path.strip_prefix("repo/.git/worktrees/");
    let file = below.and_then(|path| path.split_once('/'));
    target == WORKTREE_EXCLUDE_TARGET && file.is_some_and(|(_, file)| file == WORKTREE_EXCLUDE)
}

/// Rewrite any absolute mount-root prefix written by older Git clients inside `ws/<ws>/.git`
/// into the portable relative form `gitdir: ../../repo/.git/worktrees/<ws>\n`.
#[must_use]
pub fn normalize_worktree_gitfile(
    content: &str,
    mount_root: &str,
    workspace: &WorkspaceName,
) -> String {
    let trimmed = content.trim();
    let expected_suffix = format!("/repo/.git/worktrees/{workspace}");
    let rel_expected = format!("../../repo/.git/worktrees/{workspace}");
    let normalized_mount = mount_root.trim_end_matches('/');
    if let Some(raw_target) = trimmed.strip_prefix("gitdir:") {
        let target = raw_target.trim();
        let abs_expected = format!("{normalized_mount}{expected_suffix}");
        if target == abs_expected
            || target == rel_expected
            || (target.starts_with('/') && target.ends_with(&expected_suffix))
        {
            return canonical_ws_gitfile(workspace);
        }
    }
    content.to_owned()
}

/// Rewrite any absolute mount-root prefix written inside `repo/.git/worktrees/<ws>/gitdir`
/// into the portable relative form `../../../../ws/<ws>/.git\n`.
#[must_use]
pub fn normalize_worktree_backpointer(
    content: &str,
    mount_root: &str,
    workspace: &WorkspaceName,
) -> String {
    let trimmed = content.trim();
    let expected_suffix = format!("/ws/{workspace}/.git");
    let rel_expected = format!("../../../../ws/{workspace}/.git");
    let normalized_mount = mount_root.trim_end_matches('/');
    let abs_expected = format!("{normalized_mount}{expected_suffix}");
    if trimmed == abs_expected
        || trimmed == rel_expected
        || (trimmed.starts_with('/') && trimmed.ends_with(&expected_suffix))
    {
        return canonical_worktree_backpointer(workspace);
    }
    content.to_owned()
}

/// Settings that every host writes into its own `repo/.git/config`: section, key and value.
///
/// Git writes the first two itself with the first worktree that has relative paths. They are in
/// every repository from the beginning, so that all hosts have the same format whether or not they
/// have made a worktree. Git accepts the extension only in format version 1.
///
/// Git checks files out with the last one's number of processes. Each new file waits until the local
/// store is synced, and files that wait at the same time share a sync.
const MANAGED_GIT_CONFIG: [(&str, &str, &str); 6] = [
    ("core", "repositoryformatversion", "1"),
    ("extensions", "relativeWorktrees", "true"),
    ("worktree", "useRelativePaths", "true"),
    ("gc", "auto", "0"),
    ("maintenance", "auto", "false"),
    ("checkout", "workers", "16"),
];
/// How many of them say what format the repository has. Git does not look for these in included
/// files.
const FORMAT_SETTINGS: usize = 2;
/// Extensions with which a repository of format version 0 can become one of version 1. Git ignores
/// any other in version 0, and refuses the repository in version 1.
const GIT_EXTENSIONS: [&str; 9] = [
    "noop",
    "noop-v1",
    "preciousobjects",
    "partialclone",
    "worktreeconfig",
    "objectformat",
    "compatobjectformat",
    "refstorage",
    "relativeworktrees",
];
const _: () = assert!(FORMAT_SETTINGS < MANAGED_GIT_CONFIG.len());

/// Return `existing`, a Git config file, with the managed settings: a value that differs is
/// replaced where it is, and a setting that is missing, or that an included file could change, is
/// added at the end, where it counts most. Everything else stays as it is, and a file that has them
/// all is returned unchanged. The result [is of a repository](is_repository_config).
#[must_use]
pub fn ensure_managed_git_config(existing: &[u8]) -> Vec<u8> {
    let mut seen = [false; MANAGED_GIT_CONFIG.len()];
    let format = RepositoryFormat::read(existing);
    let keeps_format = format.is_other();
    if keeps_format {
        seen[..FORMAT_SETTINGS].fill(true);
    }
    let mut out = Vec::with_capacity(existing.len());
    let mut lines = ConfigLines::new(existing);
    let mut last_at = 0;
    while let Some((headers, setting)) = lines.next() {
        last_at = out.len();
        if matches!(lines.section.as_slice(), b"include" | b"includeif\"") {
            seen[FORMAT_SETTINGS..].fill(false);
        }
        let managed = managed_setting(&lines.section, setting);
        let managed = managed.filter(|at| !keeps_format || *at >= FORMAT_SETTINGS);
        let (value, comment) = value_and_comment(setting);
        if let Some(at) = managed {
            seen[at] = true;
            let (_, key, right) = MANAGED_GIT_CONFIG[at];
            if value.as_deref() != Some(right.as_bytes()) {
                out.extend_from_slice(headers);
                out.extend_from_slice(if headers.is_empty() { b"\t" } else { b"\n\t" });
                let space = if comment.is_empty() { "" } else { " " };
                out.extend_from_slice(format!("{key} = {right}{space}").as_bytes());
                out.extend_from_slice(comment);
                out.push(b'\n');
                continue;
            }
        }
        out.extend_from_slice(headers);
        out.extend_from_slice(setting);
    }
    let lacks_version = keeps_format && format.version.is_none();
    if lacks_version || seen.contains(&false) {
        // Whatever is added must not become a part of the last value.
        while last_at < out.len() && !logical_line(&out[last_at..]).1 {
            out.push(b'\n');
        }
        if lacks_version {
            // Without one, Git takes it for this one.
            out.extend_from_slice(b"[core]\n\trepositoryformatversion = 0\n");
        }
        add_missing_settings(&mut out, seen);
    }
    assert!(existing.is_empty() || out.len() > last_at);
    out
}

fn add_missing_settings(config: &mut Vec<u8>, seen: [bool; MANAGED_GIT_CONFIG.len()]) {
    for ((section, key, value), _) in MANAGED_GIT_CONFIG.iter().zip(seen).filter(|(_, it)| !it) {
        config.extend_from_slice(format!("[{section}]\n\t{key} = {value}\n").as_bytes());
    }
}

/// Whether `config` has the format version, which Git writes into the config of every repository.
///
/// A file without it, such as an empty one or one with nothing but comments, has lost what was in
/// it. What it lacks was not deleted on purpose.
#[must_use]
pub fn is_repository_config(config: &[u8]) -> bool {
    RepositoryFormat::read(config).version.is_some()
}

/// What the config of a repository says of its format.
#[derive(Default)]
struct RepositoryFormat {
    version: Option<u64>,
    /// Whether it has an extension that Git would refuse once the version is 1.
    has_other_extension: bool,
}

impl RepositoryFormat {
    fn read(config: &[u8]) -> Self {
        let mut format = Self::default();
        let mut lines = ConfigLines::new(config);
        while let Some((_, setting)) = lines.next() {
            let key = setting_name(setting).to_ascii_lowercase();
            if lines.section == b"core" && key == b"repositoryformatversion" {
                let value = value_and_comment(setting).0.unwrap_or_default();
                let value = std::str::from_utf8(&value).unwrap_or_default();
                format.version = Some(value.parse().unwrap_or(0));
            } else if lines.section == b"extensions" && !key.is_empty() {
                let is_known = GIT_EXTENSIONS.iter().any(|known| known.as_bytes() == key);
                format.has_other_extension |= !is_known;
            }
        }
        format
    }

    /// Whether it is not known here: a later version, or one that has to stay 0.
    fn is_other(&self) -> bool {
        let version = self.version.unwrap_or(0);
        version > 1 || version == 0 && self.has_other_extension
    }
}

/// The lines of a Git config file. One whose value goes on in the next line ends with the value.
struct ConfigLines<'a> {
    rest: &'a [u8],
    /// Name of the section that the last line belongs to, in small letters, and with a `"` behind
    /// it if it has a subsection. Such a section has no managed settings.
    section: Vec<u8>,
}

impl<'a> ConfigLines<'a> {
    const fn new(config: &'a [u8]) -> Self {
        Self {
            rest: config,
            section: Vec::new(),
        }
    }

    /// The headers of sections at the beginning of the next line, and what follows them.
    fn next(&mut self) -> Option<(&'a [u8], &'a [u8])> {
        if self.rest.is_empty() {
            return None;
        }
        let len = logical_line(self.rest).0;
        assert!(len > 0, "a line has at least one byte");
        let (line, rest) = self.rest.split_at(len);
        self.rest = rest;
        let mut headers_len = 0;
        while let Some(len) = section_header(&line[headers_len..], &mut self.section) {
            headers_len += len;
        }
        Some(line.split_at(headers_len))
    }
}

/// Length of the first line of `config` with everything that belongs to its value, and whether it
/// is complete, so that nothing that follows can belong to it.
fn logical_line(config: &[u8]) -> (usize, bool) {
    let (mut is_quoted, mut is_escaped, mut is_comment) = (false, false, false);
    for (at, byte) in config.iter().enumerate() {
        match byte {
            b'\r' if config.get(at + 1) == Some(&b'\n') => {}
            b'\n' if !is_escaped => return (at + 1, true),
            _ if is_escaped => is_escaped = false,
            _ if is_comment => {}
            b'\\' => is_escaped = true,
            b'"' => is_quoted = !is_quoted,
            b'#' | b';' if !is_quoted => is_comment = true,
            _ => {}
        }
    }
    (config.len(), false)
}

/// Length of the section header at the beginning of `line`, if there is one. Its name is then in
/// `section`.
fn section_header(line: &[u8], section: &mut Vec<u8>) -> Option<usize> {
    let start = line.len() - line.trim_ascii_start().len();
    if line.get(start) != Some(&b'[') {
        return None;
    }
    let (mut is_quoted, mut is_escaped) = (false, false);
    for (at, byte) in line.iter().enumerate().skip(start + 1) {
        match byte {
            _ if is_escaped => is_escaped = false,
            b'\\' if is_quoted => is_escaped = true,
            b'"' => is_quoted = !is_quoted,
            b']' if !is_quoted => {
                let name = &line[start + 1..at];
                let end = name.iter().position(|byte| *byte == b'"');
                section.clear();
                section.extend(name[..end.unwrap_or(name.len())].trim_ascii());
                section.make_ascii_lowercase();
                section.extend(end.map(|_| b'"'));
                return Some(at + 1);
            }
            _ => {}
        }
    }
    None
}

/// Name of the setting in `line`, or nothing if it has none.
fn setting_name(line: &[u8]) -> &[u8] {
    let line = line.trim_ascii_start();
    let is_name = |byte: &u8| byte.is_ascii_alphanumeric() || *byte == b'-';
    let end = line.iter().position(|byte| !is_name(byte));
    &line[..end.unwrap_or(line.len())]
}

/// Which managed setting `line` of `section` has, if it has one.
fn managed_setting(section: &[u8], line: &[u8]) -> Option<usize> {
    let name = setting_name(line);
    MANAGED_GIT_CONFIG.iter().position(|(of, key, _)| {
        section == of.as_bytes() && name.eq_ignore_ascii_case(key.as_bytes())
    })
}

/// The value of the setting in `line` as Git reads it, or `None` if it has no `=`, and the comment
/// behind it.
fn value_and_comment(line: &[u8]) -> (Option<Vec<u8>>, &[u8]) {
    let name_end = line.len() - line.trim_ascii_start().len() + setting_name(line).len();
    let line = line[name_end..].trim_ascii_start();
    let (has_value, line) = match line.strip_prefix(b"=") {
        Some(line) => (true, line),
        None => (false, line),
    };
    // Spaces count between other characters, or in quotes.
    let (mut value, mut value_len) = (Vec::new(), 0);
    let (mut is_quoted, mut is_escaped, mut comment) = (false, false, &line[..0]);
    for (at, byte) in line.iter().enumerate() {
        match byte {
            b'\r' if line.get(at + 1) == Some(&b'\n') => {}
            b'\n' if !is_escaped => break,
            b'\\' if !is_escaped => is_escaped = true,
            b'"' if !is_escaped => is_quoted = !is_quoted,
            b'#' | b';' if !is_escaped && !is_quoted => {
                comment = line[at..].trim_ascii_end();
                break;
            }
            b'\n' => is_escaped = false,
            byte if byte.is_ascii_whitespace() && !is_quoted && value.is_empty() => {}
            byte => {
                value.push(*byte);
                if is_quoted || is_escaped || !byte.is_ascii_whitespace() {
                    value_len = value.len();
                }
                is_escaped = false;
            }
        }
    }
    value.truncate(value_len);
    (has_value.then_some(value), comment)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_link_of_a_worktree_is_one_that_a_host_makes_itself() {
        let link = "repo/.git/worktrees/dev/info/exclude";
        assert!(is_worktree_exclude_link(link, WORKTREE_EXCLUDE_TARGET));
        assert!(!is_worktree_exclude_link(link, "../../info/exclude"));
        for path in [
            "repo/.git/worktrees/info/exclude",
            "repo/.git/worktrees/dev/logs/info/exclude",
            "repo/.git/worktrees/dev/info/exclude/x",
            "repo/.git/info/exclude",
            "ws/dev/.git/worktrees/dev/info/exclude",
        ] {
            assert!(
                !is_worktree_exclude_link(path, WORKTREE_EXCLUDE_TARGET),
                "{path}"
            );
        }
    }

    #[test]
    fn versions_are_read_as_jj_prints_them() {
        for (printed, version) in [
            ("jj 0.39.0-ab12cd\n", Some((0, 39, 0))),
            ("jj 0.48.0", Some((0, 48, 0))),
            ("jj 1.2.10+x", Some((1, 2, 10))),
            ("jj 0.39", None),
            ("jujutsu 0.39.0", None),
            ("", None),
        ] {
            assert_eq!(parse_jj_version(printed), version, "{printed}");
        }
    }

    #[test]
    fn git_worktree_normalizer_rewrites_absolute_paths_and_config() {
        let ws = WorkspaceName::new("dev-eu").unwrap();
        let abs_git = "gitdir: /Users/alice/space/proj/repo/.git/worktrees/dev-eu\n";
        assert_eq!(
            normalize_worktree_gitfile(abs_git, "/Users/alice/space/proj", &ws),
            "gitdir: ../../repo/.git/worktrees/dev-eu\n"
        );
        let abs_back = "/home/ec2-user/space/proj/ws/dev-eu/.git\n";
        assert_eq!(
            normalize_worktree_backpointer(abs_back, "/home/ec2-user/space/proj", &ws),
            "../../../../ws/dev-eu/.git\n"
        );
    }

    const MANAGED: &str = "[core]\n\trepositoryformatversion = 1\n\
                           [extensions]\n\trelativeWorktrees = true\n\
                           [worktree]\n\tuseRelativePaths = true\n\
                           [gc]\n\tauto = 0\n[maintenance]\n\tauto = false\n\
                           [checkout]\n\tworkers = 16\n";

    /// What becomes of `existing`, which has to stay as it is from then on.
    fn managed(existing: &str) -> String {
        let once = ensure_managed_git_config(existing.as_bytes());
        assert_eq!(ensure_managed_git_config(&once), once);
        String::from_utf8(once).unwrap()
    }

    #[test]
    fn a_config_gets_the_managed_settings_and_keeps_all_others() {
        assert_eq!(managed(""), MANAGED);
        assert_eq!(managed(MANAGED), MANAGED);
        let others = "[core]\n\tbare = true\n[color]\n\tauto = no\n[gc \"x\"]\n\tauto = 5\n";
        assert_eq!(managed(others), format!("{others}{MANAGED}"));
        // Without the end of its last line, which stays the last of its section.
        assert_eq!(managed(others.trim_end()), format!("{others}{MANAGED}"));
        let old = MANAGED.replace("version = 1", "version = 0");
        assert_eq!(managed(&old), MANAGED);
        let latin = b"[user]\n\tname = Zo\xeb\n";
        assert!(ensure_managed_git_config(latin).starts_with(latin));
    }

    #[test]
    fn settings_are_found_in_every_form_that_git_reads() {
        let rest =
            "[core]\n\trepositoryformatversion = 1\n[extensions]\n\trelativeWorktrees = true\n\
                    [worktree]\n\tuseRelativePaths = true\n[maintenance]\n\tauto = false\n\
                    [checkout]\n\tworkers = 16\n";
        for (other, corrected) in [
            ("[GC] AUTO=256\n", "[GC]\n\tauto = 0\n"),
            ("[gc] ; often\n\tauto\n", "[gc] ; often\n\tauto = 0\n"),
            (
                "[gc]\n\tauto = 2\\\n56\n\tpruneExpire = now\n",
                "[gc]\n\tauto = 0\n\tpruneExpire = now\n",
            ),
            (
                "[gc]\n\tauto = 1\n\tauto = 2 # more\n",
                "[gc]\n\tauto = 0\n\tauto = 0 # more\n",
            ),
            (
                "[gc]\n\tauto = 1 # \\\n\tpruneExpire = now\n",
                "[gc]\n\tauto = 0 # \\\n\tpruneExpire = now\n",
            ),
            (
                "[gc]\n\tauto = 2\\\n5 ; seldom\r\n",
                "[gc]\n\tauto = 0 ; seldom\n",
            ),
            (
                "[gc]\r\n\tauto = 2\\\r\n5\r\n\tx = 1\r\n",
                "[gc]\r\n\tauto = 0\n\tx = 1\r\n",
            ),
            ("[gc]\n\tauto # x = 0\n", "[gc]\n\tauto = 0 # x = 0\n"),
            ("[gc]\n\tauto = \" 0\"\n", "[gc]\n\tauto = 0\n"),
            ("[gc]\n\tauto = \"0\r\"\n", "[gc]\n\tauto = 0\n"),
            // What looks like the beginning of a comment, or like the end of quotes.
            (
                "[gc]\n\tauto = \"#\" ; one\n\tauto = \\\" ; two\n\tauto = \"\\\\\" ; three\n",
                "[gc]\n\tauto = 0 ; one\n\tauto = 0 ; two\n\tauto = 0 ; three\n",
            ),
            // Only the last one counts.
            ("[a] [gc] auto = 5\n", "[a] [gc]\n\tauto = 0\n"),
            (
                "[a \"]\"] [b \"\\\"]\"] [gc] auto = 5\n",
                "[a \"]\"] [b \"\\\"]\"] [gc]\n\tauto = 0\n",
            ),
            // The name of the branch has a bracket, and only a comment ends in a backslash.
            (
                "[branch \"a\\\"]\"] x = 1 ; \\\n[gc]\n\tauto = 5\n",
                "[branch \"a\\\"]\"] x = 1 ; \\\n[gc]\n\tauto = 0\n",
            ),
        ] {
            assert_eq!(
                managed(&format!("{other}{rest}")),
                format!("{corrected}{rest}")
            );
        }
        // The last value has no end.
        let expected = format!("[alias]\n\tx = y \\\n\n{MANAGED}");
        assert_eq!(managed("[alias]\n\tx = y \\"), expected);
        // Neither is a setting: a part of the value before it, and a comment.
        for not_one in [
            "[gc]\n\tlogExpiry = a\\\nauto = 1\n",
            "[alias]\n\tx = \"!f() { \\\n[gc] \\\nauto = 1\"\n",
            "[branch \"a]\\\"b\"]\n\tauto = 1\n[gc]\n\t# auto = 1\n",
            "[alias]\n\tx = \"\\\"; \\\n[gc] # \\\nauto = 1 \\\nauto = 1\"\n",
            "[gc] [a] auto = 1\n",
        ] {
            let expected = format!("{not_one}{rest}[gc]\n\tauto = 0\n");
            assert_eq!(managed(&format!("{not_one}{rest}")), expected);
        }
        // A right value stays, however it is written.
        for right in [
            "[gc]\nauto=0\n",
            "[gc]\r\n\tauto = 0\r\n",
            "[gc]\n\tauto = \"0\" ; never\n",
            "[gc] auto = \\\n0",
            "[gc] auto = \\\r\n0",
        ] {
            let right = format!("{rest}{right}");
            assert_eq!(managed(&right), right);
        }
    }

    #[test]
    fn a_setting_counts_only_behind_the_files_that_are_included() {
        let last = "[worktree]\n\tuseRelativePaths = true\n[gc]\n\tauto = 0\n\
                    [maintenance]\n\tauto = false\n[checkout]\n\tworkers = 16\n";
        for include in [
            "[include]\n\tpath = more\n",
            "[IncludeIf \"gitdir:~/x\"] path = more\n",
        ] {
            let before = format!("{MANAGED}{include}");
            assert_eq!(managed(&before), format!("{before}{last}"));
            let behind = format!("{include}{MANAGED}");
            assert_eq!(managed(&behind), behind);
        }
    }

    #[test]
    fn only_a_config_with_the_format_version_is_of_a_repository() {
        for lost in [
            "",
            "\n",
            " \t\r\n\n",
            "# all gone\n; [core] repositoryformatversion = 1\n",
            "[core]\n[remote \"origin\"]\n",
            "[user]\n\tname = Zoe\n",
            "[core \"x\"]\n\trepositoryformatversion = 1\n",
            "[extensions]\n\tmine = x\n",
        ] {
            assert!(!is_repository_config(lost.as_bytes()), "{lost:?}");
            let corrected = ensure_managed_git_config(lost.as_bytes());
            assert!(is_repository_config(&corrected), "{lost:?}");
            assert!(corrected.starts_with(lost.as_bytes()));
        }
        for whole in [MANAGED, "[CORE]\n\trepositoryFormatVersion = 0\n"] {
            assert!(is_repository_config(whole.as_bytes()), "{whole:?}");
        }
    }

    #[test]
    fn a_format_that_is_not_known_stays() {
        let rest = "[worktree]\n\tuseRelativePaths = true\n[gc]\n\tauto = 0\n\
                    [maintenance]\n\tauto = false\n[checkout]\n\tworkers = 16\n";
        for other in [
            "[core]\n\trepositoryformatversion = 2\n",
            "[core]\n\trepositoryformatversion = 0\n[extensions]\n\tmine = x\n",
        ] {
            assert_eq!(managed(other), format!("{other}{rest}"));
        }
        let other = "[extensions]\n\trelativeWorktrees = false\n\tmine\n";
        let expected = format!("{other}[core]\n\trepositoryformatversion = 0\n{rest}");
        assert_eq!(managed(other), expected);
        assert_eq!(managed(&expected), expected);
        // Another number is no version.
        let number = "[core]\n\tcompression = 9\n[x]\n\trepositoryformatversion = 9\n";
        assert_eq!(managed(number), format!("{number}{MANAGED}"));
        // Git has accepted this one.
        let one = "[core]\n\trepositoryformatversion = 1\n[extensions]\n\tnew = x\n";
        let expected = format!("{one}[extensions]\n\trelativeWorktrees = true\n{rest}");
        assert_eq!(managed(one), expected);
        for known in GIT_EXTENSIONS
            .iter()
            .filter(|it| **it != "relativeworktrees")
        {
            let config = format!("[extensions]\n\t{known} = x\n");
            assert_eq!(managed(&config), format!("{config}{MANAGED}"));
        }
    }
}
