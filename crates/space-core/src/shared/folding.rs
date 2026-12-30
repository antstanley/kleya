//! Names that Git tells apart and a file system does not.
//!
//! Git keeps a ref as a file with its name. On a disk that ignores case, `Foo` and `foo` are one
//! file, and `foo/x` is in the directory `Foo`: Git then refuses the second ref, or reads one in
//! place of the other. A disk can also take the ways in which Unicode writes one letter for equal.

use super::{
    refs::{CONTRIBUTED_REFS, COPIES_OF_OTHERS, EARLIER_CONTRIBUTED_REFS, SHOWN_REMOTE},
    RefName,
};
use icu_normalizer::DecomposingNormalizerBorrowed;
use std::collections::BTreeMap;

/// What a file system ignores when it looks for a name.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Folding {
    /// `Foo` and `foo` are one file.
    pub ignores_case: bool,
    /// `é` in one character and in two, a letter and its accent, are one file.
    pub ignores_form: bool,
}

/// Characters that show nothing, first and last of each range. A disk that ignores the form of
/// names can ignore these too.
const IGNORABLE: [(char, char); 17] = [
    ('\u{ad}', '\u{ad}'),
    ('\u{34f}', '\u{34f}'),
    ('\u{61c}', '\u{61c}'),
    ('\u{115f}', '\u{1160}'),
    ('\u{17b4}', '\u{17b5}'),
    ('\u{180b}', '\u{180f}'),
    ('\u{200b}', '\u{200f}'),
    ('\u{202a}', '\u{202e}'),
    ('\u{2060}', '\u{206f}'),
    ('\u{3164}', '\u{3164}'),
    ('\u{fe00}', '\u{fe0f}'),
    ('\u{feff}', '\u{feff}'),
    ('\u{ffa0}', '\u{ffa0}'),
    ('\u{fff0}', '\u{fff8}'),
    ('\u{1bca0}', '\u{1bca3}'),
    ('\u{1d173}', '\u{1d17a}'),
    ('\u{e0000}', '\u{e0fff}'),
];

fn is_ignorable(letter: char) -> bool {
    let mut ranges = IGNORABLE.iter();
    ranges.any(|(first, last)| (*first..=*last).contains(&letter))
}

fn without_case(text: &str) -> String {
    let mut text = text.to_owned();
    // Twice, because the capital `ẞ` first becomes `ß`, and only that becomes `ss`.
    for _ in 0..2 {
        // Upper case first: `ß` and `ss` are one name for some disks, and so are `ſ` and `s`.
        let upper = text.chars().flat_map(char::to_uppercase);
        text = upper.flat_map(char::to_lowercase).collect();
    }
    text
}

fn without_form(text: &str) -> String {
    let seen: String = text.chars().filter(|it| !is_ignorable(*it)).collect();
    // The form that takes the most names for equal, also `ﬁ` and `fi`. Some disks use it.
    DecomposingNormalizerBorrowed::new_nfkd()
        .normalize(&seen)
        .into_owned()
}

impl Folding {
    /// Whether every name is a file of its own, as on most disks of Linux and in the mount.
    #[must_use]
    pub const fn is_exact(self) -> bool {
        !self.ignores_case && !self.ignores_form
    }

    /// What two names have in common that can be one file. File systems have rules of their own
    /// for rare letters. Where they differ, this takes more names for equal and not fewer.
    fn key(self, name: &str) -> String {
        let mut key = name.to_owned();
        if self.ignores_form {
            key = without_form(&key);
        }
        if self.ignores_case {
            key = without_case(&key);
        }
        if self.ignores_form {
            key = without_form(&key);
        }
        key
    }
}

/// Directories that have their spelling whatever the refs of a host are called.
const DIRS: [&str; 7] = [
    "refs/heads",
    "refs/tags",
    "refs/remotes",
    CONTRIBUTED_REFS,
    EARLIER_CONTRIBUTED_REFS,
    SHOWN_REMOTE,
    COPIES_OF_OTHERS,
];

