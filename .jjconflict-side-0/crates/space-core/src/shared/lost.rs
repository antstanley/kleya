//! What is left of a slice when some of its objects are lost.

use super::{classify_repo_path, Listing, PackPart, RepoPath, SharedEntry};
use crate::{
    error::Result,
    model::{Blake3Digest, SharedSlice},
};
use std::collections::{BTreeMap, BTreeSet};

/// Take the files that need a chunk in `missing` out of `listings`, a snapshot of `slice` and its
/// parts, and return their paths in the mount.
///
/// Git reads a pack only with its index, so the rest of a pack goes with either of them.
pub fn take_lost(
    slice: SharedSlice,
    listings: &mut [Listing],
    missing: &BTreeSet<Blake3Digest>,
) -> Result<Vec<String>> {
    let mut lost = BTreeSet::new();
    for listing in &mut *listings {
        let is_lost = |entry: &SharedEntry| {
            let chunks = listing.chunks_of(entry)?;
            Ok::<_, crate::SpaceError>(chunks.iter().any(|chunk| missing.contains(chunk)))
        };
        for (path, entry) in &listing.repo {
            if is_lost(entry)? {
                lost.insert(format!("repo/{path}"));
            }
        }
        for (path, entry) in &listing.area {
            if is_lost(entry)? {
                lost.insert(format!("{}/{path}", slice.area()));
            }
        }
        listing
            .repo
            .retain(|path, _| !lost.contains(&format!("repo/{path}")));
        let area = slice.area();
        listing
            .area
            .retain(|path, _| !lost.contains(&format!("{area}/{path}")));
    }
    let halves = broken_packs(listings);
    for listing in listings {
        listing.repo.retain(|path, _| {
            let is_half = matches!(
                classify_repo_path(path),
                RepoPath::GitPack { id, .. } if halves.contains(&id)
            );
            if is_half {
                lost.insert(format!("repo/{path}"));
            }
            !is_half
        });
        listing.retain_needed_manifests();
    }
    Ok(lost.into_iter().collect())
}

/// Packs that lack their pack or their index.
fn broken_packs(listings: &[Listing]) -> BTreeSet<String> {
    let mut packs: BTreeMap<String, BTreeSet<PackPart>> = BTreeMap::new();
    for path in listings.iter().flat_map(|listing| listing.repo.keys()) {
        if let RepoPath::GitPack { id, part } = classify_repo_path(path) {
            packs.entry(id).or_default().insert(part);
        }
    }
    packs.retain(|_, parts| !(parts.contains(&PackPart::Pack) && parts.contains(&PackPart::Index)));
    packs.into_keys().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::InodePayload;

    fn chunk(name: &str) -> Blake3Digest {
        Blake3Digest::hash(name.as_bytes())
    }

    fn file(name: &str) -> SharedEntry {
        SharedEntry::File {
            payload: InodePayload::SingleChunk {
                blake3: chunk(name),
            },
            mode: 0o444,
            size: 1,
            mtime_ns: 0,
        }
    }

    fn pack(id: char, part: &str) -> String {
        let id = id.to_string().repeat(40);
        format!(".git/objects/pack/pack-{id}.{part}")
    }

    #[test]
    fn a_pack_goes_with_its_index_and_everything_else_stays() {
        let (mut root, mut part) = (Listing::default(), Listing::default());
        // The halves of a pack can be in different parts.
        root.repo.insert(pack('a', "pack"), file("a.pack"));
        part.repo.insert(pack('a', "idx"), file("a.idx"));
        part.repo.insert(pack('b', "pack"), file("b.pack"));
        part.repo.insert(pack('b', "idx"), file("b.idx"));
        root.area.insert("kept".into(), file("kept"));
        root.area.insert("lost".into(), file("lost"));
        root.area
            .insert("dir".into(), SharedEntry::Dir { mode: 0o755 });
        let mut listings = [root, part];
        let missing = [chunk("a.idx"), chunk("lost")].into();

        let lost = take_lost(SharedSlice::UnionCas, &mut listings, &missing).unwrap();
        let (a_idx, a_pack) = (pack('a', "idx"), pack('a', "pack"));
        let expected = [
            "artifacts/lost".to_owned(),
            format!("repo/{a_idx}"),
            format!("repo/{a_pack}"),
        ];
        assert_eq!(lost, expected);
        let [root, part] = &listings;
        assert_eq!(root.repo.len(), 0);
        assert!(root.area.keys().eq(["dir", "kept"]));
        assert!(part.repo.keys().eq([&pack('b', "idx"), &pack('b', "pack")]));

        let unchanged = listings.clone();
        let lost = take_lost(SharedSlice::UnionCas, &mut listings, &missing).unwrap();
        assert_eq!((lost, listings), (Vec::new(), unchanged));
    }

    #[test]
    fn a_file_is_lost_with_any_of_its_chunks() {
        use crate::model::ChunkRef;
        let chunks: Vec<ChunkRef> = ["one", "two"]
            .map(|name| ChunkRef {
                blake3: chunk(name),
                offset: 0,
                len: 5,
            })
            .into();
        let manifest = chunk("manifest");
        let entry = SharedEntry::File {
            payload: InodePayload::Chunked {
                manifest_blake3: manifest,
            },
            mode: 0o644,
            size: 10,
            mtime_ns: 0,
        };
        let mut listing = Listing::default();
        listing.area.insert("big".into(), entry);
        listing.manifests.insert(manifest, chunks);
        for (missing, lost) in [("other", 0), ("one", 1), ("two", 1)] {
            let mut listings = [listing.clone()];
            let found = take_lost(SharedSlice::Coord, &mut listings, &[chunk(missing)].into());
            assert_eq!(found.unwrap().len(), lost, "{missing}");
            assert_eq!(listings[0].manifests.len(), 1 - lost);
        }
    }
}
