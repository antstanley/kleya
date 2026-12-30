//! Names and values of Git refs, and the two forms in which a repository keeps them.

use crate::{
    error::{Result, SpaceError},
    limits::{GIT_OID_HEX_LEN, REF_COMPONENT_BYTES_MAX, REF_NAME_BYTES_MAX, SHARED_REFS_BYTES_MAX},
};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::{
    borrow::Borrow,
    collections::{BTreeMap, BTreeSet},
    fmt,
    ops::Bound,
};

/// Refs of contributions, `refs/space/<ws>/<branch>`. `jj` imports nothing from there, so the work
/// of other hosts fills no operation log, and none of its commits becomes immutable.
pub const CONTRIBUTED_REFS: &str = "refs/space";
/// Where contributions were shown before. `jj` takes the refs there for bookmarks of a remote.
pub const EARLIER_CONTRIBUTED_REFS: &str = "refs/remotes/space";
/// Stored values that this host does not apply, `refs/remotes/space-shared/<branch>`.
pub const SHOWN_REMOTE: &str = "refs/remotes/space-shared";
/// Directories of refs that only `kleya-spaced` writes. None of them is ever published.
pub const MANAGED_REFS: [&str; 3] = [CONTRIBUTED_REFS, EARLIER_CONTRIBUTED_REFS, SHOWN_REMOTE];
/// Where local commits of diverged branches are kept.
pub(super) const COPIES_OF_BRANCHES: &str = "refs/heads/space-diverged";
/// Where local values of other diverged refs are kept.
pub(super) const COPIES_OF_OTHERS: &str = "refs/space-diverged";
pub(super) const BRANCHES: &str = "refs/heads/";
/// Where `jj` names each of its commits, so that Git does not delete it: `refs/jj/keep/<commit>`.
pub(super) const JJ_KEPT: &str = "refs/jj/keep/";

/// Length of a Git object name.
pub(super) const OID_BYTES: usize = GIT_OID_HEX_LEN / 2;
/// Symbolic refs in a row that Git follows.
const SYMBOLIC_REFS_MAX: usize = 5;

fn invalid(kind: &'static str, reason: impl Into<String>) -> SpaceError {
    SpaceError::InvalidIdentifier {
        kind,
        reason: reason.into(),
    }
}

/// Whether `path` is `dir` or below it.
fn is_at(path: &str, dir: &str) -> bool {
    let rest = path.strip_prefix(dir);
    rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// Whether `path`, a path below `.git/` that need not be the name of a ref, is at or below one of
/// [`MANAGED_REFS`].
#[must_use]
pub fn is_managed(path: &str) -> bool {
    MANAGED_REFS.iter().any(|dir| is_at(path, dir))
}

/// Whether this is the lock that Git takes before it writes the file without the ending.
pub(super) fn is_lock(path: &str) -> bool {
    path.as_bytes().ends_with(b".lock")
}

/// SHA-1 name of a Git object.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Oid([u8; OID_BYTES]);

impl Oid {
    /// Take the bytes of a name. All zeros, the name of no object, are refused.
    pub fn from_bytes(bytes: [u8; OID_BYTES]) -> Result<Self> {
        if bytes == [0; OID_BYTES] {
            return Err(invalid("Oid", "must not be all zeros"));
        }
        Ok(Self(bytes))
    }

    /// Parse 40 lowercase hex digits. The name of no object, all zeros, is refused.
    pub fn new(hex_digits: &str) -> Result<Self> {
        let refused = || invalid("Oid", "must be 40 lowercase hex digits and not all zeros");
        if hex_digits.bytes().any(|b| b.is_ascii_uppercase()) {
            return Err(refused());
        }
        let mut bytes = [0; OID_BYTES];
        hex::decode_to_slice(hex_digits, &mut bytes).map_err(|_| refused())?;
        Self::from_bytes(bytes).map_err(|_| refused())
    }
}

impl fmt::Display for Oid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&hex::encode(self.0))
    }
}

