use super::*;
use crate::{
    flights::{ColdReadPolicy, OfflineChunkHydrator},
    proto::{SAttr3, WccData},
    storage::{EncryptedLocalStore, StoredInode},
};
use async_trait::async_trait;
use space_core::{model::SpaceName, SpaceError};
use std::sync::Mutex;

const GUARDED: CreateHow3 = CreateHow3::Guarded(SAttr3 {
    mode: Some(0o600),
    uid: None,
    gid: None,
    size: None,
    atime: None,
    mtime: None,
});
const NOTE: &str = "test/note";
const NOTHING: fn(&mut StoreTx<'_>) -> Result<()> = |_| Ok(());

/// Notes what it is asked, and refuses all of it.
#[derive(Default)]
struct Refusing(Mutex<Vec<NameCall>>);

#[async_trait]
impl NameStore for Refusing {
    async fn change(&self, call: NameCall) -> NameReply {
        let reply = call.refused(NfsStat3::Perm);
        self.0.lock().unwrap().push(call);
        reply
    }
}

struct Bench {
    _dir: tempfile::TempDir,
    store: Arc<Refusing>,
    vfs: SpaceVfs,
}

impl Bench {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let local = EncryptedLocalStore::open(dir.path(), [7; 32], 1 << 20).unwrap();
        let store = Arc::new(Refusing::default());
        let vfs = SpaceVfs::new(
            SpaceName::new("names").unwrap(),
            Arc::new(local),
            Arc::new(OfflineChunkHydrator),
            ColdReadPolicy::default(),
        );
        let names = Arc::clone(&store) as Arc<dyn NameStore>;
        Self {
            _dir: dir,
            store,
            vfs: vfs.unwrap().with_name_store(names),
        }
    }

    fn at(&self, path: &str) -> NameAt {
        let (dir, name) = path.rsplit_once('/').unwrap();
        NameAt {
            dir: self.ino(dir).unwrap(),
            name: name.to_owned(),
        }
    }

    fn ino(&self, path: &str) -> Option<u64> {
        self.vfs.lookup_rel_path(path).unwrap()
    }

    fn inode(&self, path: &str) -> StoredInode {
        let ino = self.ino(path).unwrap();
        self.vfs.store.get_inode(ino).unwrap().unwrap()
    }

    /// Make a change as if the store had it.
    fn finish(&self, call: &NameCall, mtime_ns: u64) -> NameReply {
        let note = NOTHING;
        self.vfs.finish_call(
            call,
            &Decided {
                mtime_ns,
                note: &note,
            },
        )
    }

    fn make_dir(&self, path: &str) {
        let made = self.finish(&dir(self.at(path)), 1);
        assert_eq!(made.refusal(), None, "{path}");
    }

    fn make_file(&self, path: &str) {
        let made = self.finish(&file(self.at(path)), 1);
        assert_eq!(made.refusal(), None, "{path}");
    }

    async fn is_asked(&self, call: NameCall) -> bool {
        let _ = self.vfs.change_names(call.clone()).await;
        let asked = std::mem::take(&mut *self.store.0.lock().unwrap());
        assert!(asked.is_empty() || asked == [call]);
        !asked.is_empty()
    }

    fn possible(&self, call: &NameCall) -> NamePaths {
        match self.vfs.check_call(call).unwrap() {
            CheckedCall::Possible(paths) => paths,
            CheckedCall::Answer(reply) => panic!("{call:?} is answered with {reply:?}"),
        }
    }

    fn answer(&self, call: &NameCall) -> NameReply {
        match self.vfs.check_call(call).unwrap() {
            CheckedCall::Answer(reply) => reply,
            CheckedCall::Possible(paths) => panic!("{call:?} is possible: {paths:?}"),
        }
    }
}

fn file(at: NameAt) -> NameCall {
    NameCall::Create { at, how: GUARDED }
}

