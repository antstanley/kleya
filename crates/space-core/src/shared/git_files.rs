//! Which objects the index of a worktree and the index of a pack name.

use super::refs::{Oid, OID_BYTES};
use crate::{
    error::{Result, SpaceError},
    limits::GIT_OID_HEX_LEN,
};
use std::collections::BTreeSet;

/// Times, device, inode, mode, owner and size of an entry, which come before its object name.
const ENTRY_STAT_BYTES: usize = 40;
/// Offset of the mode in an entry.
const ENTRY_MODE_AT: usize = 24;
/// Entries of versions 2 and 3 are filled up to a multiple of this.
const ENTRY_ALIGN_BYTES: usize = 8;
/// Set in the flags of an entry that has two more bytes of them.
const FLAG_EXTENDED: u16 = 0x4000;
/// Type of an entry that names a commit of another repository.
const MODE_SUBMODULE: u32 = 0o160_000;
const MODE_TYPE_MASK: u32 = 0o170_000;
/// Beginning of the second version of a pack index, which every supported Git writes.
const PACK_INDEX_HEADER: [u8; 8] = [0xff, b't', b'O', b'c', 0, 0, 0, 2];
const PACK_INDEX_FANOUT: usize = 256;

/// Reads a file from its beginning. Every read fails at the end of the file.
struct Bytes<'a>(&'a [u8]);

impl<'a> Bytes<'a> {
    fn take(&mut self, len: usize) -> Option<&'a [u8]> {
        let (taken, rest) = self.0.split_at_checked(len)?;
        self.0 = rest;
        Some(taken)
    }

    fn u16(&mut self) -> Option<u16> {
        Some(u16::from_be_bytes(self.take(2)?.try_into().ok()?))
    }

    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_be_bytes(self.take(4)?.try_into().ok()?))
    }

    /// Everything up to the next zero byte, which is left out.
    fn until_zero(&mut self) -> Option<&'a [u8]> {
        let end = self.0.iter().position(|b| *b == 0)?;
        let taken = self.take(end)?;
        self.take(1)?;
        Some(taken)
    }
}

fn oid(bytes: &[u8]) -> Option<Oid> {
    Oid::from_bytes(bytes.try_into().ok()?).ok()
}

/// Objects that the entries of a worktree's `index` file name.
///
/// Returns `None` if that cannot be told: the file is damaged, has an unknown version, or is only
/// a part of an index that Git has split.
#[must_use]
pub fn index_objects(content: &[u8]) -> Option<BTreeSet<Oid>> {
    let mut rest = Bytes(content);
    let (magic, version, count) = (rest.take(4)?, rest.u32()?, rest.u32()?);
    if magic != b"DIRC" || !(2..=4).contains(&version) {
        return None;
    }
    let mut objects = BTreeSet::new();
    for _ in 0..count {
        let before = rest.0.len();
        let stat = rest.take(ENTRY_STAT_BYTES)?;
        let mode = Bytes(&stat[ENTRY_MODE_AT..]).u32()?;
        let object = oid(rest.take(OID_BYTES)?)?;
        if rest.u16()? & FLAG_EXTENDED != 0 {
            rest.u16()?;
        }
        if version == 4 {
            // How much of the last name to drop: a number of any length, and then the new end.
            while rest.take(1)?.first()? & 0x80 != 0 {}
            rest.until_zero()?;
        } else {
            rest.until_zero()?;
            let used = before - rest.0.len();
            rest.take(used.next_multiple_of(ENTRY_ALIGN_BYTES) - used)?;
        }
        if mode & MODE_TYPE_MASK != MODE_SUBMODULE {
            objects.insert(object);
        }
    }
    // The checksum of the file comes after the extensions.
    while rest.0.len() > OID_BYTES {
        let is_split = rest.take(4)? == b"link";
        let len = usize::try_from(rest.u32()?).ok()?;
        rest.take(len)?;
        if is_split {
            return None;
        }
    }
    (rest.0.len() == OID_BYTES).then_some(objects)
}

/// Everything in `content` that looks like the full name of an object.
///
/// Git writes such names into many files of a worktree: what is being merged or picked, the steps
/// of a rebase, where `HEAD` was before.
#[must_use]
pub fn named_objects(content: &[u8]) -> BTreeSet<Oid> {
    let words = content.split(|byte| !byte.is_ascii_hexdigit());
    let names = words.filter(|word| word.len() == GIT_OID_HEX_LEN);
    let names = names.filter_map(|name| std::str::from_utf8(name).ok());
    names.filter_map(|name| Oid::new(name).ok()).collect()
}

