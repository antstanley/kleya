//! Which command helps. It has only names that this host knows itself, never one that a Node says.

use crate::bindings::is_manual;
use kleya_core::{util::shell_word, PluginName};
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
    /// Whether a Node says that it has the Space without a mount, and may not be able to mount it.
    pub(super) is_headless: bool,
}

impl Place<'_> {
    /// How the host gets access to `space` again, or for longer.
    pub(super) fn renew(&self, space: &SpaceName) -> String {
        match (self.node, self.is_configured) {
            (Some(node), true) => {
                let headless = if self.is_headless {
                    ", and with --no-mount, because it is not mounted there"
                } else {
                    ""
                };
                format!(
                    "run kleya space attach {space} --node {} with the --ws or --shared-write \
                     that it should have{headless}",
                    shell_word(node)
                )
            }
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
///
/// `is_listed` says whether `kleya list` can ask its provider.
pub(super) fn about_absent(node: &str, provider: &PluginName, is_listed: bool) -> String {
    let node = shell_word(node);
    if is_manual(provider) {
        return format!(
            "It may be starting, stopped or gone. Only if it is gone for good, forget it with \
             'kleya node revoke {node}', which cannot be undone"
        );
    }
    let state = if is_listed {
        format!("{}. ", state_at(provider))
    } else {
        String::new()
    };
    format!(
        "It may be starting, stopped or gone. {state}'kleya terminate {node}' with the --region \
         and --profile of its launch removes the record if it is gone, and asks before it ends \
         one that is not"
    )
}

/// Where the state of a Node of `provider` can be seen.
pub(super) fn state_at(provider: &PluginName) -> String {
    format!("'kleya list --provider {provider}' shows its state")
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_space_that_only_the_node_names_is_in_no_command() {
        let space = SpaceName::new("work").unwrap();
        let place = Place {
            node: Some("dev"),
            is_configured: false,
            mountpoint: None,
            is_headless: false,
        };
        assert_eq!(place.space_command("status", &space), None);
        assert!(!place.renew(&space).contains("work"));
        let place = Place {
            is_configured: true,
            ..place
        };
        let command = place.space_command("status", &space).unwrap();
        assert_eq!(command, "kleya node exec dev -- kleya space status work");
        let renew = place.renew(&space);
        assert!(renew.starts_with("run kleya space attach work --node dev with"));
        assert!(!renew.contains("--no-mount"), "{renew}");
        let place = Place {
            is_headless: true,
            ..place
        };
        assert!(place.renew(&space).contains("with --no-mount"));
    }

    #[test]
    fn this_host_is_told_to_mount_where_it_was() {
        let space = SpaceName::new("work").unwrap();
        let place = |mountpoint| Place {
            node: None,
            is_configured: true,
            mountpoint,
            is_headless: false,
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
        let listed = about_absent("dev", &provider, true);
        assert!(
            listed.contains("'kleya list --provider hetzner'"),
            "{listed}"
        );
        for text in [listed, about_absent("dev", &provider, false)] {
            assert!(text.contains("'kleya terminate dev' with"), "{text}");
            assert!(!text.contains("revoke"), "{text}");
        }
        // No provider can say that a Node is gone that was enrolled by hand.
        let manual = PluginName::new("manual").unwrap();
        let by_hand = about_absent("dev", &manual, false);
        assert!(
            by_hand.contains("'kleya node revoke dev', which cannot"),
            "{by_hand}"
        );
        assert!(!by_hand.contains("terminate"), "{by_hand}");
    }
}