fn dir(at: NameAt) -> NameCall {
    let sattr = SAttr3::default();
    NameCall::MakeDir { at, sattr }
}

fn paths(source: Option<&str>, taken: Option<&str>, given: Option<&str>) -> NamePaths {
    NamePaths {
        source: source.map(str::to_owned),
        taken: taken.map(str::to_owned),
        given: given.map(str::to_owned),
    }
}

#[tokio::test]
async fn the_store_decides_only_about_names_in_shared() {
    let bench = Bench::new();
    bench.make_dir("shared/sub");
    bench.make_file("shared/sub/file");
    bench.make_file("artifacts/report");
    let ino = bench.ino("shared/sub/file").unwrap();
    let at = |path| bench.at(path);
    let rename = |from, to| NameCall::Rename {
        from: at(from),
        to: at(to),
    };
    let decided = [
        file(at("shared/new")),
        NameCall::Create {
            at: at("shared/new"),
            how: CreateHow3::Exclusive([1; 8]),
        },
        dir(at("shared/sub/new")),
        NameCall::Symlink {
            at: at("shared/link"),
            target: "sub".into(),
            sattr: SAttr3::default(),
        },
        NameCall::Remove(at("shared/sub/file")),
        NameCall::RemoveDir(at("shared/sub")),
        NameCall::Link {
            file: ino,
            at: at("shared/same"),
        },
        rename("shared/sub", "shared/other"),
        rename("artifacts/report", "shared/report"),
        rename("shared/sub/file", "artifacts/file"),
        rename("shared/sub/file", "shared/.nfs000000000000002a00000001"),
    ];
    for call in decided {
        assert!(bench.is_asked(call.clone()).await, "{call:?}");
    }
    let unchecked = CreateHow3::Unchecked(SAttr3::default());
    let here = [
        NameCall::Create {
            at: at("shared/plain"),
            how: unchecked,
        },
        file(at("artifacts/new")),
        dir(at("artifacts/dir")),
        rename("artifacts/new", "artifacts/newer"),
        NameCall::Remove(at("shared/.nfs000000000000002a00000001")),
        // Those have rules of their own.
        NameCall::RemoveDir(NameAt {
            dir: 1,
            name: "shared".into(),
        }),
        NameCall::RemoveDir(at("shared/claims")),
        dir(at("shared/claims")),
    ];
    for call in here {
        assert!(!bench.is_asked(call.clone()).await, "{call:?}");
    }
    assert!(bench.ino("shared/plain").is_some());
    assert!(bench.ino("artifacts/newer").is_some());
    // A host that may not write there is told so without a question.
    bench.vfs.set_writes_shared(false);
    assert!(!bench.is_asked(dir(at("shared/new"))).await);
    let refused = bench.vfs.change_names(dir(at("shared/new"))).await;
    assert_eq!(refused.refusal(), Some(NfsStat3::RoFs));
}

