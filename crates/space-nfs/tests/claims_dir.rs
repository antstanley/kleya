//! The directory `shared/claims/` as an NFS client sees it.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use space_core::{
    limits::{CLAIMS_PER_WORKSPACE_MAX, CLAIM_BYTES_MAX, CLAIM_NAME_BYTES_MAX},
    model::WorkspaceName,
};
use space_nfs::{
    proto::{access3, CreateHow3, FAttr3, FType3, NfsStat3, NfsTime3, SAttr3, WccData},
    NfsServer, OfflineChunkHydrator, SharedClaims, SpaceVfs,
};
use std::sync::{atomic::Ordering, Arc};
use support::{claims::MemoryClaims, endpoints, private_dir, RpcClient};

const ANY: CreateHow3 = CreateHow3::Unchecked(SIZE_ONLY);
const GUARDED: CreateHow3 = CreateHow3::Guarded(SIZE_ONLY);
const SIZE_ONLY: SAttr3 = SAttr3 {
    mode: Some(0o600),
    uid: None,
    gid: None,
    size: None,
    atime: None,
    mtime: None,
};

struct Bench {
    claims: Arc<MemoryClaims>,
    vfs: Arc<SpaceVfs>,
    shared: u64,
    dir: u64,
    _tmp: tempfile::TempDir,
}

impl Bench {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let claims = Arc::new(MemoryClaims::default());
        let port = Arc::clone(&claims) as Arc<dyn SharedClaims>;
        let hydrator = Arc::new(OfflineChunkHydrator);
        let vfs = support::space_with_claims(tmp.path(), "claims", hydrator, port);
        let shared = vfs.lookup_rel_path("shared").unwrap().unwrap();
        let dir = vfs.lookup(shared, "claims").unwrap().0;
        Self {
            claims,
            vfs,
            shared,
            dir,
            _tmp: tmp,
        }
    }

    async fn create(&self, name: &str, how: CreateHow3) -> Result<(u64, WccData), NfsStat3> {
        let created = self.vfs.create(self.dir, name, how).await;
        created
            .map(|made| (made.ino, made.dir_wcc))
            .map_err(|(stat, _)| stat)
    }

    async fn resize(&self, ino: u64, size: u64) -> Result<WccData, NfsStat3> {
        let sattr = SAttr3 {
            size: Some(size),
            ..SAttr3::default()
        };
        let set = self.vfs.setattr(ino, sattr, None).await;
        set.map_err(|(stat, _)| stat)
    }

    fn dir_attr(&self) -> FAttr3 {
        self.vfs.getattr(self.dir).unwrap()
    }
}

/// Assert that `wcc` describes a change from what `before` was to what `after` is.
#[track_caller]
fn assert_changed(wcc: WccData, before: &FAttr3, after: &FAttr3) {
    assert_eq!(wcc.before.unwrap(), before.to_wcc_attr());
    assert_eq!(wcc.after.unwrap(), *after);
    assert_ne!(before.ctime, after.ctime);
    assert_ne!(before.mtime, after.mtime);
}

