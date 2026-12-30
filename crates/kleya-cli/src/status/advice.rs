//! Which command helps. It has only names that this host knows itself, never one that a Node says.

use crate::bindings::is_manual;
use crate::bus::state_at;
use crate::caller::Kleya;
use crate::space::Program;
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
    /// Whether the host can run the programs of this one. True for this host.
    pub(super) runs_ours: bool,
}

impl Place<'_> {
    /// How the host gets access to `space` again, or for longer.
    pub(super) fn renew(&self, space: &SpaceName) -> String {
        match (self.node, self.is_configured) {
            (Some(node), true) => {
                let options = match self.form {
                    Form::Mounted => "every --ws, or the --shared-write, that it should have",
                    Form::Headless => {
                        "every --ws, or the --shared-write, that it should have, and with \
                         --no-mount, because it is not mounted there"
                    }
                    Form::Copied => "--copy and every --ws that it should have",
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
            (_, false) => "ask its owner to run kleya space attach for this host again, \
                           with all options that it had"
                .to_owned(),
        }
    }

    /// How the host gets a newer `kleya-spaced` for `space`. `changes_wait` says whether it has
    /// shared changes, without which a plain unmount fails.
    pub(super) fn update(&self, space: &SpaceName, changes_wait: bool) -> String {
        let option = if changes_wait { " --offline" } else { "" };
        match (self.node, self.is_configured) {
            (Some(node), true) => {
                let runs_ours = self.runs_ours;
                let update = Program { node, runs_ours }.command();
                let node = shell_word(node);
                format!(
                    "To update it, run {update}, then {Kleya} node exec {node} -- kleya space \
                     unmount {space}{option}, then {}",
                    self.renew(space).trim_start_matches("run ")
                )
            }
            (None, true) => format!(
                "To update it, run {Kleya} update, then {Kleya} space unmount {space}{option}, \
                 then {}",
                self.renew(space).trim_start_matches("run ")
            ),
            (_, false) => format!(
                "To update it, {}, after an update of Kleya there",
                self.renew(space)
            ),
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
///
/// `is_listed` says whether `kleya list` can ask its provider.
pub(super) fn about_absent(node: &str, provider: &PluginName, is_listed: bool) -> String {
    let node = shell_word(node);
    if is_manual(provider) {
        return format!(
            "It may be starting, stopped or gone. Only if it is gone for good, forget it with \
             '{Kleya} node revoke {node}', which cannot be undone"
        );
    }
    let state = if is_listed {
        format!("{}. ", state_at(provider))
    } else {
        String::new()
    };
    format!(
        "It may be starting, stopped or gone. {state}'kleya terminate {node} --provider \
         {provider}' with the --region and --profile of its launch removes the record if it is \
         gone, and asks before it ends one that is not"
    )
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
            runs_ours: true,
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
            runs_ours: true,
        };
        assert_eq!(
            place(Some("dev")).renew(&space),
            "run kleya space attach work --node dev with --copy and every --ws that it should have"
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
            runs_ours: true,
        };
        assert_eq!(place(None).renew(&space), "run kleya space mount work");
        let elsewhere = place(Some("/mnt/my work")).renew(&space);
        assert_eq!(
            elsewhere,
            "run kleya space mount work --mountpoint '/mnt/my work'"
        );
    }

    #[test]
    fn a_node_of_another_system_fetches_its_update_itself() {
        let space = SpaceName::new("work").unwrap();
        let place = Place {
            node: Some("dev"),
            is_configured: true,
            mountpoint: None,
            form: Form::Mounted,
            runs_ours: false,
        };
        let text = place.update(&space, true);
        let commands = format!(
            "run kleya node exec dev -- kleya update --yes --version {}, then kleya node exec dev \
             -- kleya space unmount work --offline, then kleya space attach work --node dev",
            env!("CARGO_PKG_VERSION")
        );
        assert!(text.contains(&commands), "{text}");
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
            assert!(
                text.contains("'kleya terminate dev --provider hetzner' with"),
                "{text}"
            );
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