#[test]
fn a_check_says_what_a_change_needs_and_changes_nothing() {
    let bench = Bench::new();
    bench.make_dir("shared/sub");
    bench.make_dir("shared/empty");
    bench.make_file("shared/sub/file");
    bench.make_file("artifacts/report");
    let ino = bench.ino("shared/sub/file").unwrap();
    let at = |path| bench.at(path);
    let rename = |from, to| NameCall::Rename {
        from: at(from),
        to: at(to),
    };
    let sub = bench.vfs.readdir(bench.ino("shared").unwrap(), 0).unwrap();
    for (call, expected) in [
        (file(at("shared/new")), paths(None, None, Some("new"))),
        (
            dir(at("shared/sub/new")),
            paths(None, None, Some("sub/new")),
        ),
        (
            NameCall::Remove(at("shared/sub/file")),
            paths(None, Some("sub/file"), None),
        ),
        (
            NameCall::RemoveDir(at("shared/empty")),
            paths(None, Some("empty"), None),
        ),
        (
            NameCall::Link {
                file: ino,
                at: at("shared/same"),
            },
            paths(Some("shared/sub/file"), None, Some("same")),
        ),
        (
            rename("shared/sub", "shared/empty"),
            paths(Some("shared/sub"), Some("sub"), Some("empty")),
        ),
        (
            rename("artifacts/report", "shared/report"),
            paths(Some("artifacts/report"), None, Some("report")),
        ),
        (
            rename("shared/sub/file", "shared/.nfs000000000000002a00000001"),
            paths(Some("shared/sub/file"), Some("sub/file"), None),
        ),
    ] {
        assert_eq!(bench.possible(&call), expected, "{call:?}");
    }
    for (call, stat) in [
        (file(at("shared/sub")), NfsStat3::Exist),
        (dir(at("shared/sub")), NfsStat3::Exist),
        (NameCall::Remove(at("shared/sub")), NfsStat3::IsDir),
        (NameCall::Remove(at("shared/missing")), NfsStat3::NoEnt),
        (NameCall::RemoveDir(at("shared/sub")), NfsStat3::NotEmpty),
        (NameCall::RemoveDir(at("shared/sub/file")), NfsStat3::NotDir),
        (
            NameCall::Link {
                file: ino,
                at: at("shared/empty"),
            },
            NfsStat3::Exist,
        ),
        (rename("shared/empty", "shared/sub"), NfsStat3::NotEmpty),
        (rename("shared/missing", "shared/new"), NfsStat3::NoEnt),
        (
            file(NameAt {
                dir: 9_999,
                name: "a".into(),
            }),
            NfsStat3::Stale,
        ),
    ] {
        assert_eq!(bench.answer(&call).refusal(), Some(stat), "{call:?}");
    }
    // Two names of one file both stay.
    let same = rename("shared/sub/file", "shared/sub/file");
    assert_eq!(bench.answer(&same).refusal(), None);
    let after = bench.vfs.readdir(bench.ino("shared").unwrap(), 0).unwrap();
    assert_eq!(after.dir_attr, sub.dir_attr);
    assert_eq!(after.entries.len(), sub.entries.len());
    assert_eq!(bench.ino("shared/sub/file"), Some(ino));
}

#[test]
fn a_repeated_exclusive_creation_gets_its_file() {
    let bench = Bench::new();
    let how = CreateHow3::Exclusive([3; 8]);
    let call = NameCall::Create {
        at: bench.at("shared/lock"),
        how,
    };
    let made = bench.finish(&call, 5);
    let NameReply::Created(Ok(made)) = made else {
        panic!("{made:?}");
    };
    let NameReply::Created(Ok(again)) = bench.answer(&call) else {
        panic!("it was refused");
    };
    assert_eq!(again.ino, made.ino);
    let other = CreateHow3::Exclusive([4; 8]);
    let other = NameCall::Create {
        at: bench.at("shared/lock"),
        how: other,
    };
    assert_eq!(bench.answer(&other).refusal(), Some(NfsStat3::Exist));
}

