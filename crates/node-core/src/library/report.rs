//! What a Node says about its Library.

use super::{
    limits::{
        LIBRARY_CREDENTIAL_VALUES_MAX, LIBRARY_LOOSE_FILES_MAX, LIBRARY_REPORT_ITEMS_MAX,
        LIBRARY_REPORT_ITEM_BYTES_MAX, LIBRARY_SERVERS_MAX,
    },
    names::{LibraryServerName, LibraryVariable},
};
use crate::config_invalid;
use kleya_core::{Blake3Digest, LibraryName, Result};
use serde::{Deserialize, Serialize};

/// What a request to a Node did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LibraryOutcome {
    /// The request asked only for the status.
    Status,
    /// A dry run: the items are what would change.
    Planned,
    /// Nothing had to change.
    Unchanged,
    /// The items were changed.
    Changed,
    /// Nothing was changed because of the items.
    Refused,
}

/// What happens to an item, or what is wrong with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LibraryItemState {
    /// It is new.
    Create,
    /// It is replaced.
    Update,
    /// It is removed.
    Remove,
    /// It was changed on the Node.
    Modified,
    /// It was removed on the Node.
    Missing,
    /// It exists, and Kleya did not write it.
    Conflict,
}

/// Why an item is in conflict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LibraryCause {
    /// It exists, and Kleya did not write it.
    Exists,
    /// The path leads through a symlink, or to something that is no regular file.
    Path,
    /// The file belongs to another user.
    Owner,
    /// The configuration file cannot be parsed or has duplicate keys.
    Syntax,
    /// The configuration file cannot be written back without changing its layout.
    Layout,
    /// The configuration file has something other than a table where the servers belong.
    Shape,
    /// The configuration file is too large, or would become so.
    Size,
    /// Two configuration files exist of which the harness should have one.
    Ambiguous,
    /// The machine settings manage the file or move the directory of the harness.
    Machine,
    /// The repository of the project has it, or had it in a commit.
    Tracked,
    /// Claude Code would use the skill of the user in place of that of the project.
    Hidden,
}

impl LibraryCause {
    /// What a person can do something about.
    #[must_use]
    pub const fn reason(self) -> &'static str {
        match self {
            Self::Exists => "exists already and was not written by Kleya",
            Self::Path => "leads through a symlink or is no regular file",
            Self::Owner => "belongs to another user",
            Self::Syntax => "cannot be parsed or has duplicate keys",
            Self::Layout => "has mixed line endings or scattered dotted keys",
            Self::Shape => "has something other than a table where the servers belong",
            Self::Size => "is larger than 1 MiB, or would become so",
            Self::Ambiguous => "exists beside another configuration file of the harness",
            Self::Machine => "is set by the machine settings of the Node",
            Self::Tracked => "is or was in the repository of the project",
            Self::Hidden => "is hidden by a skill of the user with the same name",
        }
    }
}

/// The directory of a skill, or an entry of a configuration file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LibraryItem {
    /// Path below the home directory, and for an entry also `#` and its key.
    pub item: String,
    /// Its state.
    pub state: LibraryItemState,
    /// Why it is in conflict. Only a conflict has a cause.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<LibraryCause>,
}

/// Answer to a request about the Library of a Node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LibraryReport {
    /// Name of the Library that is attached when the request ends.
    pub name: Option<LibraryName>,
    /// Digest of that Library.
    pub digest: Option<Blake3Digest>,
    /// What the request did.
    pub outcome: LibraryOutcome,
    /// Whether this `kleya-noded` would write the attached Library differently.
    pub stale: bool,
    /// The first items.
    pub items: Vec<LibraryItem>,
    /// How many items there are.
    pub items_total: u64,
    /// Servers whose command is missing.
    pub missing_commands: Vec<LibraryServerName>,
    /// Variables that have no value now.
    pub credentials_needed: Vec<LibraryVariable>,
    /// When the credentials expire, in Unix seconds.
    pub credentials_expire: Option<u64>,
    /// Configuration files with a comment, a trailing comma or a byte order mark, for which an
    /// engine of their harness ignores all of the file.
    pub loose_files: Vec<String>,
}

