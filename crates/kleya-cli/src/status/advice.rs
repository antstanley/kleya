//! Which command helps. It has only names that this host knows itself, never one that a Node says.

use kleya_core::PluginName;
use space_core::model::SpaceName;
use std::fmt::Write as _;

/// Whose Space it is that needs something.
#[derive(Debug, Clone, Copy)]
pub(super) struct Place<'a> {
    /// The Node, or `None` for this host.
    pub(super) node: Option<&'a str>,
    /// Whether the Space is configured on this host, which then can give access to it.
    pub(super) is_configured: bool,
    /// Where the daemon of this host says that the Space was mounted, if not at the usual place.
    pub(super) mountpoint: Option<&'a str>,
}

impl Place<'_> {
    /// How the host gets access to `space` again, or for longer.
    pub(super) fn renew(&self, space: &SpaceName) -> String {
        match (self.node, self.is_configured) {
            (Some(node), true) => format!(
                "run kleya space attach {space} --node {} with the --ws or --shared-write that \
                 it should have",
                shell_word(node)
            ),
            (None, true) => {
                let mut command = format!("run kleya space mount {space}");
                if let Some(path) = self.mountpoint {
                    let _ = write!(command, " --mountpoint {}", shell_word(path));
                }
                command
            }
            (_, false) => "ask its owner to run kleya space attach for this host again".to_owned(),
        }
    }

    /// Run `kleya space <what>` where the Space is, if this host may name the Space.
    pub(super) fn space_command(&self, what: &str, space: &SpaceName) -> Option<String> {
        match (self.node, self.is_configured) {
            (Some(node), true) => Some(format!(
                "kleya node exec {} -- kleya space {what} {space}",
                shell_word(node)
            )),
            (Some(_), false) => None,
            (None, _) => Some(format!("kleya space {what} {space}")),
        }
    }
}

/// What to do about a Node that does not answer. `provider` is given if its plugin can list Nodes.
pub(super) fn about_absent(node: &str, provider: Option<&PluginName>) -> String {
    let node = shell_word(node);
    let mut advice = "It may be starting, stopped or gone. ".to_owned();
    if let Some(provider) = provider {
        let _ = write!(
            advice,
            "'kleya list --provider {provider}' shows its state, and "
        );
    }
    let _ = write!(
        advice,
        "'kleya node revoke {node}' forgets one that is gone"
    );
    advice
}

/// `text` as one word for a shell.
pub(super) fn shell_word(text: &str) -> String {
    let is_plain = |c: char| c.is_ascii_alphanumeric() || "/._-:@%+=,".contains(c);
    if !text.is_empty() && text.chars().all(is_plain) {
        return text.to_owned();
    }
    format!("'{}'", text.replace('\'', r"'\''"))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_word_that_a_shell_would_change_is_quoted() {
        for (text, word) in [
            ("dev-1.eu", "dev-1.eu"),
            ("/home/me/space/work", "/home/me/space/work"),
            ("", "''"),
            ("a b", "'a b'"),
            ("$(id)", "'$(id)'"),
            ("a;b", "'a;b'"),
            ("it's", r"'it'\''s'"),
        ] {
            assert_eq!(shell_word(text), word);
        }
    }

    #[test]
    fn a_space_that_only_the_node_names_is_in_no_command() {
        let space = SpaceName::new("work").unwrap();
        let place = Place {
            node: Some("dev"),
            is_configured: false,
            mountpoint: None,
        };
        assert_eq!(place.space_command("status", &space), None);
        assert!(!place.renew(&space).contains("work"));
        let place = Place {
            is_configured: true,
            ..place
        };
        let command = place.space_command("status", &space).unwrap();
        assert_eq!(command, "kleya node exec dev -- kleya space status work");
        assert!(place
            .renew(&space)
            .starts_with("run kleya space attach work --node dev with"));
    }

    #[test]
    fn this_host_is_told_to_mount_where_it_was() {
        let space = SpaceName::new("work").unwrap();
        let place = |mountpoint| Place {
            node: None,
            is_configured: true,
            mountpoint,
        };
        assert_eq!(place(None).renew(&space), "run kleya space mount work");
        let elsewhere = place(Some("/mnt/my work")).renew(&space);
        assert_eq!(
            elsewhere,
            "run kleya space mount work --mountpoint '/mnt/my work'"
        );
    }

    #[test]
    fn a_provider_without_its_plugin_is_not_named() {
        let provider = PluginName::new("hetzner").unwrap();
        let listed = about_absent("dev", Some(&provider));
        assert!(
            listed.contains("'kleya list --provider hetzner'"),
            "{listed}"
        );
        let other = about_absent("dev", None);
        assert!(!other.contains("kleya list"), "{other}");
        assert!(other.contains("'kleya node revoke dev' forgets"), "{other}");
    }
}
