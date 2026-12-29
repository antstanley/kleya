//! Who may use a mounted Space, when, and within which bounds, over every kind of endpoint.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use async_trait::async_trait;
use space_core::{
    limits::FILE_BYTES_MAX,
    model::{Blake3Digest, InodePayload, WorkspaceName},
    Result,
};
use space_nfs::{
    limits::NFS_CONNECTIONS_MAX,
    proto::{mount_proc, nfs_proc, NfsStat3, MOUNT_PROGRAM, NFS_PROGRAM},
    xdr::{XdrReader, XdrWriter},
    ChunkHydrator, FetchIntent, NfsEndpoint, NfsServer, NfsServerHandle, OfflineChunkHydrator,
    SpaceVfs,
};
use std::{fs, path::Path, sync::Arc, time::Duration};
use support::{endpoints, owner_uid, private_dir, space, Attrs, Cred, RpcClient};
use tokio::{io::AsyncReadExt, sync::Notify, time::timeout};

const NAME: &str = "docs";
/// Longest wait for something that has to happen.
const PATIENCE: Duration = Duration::from_secs(20);
const BAD_CRED: u32 = 1;
const TOO_WEAK: u32 = 5;

/// A served Space whose workspace `dev` holds `note.txt`.
struct Fixture {
    vfs: Arc<SpaceVfs>,
    server: NfsServerHandle,
    cli: RpcClient,
    root: Vec<u8>,
    ws: Vec<u8>,
    file: Vec<u8>,
}

async fn mounted(dir: &Path, endpoint: NfsEndpoint) -> Fixture {
    let vfs = space(dir, NAME, Arc::new(OfflineChunkHydrator));
    let dev = WorkspaceName::new("dev").unwrap();
    vfs.activate_workspace_lease(&dev).unwrap();
    let server = NfsServer::bind(endpoint, Arc::clone(&vfs)).await.unwrap();
    let mut cli = RpcClient::connect(server.address()).await;
    let root = cli.mount(NAME, &server).await;
    let ws_dir = cli.lookup(&root, "ws").await.1.unwrap();
    let ws = cli.lookup(&ws_dir, "dev").await.1.unwrap();
    let file = cli.create_unchecked(&ws, "note.txt").await.1.unwrap();
    assert_eq!(cli.write_file(&file, 0, b"private").await.0, 0);
    Fixture {
        vfs,
        server,
        cli,
        root,
        ws,
        file,
    }
}

/// Uids that are not the owner's.
fn strangers() -> Vec<u32> {
    let owner = owner_uid();
    let mut uids = vec![owner + 1];
    if owner != 0 {
        uids.push(0);
    }
    uids
}

/// Well-formed arguments of every `NFSv3` procedure except `NULL`, on `dir` and its file.
fn all_calls(dir: &[u8], file: &[u8]) -> Vec<(u32, Vec<u8>)> {
    let mut calls = calls_that_read(dir, file);
    calls.extend(calls_that_change(dir, file));
    calls
}

fn arguments(build: impl Fn(&mut XdrWriter)) -> Vec<u8> {
    let mut w = XdrWriter::new();
    build(&mut w);
    w.into_bytes()
}

/// A name in a directory.
fn named(dir: &[u8], name: &str) -> Vec<u8> {
    arguments(|w| {
        w.write_opaque(dir);
        w.write_string(name);
    })
}

fn with(mut head: Vec<u8>, build: impl Fn(&mut XdrWriter)) -> Vec<u8> {
    head.extend(arguments(build));
    head
}

/// The first 4 KiB of a file.
fn range(file: &[u8]) -> Vec<u8> {
    arguments(|w| {
        w.write_opaque(file);
        w.write_u64(0);
        w.write_u32(4_096);
    })
}