#[test]
fn a_change_and_its_notes_are_stored_together_or_not_at_all() {
    let bench = Bench::new();
    bench.make_dir("shared/sub");
    bench.make_file("shared/file");
    let ino = bench.ino("shared/file").unwrap();
    let at = |path| bench.at(path);
    let calls = [
        file(at("shared/new")),
        dir(at("shared/dir")),
        NameCall::Symlink {
            at: at("shared/link"),
            target: "sub".into(),
            sattr: SAttr3::default(),
        },
        NameCall::Link {
            file: ino,
            at: at("shared/same"),
        },
        NameCall::Rename {
            from: at("shared/file"),
            to: at("shared/sub/moved"),
        },
        NameCall::Remove(at("shared/same")),
        NameCall::RemoveDir(at("shared/dir")),
    ];
    let fails = |tx: &mut StoreTx<'_>| {
        tx.put_meta(NOTE, b"lost")?;
        Err(SpaceError::Conflict {
            reason: "test".into(),
        })
    };
    for (number, call) in calls.iter().enumerate() {
        let value = [u8::try_from(number).unwrap()];
        let mtime_ns = 1_000 + number as u64;
        let failed = bench.vfs.finish_call(
            call,
            &Decided {
                mtime_ns,
                note: &fails,
            },
        );
        assert_eq!(failed.refusal(), Some(NfsStat3::Io), "{call:?}");
        // Nothing has changed, so the same is still possible.
        bench.possible(call);
        let note = |tx: &mut StoreTx<'_>| tx.put_meta(NOTE, &value);
        let made = bench.vfs.finish_call(
            call,
            &Decided {
                mtime_ns,
                note: &note,
            },
        );
        assert_eq!(made.refusal(), None, "{call:?}");
        let noted = bench.vfs.store.get_meta(NOTE).unwrap();
        assert_eq!(noted.as_deref(), Some(value.as_slice()));
    }
    assert_eq!(bench.inode("shared/new").mtime_ns, 1_000);
    assert_eq!(bench.inode("shared/new").mode, 0o600);
    assert_eq!(bench.inode("shared/link").mtime_ns, 1_002);
    assert_eq!(bench.ino("shared/sub/moved"), Some(ino));
    for gone in ["shared/file", "shared/same", "shared/dir"] {
        assert_eq!(bench.ino(gone), None, "{gone}");
    }
}

#[test]
fn a_refusal_of_another_kind_is_no_success() {
    let none = WccData::NONE;
    let reply = NameReply::Removed(Err((NfsStat3::Io, none)));
    assert_eq!(reply.refusal(), Some(NfsStat3::Io));
    assert_eq!(NameReply::Removed(Ok(none)).refusal(), None);
}

#[test]
fn a_reply_shows_until_its_change_is_undone() {
    let bench = Bench::new();
    let at = |name: &str| bench.at(&format!("shared/{name}"));
    let shown = |call: &NameCall, reply: &NameReply| bench.vfs.shows(call, reply);
    let carry_out = |call: &NameCall| {
        let reply = bench.finish(call, 1);
        assert_eq!(reply.refusal(), None, "{call:?}");
        assert!(shown(call, &reply), "{call:?}");
        reply
    };
    let (create_call, dir_call) = (file(at("a")), dir(at("d")));
    let (made, made_dir) = (carry_out(&create_call), carry_out(&dir_call));
    let link = NameCall::Link {
        file: bench.ino("shared/a").unwrap(),
        at: at("b"),
    };
    let linked = carry_out(&link);
    let rename = NameCall::Rename {
        from: at("a"),
        to: at("c"),
    };
    let renamed = carry_out(&rename);
    assert!(!shown(&create_call, &made) && shown(&link, &linked));
    // Another file with the name is not the one that was made.
    bench.make_file("shared/a");
    assert!(!shown(&create_call, &made) && !shown(&rename, &renamed));
    let remove = NameCall::Remove(at("a"));
    let removed = carry_out(&remove);
    assert!(shown(&rename, &renamed));
    carry_out(&NameCall::Remove(at("c")));
    assert!(!shown(&rename, &renamed));
    carry_out(&NameCall::Remove(at("b")));
    assert!(!shown(&link, &linked));
    bench.make_file("shared/a");
    assert!(!shown(&remove, &removed));
    let remove_dir = NameCall::RemoveDir(at("d"));
    let without_dir = carry_out(&remove_dir);
    assert!(!shown(&dir_call, &made_dir));
    bench.make_dir("shared/d");
    assert!(!shown(&remove_dir, &without_dir));
    // A refused request has changed nothing that could be shown.
    assert!(!shown(&create_call, &create_call.refused(NfsStat3::Exist)));
    assert!(!shown(&remove, &made));
}
