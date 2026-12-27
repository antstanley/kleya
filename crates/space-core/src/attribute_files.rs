//! Files in which macOS keeps extended attributes on a mount that has none.
//!
//! The attributes of `<name>` are in `._<name>` beside it, in the format `AppleDouble`. macOS makes
//! such files by itself, so they are not the work of a user.

/// Beginning of the name of an attribute file.
const PREFIX: &str = "._";
/// The bytes with which every `AppleDouble` file begins.
const MAGIC: [u8; 4] = [0x00, 0x05, 0x16, 0x07];
/// How much of the content [`is_attribute_file`] needs.
pub const ATTRIBUTE_FILE_HEAD_BYTES: u32 = 4;
const _: () = assert!(ATTRIBUTE_FILE_HEAD_BYTES as usize == MAGIC.len());

/// Whether a file with this name is an attribute file if its content fits.
#[must_use]
pub fn has_attribute_name(name: &str) -> bool {
    name.strip_prefix(PREFIX)
        .is_some_and(|rest| !rest.is_empty())
}

/// Whether the regular file `name`, whose content begins with `head`, is an attribute file. That
/// can still be empty. Any other content under such a name is a user's own.
#[must_use]
pub fn is_attribute_file(name: &str, head: &[u8]) -> bool {
    has_attribute_name(name) && (head.is_empty() || head.starts_with(&MAGIC))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_name_and_the_first_bytes_decide() {
        let heads: [(&[u8], bool); 7] = [
            (&[], true),
            (&[0, 5, 0x16], false),
            (&[0, 5, 0x16, 7], true),
            (&[0, 5, 0x16, 7, 0], true),
            (b"abc", false),
            (b"abcd", false),
            (b"abcde", false),
        ];
        for (name, fits) in [
            ("._x", true),
            ("._._x", true),
            ("._", false),
            ("..x", false),
            (".x", false),
            ("x._", false),
            ("x", false),
            ("", false),
        ] {
            assert_eq!(has_attribute_name(name), fits, "{name}");
            for (head, is_one) in heads {
                let expected = fits && is_one;
                assert_eq!(is_attribute_file(name, head), expected, "{name} {head:?}");
            }
        }
    }
}
