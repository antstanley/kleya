//! A `kleya-spaced` of another build than this `kleya`.

use crate::caller::Kleya;
use kleya_core::util::shell_word;
use space_core::model::SpaceName;

/// The commands with which `node` gets the `kleya-spaced` of this machine for a Space.
///
/// `kleya node update` leaves out this program, and a daemon that runs goes on with its own.
pub(super) fn renewal_on_node(space: &SpaceName, node: &str) -> String {
    let node = shell_word(node);
    format!(
        "`{Kleya} cap update spaces --node {node}`, then `{Kleya} node exec {node} -- kleya space \
         unmount {space}`, then `{Kleya} space attach {space} --node {node}` with each --ws, or \
         the --shared-write, that it had"
    )
}