/// How the files and directories of refs are spelled on a disk.
#[derive(Debug, Clone, Default)]
pub struct Spellings {
    folding: Folding,
    /// The spelling by what it has in common with others. `None` if refs of the host itself have
    /// several, which only a list of refs can hold.
    by_key: BTreeMap<String, Option<String>>,
}

/// The name, and before it the directories that it is in.
fn with_dirs(name: &str) -> impl Iterator<Item = &str> {
    let dirs = name.match_indices('/').map(|(at, _)| &name[..at]);
    dirs.chain([name])
}

impl Spellings {
    /// Those of `refs` on a disk with this `folding`.
    pub fn new<'a>(folding: Folding, refs: impl IntoIterator<Item = &'a RefName>) -> Self {
        let mut spellings = Self {
            folding,
            by_key: BTreeMap::new(),
        };
        if folding.is_exact() {
            return spellings;
        }
        for path in DIRS.into_iter().flat_map(with_dirs) {
            let key = folding.key(path);
            spellings.by_key.insert(key, Some(path.to_owned()));
        }
        let fixed = spellings.by_key.clone();
        for path in refs.into_iter().flat_map(|name| with_dirs(name.as_str())) {
            let key = folding.key(path);
            if fixed.contains_key(&key) {
                continue;
            }
            let there = spellings.by_key.entry(key);
            let there = there.or_insert_with(|| Some(path.to_owned()));
            if there.as_deref() != Some(path) {
                *there = None;
            }
        }
        spellings
    }

    /// Whether the disk can have `path`, a ref or a directory of refs, under this name: nothing is
    /// there with another spelling of it, or of a directory above it.
    #[must_use]
    pub fn has_room(&self, path: &str) -> bool {
        self.folding.is_exact()
            || with_dirs(path).all(|path| {
                let there = self.by_key.get(&self.folding.key(path));
                there.is_none_or(|there| there.as_deref() == Some(path))
            })
    }

    /// Note that `path` is there from now on. Returns `false`, and notes nothing, if the disk has
    /// no room for it.
    pub fn add(&mut self, path: &str) -> bool {
        if !self.has_room(path) {
            return false;
        }
        if !self.folding.is_exact() {
            for path in with_dirs(path) {
                let key = self.folding.key(path);
                self.by_key.insert(key, Some(path.to_owned()));
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: Folding = Folding {
        ignores_case: true,
        ignores_form: true,
    };
    const CASE: Folding = Folding {
        ignores_case: true,
        ignores_form: false,
    };
    const FORM: Folding = Folding {
        ignores_case: false,
        ignores_form: true,
    };

    fn name(text: &str) -> RefName {
        RefName::new(text).unwrap()
    }

    #[test]
    fn names_are_one_file_if_the_disk_ignores_what_differs() {
        // Each pair, and whether it is one file without case, without form, and without both.
        for (one, other, is_one) in [
            ("a", "a", [true; 3]),
            ("a", "b", [false; 3]),
            ("Foo", "fOO", [true, false, true]),
            ("\u{e9}", "e\u{301}", [false, true, true]),
            ("\u{c9}", "e\u{301}", [false, false, true]),
            ("\u{c9}", "\u{e9}", [true, false, true]),
            ("stra\u{df}e", "STRASSE", [true, false, true]),
            // The sign of the Kelvin is a letter K, also in its decomposed form.
            ("\u{212a}", "k", [true, false, true]),
            ("\u{212a}", "K", [true, true, true]),
            // Capital sigma has two small letters.
            ("\u{3c2}", "\u{3c3}", [true, false, true]),
            ("a\u{200d}b", "ab", [false, true, true]),
            ("\u{345}", "\u{3b9}", [true, false, true]),
            ("\u{1e9e}", "\u{df}", [true, false, true]),
            ("\u{1e9e}", "SS", [true, false, true]),
            ("\u{fb01}", "fi", [true, true, true]),
            ("\u{ff21}", "a", [false, false, true]),
        ] {
            for (folding, is_one) in [CASE, FORM, ALL].into_iter().zip(is_one) {
                let keys = [one, other].map(|name| folding.key(name));
                assert_eq!(keys[0] == keys[1], is_one, "{one} {other} {folding:?}");
            }
        }
        let exact = Folding::default();
        assert!(exact.is_exact() && ![CASE, FORM, ALL].iter().any(|it| it.is_exact()));
        assert_eq!(exact.key("\u{c9}"), "\u{c9}");
    }

    /// Otherwise two names could be one file and have different keys.
    #[test]
    fn every_letter_has_the_key_of_its_other_cases_and_forms() {
        let decomposed = DecomposingNormalizerBorrowed::new_nfd();
        for letter in (0..=u32::from(char::MAX)).filter_map(char::from_u32) {
            let name = letter.to_string();
            let cased = [name.to_uppercase(), name.to_lowercase()];
            let nfd = decomposed.normalize(&name);
            if nfd == name && cased.iter().all(|other| *other == name) {
                continue;
            }
            for folding in [CASE, ALL] {
                let key = folding.key(&name);
                for other in cased.iter().chain([&key]) {
                    assert_eq!(folding.key(other), key, "{letter:?} {other:?} {folding:?}");
                }
            }
            for folding in [FORM, ALL] {
                let key = folding.key(&name);
                assert_eq!(folding.key(&nfd), key, "{letter:?} {folding:?}");
                assert_eq!(folding.key(&key), key, "{letter:?} {folding:?}");
            }
        }
    }

    #[test]
    fn a_ref_has_room_if_nothing_is_there_with_another_spelling() {
        let refs = ["refs/heads/Foo", "refs/heads/dir/a", "refs/tags/v1"].map(name);
        let spellings = Spellings::new(ALL, &refs);
        for (path, has_room) in [
            ("refs/heads/Foo", true),
            ("refs/heads/foo", false),
            ("refs/heads/foo/bar", false),
            ("refs/heads/food", true),
            ("refs/heads/dir/b", true),
            ("refs/heads/dir/A", false),
            ("refs/heads/Dir/b", false),
            ("refs/heads/Dir", false),
            ("refs/tags/V1", false),
            ("refs/tags/foo", true),
            // Directories of the daemon and of Git, also without a ref in them.
            ("refs/Space/main", false),
            ("refs/space/main", true),
            ("refs/remotes/Space/main", false),
            ("refs/remotes/space/main", true),
            ("refs/Tags/x", false),
        ] {
            assert_eq!(spellings.has_room(path), has_room, "{path}");
            assert!(Spellings::new(Folding::default(), &refs).has_room(path));
        }
    }

    #[test]
    fn a_ref_that_is_added_takes_its_room() {
        let mut spellings = Spellings::new(ALL, []);
        assert!(spellings.add("refs/heads/a/b"));
        assert!(spellings.add("refs/heads/a/b"));
        assert!(!spellings.add("refs/heads/A/c"));
        assert!(!spellings.has_room("refs/heads/a/B"));
        // Nothing was noted of the one that has none.
        assert!(spellings.has_room("refs/heads/a/c"));
        let mut exact = Spellings::new(Folding::default(), []);
        assert!(exact.add("refs/heads/a") && exact.add("refs/heads/A"));
    }

    /// Git writes a new value to a file, which would then stand for both.
    #[test]
    fn two_refs_of_the_host_that_need_one_file_can_neither_change() {
        let refs = ["refs/tags/V1", "refs/tags/v1", "refs/Tags/x"].map(name);
        let spellings = Spellings::new(CASE, &refs);
        for path in ["refs/tags/V1", "refs/tags/v1"] {
            assert!(!spellings.has_room(path), "{path}");
        }
        // One with a strange name does not take the place of the others.
        assert!(spellings.has_room("refs/tags/v2"));
        assert!(!spellings.has_room("refs/Tags/x"));
    }
}