/// Who a ref belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefClass {
    /// Shared by every host.
    Shared,
    /// Stays on the host that has it, such as a stash.
    HostLocal,
    /// Written by `kleya-spaced` on each host from what the store holds, and never published.
    Managed,
}

/// Full name of a Git ref: `HEAD`, or a name below `refs/` that Git accepts.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RefName(String);

impl RefName {
    /// Check the rules of `git check-ref-format`, and that every host can hold the ref as a file
    /// beside its lock.
    pub fn new(name: impl Into<String>) -> Result<Self> {
        let name = name.into();
        if name == "HEAD" {
            return Ok(Self(name));
        }
        let refused = |reason: &str| Err(invalid("RefName", reason));
        if name.len() > REF_NAME_BYTES_MAX {
            return refused("is too long");
        }
        let Some(below) = name.strip_prefix("refs/") else {
            return refused("must be HEAD or start with refs/");
        };
        let is_bad = |b: u8| b <= b' ' || b == 0x7f || b"~^:?*[\\".contains(&b);
        if name.bytes().any(is_bad) || name.contains("..") || name.contains("@{") {
            return refused("contains characters that Git does not allow");
        }
        for part in below.split('/') {
            if part.is_empty() || part.starts_with('.') || part.ends_with('.') {
                return refused("has an empty part, or one with a dot at an end");
            }
            if is_lock(part) || part.len() > REF_COMPONENT_BYTES_MAX {
                return refused("has a part that is too long or ends in .lock");
            }
        }
        Ok(Self(name))
    }

    /// A name that is known to follow the rules.
    pub(super) fn unchecked(name: String) -> Self {
        debug_assert!(Self::new(name.as_str()).is_ok(), "{name}");
        Self(name)
    }

    /// The name as Git writes it.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The part after `refs/heads/`, if this is a branch.
    #[must_use]
    pub fn branch(&self) -> Option<&str> {
        self.0.strip_prefix(BRANCHES)
    }

    /// Whether this is a mark with which `jj` protects a commit from `git gc`.
    #[must_use]
    pub fn is_mark_of_jj(&self) -> bool {
        self.0.starts_with(JJ_KEPT)
    }

    /// Who the ref belongs to.
    #[must_use]
    pub fn class(&self) -> RefClass {
        let is_in = |dir: &str| is_at(&self.0, dir);
        if is_managed(&self.0) {
            return RefClass::Managed;
        }
        // Git keeps the last three separately for each worktree. A ref that has the name of the
        // directory for diverged refs would leave no place for them on any host.
        let per_worktree = ["refs/bisect", "refs/rewritten", "refs/worktree"];
        let is_local = is_in("refs/stash") || per_worktree.into_iter().any(is_in);
        if is_local || self.0 == COPIES_OF_BRANCHES || self.0 == COPIES_OF_OTHERS {
            return RefClass::HostLocal;
        }
        RefClass::Shared
    }
}

impl Borrow<str> for RefName {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RefName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// What a ref points to.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RefValue {
    /// An object: a commit, or a tag object.
    Oid(Oid),
    /// Another ref.
    Symbolic(RefName),
}

impl RefValue {
    /// The object that the ref names itself.
    #[must_use]
    pub const fn oid(&self) -> Option<Oid> {
        match self {
            Self::Oid(oid) => Some(*oid),
            Self::Symbolic(_) => None,
        }
    }

    /// Content of the ref's file below `.git/`.
    #[must_use]
    pub fn to_file(&self) -> String {
        match self {
            Self::Oid(oid) => format!("{oid}\n"),
            Self::Symbolic(name) => format!("ref: {name}\n"),
        }
    }

    /// Read a ref from the content of its file. Returns `None` if it holds no valid ref.
    #[must_use]
    pub fn from_file(content: &[u8]) -> Option<Self> {
        let text = std::str::from_utf8(content).ok()?.trim_end();
        match text.strip_prefix("ref:") {
            Some(target) => RefName::new(target.trim_start()).ok().map(Self::Symbolic),
            None => Oid::new(text).ok().map(Self::Oid),
        }
    }
}

