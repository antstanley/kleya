//! Merging of the data that all hosts of a Space share: Git refs and config, `jj` heads, objects,
//! `artifacts/` and `shared/`.
//!
//! Everything here is a pure function of three states and what is known about commits:
//!
//! - **local**: what this host has now,
//! - **stored**: what the store has now,
//! - **base** ([`Bases`]): for each name, the stored value that this host last applied to it or
//!   published from it.
//!
//! A side that still has the base has not changed the name, so the other side's value is the
//! newer one. Only where both have changed it do the kinds of data differ.
//!
//! # Use
//!
//! 1. Read the local state and the stored root, and pass the root to [`SliceBases::admit`].
//! 2. Merge. A result says what the store should hold and what this host has to change.
//! 3. If it `publishes()`, or the root replaces a missing or refused one, take the root's place
//!    from [`SliceBases::next`], save [`SliceBases::sending`] and [`Bases::sending`] with it, and
//!    write the root. Once the write is confirmed, admit that root and call [`Bases::record`] with
//!    `published` set. If the store refuses the write because another host was first, start again
//!    at 1.
//! 4. Make the local changes in the order given, each only while the name still has the value
//!    `from`, and note each with [`Bases::applied`] in the transaction that makes it. Skip those
//!    with `after_publish` if step 3 did not succeed.
//!
//! A slice whose root is missing or refused is not an empty one: call [`SliceBases::repair`] before
//! merging with it.
//!
//! Nothing is lost if this stops anywhere: the next merge continues from the bases that were saved.

mod bases;
mod config;
mod contribution;
mod folding;
mod git_files;
mod heads;
mod listing;
mod lost;
mod names;
mod parts;
mod passed_on;
mod paths;
mod ref_merge;
mod refs;
mod repo_paths;
mod take_over;
mod union;
mod without_room;

pub use bases::{Agreed, Bases, RootPosition, SharedBases, SliceBases};
pub use config::{
    encode_config, merge_config, shareable_config, ConfigKey, ConfigMerge, SharedConfig,
};
pub use contribution::{
    contributed_branches, encode_branches, shown_refs, ContributedBranches, ContributedPack,
    LinkedFiles, LINKED_ARTIFACTS, LINKED_HEAD, LINKED_REFS, LINKED_REPO,
};
pub use folding::{Folding, Spellings};
pub use git_files::{index_objects, named_objects, pack_objects};
pub use heads::{merge_heads, Head, HeadMerge};
pub use listing::{Listing, ListingTree};
pub use lost::take_lost;
pub use names::{edit_names, EditedNames, Given, NameEdit, NameEditError, SeenPaths};
pub use parts::{ContributionListing, DividedContribution};
pub use passed_on::{take_passed_on, PassedOn, PassedOnInput};
pub use paths::{conflict_name, merge_paths, PathChange, PathMerge, PathMergeInput, SharedEntry};
pub use ref_merge::{
    merge_refs, merge_refs_of_limited_writer, Ancestry, AncestryQuestion, RefBases, RefChange,
    RefMerge, RefMergeInput,
};
pub use refs::{
    encode_refs, is_managed, read_refs, resolve, HeldRefs, Oid, RefClass, RefFiles, RefMap,
    RefName, RefValue, StoredRefs, CONTRIBUTED_REFS, EARLIER_CONTRIBUTED_REFS, MANAGED_REFS,
    SHOWN_REMOTE,
};
pub use repo_paths::{classify_repo_path, repository_blocker, PackPart, RepoPath};
pub use take_over::{take_over, Branches, TakeOver, TakeOverInput};
pub use union::{merge_packs, merge_union, UnionMerge};
pub use without_room::{Placed, WithoutRoom};

use crate::limits::FILE_NAME_BYTES_MAX;

/// Which side has changed a value since the base.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Since {
    /// Both sides have the same value, whether they changed it or not.
    Same,
    /// Only this host.
    Here,
    /// Only the store.
    There,
    /// Both, to different values.
    Both,
}

fn since<T: PartialEq>(base: Option<&T>, local: Option<&T>, stored: Option<&T>) -> Since {
    if local == stored {
        Since::Same
    } else if local == base {
        Since::There
    } else if stored == base {
        Since::Here
    } else {
        Since::Both
    }
}

