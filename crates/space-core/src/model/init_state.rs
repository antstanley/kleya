//! What `kleya space init` finds in the prefix that it is given.

use crate::crypto::s3_keys::SPACE_LAYOUT_NAMES;
use serde::{de::Error as _, Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;

/// One of [`SPACE_LAYOUT_NAMES`].
///
/// A message can show it, because it never has text that somebody else has put into the bucket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LayoutName(&'static str);

impl LayoutName {
    /// Every name, in the order in which a prefix is looked at.
    pub fn all() -> impl Iterator<Item = Self> {
        SPACE_LAYOUT_NAMES.into_iter().map(Self)
    }

    /// The name as it stands below the prefix.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        self.0
    }

    /// Whether the object `key` has this name, or is under it.
    #[must_use]
    pub fn covers(self, key: &str) -> bool {
        if self.0.ends_with('/') {
            key.starts_with(self.0)
        } else {
            key == self.0
        }
    }
}

impl fmt::Display for LayoutName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl Serialize for LayoutName {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.0)
    }
}

impl<'de> Deserialize<'de> for LayoutName {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        let found = Self::all().find(|name| name.0 == raw);
        found.ok_or_else(|| D::Error::custom("this is not a name of the layout of a Space"))
    }
}

/// State of a prefix for the Space that is to be made there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum InitState {
    /// Nothing there has a name of the layout.
    Empty,
    /// It has a manifest that the same root key signed.
    Complete,
    /// It has no manifest, but records that open with the same keys.
    Unfinished,
    /// It has no manifest, and the same root key has changed the keys since the first ones.
    KeysChanged,
    /// It holds a Space, or parts of one, of which nothing says that it is the same.
    Occupied,
}

impl InitState {
    /// Whether an answer can have this state together with `found`: a name, unless it is empty.
    #[must_use]
    pub fn fits(self, found: Option<LayoutName>) -> bool {
        (self == Self::Empty) == found.is_none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_names_of_the_layout_can_be_sent() {
        for name in LayoutName::all() {
            let json = serde_json::to_string(&name).unwrap();
            assert_eq!(json, format!("\"{name}\""));
            assert_eq!(serde_json::from_str::<LayoutName>(&json).unwrap(), name);
        }
        for other in ["", "leases", "leases/x", "README", "manifest.sealed\\n"] {
            let json = format!("\"{other}\"");
            assert!(serde_json::from_str::<LayoutName>(&json).is_err(), "{json}");
        }
    }

    #[test]
    fn a_file_is_covered_by_its_whole_name_and_a_directory_by_its_beginning() {
        let covered = |key: &str| LayoutName::all().any(|name| name.covers(key));
        for key in ["manifest.sealed", "access.signed", "leases/", "leases/x"] {
            assert!(covered(key), "{key}");
        }
        for key in [
            "manifest.sealed.bak",
            "manifest.sealed/x",
            "leases",
            "x/leases/y",
            "",
        ] {
            assert!(!covered(key), "{key}");
        }
    }

    #[test]
    fn a_name_is_given_unless_the_prefix_is_empty() {
        let name = LayoutName::all().next();
        assert!(InitState::Empty.fits(None) && !InitState::Empty.fits(name));
        for (state, spelled) in [
            (InitState::Complete, "complete"),
            (InitState::Unfinished, "unfinished"),
            (InitState::KeysChanged, "keys-changed"),
            (InitState::Occupied, "occupied"),
        ] {
            assert!(state.fits(name) && !state.fits(None), "{state:?}");
            assert_eq!(serde_json::to_value(state).unwrap(), spelled);
        }
    }
}