macro_rules! serde_as_text {
    ($type:ty, $parse:expr) => {
        impl Serialize for $type {
            fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
                s.collect_str(self)
            }
        }
        impl<'de> Deserialize<'de> for $type {
            fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
                let text = String::deserialize(d)?;
                $parse(&text).map_err(serde::de::Error::custom)
            }
        }
    };
}
serde_as_text!(Oid, |text: &str| Oid::new(text));
serde_as_text!(RefName, |text: &str| RefName::new(text));

/// Refs by their full name.
pub type RefMap = BTreeMap<RefName, RefValue>;

/// The object to which a ref leads. A ref that leads back to itself has none.
#[must_use]
pub fn resolve(refs: &RefMap, value: &RefValue) -> Option<Oid> {
    let mut value = value;
    for _ in 0..=SYMBOLIC_REFS_MAX {
        match value {
            RefValue::Oid(oid) => return Some(*oid),
            RefValue::Symbolic(name) => value = refs.get(name)?,
        }
    }
    None
}

/// Whether Git cannot keep `name` beside the refs in `map`, as `feat` beside `feat/x`.
pub(super) fn clashes<V>(map: &BTreeMap<RefName, V>, name: &str) -> bool {
    let is_below = has_parent(map, name);
    let dir = format!("{name}/");
    let next = map
        .range::<str, _>((Bound::Included(dir.as_str()), Bound::Unbounded))
        .next();
    is_below || next.is_some_and(|(other, _)| other.as_str().starts_with(&dir))
}

/// Whether a ref in `map` has the name of a directory of `name`.
pub(super) fn has_parent<V>(map: &BTreeMap<RefName, V>, name: &str) -> bool {
    let mut dirs = name.match_indices('/').map(|(at, _)| &name[..at]);
    dirs.any(|dir| map.contains_key(dir))
}

/// The shared refs of a repository, and what is left out of them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RefFiles {
    /// The effective set of shared refs.
    pub refs: RefMap,
    /// Refs that stay on this host, and shared ones whose file cannot be read. A merge leaves both
    /// alone; an unreadable ref must not look like a deleted one.
    pub skipped: BTreeSet<RefName>,
    /// Names of the files that hold no valid ref, for the status.
    pub unreadable: BTreeSet<String>,
}

/// Read the refs of a repository, or those that the store holds.
///
/// `packed` is the content of `packed-refs`. `loose` are the files `HEAD` and `refs/**` with their
/// paths below `.git/`; they take precedence. Lock files are ignored, and so are the refs that
/// `kleya-spaced` writes itself. A damaged `packed-refs` is an error, because the refs in it would
/// otherwise look deleted.
pub fn read_refs<'a>(
    packed: Option<&[u8]>,
    loose: impl IntoIterator<Item = (&'a str, &'a [u8])>,
) -> Result<RefFiles> {
    let mut files = RefFiles::default();
    for (name, value) in parse_packed(packed.unwrap_or_default())? {
        files.put(&name, Some(value));
    }
    for (path, content) in loose {
        if !is_lock(path) {
            files.put(path, RefValue::from_file(content));
        }
    }
    assert!(files
        .refs
        .keys()
        .all(|name| name.class() == RefClass::Shared));
    assert!(files
        .skipped
        .iter()
        .all(|name| !files.refs.contains_key(name)));
    Ok(files)
}

impl RefFiles {
    fn put(&mut self, path: &str, value: Option<RefValue>) {
        if is_managed(path) {
            return;
        }
        let Ok(name) = RefName::new(path) else {
            self.unreadable.insert(path.to_owned());
            return;
        };
        match (name.class(), value) {
            // It is not one of them, as was asked above.
            (RefClass::Managed, _) => {}
            (RefClass::HostLocal, _) => {
                self.skipped.insert(name);
            }
            (RefClass::Shared, Some(value)) => {
                self.refs.insert(name, value);
            }
            (RefClass::Shared, None) => {
                self.refs.remove(&name);
                self.unreadable.insert(path.to_owned());
                self.skipped.insert(name);
            }
        }
    }
}

