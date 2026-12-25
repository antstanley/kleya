use super::*;
use crate::{crypto::hybrid::canonical_cbor, merkle::hash_manifest};

const MANIFEST_CHUNK: u32 = 65_537;

fn entry(target: usize) -> SharedEntry {
    let target = "t".repeat(target);
    SharedEntry::File {
        size: target.len() as u64,
        payload: InodePayload::Symlink { target },
        mode: 0o444,
        mtime_ns: 0,
    }
}

/// An entry that `encoded_bytes` counts as `size` at the path of an object.
fn object_of(size: usize) -> SharedEntry {
    entry(size - ENTRY_BYTES - object(0).len())
}

/// Path of an object. No object has the name that is all zeros.
fn object(n: usize) -> String {
    let digits = format!("{:040x}", n + 1);
    let (last, first) = digits.split_at(38);
    format!("repo/.git/objects/{first}/{last}")
}

fn listing(files: impl IntoIterator<Item = (String, SharedEntry)>) -> ContributionListing {
    ContributionListing {
        files: files.into_iter().collect(),
        manifests: BTreeMap::new(),
    }
}

fn digest(n: usize) -> Blake3Digest {
    Blake3Digest::hash(&n.to_be_bytes())
}

fn no_parts() -> BTreeMap<Blake3Digest, ContributionListing> {
    BTreeMap::new()
}

fn manifest(chunks: usize) -> (Blake3Digest, Vec<ChunkRef>) {
    let chunks: Vec<ChunkRef> = (0..chunks)
        .map(|n| ChunkRef {
            blake3: digest(n),
            offset: n as u64 * u64::from(MANIFEST_CHUNK),
            len: MANIFEST_CHUNK,
        })
        .collect();
    (hash_manifest(&chunks).unwrap(), chunks)
}

/// What a reader puts together of `divided`, whose new parts were stored as `stored`.
fn joined(
    divided: &DividedContribution,
    stored: &BTreeMap<Blake3Digest, ContributionListing>,
) -> ContributionListing {
    let mut whole = divided.listed.clone();
    for digest in &divided.kept {
        whole.add(stored[digest].clone()).unwrap();
    }
    for part in &divided.new {
        whole.add(part.clone()).unwrap();
    }
    whole
}

#[test]
fn the_size_of_an_entry_is_never_counted_too_low() {
    let (chunked, chunks) = manifest(700);
    let single = InodePayload::SingleChunk { blake3: digest(1) };
    let inline = InodePayload::Inline {
        data_b64: "QUFB".repeat(300),
    };
    let link = InodePayload::Symlink {
        target: "x".repeat(4_000),
    };
    let manifests = BTreeMap::from([(chunked, chunks)]);
    let chunked = InodePayload::Chunked {
        manifest_blake3: chunked,
    };
    for payload in [single, inline, link, chunked] {
        let entry = InodeEntry {
            name: "n".repeat(250),
            mode: u32::MAX,
            size: u64::MAX,
            mtime_ns: u64::MAX,
            payload,
        };
        let mut encoded = canonical_cbor(&entry).unwrap().len();
        if matches!(entry.payload, InodePayload::Chunked { .. }) {
            encoded += canonical_cbor(&manifests).unwrap().len();
        }
        let path = format!("artifacts/{}", entry.name);
        let counted = encoded_bytes(&path, &SharedEntry::from(&entry), &manifests);
        assert!(counted >= encoded, "{counted} {encoded}");
        assert!(counted < encoded + ENTRY_BYTES + 700 * 32, "{counted}");
    }
}

#[test]
fn only_what_never_changes_goes_into_parts() {
    let hex = "5a".repeat(64);
    for (path, is_listed) in [
        ("head".to_owned(), true),
        (format!("repo/{}", super::super::LINKED_REFS), true),
        (format!("repo/.jj/repo/op_heads/heads/{hex}"), true),
        (object(7), false),
        (
            format!("repo/.git/objects/pack/pack-{}.pack", "12".repeat(20)),
            false,
        ),
        (format!("repo/.jj/repo/op_store/operations/{hex}"), false),
        ("artifacts/plan.md".to_owned(), false),
        ("artifacts/head".to_owned(), false),
    ] {
        assert_eq!(stays_listed(&path), is_listed, "{path}");
        let is_artifact = path.starts_with("artifacts/");
        assert_eq!(Area::of(&path) == Area::Artifacts, is_artifact, "{path}");
    }
}