/// Objects in the pack to which the index file `content` belongs, in order.
pub fn pack_objects(content: &[u8]) -> Result<Vec<Oid>> {
    let read = || {
        let mut rest = Bytes(content.strip_prefix(&PACK_INDEX_HEADER)?);
        // The number of objects whose first byte is at most the place of the entry.
        let fanout = rest.take(PACK_INDEX_FANOUT * 4)?;
        let count = Bytes(&fanout[fanout.len() - 4..]).u32()?;
        let names = rest.take(usize::try_from(count).ok()?.checked_mul(OID_BYTES)?)?;
        let (names, _) = names.as_chunks::<OID_BYTES>();
        let names = names.iter().map(|name| Oid::from_bytes(*name).ok());
        names.collect::<Option<Vec<Oid>>>()
    };
    let names = read().filter(|names| names.is_sorted());
    names.ok_or_else(|| SpaceError::Validation {
        reason: "the index of a Git pack is damaged or has an unknown version".into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_of_objects_are_found_between_other_text() {
        let name = |first: u8| oid(&object(first)).unwrap();
        let (one, two) = (name(1), name(2));
        let zero = "0".repeat(GIT_OID_HEX_LEN);
        let text = format!("{zero} {one} Kleya <k@example.com> 7\tcommit\npick {two} # x\n{two}a");
        assert_eq!(named_objects(text.as_bytes()), [one, two].into());
        let short = &one.to_string()[1..];
        for none in [short, &format!("{one}0"), &zero, "", "ref: refs/heads/main"] {
            assert_eq!(named_objects(none.as_bytes()), BTreeSet::new(), "{none}");
        }
    }

    fn object(first: u8) -> [u8; OID_BYTES] {
        let mut bytes = [7; OID_BYTES];
        bytes[0] = first;
        bytes
    }

    fn entry(version: u32, mode: u32, first: u8, name: &str, is_extended: bool) -> Vec<u8> {
        let mut entry = vec![0; ENTRY_STAT_BYTES];
        entry[ENTRY_MODE_AT..ENTRY_MODE_AT + 4].copy_from_slice(&mode.to_be_bytes());
        entry.extend(object(first));
        let flags = if is_extended { FLAG_EXTENDED } else { 0 };
        entry.extend(flags.to_be_bytes());
        if is_extended {
            entry.extend([0x20, 0]);
        }
        if version == 4 {
            entry.extend([0x81, 0x00]);
        }
        entry.extend(name.as_bytes());
        entry.push(0);
        if version != 4 {
            entry.resize(entry.len().next_multiple_of(ENTRY_ALIGN_BYTES), 0);
        }
        entry
    }

    fn index(version: u32, extensions: &[(&[u8; 4], &[u8])]) -> Vec<u8> {
        let mut file = b"DIRC".to_vec();
        file.extend(version.to_be_bytes());
        file.extend(4_u32.to_be_bytes());
        file.extend(entry(version, 0o100_644, 1, "a", false));
        file.extend(entry(version, 0o120_000, 2, "a-longer-name/b", version > 2));
        file.extend(entry(version, MODE_SUBMODULE, 3, "module", false));
        file.extend(entry(version, 0o100_755, 1, "seven77", false));
        for (name, content) in extensions {
            file.extend(*name);
            file.extend(u32::try_from(content.len()).unwrap().to_be_bytes());
            file.extend(*content);
        }
        file.extend([9; OID_BYTES]);
        file
    }

    #[test]
    fn an_index_names_its_files_and_not_its_submodules() {
        let expected: BTreeSet<Oid> = [1, 2]
            .into_iter()
            .map(|first| Oid::from_bytes(object(first)).unwrap())
            .collect();
        for version in [2, 3, 4] {
            let two: [(&[u8; 4], &[u8]); 2] = [(b"TREE", b"xyz"), (b"REUC", b"")];
            for extensions in [&[][..], &two] {
                let file = index(version, extensions);
                assert_eq!(index_objects(&file).as_ref(), Some(&expected), "{version}");
            }
        }
    }

    #[test]
    fn an_index_that_cannot_be_read_whole_names_nothing() {
        assert_eq!(index_objects(&index(2, &[(b"link", &[0; 20])])), None);
        for version in [1, 5] {
            assert_eq!(index_objects(&index(version, &[])), None);
        }
        let file = index(3, &[]);
        for len in 0..file.len() {
            assert_eq!(index_objects(&file[..len]), None, "{len}");
        }
        assert_eq!(index_objects(b"DIRX"), None);
    }

    fn pack_index(objects: &[u8]) -> Vec<u8> {
        let mut file = PACK_INDEX_HEADER.to_vec();
        for first in 0..=u8::MAX {
            let until = objects.iter().filter(|object| **object <= first).count();
            file.extend(u32::try_from(until).unwrap().to_be_bytes());
        }
        file.extend(objects.iter().flat_map(|first| object(*first)));
        file.extend([5; 2 * OID_BYTES]);
        file
    }

    #[test]
    fn a_pack_index_names_every_object_of_the_pack() {
        for objects in [&[][..], &[1], &[1, 2, 255]] {
            let names = pack_objects(&pack_index(objects)).unwrap();
            let expected = objects.iter().map(|first| Oid::from_bytes(object(*first)));
            assert_eq!(names, expected.map(Result::unwrap).collect::<Vec<_>>());
        }
        let file = pack_index(&[1, 2]);
        let names_end = file.len() - 2 * OID_BYTES;
        assert!(pack_objects(&file[..names_end]).is_ok());
        assert!(pack_objects(&file[..names_end - 1]).is_err());
        assert!(pack_objects(&pack_index(&[2, 1])).is_err(), "not sorted");
        assert!(pack_objects(&file[1..]).is_err());
        assert!(pack_objects(b"").is_err());
    }
}