fn parse_packed(content: &[u8]) -> Result<Vec<(String, RefValue)>> {
    if content.len() > SHARED_REFS_BYTES_MAX {
        return Err(SpaceError::PayloadTooLarge {
            kind: "packed-refs",
            bytes: content.len(),
            max: SHARED_REFS_BYTES_MAX,
        });
    }
    let damaged = |number: usize| SpaceError::Validation {
        reason: format!("line {number} of packed-refs is not a ref"),
    };
    let text = std::str::from_utf8(content).map_err(|_| damaged(0))?;
    let mut refs = Vec::new();
    for (at, line) in text.lines().enumerate() {
        // `^` names the commit of the tag above, which Git finds without it.
        if line.starts_with('#') || line.starts_with('^') || line.is_empty() {
            continue;
        }
        let (oid, name) = line.split_once(' ').ok_or_else(|| damaged(at + 1))?;
        let oid = Oid::new(oid).map_err(|_| damaged(at + 1))?;
        refs.push((name.to_owned(), RefValue::Oid(oid)));
    }
    Ok(refs)
}

/// The effective ref set as the store keeps it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredRefs {
    /// One sorted file in the format of `packed-refs`.
    pub packed: String,
    /// Files for what that format cannot hold: symbolic refs, and `HEAD`.
    pub beside: BTreeMap<RefName, String>,
}

/// Write a ref set as the store keeps it. Equal sets give equal bytes.
pub fn encode_refs(refs: &RefMap) -> Result<StoredRefs> {
    let mut packed = String::from("# pack-refs with: sorted \n");
    let mut beside = BTreeMap::new();
    for (name, value) in refs {
        assert_eq!(name.class(), RefClass::Shared, "{name} is not published");
        match value {
            RefValue::Oid(oid) if name.as_str() != "HEAD" => {
                packed.extend([&oid.to_string(), " ", name.as_str(), "\n"]);
            }
            _ => {
                beside.insert(name.clone(), value.to_file());
            }
        }
    }
    if packed.len() > SHARED_REFS_BYTES_MAX {
        return Err(SpaceError::PayloadTooLarge {
            kind: "packed-refs",
            bytes: packed.len(),
            max: SHARED_REFS_BYTES_MAX,
        });
    }
    Ok(StoredRefs { packed, beside })
}

/// Branches that a worktree of this host has checked out, or that a command is working on there.
///
/// Moving one of them would leave the files and the index of the worktree on another commit, and
/// would make a rebase or bisection fail.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HeldRefs(pub BTreeSet<RefName>);

impl HeldRefs {
    /// Files below `.git/worktrees/<ws>/` that name such branches.
    pub const FILES: [&'static str; 5] = [
        "HEAD",
        "rebase-merge/head-name",
        "rebase-apply/head-name",
        "rebase-merge/update-refs",
        "BISECT_START",
    ];