#[test]
fn new_files_become_a_part_at_a_limit() {
    let heads = || [("head".to_owned(), entry(LISTING_PART_BYTES))];
    let half = CONTRIBUTION_TAIL_BYTES / 2;
    for (size, has_part) in [
        (CONTRIBUTION_TAIL_BYTES - 1, false),
        (CONTRIBUTION_TAIL_BYTES, true),
        (CONTRIBUTION_TAIL_BYTES + 1, true),
    ] {
        let files = [
            (object(1), object_of(half)),
            (object(2), object_of(size - half)),
        ];
        let all = listing(files.into_iter().chain(heads()));
        let divided = all.divide(&no_parts()).unwrap();
        assert_eq!(divided.new.len(), usize::from(has_part), "{size}");
        assert_eq!(divided.listed.paths().count(), if has_part { 1 } else { 3 });
        assert!(divided.listed.paths().any(|path| path == "head"));
        assert_eq!(joined(&divided, &no_parts()), all);
    }
    let nothing = ContributionListing::default();
    assert_eq!(
        nothing.divide(&no_parts()).unwrap(),
        DividedContribution::default()
    );
}

#[test]
fn parts_are_full_at_a_limit_and_hold_one_area() {
    let half = LISTING_PART_BYTES / 2;
    for (size, parts) in [
        (LISTING_PART_BYTES - 1, 1),
        (LISTING_PART_BYTES, 1),
        (LISTING_PART_BYTES + 1, 2),
    ] {
        let files = [
            (object(1), object_of(half)),
            (object(2), object_of(size - half)),
        ];
        let divided = listing(files).divide(&no_parts()).unwrap();
        assert_eq!(divided.new.len(), parts, "{size}");
    }
    // One that is too large by itself has a part of its own.
    let files = [
        (object(1), object_of(3 * half)),
        (object(2), object_of(half)),
    ];
    assert_eq!(listing(files).divide(&no_parts()).unwrap().new.len(), 2);
    let files = [
        (object(1), object_of(half)),
        ("artifacts/a".to_owned(), entry(half / 2)),
        ("artifacts/b".to_owned(), entry(half / 2)),
    ];
    let divided = listing(files).divide(&no_parts()).unwrap();
    let paths: Vec<Vec<&str>> = divided.new.iter().map(|it| it.paths().collect()).collect();
    let object = object(1);
    assert_eq!(
        paths,
        [vec![object.as_str()], vec!["artifacts/a", "artifacts/b"]]
    );
}

#[test]
fn a_part_stays_only_while_every_file_in_it_is_needed_as_it_is() {
    let one = |n: usize| (object(n), object_of(400));
    let part = listing([one(1), one(2)]);
    let known = BTreeMap::from([(digest(1), part.clone())]);
    let kept = |all: ContributionListing| {
        let divided = all.divide(&known).unwrap();
        assert_eq!(joined(&divided, &known), all, "nothing is lost or added");
        assert_eq!(divided.new, []);
        !divided.kept.is_empty()
    };
    assert!(kept(part.clone()));
    assert!(kept(listing([one(1), one(2), one(3)])));
    assert!(!kept(listing([one(1), one(3)])), "a file is gone");
    let changed = (object(2), object_of(401));
    assert!(!kept(listing([one(1), changed])), "a file is another one");
    assert!(!kept(ContributionListing::default()));

    // No writer makes such parts, but the one that is read may be from anybody.
    let twice = BTreeMap::from([
        (digest(1), part.clone()),
        (digest(2), listing([one(2), one(3)])),
    ]);
    let all = listing([one(1), one(2), one(3)]);
    let divided = all.divide(&twice).unwrap();
    assert_eq!((divided.kept.len(), joined(&divided, &twice)), (1, all));
    let head = ("head".to_owned(), entry(1));
    let odd = BTreeMap::from([
        (digest(1), listing([one(1), head.clone()])),
        (digest(2), ContributionListing::default()),
    ]);
    let divided = listing([one(1), head]).divide(&odd).unwrap();
    assert_eq!(divided.kept, BTreeSet::new());
}

