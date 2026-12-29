//! The few keys of the Git config that hosts share: remotes, and what branches track.

use super::{since, Agreed, Bases, Since};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};

/// URL schemes that Git handles itself. For any other it runs the program `git-remote-<scheme>`.
const URL_SCHEMES: [&str; 8] = [
    "https", "http", "ssh", "git", "file", "git+ssh", "ssh+git", "ftps",
];

/// A shared key, such as `remote.origin.url`, as `git config --list` prints it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ConfigKey(String);

impl ConfigKey {
    /// Accept `remote.<name>.url`, `pushurl` and `fetch`, and `branch.<name>.remote` and `merge`.
    #[must_use]
    pub fn new(key: &str) -> Option<Self> {
        let (section, rest) = key.split_once('.')?;
        let (name, variable) = rest.rsplit_once('.')?;
        let (section, variable) = (section.to_ascii_lowercase(), variable.to_ascii_lowercase());
        let is_shared = match section.as_str() {
            "remote" => matches!(variable.as_str(), "url" | "pushurl" | "fetch"),
            "branch" => matches!(variable.as_str(), "remote" | "merge"),
            _ => false,
        };
        let is_plain = !name.is_empty() && !name.chars().any(char::is_control);
        (is_shared && is_plain).then(|| Self(format!("{section}.{name}.{variable}")))
    }

    /// The key as Git prints it.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether every host may have `value`: it holds no credentials and runs no program.
    fn allows(&self, value: &str) -> bool {
        let is_place = self.0.ends_with("url") || self.0.ends_with(".remote");
        let is_plain = !value.chars().any(char::is_control) && !value.starts_with('-');
        is_plain && (!is_place || is_plain_url(value))
    }
}

impl TryFrom<String> for ConfigKey {
    type Error = String;

    fn try_from(key: String) -> Result<Self, String> {
        Self::new(&key).ok_or_else(|| format!("'{key}' is not a shared config key"))
    }
}

impl From<ConfigKey> for String {
    fn from(key: ConfigKey) -> Self {
        key.0
    }
}

impl fmt::Display for ConfigKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Whether a place from which Git fetches is free of credentials and handled by Git itself.
fn is_plain_url(url: &str) -> bool {
    let start = url.split(['/', '?', '#']).next().unwrap_or_default();
    let Some((scheme, rest)) = url.split_once("://") else {
        // `<helper>::<address>`, or a password in what looks like `user@host:path`.
        let has_login = start
            .split_once(':')
            .is_some_and(|(_, rest)| rest.contains('@'));
        return !start.contains("::") && !has_login;
    };
    let scheme = scheme.to_ascii_lowercase();
    if !URL_SCHEMES.contains(&scheme.as_str()) {
        return false;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let user = authority.rsplit_once('@').map(|(user, _)| user);
    if scheme.starts_with("http") || scheme == "ftps" {
        // A name alone can be a token there, and so can a parameter.
        return user.is_none() && !rest.contains('?');
    }
    !user.is_some_and(|user| user.contains(':'))
}

/// The shared part of a Git config.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SharedConfig {
    /// All values of each shared key, in order.
    pub values: BTreeMap<ConfigKey, Vec<String>>,
    /// Keys of that kind with a value that stays on this host. A merge leaves them alone on both
    /// sides; such a key must not look deleted.
    pub host_local: BTreeSet<ConfigKey>,
}

/// Pick the shared part of a config, given as the keys and values that `git config --list` prints.
/// Use it for the stored config as well, so that nothing else can come from there.
pub fn shareable_config<'a>(entries: impl IntoIterator<Item = (&'a str, &'a str)>) -> SharedConfig {
    let mut config = SharedConfig::default();
    for (key, value) in entries {
        let Some(key) = ConfigKey::new(key) else {
            continue;
        };
        if !key.allows(value) {
            config.host_local.insert(key.clone());
        }
        config.values.entry(key).or_default().push(value.to_owned());
    }
    config
        .values
        .retain(|key, _| !config.host_local.contains(key));
    assert!(config.values.values().all(|values| !values.is_empty()));
    config
}