fn calls_that_read(dir: &[u8], file: &[u8]) -> Vec<(u32, Vec<u8>)> {
    let on_file = arguments(|w| w.write_opaque(file));
    let listing = arguments(|w| {
        w.write_opaque(dir);
        w.write_u64(0);
        w.write_u64(0);
        w.write_u32(4_096);
    });
    let access = with(on_file.clone(), |w| w.write_u32(0x3f));
    let listing_plus = with(listing.clone(), |w| w.write_u32(4_096));
    vec![
        (nfs_proc::GETATTR, on_file.clone()),
        (nfs_proc::LOOKUP, named(dir, "note.txt")),
        (nfs_proc::ACCESS, access),
        (nfs_proc::READLINK, on_file.clone()),
        (nfs_proc::READ, range(file)),
        (nfs_proc::READDIR, listing),
        (nfs_proc::READDIRPLUS, listing_plus),
        (nfs_proc::FSSTAT, on_file.clone()),
        (nfs_proc::FSINFO, on_file.clone()),
        (nfs_proc::PATHCONF, on_file),
    ]
}

fn calls_that_change(dir: &[u8], file: &[u8]) -> Vec<(u32, Vec<u8>)> {
    let none = Attrs::default();
    let on_file = arguments(|w| w.write_opaque(file));
    let new = || named(dir, "new");
    let set = with(on_file.clone(), |w| {
        none.encode(w);
        w.write_bool(false);
    });
    let write = with(range(file), |w| {
        w.write_u32(2);
        w.write_opaque(b"tampered");
    });
    let create = with(new(), |w| {
        w.write_u32(0);
        none.encode(w);
    });
    let link_to_etc = with(new(), |w| {
        none.encode(w);
        w.write_string("/etc");
    });
    let rename = with(named(dir, "note.txt"), |w| {
        w.write_opaque(dir);
        w.write_string("moved");
    });
    let link = with(on_file, |w| {
        w.write_opaque(dir);
        w.write_string("new");
    });
    vec![
        (nfs_proc::SETATTR, set),
        (nfs_proc::WRITE, write),
        (nfs_proc::CREATE, create),
        (nfs_proc::MKDIR, with(new(), |w| none.encode(w))),
        (nfs_proc::SYMLINK, link_to_etc),
        (nfs_proc::MKNOD, with(new(), |w| w.write_u32(7))),
        (nfs_proc::REMOVE, named(dir, "note.txt")),
        (nfs_proc::RMDIR, named(dir, "note.txt")),
        (nfs_proc::RENAME, rename),
        (nfs_proc::LINK, link),
        (nfs_proc::COMMIT, range(file)),
    ]
}

/// Whether the procedure that does nothing succeeds.
async fn answers_null(cli: &mut RpcClient) -> bool {
    let result = cli.call(NFS_PROGRAM, nfs_proc::NULL, &[]).await;
    result.is_empty()
}

const fn is_metadata(proc_num: u32) -> bool {
    matches!(proc_num, 1 | 18 | 19 | 20)
}

