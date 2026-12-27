//! What a power failure takes of a mix of attribute files of macOS and files of the user.

use super::*;
use crate::storage::disk::power::{Dice, Recording};
use space_core::attribute_files::ATTRIBUTE_MAGIC;
use std::collections::BTreeMap;

/// Size of the files that the kernel of macOS makes, in bytes.
const ATTRIBUTES_BYTES: usize = 4_096;
const CHANGES: usize = 220;
const FAILURES: usize = 200;
const KEY: [u8; 32] = [1; 32];

/// Files of a directory by name.
type Files = BTreeMap<String, Vec<u8>>;

struct Client {
    ctx: Arc<ServerCtx>,
    vfs: Arc<SpaceVfs>,
    dir: u64,
}

impl Client {
    async fn new(dir: &std::path::Path) -> Self {
        // The database has another name until the store is complete.
        drop(context(dir));
        let ctx = context(dir);
        ctx.served.write().await.phase = Phase::Active;
        let vfs = Arc::clone(ctx.served.read().await.vfs.as_ref().unwrap());
        vfs.store().sync_only_when_asked();
        let dir = vfs.lookup_rel_path("shared").unwrap().unwrap();
        Self { ctx, vfs, dir }
    }

    async fn call(&self, proc_num: u32, args: XdrWriter) {
        let args = args.into_bytes();
        let call = RpcCall {
            xid: 1,
            prog: NFS_PROGRAM,
            vers: NFS_V3,
            proc_num,
            cred: Credential::Sys { uid: 1_000 },
            args: &args,
        };
        let connection = Connection::without_places();
        let reply = handle_authorized_nfs(&self.ctx, &connection, &call).await;
        assert_eq!(nfs_status(&reply), Some(NfsStat3::Ok as u32), "{proc_num}");
    }

    fn at(&self, name: &str) -> XdrWriter {
        let mut w = XdrWriter::new();
        w.write_opaque(&self.ctx.handles.encode(self.dir));
        w.write_string(name);
        w
    }

    fn handle(&self, name: &str) -> XdrWriter {
        let ino = self.vfs.lookup_rel_path(&format!("shared/{name}"));
        let mut w = XdrWriter::new();
        w.write_opaque(&self.ctx.handles.encode(ino.unwrap().unwrap()));
        w
    }

    /// Create a file, or make it empty.
    async fn create(&self, name: &str) {
        let mut w = self.at(name);
        // UNCHECKED, with no mode, owner or group, and the size 0.
        for word in [0, 0, 0, 0, 1, 0, 0, 0, 0] {
            w.write_u32(word);
        }
        self.call(nfs_proc::CREATE, w).await;
    }

    async fn write(&self, name: &str, offset: u64, data: &[u8]) {
        let mut w = self.handle(name);
        w.write_u64(offset);
        w.write_u32(u32::try_from(data.len()).unwrap());
        w.write_u32(UNSTABLE);
        w.write_opaque(data);
        self.call(nfs_proc::WRITE, w).await;
    }

    async fn commit(&self, name: &str) {
        let mut w = self.handle(name);
        w.write_u64(0);
        w.write_u32(0);
        self.call(nfs_proc::COMMIT, w).await;
    }

    async fn rename(&self, from: &str, to: &str) {
        let mut w = self.at(from);
        w.write_opaque(&self.ctx.handles.encode(self.dir));
        w.write_string(to);
        self.call(nfs_proc::RENAME, w).await;
    }

    async fn remove(&self, name: &str) {
        self.call(nfs_proc::REMOVE, self.at(name)).await;
    }
}

fn files(store: &EncryptedLocalStore, dir: u64) -> Files {
    let entries = store.get_dirents(dir).unwrap().into_iter();
    let read = entries.map(|(name, ino)| {
        let size = store.get_inode(ino).unwrap().unwrap().size;
        let content = store.read_upper_range(ino, 0, usize::MAX, size);
        (name, content.unwrap())
    });
    read.collect()
}

/// What the client was told, and what it found after each of its calls.
struct History {
    states: Vec<Files>,
    /// Moment, and number of calls that a failure from then on does not take.
    promises: Vec<(usize, usize)>,
}

/// Every call that changes something of the user is kept once it is answered. A failure takes
/// whole calls from the end, so nothing of the user is lost by what is not promised for the
/// attributes.
#[tokio::test]
async fn a_power_failure_takes_attributes_and_nothing_else_that_was_promised() {
    let dir = tempfile::tempdir().unwrap();
    let client = Client::new(dir.path()).await;
    let store = Arc::clone(client.vfs.store());
    store.sync().unwrap();
    let recording = Recording::of_store(dir.path());
    let now = || files(&store, client.dir);
    let mut dice = Dice::new(5);
    let mut history = History {
        states: vec![now()],
        promises: vec![(0, 0)],
    };
    let mut attributes = vec![0; ATTRIBUTES_BYTES];
    attributes[..4].copy_from_slice(&ATTRIBUTE_MAGIC);
    for number in 0..CHANGES {
        let user = [
            format!("f{}", dice.below(2)),
            format!("._u{}", dice.below(2)),
        ];
        let user = &user[dice.below(2)];
        let other = format!("._f{}", dice.below(3));
        let mut note = |is_promised: bool| {
            history.states.push(now());
            if is_promised {
                let promise = (recording.moment(), history.states.len() - 1);
                history.promises.push(promise);
            }
        };
        attributes[4..12].copy_from_slice(&number.to_be_bytes());
        match dice.below(6) {
            0 | 1 => {
                let was_of_user = now().get(&other).is_some_and(|it| it.starts_with(b"user"));
                client.create(&other).await;
                note(was_of_user);
                client.write(&other, 0, &attributes).await;
                note(false);
                client.commit(&other).await;
                note(false);
            }
            // Not from the beginning, so that the file begins with zeros for a moment.
            2 | 3 => {
                let content = format!("user {number}");
                client.create(user).await;
                note(false);
                client.write(user, 4, &content.as_bytes()[4..]).await;
                note(false);
                client.write(user, 0, content.as_bytes()).await;
                note(false);
                client.commit(user).await;
                note(true);
            }
            // The user's own file gets the name of an attribute file.
            4 => {
                let source = format!("source{number}");
                client.create(&source).await;
                note(true);
                client
                    .write(&source, 0, format!("user {number}").as_bytes())
                    .await;
                note(false);
                client.rename(&source, &other).await;
                note(true);
            }
            _ => {
                let Some((name, content)) = now().into_iter().nth(dice.below(4)) else {
                    continue;
                };
                client.remove(&name).await;
                note(content.starts_with(b"user"));
            }
        }
    }
    let end = recording.moment();
    let mut lost = 0;
    for _ in 0..FAILURES {
        let moment = dice.below(end + 1);
        let after = tempfile::tempdir().unwrap();
        recording.fail_at(moment, &mut dice, after.path());
        let store = EncryptedLocalStore::open(after.path(), KEY, 1_024).unwrap();
        let found = files(&store, client.dir);
        let kept = history.promises.iter().rev().find(|(at, _)| *at <= moment);
        let kept = kept.unwrap().1;
        let at = history.states[kept..].iter().position(|it| *it == found);
        assert!(
            at.is_some(),
            "a promised change is lost at {moment}: {found:?}"
        );
        lost += usize::from(at == Some(0) && history.states.get(kept + 1).is_some());
    }
    assert!(lost > 0, "no failure has lost anything");
    // Otherwise the attribute files have been promised, too.
    assert!(history.states.len() > history.promises.len() * 2);
}