/// Write shared keys as a Git config. Equal keys give equal bytes.
#[must_use]
pub fn encode_config(values: &BTreeMap<ConfigKey, Vec<String>>) -> String {
    let mut content = String::new();
    for (key, values) in values {
        // Every shared key has three parts, of which only the middle one can contain dots.
        let (section, rest) = key.as_str().split_once('.').unwrap_or_default();
        let (name, variable) = rest.rsplit_once('.').unwrap_or_default();
        assert!(!section.is_empty() && !name.is_empty() && !variable.is_empty());
        let name = name.replace('\\', "\\\\").replace('"', "\\\"");
        content.extend(["[", section, " \"", &name, "\"]\n"]);
        for value in values {
            content.extend(["\t", variable, " = \"", &escaped(value), "\"\n"]);
        }
    }
    content
}

fn escaped(value: &str) -> String {
    let mut text = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '\\' => text.push_str("\\\\"),
            '"' => text.push_str("\\\""),
            '\n' => text.push_str("\\n"),
            '\t' => text.push_str("\\t"),
            _ => text.push(c),
        }
    }
    text
}

/// Result of [`merge_config`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigMerge {
    /// What the store should hold.
    pub stored: BTreeMap<ConfigKey, Vec<String>>,
    /// Keys to set on this host, or to remove. Every one of these values is in the store already.
    pub changes: BTreeMap<ConfigKey, Option<Vec<String>>>,
    /// What to pass to [`Bases::sending`] and [`Bases::record`].
    pub agreed: Agreed<ConfigKey, Vec<String>>,
    publishes: bool,
}

impl ConfigMerge {
    /// Whether [`ConfigMerge::stored`] differs from what the store holds.
    #[must_use]
    pub const fn publishes(&self) -> bool {
        self.publishes
    }
}

