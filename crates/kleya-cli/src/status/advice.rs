//! Which command helps. It has only names that this host knows itself, never one that a Node says.

use crate::caller::Kleya;
use kleya_core::{util::shell_word, PluginName};
use space_core::model::SpaceName;
use std::fmt::Write as _;

/// How a host has the files of a Space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Form {
    /// Mounted, or nobody has said anything else.
    Mounted,
    /// A Node says that it has the Space without a mount, and may not be able to mount it.
    Headless,
    /// As a local copy, which only stays one if the command says so.
    Copied,
}

/// Whose Space it is that needs something.
#[derive(Debug, Clone, Copy)]
pub(super) struct Place<'a> {
    /// The Node, or `None` for this host.
    pub(super) node: Option<&'a str>,
    /// Whether the Space is configured on this host, which then can give access to it.
    pub(super) is_configured: bool,
    /// Where the daemon of this host says that the Space was mounted, if not at the usual place.
    pub(super) mountpoint: Option<&'a str>,
    pub(super) form: Form,
}

impl Place<'_> {
    /// How the host gets access to `space` again, or for longer.
    pub(super) fn renew(&self, space: &SpaceName) -> String {
        match (self.node, self.is_configured) {
            (Some(node), true) => {
                let options = match self.form {
                    Form::Mounted => "the --ws or --shared-write that it should have",
                    Form::Headless => {
                        "the --ws or --shared-write that it should have, and with --no-mount, \
                         because it is not mounted there"
                    }
                    Form::Copied => "--copy and the --ws that it should have",
                };
                format!(
                    "run {Kleya} space attach {space} --node {} with {options}",
                    shell_word(node)
                )
            }
            (None, true) if self.form == Form::Copied => format!(
                "run {Kleya} space mount {space} with --copy and the --ws and --mountpoint that it \
                 had"
            ),
            (None, true) => {
                let mut command = format!("run {Kleya} space mount {space}");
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
                "{Kleya} node exec {} -- kleya space {what} {space}",
                shell_word(node)
            )),
            (Some(_), false) => None,
            (None, _) => Some(format!("{Kleya} space {what} {space}")),
        }
    }
}

/// What to do about a Node that does not answer. `provider` is given if its plugin can list Nodes.
pub(super) fn about_absent(node: &str, provider: Option<&PluginName>) -> String {
    let state = provider.map_or_else(String::new, |it| format!("{}. ", state_at(it)));
    format!(
        "It may be starting, stopped or gone. {state}Only if it is gone for good, forget it with \
         '{Kleya} node revoke {}', which cannot be undone",
        shell_word(node)
    )
}

/// Where the state of a Node of `provider` can be seen.
pub(super) fn state_at(provider: &PluginName) -> String {
    format!("'{Kleya} list --provider {provider}' shows its state")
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
            form: Form::Mounted,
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
            form: Form::Headless,
            ..place
        };
        assert!(place.renew(&space).contains("with --no-mount"));
    }

    /// Without `--copy`, the daemon refuses to go on with a local copy.
    #[test]
    fn the_access_of_a_local_copy_is_renewed_as_a_copy() {
        let space = SpaceName::new("work").unwrap();
        let place = |node| Place {
            node,
            is_configured: true,
            mountpoint: None,
            form: Form::Copied,
        };
        assert_eq!(
            place(Some("dev")).renew(&space),
            "run kleya space attach work --node dev with --copy and the --ws that it should have"
        );
        assert_eq!(
            place(None).renew(&space),
            "run kleya space mount work with --copy and the --ws and --mountpoint that it had"
        );
    }

    #[test]
    fn this_host_is_told_to_mount_where_it_was() {
        let space = SpaceName::new("work").unwrap();
        let place = |mountpoint| Place {
            node: None,
            is_configured: true,
            mountpoint,
            form: Form::Mounted,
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
        assert!(
            other.contains("'kleya node revoke dev', which cannot"),
            "{other}"
        );
    }
}