#[tokio::test]
async fn files_are_created_changed_listed_and_removed() {
    let bench = Bench::new();
    let vfs = &bench.vfs;
    let dir_before = bench.dir_attr();
    assert_eq!((dir_before.ftype, dir_before.mode), (FType3::Dir, 0o755));
    let how = CreateHow3::Exclusive(*b"verifier");
    let (file, dir_wcc) = bench.create("task", how).await.unwrap();
    assert_changed(dir_wcc, &dir_before, &bench.dir_attr());
    assert_eq!(bench.create("task", how).await.unwrap().0, file);
    for other in [CreateHow3::Exclusive(*b"another."), GUARDED] {
        assert_eq!(bench.create("task", other).await, Err(NfsStat3::Exist));
    }
    assert_eq!(bench.create("task", ANY).await.unwrap().0, file);

    let empty = vfs.getattr(file).unwrap();
    assert_eq!(
        (empty.ftype, empty.mode, empty.size),
        (FType3::Reg, 0o644, 0)
    );
    let written = vfs.write(file, 2, b"text").await.unwrap();
    assert_eq!(written.count, 4);
    let full = vfs.getattr(file).unwrap();
    assert_changed(written.file_wcc, &empty, &full);
    let cut = bench.resize(file, 3).await.unwrap();
    assert_changed(cut, &full, &vfs.getattr(file).unwrap());
    let read = vfs.read(file, 1, 100).await.unwrap();
    assert_eq!((read.data.as_slice(), read.eof), (&b"\0t"[..], true));
    assert!(!vfs.read(file, 0, 2).await.unwrap().eof);
    assert_eq!(vfs.read(file, 9, 2).await.unwrap().data, b"");

    let found = vfs.lookup(bench.dir, "task").unwrap();
    assert_eq!((found.0, found.1.fileid), (file, file));
    let listed = vfs.readdir(bench.dir, 0).unwrap();
    let all: Vec<_> = listed
        .entries
        .iter()
        .map(|e| (e.name.as_str(), e.ino))
        .collect();
    assert_eq!(
        all,
        [(".", bench.dir), ("..", bench.shared), ("task", file)]
    );
    let last = listed.entries[1].cookie;
    let rest = vfs.readdir(bench.dir, last).unwrap();
    assert!(rest.eof && rest.entries.len() == 1);

    let dir_before = bench.dir_attr();
    let removed = vfs.remove(bench.dir, "task").await.unwrap();
    assert_changed(removed, &dir_before, &bench.dir_attr());
    assert_eq!(vfs.getattr(file), Err(NfsStat3::Stale));
    assert_eq!(
        vfs.lookup(bench.dir, "task").unwrap_err().0,
        NfsStat3::NoEnt
    );
    let gone = vfs.remove(bench.dir, "task").await.unwrap_err();
    assert_eq!(gone.0, NfsStat3::NoEnt);
    // Nothing of it was in the local store or is an edit.
    assert!(vfs.store().get_inode(bench.dir).unwrap().is_none());
    let entries = vfs.store().get_dirents(bench.shared).unwrap();
    assert!(!entries.contains_key("claims"));
}

#[tokio::test]
async fn the_directory_is_flat_and_takes_nothing_but_claims() {
    let bench = Bench::new();
    let (vfs, dir, shared) = (&bench.vfs, bench.dir, bench.shared);
    let (file, _) = bench.create("task", GUARDED).await.unwrap();
    let plain = vfs.create(shared, "plain", ANY).await.unwrap().ino;
    let attributes = SAttr3::default;
    let perm = NfsStat3::Perm;
    assert_eq!(vfs.mkdir(dir, "sub", attributes()).unwrap_err().0, perm);
    let link = vfs.symlink(dir, "link", "task", attributes());
    assert_eq!(link.unwrap_err().0, perm);
    for (from, to) in [(plain, dir), (file, shared), (file, dir)] {
        assert_eq!(vfs.link(from, to, "other").unwrap_err().0, perm);
    }
    for (from, to) in [
        ((dir, "task"), (dir, "other")),
        ((dir, "task"), (shared, "other")),
        ((shared, "plain"), (dir, "other")),
        ((shared, "claims"), (shared, "other")),
        ((shared, "plain"), (shared, "claims")),
    ] {
        let renamed = vfs.rename(from.0, from.1, to.0, to.1);
        assert_eq!(renamed.unwrap_err().0, perm, "{from:?} to {to:?}");
    }
    let longest = "n".repeat(CLAIM_NAME_BYTES_MAX);
    for name in [&longest[1..], &longest] {
        bench.create(name, GUARDED).await.unwrap();
    }
    for name in [&format!("{longest}n"), ".hidden", "a b", "ä", ".nfs0001"] {
        assert_eq!(bench.create(name, ANY).await, Err(perm), "{name}");
        assert_eq!(vfs.lookup(dir, name).unwrap_err().0, NfsStat3::NoEnt);
        assert_eq!(vfs.remove(dir, name).await.unwrap_err().0, NfsStat3::NoEnt);
    }
    // A file is not a directory.
    assert_eq!(vfs.lookup(file, "x").unwrap_err().0, NfsStat3::NotDir);
    assert_eq!(vfs.readdir(file, 0).unwrap_err().0, NfsStat3::NotDir);
    let inside = vfs.create(file, "x", ANY).await.unwrap_err();
    assert_eq!(inside.0, NfsStat3::NotDir);
    assert_eq!(vfs.rmdir(dir, "task").unwrap_err().0, NfsStat3::NotDir);
}

