//! Files that may lack something that programs have written, because the Space refused it.

use space_core::model::{count_files, RefusedWrites};

/// What to say of such files, and what to do about them. The paths are for people, and can come
/// from a Node, so [`crate::output`] has to print them.
pub(super) fn note(space: &str, refused: &RefusedWrites) -> Option<String> {
    if refused.is_empty() {
        return None;
    }
    let (files, named) = (
        count_files(refused.count()),
        refused.named(|write| write.path.as_str()),
    );
    let them = if refused.count() == 1 { "it" } else { "them" };
    Some(format!(
        "{files} of space '{space}' may lack something that programs have written, which was \
         refused: {named}. Write {them} again, or delete {them}"
    ))
}