#[tokio::test]
async fn the_export_token_mounts_once_and_nothing_else_does() {
    let dir = private_dir();
    for (index, endpoint) in endpoints(dir.path()).into_iter().enumerate() {
        let state = dir.path().join(format!("state-{index}"));
        let vfs = space(&state, NAME, Arc::new(OfflineChunkHydrator));
        let server = NfsServer::bind(endpoint, vfs).await.unwrap();
        let token = server.export_token().to_owned();
        assert_eq!(token.len(), 32);
        assert!(token
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
        let mut cli = RpcClient::connect(server.address()).await;
        let last = if token.ends_with('0') { '1' } else { '0' };
        for path in [
            format!("/{NAME}/{}{last}", &token[..31]),
            format!("/{NAME}/{}", &token[..31]),
            format!("/{NAME}/{token}0"),
            format!("/{NAME}/"),
            format!("/{NAME}"),
            format!("/other/{token}"),
            format!("/{token}"),
            String::new(),
            "x".repeat(2_000),
        ] {
            assert_eq!(cli.mnt(&path).await.0, NfsStat3::Acces as u32, "{path}");
        }
        let path = format!("/{NAME}/{token}");
        refuse_other_mounters(&mut cli, &path).await;

        cli.cred = Cred::Sys(0);
        assert_eq!(cli.mnt(&path).await.0, 0, "refusals used the token up");
        for uid in [0, owner_uid()] {
            cli.cred = Cred::Sys(uid);
            assert_eq!(cli.mnt(&path).await.0, NfsStat3::Acces as u32);
        }
        // Neither list names the Space, and unmounting has nothing to do.
        for (proc_num, expected) in [
            (mount_proc::DUMP, [0; 4].as_slice()),
            (mount_proc::EXPORT, &[0; 4]),
            (mount_proc::UMNT, &[]),
            (mount_proc::UMNTALL, &[]),
        ] {
            let mut w = XdrWriter::new();
            w.write_string(&path);
            let reply = cli.call(MOUNT_PROGRAM, proc_num, &w.into_bytes()).await;
            assert_eq!(reply, expected);
        }
        server.activate().await.unwrap();
        server.shutdown().await;
    }
}

async fn refuse_other_mounters(cli: &mut RpcClient, path: &str) {
    let mut w = XdrWriter::new();
    w.write_string(path);
    let args = w.into_bytes();
    cli.cred = Cred::Sys(owner_uid() + 1);
    assert_eq!(cli.mnt(path).await.0, NfsStat3::Acces as u32);
    for (cred, reason) in [
        (Cred::Raw(0, Vec::new()), TOO_WEAK),
        (Cred::Raw(1, vec![0; 8]), BAD_CRED),
    ] {
        cli.cred = cred;
        let denied = cli.call_denied(MOUNT_PROGRAM, mount_proc::MNT, &args).await;
        assert_eq!(denied, reason);
    }
}

#[tokio::test]
async fn only_what_a_mount_command_needs_is_answered_before_it_ends() {
    let dir = private_dir();
    for (index, endpoint) in endpoints(dir.path()).into_iter().enumerate() {
        let state = dir.path().join(format!("state-{index}"));
        let vfs = space(&state, NAME, Arc::new(OfflineChunkHydrator));
        let server = NfsServer::bind(endpoint, vfs).await.unwrap();
        assert!(server.activate().await.is_err(), "nothing was mounted yet");
        let mut cli = RpcClient::connect(server.address()).await;
        let path = format!("/{NAME}/{}", server.export_token());
        let root = cli.mnt(&path).await.1.unwrap();
        for uid in [owner_uid(), 0] {
            cli.cred = Cred::Sys(uid);
            for (proc_num, args) in all_calls(&root, &root) {
                let expected = if is_metadata(proc_num) { 0 } else { 10_008 };
                assert_eq!(cli.status(proc_num, &args).await, expected, "{proc_num}");
            }
        }
        assert!(answers_null(&mut cli).await);

        cli.cred = Cred::Sys(owner_uid());
        server.activate().await.unwrap();
        assert!(
            server.activate().await.is_err(),
            "a server is activated once"
        );
        assert_eq!(cli.lookup(&root, "ws").await.0, 0);
        server.shutdown().await;
    }
}

/// As macOS does it: the kernel asks for the mount as root, and goes on as the mounting user.
#[tokio::test]
async fn a_mount_of_another_user_fails_and_leaves_the_token_to_the_owner() {
    let dir = private_dir();
    for (index, endpoint) in endpoints(dir.path()).into_iter().enumerate() {
        let state = dir.path().join(format!("state-{index}"));
        let vfs = space(&state, NAME, Arc::new(OfflineChunkHydrator));
        let server = NfsServer::bind(endpoint, vfs).await.unwrap();
        let path = format!("/{NAME}/{}", server.export_token());
        let mut cli = RpcClient::connect(server.address()).await;
        let refused = NfsStat3::Acces as u32;
        for metadata in [1, 18, 19, 20] {
            cli.cred = Cred::Sys(0);
            let root = cli.mnt(&path).await.1.unwrap();
            cli.cred = Cred::Sys(owner_uid() + 1);
            for (proc_num, args) in all_calls(&root, &root) {
                if proc_num == metadata {
                    assert_eq!(cli.status(proc_num, &args).await, refused);
                }
            }
            assert!(server.activate().await.is_err(), "nobody has mounted it");
        }

        cli.cred = Cred::Sys(0);
        let root = cli.mnt(&path).await.1.unwrap();
        cli.cred = Cred::Sys(owner_uid());
        let args = arguments(|w| w.write_opaque(&root));
        assert_eq!(cli.status(nfs_proc::GETATTR, &args).await, 0);
        // From here on the mount is the owner's, whoever else asks.
        cli.cred = Cred::Sys(owner_uid() + 1);
        for (proc_num, args) in all_calls(&root, &root) {
            let expected = if is_metadata(proc_num) {
                refused
            } else {
                10_008
            };
            assert_eq!(cli.status(proc_num, &args).await, expected, "{proc_num}");
        }
        cli.cred = Cred::Sys(0);
        assert_eq!(cli.mnt(&path).await.0, refused, "the token is used up");
        server.activate().await.unwrap();
        cli.cred = Cred::Sys(owner_uid());
        assert_eq!(cli.lookup(&root, "ws").await.0, 0);
        server.shutdown().await;
    }
}

#[tokio::test]
async fn other_users_and_root_get_attributes_and_nothing_else() {
    let dir = private_dir();
    for (index, endpoint) in endpoints(dir.path()).into_iter().enumerate() {
        let state = dir.path().join(format!("state-{index}"));
        let mut space = mounted(&state, endpoint).await;
        let cli = &mut space.cli;
        for uid in strangers() {
            cli.cred = Cred::Sys(uid);
            for (proc_num, args) in all_calls(&space.ws, &space.file) {
                let stat = cli.status(proc_num, &args).await;
                let allowed = is_metadata(proc_num) || proc_num == nfs_proc::ACCESS;
                let expected = if allowed { 0 } else { NfsStat3::Acces as u32 };
                assert_eq!(stat, expected, "uid {uid}, procedure {proc_num}");
                if proc_num == nfs_proc::ACCESS {
                    let body = cli.call(NFS_PROGRAM, proc_num, &args).await;
                    assert!(body.ends_with(&[0; 4]), "some access was granted");
                }
            }
        }
        for (cred, reason) in [
            (Cred::Raw(0, Vec::new()), TOO_WEAK),
            (Cred::Raw(6, vec![0; 20]), TOO_WEAK),
            (Cred::Raw(1, vec![0; 12]), BAD_CRED),
            (Cred::Raw(1, Vec::new()), BAD_CRED),
        ] {
            cli.cred = cred;
            for (proc_num, args) in all_calls(&space.ws, &space.file) {
                let denied = cli.call_denied(NFS_PROGRAM, proc_num, &args).await;
                assert_eq!(denied, reason, "procedure {proc_num}");
            }
            assert!(answers_null(cli).await);
        }
        cli.cred = Cred::Sys(owner_uid());
        assert_eq!(
            cli.read_file(&space.file, 0, 100).await,
            (0, b"private".to_vec())
        );
        for name in ["new", "moved"] {
            let found = cli.lookup(&space.ws, name).await.0;
            assert_eq!(found, NfsStat3::NoEnt as u32);
        }
        space.server.shutdown().await;
    }
}

#[tokio::test]
async fn ownership_is_fixed_and_setuid_and_setgid_are_cleared() {
    let dir = private_dir();
    let mut space = mounted(dir.path(), endpoints(dir.path()).remove(0)).await;
    let cli = &mut space.cli;
    let before = cli.getattr(&space.file).await;
    assert_eq!(before.uid, owner_uid());
    let mode = |mode| Attrs {
        mode: Some(mode),
        ..Attrs::default()
    };

    assert_eq!(cli.setattr(&space.file, &mode(0o7755)).await, 0);
    assert_eq!(cli.getattr(&space.file).await.mode, 0o1755);
    for changed in [
        Attrs {
            uid: Some(before.uid + 1),
            size: Some(1),
            ..mode(0o600)
        },
        Attrs {
            gid: Some(before.gid + 1),
            ..mode(0o600)
        },
    ] {
        let refused = cli.setattr(&space.file, &changed).await;
        assert_eq!(refused, NfsStat3::Perm as u32);
        let after = cli.getattr(&space.file).await;
        assert_eq!((after.mode, after.size), (0o1755, before.size));
    }
    let same = Attrs {
        uid: Some(before.uid),
        gid: Some(before.gid),
        ..mode(0o640)
    };
    assert_eq!(cli.setattr(&space.file, &same).await, 0);
    assert_eq!(cli.getattr(&space.file).await.mode, 0o640);

    let foreign = Attrs {
        uid: Some(before.uid + 1),
        gid: Some(before.gid + 1),
        ..mode(0o6711)
    };
    let created = cli
        .create_with(&space.ws, "tool", &foreign)
        .await
        .1
        .unwrap();
    let mut w = XdrWriter::new();
    w.write_opaque(&space.ws);
    w.write_string("dir");
    foreign.encode(&mut w);
    assert_eq!(cli.status(nfs_proc::MKDIR, &w.into_bytes()).await, 0);
    let directory = cli.lookup(&space.ws, "dir").await.1.unwrap();
    for handle in [created, directory] {
        let found = cli.getattr(&handle).await;
        assert_eq!((found.uid, found.gid), (before.uid, before.gid));
        assert_eq!(found.mode, 0o711);
    }
    space.server.shutdown().await;
}

#[tokio::test]
async fn no_procedure_makes_a_file_larger_than_the_bound() {
    let dir = private_dir();
    let mut space = mounted(dir.path(), endpoints(dir.path()).remove(0)).await;
    let cli = &mut space.cli;
    let sized = |size| Attrs {
        size: Some(size),
        ..Attrs::default()
    };
    let too_big = NfsStat3::FBig as u32;

    for size in [FILE_BYTES_MAX - 1, FILE_BYTES_MAX] {
        assert_eq!(cli.setattr(&space.file, &sized(size)).await, 0);
        assert_eq!(cli.getattr(&space.file).await.size, size);
        let name = format!("sized-{size}");
        let (stat, handle) = cli.create_with(&space.ws, &name, &sized(size)).await;
        assert_eq!(stat, 0);
        assert_eq!(cli.getattr(&handle.unwrap()).await.size, size);
    }
    assert_eq!(cli.setattr(&space.file, &sized(7)).await, 0);
    for size in [FILE_BYTES_MAX + 1, u64::MAX] {
        let attrs = Attrs {
            mode: Some(0o600),
            ..sized(size)
        };
        assert_eq!(cli.setattr(&space.file, &attrs).await, too_big);
        assert_eq!(cli.create_with(&space.ws, "huge", &attrs).await.0, too_big);
        assert_eq!(
            cli.create_with(&space.ws, "note.txt", &attrs).await.0,
            too_big
        );
    }
    let unchanged = cli.getattr(&space.file).await;
    assert_eq!(unchanged.size, 7);
    assert_ne!(unchanged.mode, 0o600);
    assert_eq!(
        cli.lookup(&space.ws, "huge").await.0,
        NfsStat3::NoEnt as u32
    );

    for offset in [FILE_BYTES_MAX, u64::MAX - 1, u64::MAX] {
        assert_eq!(cli.write_file(&space.file, offset, b"xy").await.0, too_big);
    }
    assert_eq!(
        cli.write_file(&space.file, FILE_BYTES_MAX - 1, b"xy")
            .await
            .0,
        too_big
    );
    assert_eq!(cli.getattr(&space.file).await.size, 7);
    for end in [FILE_BYTES_MAX - 1, FILE_BYTES_MAX] {
        assert_eq!(cli.write_file(&space.file, end - 2, b"xy").await.0, 0);
        assert_eq!(cli.getattr(&space.file).await.size, end);
    }

    // The file has one extent at each end, and shrinking it removes exactly those two.
    let extents = || fs::read_dir(space.vfs.store().upper_dir()).unwrap().count();
    assert_eq!(extents(), 2);
    let started = std::time::Instant::now();
    assert_eq!(cli.setattr(&space.file, &sized(0)).await, 0);
    assert_eq!(extents(), 0);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "every extent was visited"
    );
    space.server.shutdown().await;
}