impl LibraryReport {
    /// Check a report, which comes from another host.
    ///
    /// # Errors
    ///
    /// Returns [`kleya_core::Error::ConfigInvalid`] if a list or an item is out of bounds.
    pub fn validate(&self) -> Result<()> {
        let shown = u64::try_from(self.items.len()).unwrap_or(u64::MAX);
        if self.items.len() > LIBRARY_REPORT_ITEMS_MAX
            || shown > self.items_total
            || self.missing_commands.len() > LIBRARY_SERVERS_MAX
            || self.credentials_needed.len() > LIBRARY_CREDENTIAL_VALUES_MAX
            || self.loose_files.len() > LIBRARY_LOOSE_FILES_MAX
        {
            return Err(config_invalid("a list in the Library report is too long"));
        }
        if self.name.is_some() != self.digest.is_some() {
            return Err(config_invalid(
                "the Library report needs a name and a digest",
            ));
        }
        let is_shown = |path: &String| {
            (1..=LIBRARY_REPORT_ITEM_BYTES_MAX).contains(&path.len())
                && path.bytes().all(|b| matches!(b, b' '..=b'~'))
        };
        if !self.loose_files.iter().all(is_shown) {
            return Err(config_invalid("a file in the Library report is invalid"));
        }
        let valid = |item: &LibraryItem| {
            is_shown(&item.item)
                && item.cause.is_some() == (item.state == LibraryItemState::Conflict)
        };
        if !self.items.iter().all(valid) {
            return Err(config_invalid("an item in the Library report is invalid"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(items: usize, length: usize) -> LibraryReport {
        let item = LibraryItem {
            item: "a".repeat(length),
            state: LibraryItemState::Create,
            cause: None,
        };
        LibraryReport {
            name: Some(LibraryName::new("team").unwrap()),
            digest: Some(Blake3Digest::from_bytes(&[1; 32])),
            outcome: LibraryOutcome::Planned,
            stale: false,
            items: vec![item; items],
            items_total: 65,
            missing_commands: Vec::new(),
            credentials_needed: Vec::new(),
            credentials_expire: None,
            loose_files: Vec::new(),
        }
    }

    #[test]
    fn a_report_is_bounded() {
        for (items, length) in [(0, 1), (63, 1), (64, 159), (64, 160)] {
            report(items, length).validate().unwrap();
        }
        for (items, length) in [(65, 1), (1, 0), (1, 161)] {
            assert!(
                report(items, length).validate().is_err(),
                "{items} {length}"
            );
        }
        let server = LibraryServerName::new("a").unwrap();
        let variable = LibraryVariable::new("KLEYA_MCP_A__B").unwrap();
        for (count, valid) in [(31, true), (32, true), (33, false)] {
            let mut of_servers = report(0, 1);
            of_servers.missing_commands = vec![server.clone(); count];
            let mut of_credentials = report(0, 1);
            of_credentials.credentials_needed = vec![variable.clone(); count];
            assert_eq!(of_servers.validate().is_ok(), valid);
            assert_eq!(of_credentials.validate().is_ok(), valid);
        }
        for (count, length, valid) in [
            (6, 160, true),
            (7, 160, true),
            (8, 160, false),
            (1, 0, false),
            (1, 161, false),
        ] {
            let mut loose = report(0, 1);
            loose.loose_files = vec!["a".repeat(length); count];
            assert_eq!(loose.validate().is_ok(), valid, "{count} {length}");
        }
    }

    #[test]
    fn a_report_is_consistent_and_printable() {
        let mut more = report(2, 1);
        more.items_total = 1;
        let mut all = report(2, 1);
        all.items_total = 2;
        all.validate().unwrap();
        let mut nameless = report(0, 1);
        nameless.name = None;
        let mut hidden = report(1, 1);
        hidden.items[0].item = "a\u{1b}[2J".into();
        let mut causeless = report(1, 1);
        causeless.items[0].state = LibraryItemState::Conflict;
        let mut caused = report(1, 1);
        caused.items[0].cause = Some(LibraryCause::Exists);
        for bad in [more, nameless, hidden, causeless, caused] {
            assert!(bad.validate().is_err(), "{bad:?}");
        }
        let json = serde_json::to_value(report(1, 1)).unwrap();
        assert_eq!(json["outcome"], "planned");
        assert_eq!(json["items"][0]["state"], "create");
        assert!(json["credentials_expire"].is_null());
        assert_eq!(
            serde_json::from_value::<LibraryReport>(json).unwrap(),
            report(1, 1)
        );
    }
}
