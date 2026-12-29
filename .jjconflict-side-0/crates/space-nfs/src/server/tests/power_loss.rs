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
struct History<'a> {
    client: &'a Client,
    recording: &'a Recording,
    states: Vec<Files>,
    /// Moment, and number of calls that a failure from then on does not take.
    promises: Vec<(usize, usize)>,
}

impl History<'_> {
    fn now(&self) -> Files {
        files(self.client.vfs.store(), self.client.dir)
    }

    /// Note what the last call has left, and whether its answer was a promise.
    fn note(&mut self, is_promised: bool) {
        self.states.push(self.now());
        if is_promised {
            let promise = (self.recording.moment(), self.states.len() - 1);
            self.promises.push(promise);
        }
    }

    /// What macOS does to the attributes `name` of a file.
    async fn set_attributes(&mut self, name: &str, number: usize) {
        let mut attributes = vec![0; ATTRIBUTES_BYTES];
        attributes[..4].copy_from_slice(&ATTRIBUTE_MAGIC);
        attributes[4..12].copy_from_slice(&number.to_be_bytes());
        let was_of_user = is_of_user(self.now().get(name));
        self.client.create(name).await;
        self.note(was_of_user);
        self.client.write(name, 0, &attributes).await;
        self.note(false);
        self.client.commit(name).await;
        self.note(false);
    }

    /// Not from the beginning, so that the file begins with zeros for a moment.
    async fn write(&mut self, name: &str, content: &str) {
        self.client.create(name).await;
        self.note(false);
        self.client.write(name, 4, &content.as_bytes()[4..]).await;
        self.note(false);
        self.client.write(name, 0, content.as_bytes()).await;
        self.note(false);
        self.client.commit(name).await;
        self.note(true);
    }

    /// Write a file, and give it the name `name` then.
    async fn replace(&mut self, name: &str, content: &str) {
        self.client.create("new").await;
        self.note(true);
        self.client.write("new", 0, content.as_bytes()).await;
        self.note(false);
        self.client.rename("new", name).await;
        self.note(true);
    }

    async fn remove(&mut self, index: usize) {
        if let Some((name, content)) = self.now().into_iter().nth(index) {
            self.client.remove(&name).await;
            self.note(is_of_user(Some(&content)));
        }
    }
}

fn is_of_user(content: Option<&Vec<u8>>) -> bool {
    content.is_some_and(|content| content.starts_with(b"user"))
}

/// Every call that changes something of the user is kept once it is answered. A failure takes
/// whole calls from the end, so nothing of the user is lost by what is not promised for the
/// attributes.
#[tokio::test]
async fn a_power_failure_takes_attributes_and_nothing_else_that_was_promised() {
    let dir = tempfile::tempdir().unwrap();
    let client = Client::new(dir.path()).await;
    client.vfs.store().sync().unwrap();
    let recording = Recording::of_store(dir.path());
    let mut dice = Dice::new(5);
    let mut history = History {
        client: &client,
        recording: &recording,
        states: vec![Files::new()],
        promises: vec![(0, 0)],
    };
    assert_eq!(history.now(), Files::new());
    for number in 0..CHANGES {
        // Some files of the user have names of attribute files, and some of those are both in turn.
        let attributes = format!("._f{}", dice.below(3));
        let content = format!("user {number}");
        match dice.below(6) {
            0 | 1 => history.set_attributes(&attributes, number).await,
            2 => {
                history
                    .write(&format!("f{}", dice.below(2)), &content)
                    .await;
            }
            3 => {
                history
                    .write(&format!("._u{}", dice.below(2)), &content)
                    .await;
            }
            4 => history.replace(&attributes, &content).await,
            _ => history.remove(dice.below(4)).await,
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
        assert!(at.is_some(), "a promise is broken at {moment}: {found:?}");
        lost += usize::from(at == Some(0) && kept + 1 < history.states.len());
    }
    assert!(lost > 0, "no failure has lost anything");
    // Otherwise the attribute files have been promised, too.
    assert!(history.states.len() > history.promises.len() * 2);
}