#[tokio::test]
async fn sixteen_connections_are_served_and_the_next_is_closed() {
    let dir = private_dir();
    for (index, endpoint) in endpoints(dir.path()).into_iter().enumerate() {
        let state = dir.path().join(format!("state-{index}"));
        let mut space = mounted(&state, endpoint).await;
        let mut others = Vec::new();
        for _ in 1..NFS_CONNECTIONS_MAX {
            let mut cli = RpcClient::connect(space.server.address()).await;
            assert_eq!(cli.fsstat(&space.root).await, 0);
            others.push(cli);
        }
        assert_eq!(others.len(), 15);
        let mut surplus = RpcClient::connect(space.server.address()).await;
        assert!(surplus
            .exchange(NFS_PROGRAM, nfs_proc::NULL, &[])
            .await
            .is_none());
        assert_eq!(space.cli.fsstat(&space.root).await, 0);

        // A closed connection makes room for another.
        drop(others.pop());
        timeout(PATIENCE, async {
            loop {
                let mut cli = RpcClient::connect(space.server.address()).await;
                if cli
                    .exchange(NFS_PROGRAM, nfs_proc::NULL, &[])
                    .await
                    .is_some()
                {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        space.server.shutdown().await;
    }
}

/// Hydrator that never answers, and tells when it is asked.
struct SilentPeer {
    asked: Arc<Notify>,
}

#[async_trait]
impl ChunkHydrator for SilentPeer {
    async fn fetch_chunk(&self, _: &Blake3Digest, _: &FetchIntent) -> Result<Option<Vec<u8>>> {
        self.asked.notify_one();
        std::future::pending().await
    }
}

#[tokio::test]
async fn a_revoked_server_answers_stale_and_ends_cold_reads() {
    let dir = private_dir();
    for (index, endpoint) in endpoints(dir.path()).into_iter().enumerate() {
        let asked = Arc::new(Notify::new());
        let state = dir.path().join(format!("state-{index}"));
        let peer = SilentPeer {
            asked: Arc::clone(&asked),
        };
        let vfs = space(&state, NAME, Arc::new(peer));
        let blake3 = Blake3Digest::hash(b"elsewhere");
        let payload = InodePayload::SingleChunk { blake3 };
        vfs.seed_remote_file("artifacts/cold.bin", 0o444, 9, payload, None, true)
            .unwrap();
        let server = NfsServer::bind(endpoint, Arc::clone(&vfs)).await.unwrap();
        let mut cli = RpcClient::connect(server.address()).await;
        let root = cli.mount(NAME, &server).await;
        let artifacts = cli.lookup(&root, "artifacts").await.1.unwrap();
        let cold = cli.lookup(&artifacts, "cold.bin").await.1.unwrap();

        let read = tokio::spawn(async move {
            let stat = cli.read_file(&cold, 0, 9).await.0;
            (cli, stat)
        });
        timeout(PATIENCE, asked.notified()).await.unwrap();
        timeout(PATIENCE, server.revoke()).await.unwrap();
        let (mut cli, stat) = timeout(PATIENCE, read).await.unwrap().unwrap();
        assert_eq!(stat, NfsStat3::Stale as u32);
        for (proc_num, args) in all_calls(&root, &root) {
            let stat = cli.status(proc_num, &args).await;
            assert_eq!(stat, NfsStat3::Stale as u32, "procedure {proc_num}");
        }
        assert!(answers_null(&mut cli).await);
        assert!(server.activate().await.is_err());
        // The server has let go of the stored data.
        assert_eq!(Arc::strong_count(&vfs), 1);
        server.shutdown().await;
    }
}

#[tokio::test]
async fn shutdown_closes_every_connection_and_the_listener() {
    let dir = private_dir();
    for (index, endpoint) in endpoints(dir.path()).into_iter().enumerate() {
        let state = dir.path().join(format!("state-{index}"));
        let mut space = mounted(&state, endpoint).await;
        let address = space.server.address().clone();
        let mut idle = RpcClient::connect(&address).await;
        assert_eq!(idle.fsstat(&space.root).await, 0);
        timeout(PATIENCE, space.server.shutdown()).await.unwrap();
        for cli in [&mut space.cli, &mut idle] {
            let mut rest = Vec::new();
            let end = timeout(PATIENCE, cli.stream.read_to_end(&mut rest)).await;
            assert!(matches!(end.unwrap(), Ok(0) | Err(_)));
        }
        let refused = match &address {
            #[cfg(target_os = "linux")]
            space_nfs::NfsAddress::Tcp(at) => tokio::net::TcpStream::connect(at).await.is_err(),
            space_nfs::NfsAddress::Unix(path) => !path.exists(),
        };
        assert!(refused);
        assert_eq!(Arc::strong_count(&space.vfs), 1);
    }
}

#[tokio::test]
async fn fsinfo_and_pathconf_tell_the_limits() {
    let dir = private_dir();
    let mut space = mounted(dir.path(), endpoints(dir.path()).remove(0)).await;
    let mut w = XdrWriter::new();
    w.write_opaque(&space.root);
    let args = w.into_bytes();
    let info = space.cli.call(NFS_PROGRAM, nfs_proc::FSINFO, &args).await;
    // The largest file size precedes the 12 bytes of time precision and properties.
    let at = info.len() - 20;
    let mut r = XdrReader::new(&info[at..]);
    assert_eq!(r.read_u64().unwrap(), FILE_BYTES_MAX);
    let conf = space.cli.call(NFS_PROGRAM, nfs_proc::PATHCONF, &args).await;
    // `chown_restricted` precedes two flags about letter case.
    assert_eq!(conf[conf.len() - 12..conf.len() - 8], [0, 0, 0, 1]);
    space.server.shutdown().await;
}

/// Linux takes mounts of one port with the same id for one, and shares their caches and errors.
#[tokio::test]
async fn each_server_has_a_file_system_id_of_its_own() {
    let (state, sockets) = (private_dir(), private_dir());
    let vfs = space(state.path(), NAME, Arc::new(OfflineChunkHydrator));
    let mut ids = Vec::new();
    for name in ["first", "second"] {
        let endpoint = NfsEndpoint::UnixSocket(sockets.path().join(name));
        let server = NfsServer::bind(endpoint, Arc::clone(&vfs)).await.unwrap();
        let mut cli = RpcClient::connect(server.address()).await;
        let root = cli.mount(NAME, &server).await;
        let ws = cli.lookup(&root, "ws").await.1.unwrap();
        let (of_root, of_ws) = (cli.getattr(&root).await, cli.getattr(&ws).await);
        // A client takes another id within a mount for another file system.
        assert_eq!(of_root.fsid, of_ws.fsid);
        assert_ne!(of_root.fsid, 0);
        ids.push(of_root.fsid);
        server.shutdown().await;
    }
    assert_ne!(ids[0], ids[1], "the same Space, served again");
}