#[tokio::test]
async fn the_directory_itself_is_always_there() {
    let bench = Bench::new();
    let (vfs, dir, shared) = (&bench.vfs, bench.dir, bench.shared);
    assert_eq!(
        vfs.remove(shared, "claims").await.unwrap_err().0,
        NfsStat3::IsDir
    );
    assert_eq!(vfs.rmdir(shared, "claims").unwrap_err().0, NfsStat3::Perm);
    let exist = NfsStat3::Exist;
    let made = vfs.mkdir(shared, "claims", SAttr3::default());
    assert_eq!(made.unwrap_err().0, exist);
    let made = vfs.create(shared, "claims", GUARDED).await;
    assert_eq!(made.unwrap_err().0, exist);
    let made = vfs.create(shared, "claims", ANY).await;
    assert_eq!(made.unwrap_err().0, NfsStat3::IsDir);
    assert_eq!(vfs.read(dir, 0, 1).await.unwrap_err().0, NfsStat3::IsDir);
    assert_eq!(
        vfs.write(dir, 0, b"x").await.unwrap_err().0,
        NfsStat3::IsDir
    );
    assert_eq!(bench.resize(dir, 0).await, Err(NfsStat3::Inval));
    assert_eq!(vfs.lookup(dir, "..").unwrap().0, shared);
    let entries = vfs.readdir(shared, 0).unwrap().entries;
    let claims = entries.iter().filter(|entry| entry.name == "claims");
    assert_eq!(claims.map(|entry| entry.ino).collect::<Vec<_>>(), [dir]);
    // A directory of this name elsewhere is an ordinary one.
    let sub = vfs.mkdir(shared, "sub", SAttr3::default()).unwrap().ino;
    let other = vfs.mkdir(sub, "claims", SAttr3::default()).unwrap().ino;
    vfs.mkdir(other, "sub", SAttr3::default()).unwrap();
}

#[tokio::test]
async fn sizes_and_numbers_are_limited() {
    let bench = Bench::new();
    let (file, _) = bench.create("task", GUARDED).await.unwrap();
    let max = CLAIM_BYTES_MAX;
    for size in [max - 1, max] {
        let content = vec![7; size];
        bench.vfs.write(file, 0, &content).await.unwrap();
        bench.resize(file, 0).await.unwrap();
        bench.resize(file, size as u64).await.unwrap();
        assert_eq!(bench.vfs.getattr(file).unwrap().size, size as u64);
    }
    let too_large = Err(NfsStat3::FBig);
    let written = bench.vfs.write(file, 0, &vec![7; max + 1]).await;
    assert_eq!(written.map(drop).map_err(|(stat, _)| stat), too_large);
    assert_eq!(
        bench.resize(file, max as u64 + 1).await.map(drop),
        too_large
    );
    let sized = SAttr3 {
        size: Some(max as u64 + 1),
        ..SAttr3::default()
    };
    let created = bench.create("large", CreateHow3::Guarded(sized)).await;
    assert_eq!(created.map(drop), too_large);
    assert!(bench.vfs.lookup(bench.dir, "large").is_err());
    for number in 1..CLAIMS_PER_WORKSPACE_MAX {
        let name = format!("task-{number}");
        bench.create(&name, GUARDED).await.unwrap();
    }
    let more = bench.create("more", GUARDED).await;
    assert_eq!(more, Err(NfsStat3::DQuot));
}

