//! Files that are named by what they contain. Once stored they never change, and nothing that a
//! host does removes one from the store.

use super::{classify_repo_path, PackPart, RepoPath};
use std::collections::BTreeMap;

/// Result of a union.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnionMerge<V> {
    /// Files that the store lacks.
    pub publish: BTreeMap<String, V>,
    /// Files that this host lacks.
    pub add: BTreeMap<String, V>,
}

/// Unite two sets of files. A file that is already there stays as it is on both sides, also if the
/// other one has different bytes: two compressed forms of one Git object differ and are equal.
#[must_use]
pub fn merge_union<V: Clone>(
    local: &BTreeMap<String, V>,
    stored: &BTreeMap<String, V>,
) -> UnionMerge<V> {
    let minus = |a: &BTreeMap<String, V>, b: &BTreeMap<String, V>| {
        let missing = a.iter().filter(|(name, _)| !b.contains_key(*name));
        missing
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect::<BTreeMap<_, _>>()
    };
    let result = UnionMerge {
        publish: minus(local, stored),
        add: minus(stored, local),
    };
    assert_eq!(
        local.len() + result.add.len(),
        stored.len() + result.publish.len()
    );
    result
}

/// Files of one pack.
type Pack<'a, V> = BTreeMap<PackPart, (&'a String, &'a V)>;

/// Unite Git packs, given by their paths below `repo/`. Other paths are left out.
///
/// An index belongs to the bytes of its pack, so all files of a pack come from one host. A pack
/// without its index is still being written, or was left by a command that was stopped, and is not
/// taken. Write the files in the order of [`PackPart`]: Git finds a pack by its index.
#[must_use]
pub fn merge_packs<V: Clone + PartialEq>(
    local: &BTreeMap<String, V>,
    stored: &BTreeMap<String, V>,
) -> UnionMerge<V> {
    let (here, there) = (packs(local), packs(stored));
    let mut result = UnionMerge {
        publish: BTreeMap::new(),
        add: BTreeMap::new(),
    };
    for (stem, pack) in &here {
        if is_complete(pack) && !there.get(stem).is_some_and(is_complete) {
            result.publish.extend(files(pack));
        }
    }
    for (stem, pack) in &there {
        let own = here.get(stem);
        // Files that a stopped command left here can be completed only if they are the same.
        let fits = own.is_none_or(|own| {
            !is_complete(own)
                && own
                    .iter()
                    .all(|(part, file)| pack.get(part).map(|f| f.1) == Some(file.1))
        });
        if is_complete(pack) && fits {
            let missing = files(pack).filter(|(path, _)| !local.contains_key(path));
            result.add.extend(missing);
        }
    }
    assert!(result.publish.keys().all(|path| local.contains_key(path)));
    assert!(result.add.keys().all(|path| !local.contains_key(path)));
    result
}

fn packs<V>(all: &BTreeMap<String, V>) -> BTreeMap<String, Pack<'_, V>> {
    let mut packs: BTreeMap<String, Pack<'_, V>> = BTreeMap::new();
    for (path, value) in all {
        if let RepoPath::GitPack { id, part } = classify_repo_path(path) {
            packs.entry(id).or_default().insert(part, (path, value));
        }
    }
    packs
}

fn is_complete<V>(pack: &Pack<'_, V>) -> bool {
    pack.contains_key(&PackPart::Pack) && pack.contains_key(&PackPart::Index)
}

fn files<'a, V: Clone>(pack: &'a Pack<'a, V>) -> impl Iterator<Item = (String, V)> + 'a {
    pack.values()
        .map(|(path, value)| ((*path).clone(), (*value).clone()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(files: &[(&str, u8)]) -> BTreeMap<String, u8> {
        files
            .iter()
            .map(|(name, value)| ((*name).to_owned(), *value))
            .collect()
    }

    /// Files of pack `a…` with the given endings and contents.
    fn pack(files: &[(&str, u8)]) -> BTreeMap<String, u8> {
        let stem = format!(".git/objects/pack/pack-{}", "a".repeat(40));
        files
            .iter()
            .map(|(end, value)| (format!("{stem}.{end}"), *value))
            .collect()
    }

    #[test]
    fn a_union_adds_on_both_sides_and_replaces_nothing() {
        let merged = merge_union(&named(&[("a", 1), ("b", 2)]), &named(&[("b", 9), ("c", 3)]));
        assert_eq!(merged.publish, named(&[("a", 1)]));
        assert_eq!(merged.add, named(&[("c", 3)]));
        // What a host deletes, for example by packing, comes back.
        assert_eq!(
            merge_union(&named(&[]), &named(&[("a", 1)])).add,
            named(&[("a", 1)])
        );
    }

    #[test]
    fn a_pack_travels_whole_and_with_its_own_index() {
        let whole = pack(&[("pack", 1), ("idx", 1), ("rev", 1)]);
        let other = pack(&[("pack", 2), ("idx", 2)]);
        let none = BTreeMap::new();
        assert_eq!(merge_packs(&whole, &none).publish, whole);
        assert_eq!(merge_packs(&none, &whole).add, whole);
        // The same name with other bytes: nothing is mixed, also not the missing `.rev`.
        for (local, stored) in [(&whole, &other), (&other, &whole)] {
            let merged = merge_packs(local, stored);
            assert!(
                merged.publish.is_empty() && merged.add.is_empty(),
                "{merged:?}"
            );
        }
    }

    #[test]
    fn an_unfinished_pack_is_not_taken_and_is_completed_only_if_it_fits() {
        let whole = pack(&[("pack", 1), ("idx", 1), ("rev", 1)]);
        let none = BTreeMap::new();
        for part in [pack(&[("pack", 1)]), pack(&[("idx", 1), ("rev", 1)])] {
            assert!(merge_packs(&part, &none).publish.is_empty());
            assert!(merge_packs(&none, &part).add.is_empty());
            assert_eq!(merge_packs(&whole, &part).publish, whole);
            let merged = merge_packs(&part, &whole);
            assert_eq!(merged.add.len() + part.len(), whole.len());
        }
        assert!(merge_packs(&pack(&[("pack", 7)]), &whole).add.is_empty());
        let keep = pack(&[("pack", 1), ("idx", 1), ("keep", 1)]);
        assert_eq!(
            merge_packs(&keep, &none).publish.len(),
            2,
            "`.keep` stays here"
        );
    }
}
