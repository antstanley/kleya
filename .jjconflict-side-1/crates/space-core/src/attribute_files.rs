//! The files in which macOS keeps extended attributes on a mount.
//!
//! `NFSv3` has no attributes, so the macOS client writes those of `<name>` into a file `._<name>`
//! beside it, in the format `AppleDouble`. They mean nothing on another host, and stay on the one
//! that made them. A file of a user can have such a name as well, so its content decides, too.

/// Bytes at the beginning of a file that tell its format.
pub const ATTRIBUTE_HEAD_BYTES: usize = 4;
/// What every file in the format `AppleDouble` begins with.
pub const ATTRIBUTE_MAGIC: [u8; ATTRIBUTE_HEAD_BYTES] = [0x00, 0x05, 0x16, 0x07];

/// Beginning of the names of attribute files.
const PREFIX: &str = "._";

/// Whether an attribute file can have this name. Only the content tells whether it is one.
#[must_use]
pub fn is_attribute_name(name: &str) -> bool {
    name.len() > PREFIX.len() && name.starts_with(PREFIX)
}

/// Whether a regular file is an attribute file of macOS. `head` is the beginning of its content,
/// which is shorter than [`ATTRIBUTE_HEAD_BYTES`] only if the file is.
///
/// An empty one is not. The client creates the file before it writes to it, but a user can have made
/// it as well, and nothing of theirs may be taken for an attribute file. For the same reason, one
/// whose content cannot be read counts as a file of the user.
#[must_use]
pub fn is_attribute_file(name: &str, head: &[u8]) -> bool {
    is_attribute_name(name) && head.starts_with(&ATTRIBUTE_MAGIC)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_and_beginning_make_an_attribute_file() {
        let whole = [0x00, 0x05, 0x16, 0x07, 0x00];
        for name in ["._x", "._", "..x", "x", "_.x", "a._x", "._._x"] {
            let has_name = matches!(name, "._x" | "._._x");
            assert_eq!(is_attribute_name(name), has_name, "{name}");
            for len in [0, 3, 4, 5] {
                let is_whole = len >= ATTRIBUTE_HEAD_BYTES;
                let with_magic = is_attribute_file(name, &whole[..len]);
                assert_eq!(with_magic, has_name && is_whole, "{name} with {len} bytes");
                let of_user = !is_attribute_file(name, &b"mine!"[..len]);
                assert!(of_user, "{name} with {len} bytes");
            }
        }
        // Each of the four bytes counts.
        for at in 0..ATTRIBUTE_HEAD_BYTES {
            let mut other = whole;
            other[at] ^= 1;
            assert!(!is_attribute_file("._x", &other), "{at}");
        }
    }
}