#[test]
fn many_parts_of_one_size_are_put_together() {
    let limit = CONTRIBUTION_PARTS_MERGE;
    for (size, merges) in [
        (CONTRIBUTION_TAIL_BYTES, true),
        (CONTRIBUTION_PART_MIDDLE_BYTES - 1, true),
        (CONTRIBUTION_PART_MIDDLE_BYTES, true),
        (CONTRIBUTION_PART_LARGE_BYTES - 1, true),
        (CONTRIBUTION_PART_LARGE_BYTES, false),
    ] {
        let known = |count: usize| -> BTreeMap<_, _> {
            let part = |n| (digest(n), listing([(object(n), object_of(size))]));
            (0..count).map(part).collect()
        };
        for count in [limit - 1, limit, limit + 1] {
            let known = known(count);
            let files = known.values().flat_map(|part| part.files.clone());
            let all = listing(files);
            let divided = all.divide(&known).unwrap();
            let is_merged = merges && count > limit;
            assert_eq!(divided.kept.is_empty(), is_merged, "{size} {count}");
            assert_eq!(divided.new.is_empty(), !is_merged, "{size} {count}");
            assert_eq!(joined(&divided, &known), all);
            let whole = size * count / LISTING_PART_BYTES;
            assert!(divided.new.len() <= 2 * whole + 1, "{size} {count}");
        }
    }
    // Those of each area and size count for themselves.
    let mut known = no_parts();
    for n in 0..limit {
        let artifact = format!("artifacts/{n}");
        let small = CONTRIBUTION_TAIL_BYTES;
        known.insert(digest(n), listing([(object(n), object_of(small))]));
        known.insert(digest(limit + n), listing([(artifact, entry(small))]));
        let middle = object_of(CONTRIBUTION_PART_MIDDLE_BYTES);
        known.insert(
            digest(2 * limit + n),
            listing([(object(limit + n), middle)]),
        );
    }
    let all = listing(known.values().flat_map(|part| part.files.clone()));
    let divided = all.divide(&known).unwrap();
    assert_eq!((divided.kept.len(), divided.new.len()), (3 * limit, 0));
}

/// Nobody reads a contribution that is larger, so nobody may store one.
#[test]
fn a_contribution_has_a_limit() {
    // The same large text for all files would take a lot of memory, so the manifest is what is
    // large, and the last file makes up for the rest.
    let (chunked, chunks) = manifest(CONTRIBUTION_PART_LARGE_BYTES.div_ceil(CHUNK_BYTES));
    let large = SharedEntry::File {
        payload: InodePayload::Chunked {
            manifest_blake3: chunked,
        },
        mode: 0o444,
        size: 1,
        mtime_ns: 0,
    };
    let manifests = BTreeMap::from([(chunked, chunks)]);
    let each = encoded_bytes(&object(0), &large, &manifests);
    let count = CONTRIBUTION_BYTES_MAX / each - 1;
    let mut all = listing((0..count).map(|n| (object(n), large.clone())));
    all.manifests = manifests;
    assert_eq!(all.size(), count * each);
    let left = CONTRIBUTION_BYTES_MAX - all.size();
    for (size, fits) in [(left - 1, true), (left, true), (left + 1, false)] {
        all.files.insert(object(count), object_of(size));
        let divided = all.divide(&no_parts());
        if fits {
            let divided = divided.unwrap();
            assert_eq!(joined(&divided, &no_parts()), all);
            let sizes = divided.new.iter().map(ContributionListing::size);
            assert_eq!(sizes.sum::<usize>(), all.size(), "readers count the same");
        } else {
            assert!(matches!(divided, Err(SpaceError::PayloadTooLarge { .. })));
        }
    }
}

#[test]
fn files_of_two_listings_do_not_lie_in_each_other() {
    let of = |paths: &[&str]| listing(paths.iter().map(|path| ((*path).to_owned(), entry(1))));
    let all = of(&["artifacts/a", "artifacts/dir/b", "head"]);
    for (paths, has_room) in [
        (&[][..], true),
        (
            &["artifacts/dir/c", "artifacts/a-b", "artifacts/a.x/y"],
            true,
        ),
        (&["artifacts/dir/b"], false),
        (&["artifacts/c", "artifacts/a/b"], false),
        (&["artifacts/dir"], false),
        (&["artifacts"], false),
    ] {
        let other = of(paths);
        assert_eq!(all.has_room_for(&other), has_room, "{paths:?}");
        assert_eq!(other.has_room_for(&all), has_room, "{paths:?}");
        let mut both = all.clone();
        let is_added = both.add(other).and_then(|()| both.tree()).is_ok();
        assert_eq!(is_added, has_room, "{paths:?}");
    }
}