/// `stem` and `suffix` in at most `max` bytes, with the end of `stem` left out if necessary.
fn fit(stem: &str, suffix: &str, max: usize) -> String {
    assert!(suffix.len() < max, "a suffix leaves room for the name");
    let mut end = stem.len().min(max - suffix.len());
    while !stem.is_char_boundary(end) {
        end -= 1;
    }
    let name = format!("{}{suffix}", &stem[..end]);
    assert!(name.len() <= max);
    name
}

/// Path of the copy with this number that the host `endpoint_short` made of `path`:
/// `<name>.conflict-<endpoint_short>`, and from the second one on also `-<number>`. A name that
/// is too long for it is shortened.
#[must_use]
pub fn conflict_copy(path: &str, endpoint_short: &str, number: usize) -> String {
    let (dir, name) = path
        .rsplit_once('/')
        .map_or(("", path), |(dir, name)| (dir, name));
    let suffix = format!(".conflict{}", copy_suffix(endpoint_short, number));
    let name = fit(name, &suffix, FILE_NAME_BYTES_MAX);
    if dir.is_empty() {
        name
    } else {
        format!("{dir}/{name}")
    }
}

/// `-<endpoint_short>`, and from the second copy on also `-<number>`.
fn copy_suffix(endpoint_short: &str, number: usize) -> String {
    assert!(number >= 1, "copies are counted from one");
    if number == 1 {
        format!("-{endpoint_short}")
    } else {
        format!("-{endpoint_short}-{number}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_name_of_a_conflict_copy_fits_the_limit() {
        assert_eq!(conflict_copy("a", "b2b2b2b2", 1), "a.conflict-b2b2b2b2");
        let second = "d/a.conflict-b2b2b2b2-2";
        assert_eq!(conflict_copy("d/a", "b2b2b2b2", 2), second);
        let suffix = ".conflict-b2b2b2b2".len();
        for (len, copy_len) in [
            (FILE_NAME_BYTES_MAX - suffix - 1, FILE_NAME_BYTES_MAX - 1),
            (FILE_NAME_BYTES_MAX - suffix, FILE_NAME_BYTES_MAX),
            (FILE_NAME_BYTES_MAX - suffix + 1, FILE_NAME_BYTES_MAX),
            (FILE_NAME_BYTES_MAX, FILE_NAME_BYTES_MAX),
        ] {
            let copy = conflict_copy(&format!("d/{}", "n".repeat(len)), "b2b2b2b2", 1);
            assert_eq!(copy.len(), "d/".len() + copy_len);
            assert!(copy.ends_with(".conflict-b2b2b2b2"));
        }
    }

    #[test]
    fn a_change_belongs_to_the_side_that_left_the_base() {
        let cases = [
            (Some(1), Some(1), Some(1), Since::Same),
            (Some(1), Some(2), Some(2), Since::Same),
            (Some(1), None, None, Since::Same),
            (Some(1), Some(2), Some(1), Since::Here),
            (Some(1), None, Some(1), Since::Here),
            (None, Some(1), None, Since::Here),
            (Some(1), Some(1), Some(2), Since::There),
            (Some(1), Some(1), None, Since::There),
            (None, None, Some(1), Since::There),
            (Some(1), Some(2), Some(3), Since::Both),
            (Some(1), None, Some(3), Since::Both),
            (Some(1), Some(2), None, Since::Both),
            (None, Some(2), Some(3), Since::Both),
        ];
        for (base, local, stored, expected) in cases {
            let found = since(base.as_ref(), local.as_ref(), stored.as_ref());
            assert_eq!(found, expected, "{base:?} {local:?} {stored:?}");
        }
    }

    #[test]
    fn a_name_is_shortened_only_as_far_as_its_suffix_needs() {
        assert_eq!(fit("abcd", "-x", 6), "abcd-x");
        assert_eq!(fit("abcde", "-x", 6), "abcd-x");
        assert_eq!(fit("abc", "-x", 6), "abc-x");
        // `é` has two bytes and is not cut in half.
        assert_eq!(fit("abcé", "-x", 6), "abc-x");
        assert_eq!(copy_suffix("0a1b2c3d", 1), "-0a1b2c3d");
        assert_eq!(copy_suffix("0a1b2c3d", 2), "-0a1b2c3d-2");
    }
}