#[tokio::test]
async fn modes_and_times_are_accepted_and_not_kept() {
    let bench = Bench::new();
    let (file, _) = bench.create("task", GUARDED).await.unwrap();
    let time = NfsTime3 {
        seconds: 1,
        nseconds: 999_999_999,
    };
    let set = |sattr| set_attributes(&bench.vfs, file, sattr);
    let before = bench.vfs.getattr(file).unwrap();
    let kept = SAttr3 {
        mode: Some(0o600),
        uid: Some(before.uid),
        gid: Some(before.gid),
        mtime: Some(Some(time)),
        atime: Some(None),
        size: None,
    };
    let wcc = set(kept).await.unwrap();
    assert_eq!(wcc.after, Some(before));
    let refused = set(SAttr3 {
        uid: Some(before.uid + 1),
        ..SAttr3::default()
    });
    assert_eq!(refused.await, Err(NfsStat3::Perm));
    let bad = NfsTime3 {
        nseconds: 1_000_000_000,
        ..time
    };
    let refused = set(SAttr3 {
        mtime: Some(Some(bad)),
        ..SAttr3::default()
    });
    assert_eq!(refused.await, Err(NfsStat3::Inval));
}

async fn set_attributes(vfs: &SpaceVfs, ino: u64, sattr: SAttr3) -> Result<WccData, NfsStat3> {
    let set = vfs.setattr(ino, sattr, None).await;
    set.map_err(|(stat, _)| stat)
}

#[tokio::test]
async fn a_claim_of_someone_else_can_only_be_read() {
    let bench = Bench::new();
    bench.claims.put_foreign("theirs", b"text");
    let (file, attr, _) = bench.vfs.lookup(bench.dir, "theirs").unwrap();
    assert_eq!(attr.size, 4);
    let allowed = |ino| bench.vfs.access(ino, access3::ALL_RW).unwrap().0;
    assert_eq!(allowed(file), access3::ALL_READ);
    assert_eq!(allowed(bench.dir), access3::ALL_RW);
    assert_eq!(bench.vfs.read(file, 0, 10).await.unwrap().data, b"text");
    let acces = NfsStat3::Acces;
    assert_eq!(bench.vfs.write(file, 0, b"x").await.unwrap_err().0, acces);
    assert_eq!(bench.resize(file, 0).await, Err(acces));
    let removed = bench.vfs.remove(bench.dir, "theirs").await;
    assert_eq!(removed.unwrap_err().0, acces);
}

#[tokio::test]
async fn without_the_store_the_claims_are_shown_and_nothing_changes() {
    let bench = Bench::new();
    let (file, _) = bench.create("task", GUARDED).await.unwrap();
    bench.claims.is_cut.store(true, Ordering::SeqCst);
    let io = NfsStat3::Io;
    assert_eq!(bench.create("other", GUARDED).await, Err(io));
    assert_eq!(bench.vfs.write(file, 0, b"x").await.unwrap_err().0, io);
    let removed = bench.vfs.remove(bench.dir, "task").await;
    assert_eq!(removed.unwrap_err().0, io);
    assert_eq!(bench.vfs.getattr(file).unwrap().size, 0);

    // A Space that has nobody to ask has an empty directory.
    let tmp = tempfile::tempdir().unwrap();
    let vfs = support::space(tmp.path(), "alone", Arc::new(OfflineChunkHydrator));
    let shared = vfs.lookup_rel_path("shared").unwrap().unwrap();
    let dir = vfs.lookup(shared, "claims").unwrap().0;
    assert_eq!(vfs.readdir(dir, 0).unwrap().entries.len(), 2);
    assert_eq!(vfs.create(dir, "task", GUARDED).await.unwrap_err().0, io);
    assert_eq!(vfs.remove(dir, "task").await.unwrap_err().0, io);
}