#[test]
fn listings_have_their_manifests_and_a_lost_one_is_an_error() {
    let (chunked, chunks) = manifest(400);
    let file = |payload| SharedEntry::File {
        payload,
        mode: 0o644,
        size: 400 * u64::from(MANIFEST_CHUNK),
        mtime_ns: 5,
    };
    let large = file(InodePayload::Chunked {
        manifest_blake3: chunked,
    });
    let single = file(InodePayload::SingleChunk {
        blake3: digest(900),
    });
    let mut all = listing([
        ("artifacts/large".to_owned(), large),
        ("artifacts/dir/single".to_owned(), single),
        ("worktree/index".to_owned(), entry(5)),
    ]);
    all.manifests.insert(chunked, chunks);
    let chunks = all.chunks();
    assert_eq!(chunks.len(), 401);
    assert_eq!(chunks[&digest(900)], "artifacts/dir/single");
    assert_eq!(chunks[&digest(399)], "artifacts/large");

    let all = all.without_dir("worktree").without_times();
    assert_eq!(all.paths().count(), 2);
    let tree = all.tree().unwrap();
    let read = ContributionListing::read((&tree.directories, &tree.manifests), &tree.root);
    assert_eq!(read.unwrap(), all);
    let lost = ContributionListing::read((&tree.directories, &BTreeMap::new()), &tree.root);
    assert!(lost.is_err());
    let without = all.clone().without_dir("artifacts");
    assert_eq!(
        without,
        ContributionListing::default(),
        "manifests go with their files"
    );
    // A name that only begins like the directory is another one.
    assert_eq!(all.clone().without_dir("artifacts/la"), all);

    let divided = all.divide(&no_parts()).unwrap();
    assert_eq!((divided.listed.paths().count(), divided.new.len()), (0, 1));
    assert_eq!(divided.new[0].manifests.len(), 1);
    let mut twice = all.clone();
    assert!(twice.add(all).is_err());
}

/// Many commits, as an agent makes them, with files that go away from time to time. After each, a
/// reader has all of the contribution, and in the end it has not read much more than that.
#[test]
fn a_reader_of_every_version_reads_each_file_a_few_times() {
    const COMMITS: usize = 800;
    const OBJECTS: usize = 5;
    let mut all = ContributionListing::default();
    let mut stored = no_parts();
    let (mut transferred, mut most) = (0, 0);
    for commit in 0..COMMITS {
        all.files.insert("head".to_owned(), entry(41 + commit % 2));
        for n in 0..OBJECTS {
            let size = 400 + (commit * 7 + n * 131) % 1_200;
            all.files
                .insert(object(commit * OBJECTS + n), object_of(size));
        }
        if commit == COMMITS / 2 {
            // `git gc` has packed the first ones.
            for n in 0..COMMITS {
                all.files.remove(&object(n));
            }
        }
        let divided = all.divide(&stored).unwrap();
        if commit % 50 == 0 {
            assert_eq!(joined(&divided, &stored), all, "{commit}");
        }
        let size = |part: &ContributionListing| -> usize {
            let files = part.files.iter();
            let sizes = files.map(|(path, entry)| encoded_bytes(path, entry, &BTreeMap::new()));
            sizes.sum()
        };
        transferred += divided.new.iter().map(size).sum::<usize>();
        assert!(size(&divided.listed) < CONTRIBUTION_TAIL_BYTES + 512);
        most = most.max(divided.kept.len() + divided.new.len());
        stored.retain(|digest, _| divided.kept.contains(digest));
        for (n, part) in divided.new.into_iter().enumerate() {
            stored.insert(digest(1_000 * (commit + 1) + n), part);
        }
    }
    let needed: usize = (0..COMMITS * OBJECTS)
        .map(|n| 400 + (n / OBJECTS * 7 + n % OBJECTS * 131) % 1_200)
        .sum();
    assert!(transferred < 4 * needed, "{transferred} of {needed}");
    assert!(most <= 2 * CONTRIBUTION_PARTS_MERGE + 8, "{most} parts");
}