    /// Add the branches that one of [`HeldRefs::FILES`] names. Other content names none, such as
    /// a detached `HEAD`.
    pub fn read(&mut self, file: &str, content: &[u8]) {
        let text = String::from_utf8_lossy(content);
        let mut hold = |name: &str| {
            if let Ok(name) = RefName::new(name.trim()) {
                self.0.insert(name);
            }
        };
        match file {
            "HEAD" => {
                if let Some(target) = text.strip_prefix("ref:") {
                    hold(target);
                }
            }
            "rebase-merge/head-name" | "rebase-apply/head-name" => hold(&text),
            // Three lines for each ref: its name, and its values before and after.
            "rebase-merge/update-refs" => text.lines().step_by(3).for_each(hold),
            // The branch from which `git bisect start` was called, in its short form.
            "BISECT_START" => hold(&format!("{BRANCHES}{}", text.trim())),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn oid(digit: char) -> Oid {
        Oid::new(&digit.to_string().repeat(40)).unwrap()
    }

    fn name(text: &str) -> RefName {
        RefName::new(text).unwrap()
    }

    #[test]
    fn names_follow_the_rules_of_git() {
        for good in [
            "HEAD",
            "refs/heads/main",
            "refs/heads/a/b.c",
            "refs/tags/é",
            "refs/x",
            "refs/heads/-x",
            "refs/heads/a@b",
            "refs/heads/a.lockx",
            "refs/remotes/origin/HEAD",
            "refs/heads/{a}",
        ] {
            assert!(RefName::new(good).is_ok(), "{good}");
        }
        for bad in [
            "",
            "main",
            "heads/main",
            "refs/",
            "refs",
            "refs/heads/",
            "refs//x",
            "FETCH_HEAD",
            "refs/heads/a..b",
            "refs/heads/.a",
            "refs/heads/a.",
            "refs/heads/a.lock/b",
            "refs/heads/a.lock",
            "refs/heads/a b",
            "refs/heads/a\nb",
            "refs/heads/a\x7f",
            "refs/heads/a~1",
            "refs/heads/a^",
            "refs/heads/a:b",
            "refs/heads/a?",
            "refs/heads/a*",
            "refs/heads/[a",
            "refs/heads/a\\b",
            "refs/heads/a@{1}",
            "refs/heads/../../config",
        ] {
            assert!(RefName::new(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn long_names_are_refused_at_their_limits() {
        for (len, accepted) in [(249, true), (250, true), (251, false)] {
            assert_eq!(REF_COMPONENT_BYTES_MAX, 250);
            let part = RefName::new(format!("refs/heads/{}", "a".repeat(len)));
            assert_eq!(part.is_ok(), accepted, "{len}");
        }
        for (len, accepted) in [(1_023, true), (1_024, true), (1_025, false)] {
            assert_eq!(REF_NAME_BYTES_MAX, 1_024);
            let mut long = "refs/".to_owned() + &"ab/".repeat(400);
            long.truncate(len - 1);
            long = long.trim_end_matches('/').to_owned();
            long.push_str(&"c".repeat(len - long.len()));
            assert_eq!(long.len(), len);
            assert_eq!(RefName::new(long).is_ok(), accepted, "{len}");
        }
    }

    #[test]
    fn object_names_are_forty_lowercase_digits() {
        for (len, accepted) in [(39, false), (40, true), (41, false), (64, false)] {
            assert_eq!(Oid::new(&"a".repeat(len)).is_ok(), accepted, "{len}");
        }
        assert!(Oid::new(&"A".repeat(40)).is_err());
        assert!(Oid::new(&"0".repeat(40)).is_err());
        let json = serde_json::to_string(&RefValue::Oid(oid('b'))).unwrap();
        assert_eq!(json, format!("{{\"oid\":\"{}\"}}", "b".repeat(40)));
        assert_eq!(
            serde_json::from_str::<RefValue>(&json).unwrap(),
            RefValue::Oid(oid('b'))
        );
        assert!(serde_json::from_str::<RefName>("\"refs/heads/a..b\"").is_err());
    }

    #[test]
    fn every_ref_has_one_owner() {
        use RefClass::{HostLocal, Managed, Shared};
        for (ref_name, class) in [
            ("HEAD", Shared),
            ("refs/heads/main", Shared),
            ("refs/tags/v1", Shared),
            ("refs/remotes/origin/main", Shared),
            ("refs/notes/commits", Shared),
            ("refs/jj/keep/0123", Shared),
            ("refs/heads/space-diverged/main-0a1b2c3d", Shared),
            ("refs/space-diverged/tags/v1-0a1b2c3d", Shared),
            ("refs/heads/space-diverged", HostLocal),
            ("refs/space-diverged", HostLocal),
            ("refs/stash", HostLocal),
            ("refs/stashes/a", Shared),
            ("refs/bisect/bad", HostLocal),
            ("refs/worktree/x", HostLocal),
            ("refs/rewritten/x", HostLocal),
            ("refs/space", Managed),
            ("refs/space/ws/main", Managed),
            ("refs/space/space/main", Managed),
            ("refs/spaces/main", Shared),
            ("refs/heads/space", Shared),
            ("refs/heads/space/ws/main", Shared),
            ("refs/tags/space/ws/main", Shared),
            ("refs/remotes/space", Managed),
            ("refs/remotes/space/ws/main", Managed),
            ("refs/remotes/space-shared/main", Managed),
            ("refs/remotes/spaces/main", Shared),
        ] {
            assert_eq!(name(ref_name).class(), class, "{ref_name}");
        }
    }

    #[test]
    fn loose_files_take_precedence_and_damage_is_not_a_deletion() {
        let packed = format!(
            "# pack-refs with: peeled fully-peeled sorted \n{a} refs/heads/main\n{a} refs/heads/old\n\
             {b} refs/tags/v1\n^{a}\n{a} refs/stash\n",
            a = oid('a'),
            b = oid('b')
        );
        let main = oid('c').to_string();
        let files = read_refs(
            Some(packed.as_bytes()),
            [
                ("HEAD", &b"ref: refs/heads/main\n"[..]),
                ("refs/heads/main", main.as_bytes()),
                ("refs/heads/main.lock", b""),
                ("refs/heads/old", b""),
                ("refs/heads/bad name", main.as_bytes()),
                ("refs/remotes/space/ws/main", main.as_bytes()),
                ("refs/space/ws/main", main.as_bytes()),
                ("refs/space/ws/bad name", main.as_bytes()),
            ],
        )
        .unwrap();
        let expected = RefMap::from([
            (name("HEAD"), RefValue::Symbolic(name("refs/heads/main"))),
            (name("refs/heads/main"), RefValue::Oid(oid('c'))),
            (name("refs/tags/v1"), RefValue::Oid(oid('b'))),
        ]);
        assert_eq!(files.refs, expected);
        assert_eq!(
            files.skipped,
            [name("refs/heads/old"), name("refs/stash")].into()
        );
        let unreadable = ["refs/heads/bad name", "refs/heads/old"].map(String::from);
        assert_eq!(files.unreadable, unreadable.into());
        for damaged in [
            "x refs/heads/a\n",
            "refs/heads/a\n",
            &format!("{} refs/heads/a", "a".repeat(64)),
        ] {
            assert!(
                read_refs(Some(damaged.as_bytes()), []).is_err(),
                "{damaged}"
            );
        }
    }

    #[test]
    fn the_stored_form_is_sorted_and_reads_back() {
        let refs = RefMap::from([
            (name("HEAD"), RefValue::Symbolic(name("refs/heads/main"))),
            (name("refs/heads/b"), RefValue::Oid(oid('b'))),
            (name("refs/heads/a/x"), RefValue::Oid(oid('a'))),
            (name("refs/heads/a-b"), RefValue::Oid(oid('c'))),
            (
                name("refs/remotes/origin/HEAD"),
                RefValue::Symbolic(name("refs/remotes/origin/b")),
            ),
        ]);
        let stored = encode_refs(&refs).unwrap();
        let names: Vec<_> = stored
            .packed
            .lines()
            .skip(1)
            .map(|line| &line[41..])
            .collect();
        assert_eq!(names, ["refs/heads/a-b", "refs/heads/a/x", "refs/heads/b"]);
        assert_eq!(stored.beside.len(), 2);
        let beside = stored
            .beside
            .iter()
            .map(|(name, file)| (name.as_str(), file.as_bytes()));
        let read = read_refs(Some(stored.packed.as_bytes()), beside).unwrap();
        assert_eq!(
            read,
            RefFiles {
                refs,
                ..RefFiles::default()
            }
        );
        let detached = RefMap::from([(name("HEAD"), RefValue::Oid(oid('a')))]);
        assert_eq!(encode_refs(&detached).unwrap().beside.len(), 1);
    }

    #[test]
    fn a_ref_list_beyond_its_limit_is_refused() {
        for (extra, accepted) in [(0, true), (1, false)] {
            let mut packed = vec![b'\n'; SHARED_REFS_BYTES_MAX + extra];
            packed[0] = b'#';
            assert_eq!(read_refs(Some(&packed), []).is_ok(), accepted, "{extra}");
        }
    }

    #[test]
    fn a_ref_set_that_no_host_could_read_is_not_written() {
        // Each line has the object, a space, the name and its end.
        let line = GIT_OID_HEX_LEN + 1 + REF_NAME_BYTES_MAX + 1;
        let start = encode_refs(&RefMap::new()).unwrap().packed.len();
        let count = (SHARED_REFS_BYTES_MAX - start) / line;
        let rest = (SHARED_REFS_BYTES_MAX - start) % line;
        let long = |at: usize, len: usize| {
            let start = format!("refs/heads/{at:08}");
            let mut name = start.clone() + &"/y".repeat((len - start.len()) / 2);
            name.extend((name.len()..len).map(|_| 'y'));
            (RefName::new(name).unwrap(), RefValue::Oid(oid('a')))
        };
        let refs: RefMap = (1..count).map(|at| long(at, REF_NAME_BYTES_MAX)).collect();
        // Two lines share what is left.
        let left = line + rest - 2 * (line - REF_NAME_BYTES_MAX);
        for (extra, accepted) in [(0, true), (1, false)] {
            let mut refs = refs.clone();
            refs.extend([long(0, left / 2), long(count, left - left / 2 + extra)]);
            let stored = encode_refs(&refs).map(|stored| stored.packed.len());
            assert_eq!(stored.ok(), accepted.then_some(SHARED_REFS_BYTES_MAX));
        }
    }

    #[test]
    fn a_damaged_line_is_named() {
        let packed = format!("# pack-refs\n{} refs/heads/a\nnothing\n", oid('a'));
        let error = read_refs(Some(packed.as_bytes()), []).unwrap_err();
        assert!(error.to_string().contains("line 3 "), "{error}");
        let error = read_refs(Some(b"\nx refs/heads/a\n"), []).unwrap_err();
        assert!(error.to_string().contains("line 2 "), "{error}");
    }

    #[test]
    fn names_that_git_cannot_hold_together_clash() {
        let map = RefMap::from([
            (name("refs/heads/feat/x"), RefValue::Oid(oid('a'))),
            (name("refs/heads/fix"), RefValue::Oid(oid('a'))),
        ]);
        for (other, expected) in [
            ("refs/heads/feat", true),
            ("refs/heads/fix/y", true),
            ("refs/heads/fix/y/z", true),
            ("refs/heads/feat/x", false),
            ("refs/heads/feat/y", false),
            ("refs/heads/feat-x", false),
            ("refs/heads/fi", false),
        ] {
            assert_eq!(clashes(&map, other), expected, "{other}");
        }
    }

    #[test]
    fn worktree_files_name_the_branches_that_must_not_move() {
        let mut held = HeldRefs::default();
        held.read("HEAD", b"ref: refs/heads/main\n");
        held.read("rebase-merge/head-name", b"refs/heads/topic\n");
        held.read("rebase-apply/head-name", b"detached HEAD\n");
        let (a, b) = (oid('a'), oid('b'));
        let update = format!("refs/heads/one\n{a}\n{b}\nrefs/heads/two\n{a}\n{b}\n");
        held.read("rebase-merge/update-refs", update.as_bytes());
        held.read("BISECT_START", b"hunt\n");
        held.read("index", b"ref: refs/heads/other\n");
        let names: Vec<_> = held.0.iter().filter_map(RefName::branch).collect();
        assert_eq!(names, ["hunt", "main", "one", "topic", "two"]);
        let mut detached = HeldRefs::default();
        detached.read("HEAD", oid('a').to_string().as_bytes());
        detached.read("HEAD", b"\xff");
        assert!(detached.0.is_empty());
    }
}