/// What is to succeed on one host only fails in `shared/` while the store cannot be reached.
#[tokio::test]
async fn changes_of_names_in_shared_fail_offline() {
    let bench = Bench::new();
    let (vfs, shared) = (&bench.vfs, bench.shared);
    let file = vfs.create(shared, "file", ANY).await.unwrap().ino;
    vfs.mkdir(shared, "sub", SAttr3::default()).unwrap();
    let workspace = WorkspaceName::new("dev").unwrap();
    vfs.activate_workspace_lease(&workspace).unwrap();
    let root = vfs.lookup_rel_path("ws/dev").unwrap().unwrap();
    vfs.set_online(false);
    let io = NfsStat3::Io;
    for how in [CreateHow3::Exclusive(*b"verifier"), GUARDED] {
        assert_eq!(vfs.create(shared, "new", how).await.unwrap_err().0, io);
    }
    assert_eq!(
        vfs.mkdir(shared, "new", SAttr3::default()).unwrap_err().0,
        io
    );
    let link = vfs.symlink(shared, "new", "file", SAttr3::default());
    assert_eq!(link.unwrap_err().0, io);
    assert_eq!(vfs.link(file, shared, "new").unwrap_err().0, io);
    assert_eq!(vfs.rename(shared, "file", shared, "new").unwrap_err().0, io);
    assert_eq!(vfs.remove(shared, "file").await.unwrap_err().0, io);
    assert_eq!(vfs.rmdir(shared, "sub").unwrap_err().0, io);
    // Everything else goes on, there and elsewhere.
    vfs.create(shared, "plain", ANY).await.unwrap();
    vfs.write(file, 0, b"text").await.unwrap();
    vfs.mkdir(root, "new", SAttr3::default()).unwrap();
    vfs.set_online(true);
    vfs.mkdir(shared, "new", SAttr3::default()).unwrap();
    vfs.remove(shared, "file").await.unwrap();
    vfs.rmdir(shared, "sub").unwrap();
}

#[tokio::test]
async fn a_client_claims_over_the_wire() {
    let dir = private_dir();
    for endpoint in endpoints(dir.path()) {
        let bench = Bench::new();
        let server = NfsServer::bind(endpoint, Arc::clone(&bench.vfs))
            .await
            .unwrap();
        let mut client = RpcClient::connect(server.address()).await;
        let root = client.mount("claims", &server).await;
        let shared = client.lookup(&root, "shared").await.1.unwrap();
        let claims = client.lookup(&shared, "claims").await.1.unwrap();
        let verifier = *b"verifier";
        let (status, file, _) = client.create_exclusive(&claims, "task", verifier).await;
        assert_eq!(status, 0);
        let file = file.unwrap();
        assert_eq!(client.write_file(&file, 0, b"mine").await.0, 0);
        assert_eq!(client.read_file(&file, 0, 10).await, (0, b"mine".to_vec()));
        let taken = client.create_exclusive(&claims, "task", *b"another.").await;
        assert_eq!(taken.0, NfsStat3::Exist as u32);
        assert_eq!(client.remove(&claims, "task").await, 0);
        assert_eq!(client.remove(&claims, "task").await, NfsStat3::NoEnt as u32);
        for number in 0..CLAIMS_PER_WORKSPACE_MAX {
            let name = format!("task-{number}");
            let made = client.create_exclusive(&claims, &name, verifier).await;
            assert_eq!(made.0, 0);
        }
        let more = client.create_exclusive(&claims, "more", verifier).await;
        assert_eq!(more.0, 69, "NFS3ERR_DQUOT");
        drop(client);
        server.shutdown().await;
    }
}
