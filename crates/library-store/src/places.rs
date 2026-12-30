//! Where the files of the harnesses really are.
//!
//! An adapter names each file as it is without links and variables, such as `.codex/config.toml`.
//! On the machine of the operator, a link or a variable can lead elsewhere. The record has the real
//! path of each file: below the home directory without that directory, and otherwise absolute. Two
//! ways to one file are then one item, and a harness that moved has other items than before.

use node_core::library::{
    harness::{config_files, directory_of, Scope},
    limits::LIBRARY_REPORT_ITEM_BYTES_MAX,
    HarnessId,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Real paths by the place that an adapter names: a directory for skills, or a configuration file.
/// A place that is not here is where the adapter says, as every place of a Node is.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Places(BTreeMap<String, String>);

/// Every place that `harnesses` read.
pub fn places_of(harnesses: &[HarnessId]) -> BTreeSet<&'static str> {
    let of_one = |harness: &HarnessId| {
        let (files, second) = config_files(*harness);
        let files = files.iter().copied().chain(second);
        files.chain([harness.skills_directory(Scope::User)])
    };
    harnesses.iter().flat_map(of_one).collect()
}

/// What is left of `path` below `directory`, with its first slash, or nothing for itself.
fn below<'a>(path: &'a str, directory: &str) -> Option<&'a str> {
    path.strip_prefix(directory)
        .filter(|rest| rest.is_empty() || rest.starts_with('/'))
}

impl Places {
    pub fn new(places: BTreeMap<String, String>) -> Self {
        debug_assert!(places.values().all(|real| !real.is_empty()));
        Self(places)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0
            .iter()
            .map(|(place, real)| (place.as_str(), real.as_str()))
    }

    /// The real path of what an adapter calls `path`.
    pub fn real(&self, path: &str) -> String {
        let mut known = self.0.iter();
        let found = known.find_map(|(place, real)| Some((real, below(path, place)?)));
        found.map_or_else(|| path.to_owned(), |(real, rest)| format!("{real}{rest}"))
    }

    /// The place that `real` is at or below, and what an adapter calls it.
    pub fn named(&self, real: &str) -> String {
        let mut known = self.0.iter();
        let found = known.find_map(|(place, to)| Some((place, below(real, to)?)));
        found.map_or_else(|| real.to_owned(), |(place, rest)| format!("{place}{rest}"))
    }

    /// Every name that the configuration file at `real` can have, as the adapter calls them.
    pub fn names(&self, real: &str) -> Option<&'static [&'static str]> {
        let mut all = HarnessId::ALL
            .iter()
            .map(|harness| config_files(*harness).0);
        all.find(|files| files.iter().any(|file| self.real(file) == real))
    }

    /// The real paths of these names, each once.
    pub fn real_names(&self, names: &[&str]) -> Vec<String> {
        let mut found: Vec<String> = Vec::with_capacity(names.len());
        for name in names {
            let real = self.real(name);
            if !found.contains(&real) {
                found.push(real);
            }
        }
        found
    }

    /// The directory of a skill or plugin that the file at `real` belongs to.
    pub fn directory_of<'a>(&self, real: &'a str) -> &'a str {
        let skills = self
            .0
            .iter()
            .filter(|(place, _)| place.ends_with("/skills"));
        let mut ends = skills.filter_map(|(_, directory)| {
            let rest = below(real, directory)?.strip_prefix('/')?;
            let name = rest.find('/').unwrap_or(rest.len());
            Some(real.len() - rest.len() + name)
        });
        ends.next()
            .map_or_else(|| directory_of(real), |end| &real[..end])
    }

    /// What a report calls `real`, followed by `rest`: its path if that fits and can be printed,
    /// and otherwise what an adapter calls it.
    pub fn shown(&self, real: &str, rest: &str) -> String {
        let is_shown = |item: &str| {
            item.len() <= LIBRARY_REPORT_ITEM_BYTES_MAX
                && item.bytes().all(|byte| matches!(byte, b' '..=b'~'))
        };
        let item = format!("{real}{rest}");
        if is_shown(&item) {
            return item;
        }
        format!("{}{rest}", self.named(real))
    }

    /// Rename what is at or below `from`, because its directory was moved there.
    pub fn follow(&mut self, from: &str, to: &str) {
        for real in self.0.values_mut() {
            if let Some(rest) = below(real, from) {
                *real = format!("{to}{rest}");
            }
        }
    }
}

/// `path` after what was at `from` has moved to `to`.
pub fn moved(path: &str, from: &str, to: &str) -> Option<String> {
    below(path, from).map(|rest| format!("{to}{rest}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn places(known: &[(&str, &str)]) -> Places {
        let known = known.iter();
        Places::new(known.map(|(a, b)| ((*a).into(), (*b).into())).collect())
    }

    #[test]
    fn a_path_leads_to_its_real_place_and_back() {
        let places = places(&[
            (".agents/skills", "/dot files/skills"),
            (".claude/skills", "/dot files/skills"),
            (".codex/config.toml", "dot/codex.toml"),
        ]);
        for (path, real) in [
            (".agents/skills/a/SKILL.md", "/dot files/skills/a/SKILL.md"),
            (".claude/skills/a/SKILL.md", "/dot files/skills/a/SKILL.md"),
            (".codex/config.toml", "dot/codex.toml"),
            (".codex/config.toml.bak", ".codex/config.toml.bak"),
            (".grok/config.toml", ".grok/config.toml"),
        ] {
            assert_eq!(places.real(path), real);
        }
        assert_eq!(
            places.directory_of("/dot files/skills/a/b/c"),
            "/dot files/skills/a"
        );
        assert_eq!(
            places.directory_of("/dot files/skills/a"),
            "/dot files/skills/a"
        );
        assert_eq!(places.directory_of(".kiro/skills/a/b/c"), ".kiro/skills/a");
        assert_eq!(
            places.names("dot/codex.toml"),
            Some(&[".codex/config.toml"][..])
        );
        assert_eq!(places.names(".codex/config.toml"), None);
        assert_eq!(places.named("dot/codex.toml"), ".codex/config.toml");
        assert_eq!(moved("a/b/c", "a/b", "/x"), Some("/x/c".into()));
        assert_eq!(moved("a/bc", "a/b", "/x"), None);
    }

    #[test]
    fn a_report_shows_the_real_path_if_it_can() {
        let long = |length: usize| format!("/{}", "x".repeat(length - 1));
        for (real, is_shown) in [
            (long(LIBRARY_REPORT_ITEM_BYTES_MAX - 2), true),
            (long(LIBRARY_REPORT_ITEM_BYTES_MAX - 1), true),
            (long(LIBRARY_REPORT_ITEM_BYTES_MAX), false),
            ("/\u{e4}".into(), false),
        ] {
            let places = places(&[(".codex/config.toml", &real)]);
            let expected = if is_shown {
                &real
            } else {
                ".codex/config.toml"
            };
            assert_eq!(places.shown(&real, "#"), format!("{expected}#"));
        }
    }
}