/// Merge the shared part of a config key by key. The stored value wins where both sides differ.
#[must_use]
pub fn merge_config(
    bases: &Bases<ConfigKey, Vec<String>>,
    local: &SharedConfig,
    stored: &SharedConfig,
) -> ConfigMerge {
    let mut result = stored.values.clone();
    let mut changes = BTreeMap::new();
    let mut agreed = Agreed::new();
    let names: BTreeSet<&ConfigKey> = bases
        .names()
        .chain(local.values.keys())
        .chain(stored.values.keys())
        .collect();
    for key in names {
        if local.host_local.contains(key) || stored.host_local.contains(key) {
            continue;
        }
        let (here, there) = (local.values.get(key), stored.values.get(key));
        match since(bases.get(key, there), here, there) {
            Since::Same => {
                agreed.insert(key.clone(), (there.cloned(), true));
            }
            Since::There | Since::Both => {
                changes.insert(key.clone(), there.cloned());
            }
            Since::Here => {
                agreed.insert(key.clone(), (here.cloned(), false));
                match here {
                    Some(values) => result.insert(key.clone(), values.clone()),
                    None => result.remove(key),
                };
            }
        }
    }
    let publishes = result != stored.values;
    assert_eq!(publishes, agreed.values().any(|(_, is_stored)| !is_stored));
    ConfigMerge {
        stored: result,
        changes,
        agreed,
        publishes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(text: &str) -> ConfigKey {
        ConfigKey::new(text).unwrap()
    }

    #[test]
    fn only_remotes_and_tracking_are_shared() {
        for shared in [
            "remote.origin.url",
            "remote.a.b.fetch",
            "remote.origin.pushUrl",
            "branch.feat/x.merge",
            "BRANCH.Main.remote",
        ] {
            assert!(ConfigKey::new(shared).is_some(), "{shared}");
        }
        assert_eq!(
            key("REMOTE.Origin.PushURL").as_str(),
            "remote.Origin.pushurl"
        );
        let stored = key("remote.Origin.url");
        assert_eq!(stored.to_string(), "remote.Origin.url");
        assert_eq!(String::from(stored), "remote.Origin.url");
        for other in [
            "remote.origin.uploadpack",
            "remote.origin.receivepack",
            "remote.origin.vcs",
            "remote.origin.proxy",
            "remote.pushdefault",
            "remote..url",
            "core.fsmonitor",
            "core.hookspath",
            "branch.main.description",
            "branch.main.rebase",
            "url",
            "alias.x.url",
            "include.path",
            "filter.x.clean",
            "credential.helper",
        ] {
            assert!(ConfigKey::new(other).is_none(), "{other}");
        }
        assert!(serde_json::from_str::<ConfigKey>("\"core.hookspath\"").is_err());
    }

    #[test]
    fn values_with_credentials_or_programs_stay_here() {
        for shared in [
            "https://github.com/a/b.git",
            "git@github.com:a/b.git",
            "../other",
            "ssh://git@github.com/a/b",
            "ssh://git@[::1]:22/a",
            "/srv/git/a@b:c.git",
            "origin",
            ".",
            "file:///srv/a",
            "HTTPS://example.com/a@b",
        ] {
            let config = shareable_config([("remote.origin.url", shared)]);
            assert_eq!(config.values.len(), 1, "{shared}");
        }
        for stays in [
            "https://user:secret@example.com/a",
            "https://token@example.com/a",
            "HTTPS://token@example.com/a",
            "https://example.com/a?access_token=1",
            "ssh://git:secret@example.com/a",
            "user:secret@example.com:a",
            "ext::sh -c id",
            "foo::bar",
            "foo://bar",
            "-uid",
            "https://example.com/a\nb",
        ] {
            for name in [
                "remote.origin.url",
                "remote.origin.pushurl",
                "branch.main.remote",
            ] {
                let config = shareable_config([(name, stays)]);
                assert!(config.values.is_empty(), "{name}={stays}");
                assert_eq!(config.host_local, [key(name)].into(), "{name}={stays}");
            }
        }
        // One such value keeps all values of its key here.
        let urls = [
            ("remote.o.url", "https://a/b"),
            ("remote.o.url", "https://t@a/b"),
        ];
        assert!(shareable_config(urls).values.is_empty());
    }

    #[test]
    fn the_stored_value_wins_a_conflict_and_other_changes_stand() {
        let mut bases = Bases::default();
        let one = |text: &str| vec![text.to_owned()];
        for name in ["a", "b", "c", "d"] {
            bases.applied(&key(&format!("remote.{name}.url")), Some(&one("base")));
        }
        let local = shareable_config([
            ("remote.a.url", "here"),
            ("remote.b.url", "base"),
            ("remote.c.url", "here"),
            ("remote.new.fetch", "x"),
            ("remote.new.fetch", "y"),
        ]);
        let stored = shareable_config([
            ("remote.a.url", "base"),
            ("remote.b.url", "there"),
            ("remote.c.url", "there"),
            ("remote.d.url", "base"),
        ]);
        let merged = merge_config(&bases, &local, &stored);
        assert!(merged.publishes());
        let expected = shareable_config([
            ("remote.a.url", "here"),
            ("remote.b.url", "there"),
            ("remote.c.url", "there"),
            ("remote.new.fetch", "x"),
            ("remote.new.fetch", "y"),
        ]);
        assert_eq!(merged.stored, expected.values, "`d` was removed here");
        let changes = [
            (key("remote.b.url"), Some(one("there"))),
            (key("remote.c.url"), Some(one("there"))),
        ];
        assert_eq!(merged.changes, changes.into());

        bases.record(&merged.agreed, true);
        for (name, value) in &merged.changes {
            bases.applied(name, value.as_ref());
        }
        let settled = merge_config(&bases, &expected, &expected);
        assert!(!settled.publishes() && settled.changes.is_empty());
    }

    #[test]
    fn a_value_that_stays_here_does_not_look_deleted() {
        let mut bases = Bases::default();
        bases.applied(&key("remote.o.url"), Some(&vec!["https://a/b".to_owned()]));
        let stored = shareable_config([("remote.o.url", "https://a/b")]);
        let local = shareable_config([("remote.o.url", "https://token@a/b")]);
        let merged = merge_config(&bases, &local, &stored);
        assert!(!merged.publishes() && merged.changes.is_empty() && merged.agreed.is_empty());
        let foreign = merge_config(&bases, &stored, &local);
        assert!(!foreign.publishes() && foreign.changes.is_empty());
    }
}
