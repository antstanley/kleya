//! Requests that give, take or move names in `shared/`, which the stored root of `coord` decides
//! about. Every host here has a line of its own to the bucket.

use super::*;
use space_core::limits::CLAIM_TIMEOUT_SECONDS;

use space_nfs::{
    proto::{NfsStat3, NfsTime3},
    NameAt, NameCall,
};
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::{sync::Notify, time::Instant};

const COORD: &str = "roots/coord.sealed";
const GUARDED: CreateHow3 = CreateHow3::Guarded(SAttr3 {
    mode: Some(0o640),
    uid: None,
    gid: None,
    size: None,
    atime: None,
    mtime: None,
});

pub(super) type Outcome = std::result::Result<(), NfsStat3>;

fn at(vfs: &SpaceVfs, path: &str) -> std::result::Result<NameAt, NfsStat3> {
    let (dir, name) = path.rsplit_once('/').unwrap();
    let dir = vfs.lookup_rel_path(dir).unwrap().ok_or(NfsStat3::NoEnt)?;
    Ok(NameAt {
        dir,
        name: name.to_owned(),
    })
}

/// One request, by the paths that it is about.
#[derive(Debug, Clone, Copy)]
pub(super) enum Ask<'a> {
    Create(&'a str),
    MakeDir(&'a str),
    Symlink(&'a str),
    Remove(&'a str),
    RemoveDir(&'a str),
    Rename(&'a str, &'a str),
    Link(&'a str, &'a str),
}

impl Host {
    async fn space(&self) -> Arc<SpaceVfs> {
        self.daemon().daemon().vfs().await.unwrap()
    }

    pub(super) async fn ask(&self, ask: Ask<'_>) -> Outcome {
        let vfs = self.space().await;
        let sattr = SAttr3::default();
        let call = match ask {
            Ask::Create(path) => NameCall::Create {
                at: at(&vfs, path)?,
                how: GUARDED,
            },
            Ask::MakeDir(path) => NameCall::MakeDir {
                at: at(&vfs, path)?,
                sattr,
            },
            Ask::Symlink(path) => NameCall::Symlink {
                at: at(&vfs, path)?,
                target: "elsewhere".into(),
                sattr,
            },
            Ask::Remove(path) => NameCall::Remove(at(&vfs, path)?),
            Ask::RemoveDir(path) => NameCall::RemoveDir(at(&vfs, path)?),
            Ask::Rename(from, to) => NameCall::Rename {
                from: at(&vfs, from)?,
                to: at(&vfs, to)?,
            },
            Ask::Link(file, path) => NameCall::Link {
                file: vfs.lookup_rel_path(file).unwrap().ok_or(NfsStat3::NoEnt)?,
                at: at(&vfs, path)?,
            },
        };
        let reply = vfs.change_names(call).await;
        reply.refusal().map_or(Ok(()), Err)
    }

    /// Every path in `shared/` except for the claims, with the content of the files.
    pub(super) async fn shared_files(&self) -> BTreeMap<String, Option<Vec<u8>>> {
        let vfs = self.space().await;
        let mut found = BTreeMap::new();
        let mut open = vec!["shared".to_owned()];
        while let Some(dir) = open.pop() {
            let ino = vfs.lookup_rel_path(&dir).unwrap().unwrap();
            for (name, _) in vfs.store().get_dirents(ino).unwrap() {
                let path = format!("{dir}/{name}");
                let content = self.content_at(&path).await;
                if content.is_none() {
                    open.push(path.clone());
                }
                found.insert(path["shared/".len()..].to_owned(), content);
            }
        }
        found
    }

    pub(super) async fn shared_names(&self) -> Vec<String> {
        self.shared_files().await.into_keys().collect()
    }

    /// Rename something in `shared/` as a program does.
    pub(super) async fn rename_shared(&self, from: &str, to: &str) -> Outcome {
        self.ask(Ask::Rename(from, to)).await
    }
}

async fn stop_all(hosts: impl IntoIterator<Item = Host>) {
    for host in hosts {
        host.stop().await;
    }
}

async fn hosts<const N: usize>(lab: &Arc<Lab>) -> [Host; N] {
    let mut hosts = Vec::new();
    for _ in 0..N {
        hosts.push(lab.host().await);
    }
    hosts.try_into().unwrap_or_else(|_| unreachable!())
}

/// Have every host try the same at once. Exactly one succeeds.
async fn contend(hosts: &[Host], ask: impl Fn(usize) -> (String, Option<String>)) -> usize {
    let tries = hosts.iter().enumerate().map(|(number, host)| {
        let (path, from) = ask(number);
        async move {
            match from {
                None => host.ask(Ask::MakeDir(&path)).await,
                Some(from) => host.ask(Ask::Link(&from, &path)).await,
            }
        }
    });
    let mut won = Vec::new();
    for (number, outcome) in super::claims::all_at_once(tries)
        .await
        .into_iter()
        .enumerate()
    {
        match outcome {
            Ok(()) => won.push(number),
            Err(stat) => assert_eq!(stat, NfsStat3::Exist),
        }
    }
    assert_eq!(won.len(), 1, "it succeeded on {won:?}");
    won[0]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_of_many_hosts_gets_a_name_each_time() {
    let lab = Lab::new(0xA0).await;
    let hosts: [Host; 4] = hosts(&lab).await;
    for round in 0..6 {
        let dir = format!("shared/lock-{round}");
        let winner = contend(&hosts, |_| (dir.clone(), None)).await;
        // The one that has it gives it to somebody else.
        let next = &hosts[(winner + 1) % hosts.len()];
        assert_eq!(next.ask(Ask::MakeDir(&dir)).await, Err(NfsStat3::Exist));
        hosts[winner].ask(Ask::RemoveDir(&dir)).await.unwrap();
        assert_eq!(next.ask(Ask::MakeDir(&dir)).await, Ok(()));
    }
    for (number, host) in hosts.iter().enumerate() {
        let own = format!("shared/own-{number}");
        host.put(&own, own.as_bytes()).await;
    }
    let link = "shared/chosen".to_owned();
    let own = |number| Some(format!("shared/own-{number}"));
    let winner = contend(&hosts, |number| (link.clone(), own(number))).await;
    for host in &hosts {
        host.exchange().await;
        let content = host.content_at("shared/chosen").await;
        assert_eq!(content, own(winner).map(String::into_bytes));
    }
    for host in &hosts {
        host.exchange().await;
    }
    let same = hosts[0].shared_files().await;
    assert_eq!(same.len(), 6 + 1 + hosts.len());
    for host in &hosts {
        assert_eq!(host.shared_files().await, same);
    }
    stop_all(hosts).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn other_hosts_get_the_errors_of_a_local_disk() {
    let lab = Lab::new(0xA1).await;
    let [a, b] = hosts(&lab).await;
    a.ask(Ask::MakeDir("shared/dir")).await.unwrap();
    a.ask(Ask::Create("shared/file")).await.unwrap();
    a.ask(Ask::Symlink("shared/link")).await.unwrap();
    for path in ["shared/dir", "shared/file", "shared/link"] {
        for ask in [Ask::MakeDir(path), Ask::Create(path), Ask::Symlink(path)] {
            assert_eq!(b.ask(ask).await, Err(NfsStat3::Exist), "{ask:?}");
        }
    }
    assert_eq!(a.shared_files().await, b.shared_files().await);
    b.ask(Ask::Create("shared/dir/inside")).await.unwrap();
    let not_empty = a.ask(Ask::RemoveDir("shared/dir")).await;
    assert_eq!(not_empty, Err(NfsStat3::NotEmpty));
    a.ask(Ask::Remove("shared/file")).await.unwrap();
    for (ask, stat) in [
        (Ask::Remove("shared/file"), NfsStat3::NoEnt),
        (Ask::Rename("shared/file", "shared/new"), NfsStat3::NoEnt),
        (Ask::RemoveDir("shared/link"), NfsStat3::NotDir),
        (Ask::Remove("shared/dir"), NfsStat3::IsDir),
    ] {
        assert_eq!(b.ask(ask).await, Err(stat), "{ask:?}");
    }
    // A whole tree gets another name, and what replaces something needs the same kind.
    a.ask(Ask::Rename("shared/dir", "shared/tree"))
        .await
        .unwrap();
    let vfs = b.space().await;
    let old = at(&vfs, "shared/dir/more").unwrap();
    let late = vfs.change_names(NameCall::Create {
        at: old,
        how: GUARDED,
    });
    assert_eq!(late.await.refusal(), Some(NfsStat3::Stale));
    let onto = b.ask(Ask::Rename("shared/link", "shared/tree")).await;
    assert_eq!(onto, Err(NfsStat3::IsDir));
    b.ask(Ask::Rename("shared/link", "shared/tree/inside"))
        .await
        .unwrap();
    a.exchange().await;
    b.exchange().await;
    let names = ["tree", "tree/inside"];
    assert_eq!(a.shared_names().await, names);
    assert_eq!(b.shared_names().await, names);
    stop_all([a, b]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn content_is_stored_before_its_new_name() {
    let lab = Lab::new(0xA2).await;
    let [mut a, b] = hosts(&lab).await;
    a.ask(Ask::MakeDir("shared/draft")).await.unwrap();
    a.put("shared/draft/large", &content(1)).await;
    a.put("shared/draft/small", b"small").await;
    a.put_directly("artifacts/unfinished", &content(2)).await;
    a.put("shared/linked", &content(3)).await;
    a.ask(Ask::Rename("shared/draft", "shared/done"))
        .await
        .unwrap();
    a.ask(Ask::Rename("artifacts/unfinished", "shared/report"))
        .await
        .unwrap();
    a.ask(Ask::Link("shared/linked", "shared/again"))
        .await
        .unwrap();
    // Nothing else of the host was published, and it never comes back.
    a.crash().await;
    b.exchange().await;
    let files = b.shared_files().await;
    let has = |path: &str| files.get(path).cloned().flatten();
    assert_eq!(has("done/large"), Some(content(1)));
    assert_eq!(has("done/small"), Some(b"small".to_vec()));
    assert_eq!(has("report"), Some(content(2)));
    assert_eq!(has("again"), Some(content(3)));
    assert!(!files.contains_key("draft"));
    lab.clock.advance(3 * DAY);
    lab.gc().await.unwrap();
    assert_eq!(lab.recover_check().await, []);
    a.start().await;
    a.exchange().await;
    assert_eq!(a.content_at("shared/linked").await, Some(content(3)));
    stop_all([a, b]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn edits_that_are_not_published_survive_changes_of_names() {
    let lab = Lab::new(0xA3).await;
    let [a, b] = hosts(&lab).await;
    a.put("shared/plan", b"base").await;
    a.exchange().await;
    b.exchange().await;
    a.put("shared/plan", b"of a").await;
    a.put("shared/only-here", b"new").await;
    b.put("shared/plan", b"of b").await;
    b.exchange().await;
    // This brings `shared/` up to date, but only one name of it is asked for.
    a.ask(Ask::MakeDir("shared/dir")).await.unwrap();
    let root = lab.root_snapshot(SharedSlice::Coord).await;
    let listed: Vec<&str> = root
        .directories
        .values()
        .flatten()
        .map(|entry| entry.name.as_str())
        .collect();
    assert!(listed.contains(&"dir") && !listed.contains(&"only-here"));
    assert_eq!(
        a.content_at("shared/only-here").await,
        Some(b"new".to_vec())
    );
    a.exchange().await;
    b.exchange().await;
    let files = b.shared_files().await;
    assert_eq!(a.shared_files().await, files);
    let plans = files.iter().filter(|(path, _)| path.starts_with("plan"));
    let mut plans: Vec<_> = plans.map(|(_, content)| content.clone().unwrap()).collect();
    plans.sort_unstable();
    assert_eq!(plans, [b"of a", b"of b"]);
    assert_eq!(files["plan"], Some(b"of b".to_vec()));
    stop_all([a, b]).await;
}

/// One host has changed the file in a way that is not published when others take it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_with_an_unpublished_edit_is_taken_once() {
    let lab = Lab::new(0xAD).await;
    let [a, b] = hosts(&lab).await;
    for path in ["shared/time", "shared/content", "shared/unread"] {
        a.ask(Ask::Create(path)).await.unwrap();
    }
    b.exchange().await;
    let vfs = a.space().await;
    let time = vfs.lookup_rel_path("shared/time").unwrap().unwrap();
    let later = SAttr3 {
        mtime: Some(Some(NfsTime3::from_nanos(9_000_000_000))),
        ..SAttr3::default()
    };
    vfs.setattr(time, later, None).await.unwrap();
    a.put("shared/content", b"newer").await;
    for path in ["time", "content"] {
        let to = format!("shared/{path}-of-b");
        let path = format!("shared/{path}");
        b.ask(Ask::Rename(&path, &to)).await.unwrap();
        let late = a.ask(Ask::Rename(&path, "shared/of-a")).await;
        assert_eq!(late, Err(NfsStat3::NoEnt), "{path}");
        let late = a.ask(Ask::Remove(&path)).await;
        assert_eq!(late, Err(NfsStat3::NoEnt), "{path}");
    }
    b.ask(Ask::Remove("shared/unread")).await.unwrap();
    assert_eq!(
        a.ask(Ask::Remove("shared/unread")).await,
        Err(NfsStat3::NoEnt)
    );
    // The new content is a file of its own from now on.
    a.exchange().await;
    b.exchange().await;
    let names = ["content", "content-of-b", "time-of-b"];
    assert_eq!(a.shared_names().await, names);
    assert_eq!(b.shared_names().await, names);
    assert_eq!(
        b.content_at("shared/content").await,
        Some(b"newer".to_vec())
    );
    b.ask(Ask::Rename("shared/content", "shared/done"))
        .await
        .unwrap();
    stop_all([a, b]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pass_under_way_does_not_take_a_change_back() {
    let lab = Lab::new(0xA4).await;
    let [a, b] = hosts(&lab).await;
    a.put("shared/old", b"old").await;
    a.exchange().await;
    b.exchange().await;
    a.put("shared/large", &content(1)).await;
    // The pass has read everything and uploads it, when a program changes names.
    let (reached, go_on) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let (is_first, at_upload, goes_on) = (
        Arc::new(AtomicBool::new(true)),
        Arc::clone(&reached),
        Arc::clone(&go_on),
    );
    a.line.before_each(move |request| {
        let waits = request.is(Op::Put, "packlets/") && is_first.swap(false, Ordering::SeqCst);
        let (reached, go_on) = (Arc::clone(&at_upload), Arc::clone(&goes_on));
        async move {
            if waits {
                reached.notify_one();
                go_on.notified().await;
            }
            Act::Go
        }
    });
    let changes = async {
        reached.notified().await;
        a.ask(Ask::MakeDir("shared/dir")).await.unwrap();
        a.ask(Ask::Rename("shared/old", "shared/dir/new"))
            .await
            .unwrap();
        b.ask(Ask::Remove("shared/dir/new")).await.unwrap_err();
        go_on.notify_one();
    };
    tokio::join!(a.exchange(), changes);
    a.line.clear();
    b.exchange().await;
    let names = ["dir", "dir/new", "large"];
    assert_eq!(a.shared_names().await, names);
    assert_eq!(b.shared_names().await, names);
    stop_all([a, b]).await;
}

/// Let each request fail in every way in turn, and see that a change of a name is made once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_change_is_made_once_whichever_request_fails() {
    let lab = Lab::new(0xA5).await;
    let [a, b] = hosts(&lab).await;
    a.ask(Ask::MakeDir("shared/box")).await.unwrap();
    a.put("shared/box/0", &content(9)).await;
    b.exchange().await;
    let mut name = 0;
    for act in [Act::Fail, Act::LoseAnswer, Act::RefuseRepetition] {
        let mut requests = usize::MAX;
        let mut failing = 0;
        while failing < requests {
            let (from, to) = (
                format!("shared/box/{name}"),
                format!("shared/box/{}", name + 1),
            );
            name += 1;
            a.line.before_each(move |request| async move {
                let is_put = request.op == Op::Put || act != Act::RefuseRepetition;
                if request.number == failing && is_put {
                    act
                } else {
                    Act::Go
                }
            });
            let moved = a.ask(Ask::Rename(&from, &to)).await;
            assert_eq!(moved, Ok(()), "{act:?} at {failing}");
            if requests == usize::MAX {
                requests = a.line.requests().len();
            }
            a.line.clear();
            // The other host sees it, and takes the old name for something else.
            assert_eq!(b.ask(Ask::MakeDir(&to)).await, Err(NfsStat3::Exist));
            b.ask(Ask::MakeDir(&from)).await.unwrap();
            assert_eq!(a.ask(Ask::MakeDir(&from)).await, Err(NfsStat3::Exist));
            b.ask(Ask::RemoveDir(&from)).await.unwrap();
            failing += 1;
        }
        assert!((5..40).contains(&requests), "{requests} requests");
    }
    a.exchange().await;
    b.exchange().await;
    let last = format!("box/{name}");
    assert_eq!(a.shared_names().await, ["box", last.as_str()]);
    assert_eq!(b.shared_files().await, a.shared_files().await);
    assert_eq!(
        b.content_at(&format!("shared/{last}")).await,
        Some(content(9))
    );
    stop_all([a, b]).await;
}

/// A connection breaks after the store has decided, and the client asks again on a new one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_client_that_asks_again_gets_the_answer_it_has_missed() {
    let lab = Lab::new(0xA6).await;
    let [a, b] = hosts(&lab).await;
    a.ask(Ask::MakeDir("shared/first")).await.unwrap();
    let asks = [
        Ask::MakeDir("shared/dir"),
        Ask::Create("shared/file"),
        Ask::Symlink("shared/link"),
        Ask::Link("shared/file", "shared/same"),
        Ask::Rename("shared/file", "shared/dir/file"),
        Ask::Remove("shared/same"),
        Ask::RemoveDir("shared/first"),
    ];
    for ask in asks {
        let stored = Arc::new(Notify::new());
        let is_stored = Arc::clone(&stored);
        a.line.before_each(move |request| {
            let stored = Arc::clone(&is_stored);
            async move {
                if request.is(Op::Put, COORD) {
                    stored.notify_one();
                }
                Act::Go
            }
        });
        tokio::select! {
            biased;
            () = stored.notified() => {}
            answered = a.ask(ask) => panic!("{ask:?} was answered: {answered:?}"),
        }
        assert_eq!(a.ask(ask).await, Ok(()), "{ask:?}");
        assert_eq!(a.line.count(Op::Put, COORD), 1, "{ask:?}");
        a.line.clear();
        // Whoever asks after that is somebody else.
        assert!(a.ask(ask).await.is_err(), "{ask:?}");
    }
    // An answer that has become wrong is given to nobody.
    let asked = a.ask(Ask::MakeDir("shared/late"));
    let gone = tokio::time::timeout(Duration::from_millis(1), asked);
    assert!(gone.await.is_err());
    while b.ask(Ask::RemoveDir("shared/late")).await.is_err() {
        tokio::time::sleep(Duration::from_millis(10)).await;
        b.exchange().await;
    }
    a.exchange().await;
    a.ask(Ask::MakeDir("shared/late")).await.unwrap();
    assert_eq!(
        b.ask(Ask::MakeDir("shared/late")).await,
        Err(NfsStat3::Exist)
    );
    stop_all([a, b]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_program_waits_no_longer_than_its_limit() {
    let lab = Lab::new(0xA7).await;
    let [a, b] = hosts(&lab).await;
    a.put("shared/large", &content(4)).await;
    let limit = Duration::from_secs(CLAIM_TIMEOUT_SECONDS);
    let go_on = Arc::new(Notify::new());
    let goes_on = Arc::clone(&go_on);
    let is_first = Arc::new(AtomicBool::new(true));
    a.line.before_each(move |request| {
        let waits = request.is(Op::Put, "packlets/") && is_first.swap(false, Ordering::SeqCst);
        let go_on = Arc::clone(&goes_on);
        async move {
            if waits {
                go_on.notified().await;
            }
            Act::Go
        }
    });
    let began = Instant::now();
    let moved = a.ask(Ask::Rename("shared/large", "shared/moved")).await;
    assert_eq!(moved, Err(NfsStat3::Io));
    assert!((limit..limit + Duration::from_secs(5)).contains(&began.elapsed()));
    // The upload ends without anybody waiting. It has not been in vain.
    go_on.notify_one();
    a.ask(Ask::MakeDir("shared/dir")).await.unwrap();
    assert_eq!(a.shared_names().await, ["dir", "large"]);
    let uploads = a.line.count(Op::Put, "packlets/");
    a.ask(Ask::Rename("shared/large", "shared/moved"))
        .await
        .unwrap();
    assert_eq!(a.line.count(Op::Put, "packlets/"), uploads);

    // While the store is known to be out of reach, nobody waits.
    a.space().await.set_online(false);
    let began = Instant::now();
    for ask in [Ask::MakeDir("shared/new"), Ask::Remove("shared/moved")] {
        assert_eq!(a.ask(ask).await, Err(NfsStat3::Io));
    }
    assert!(began.elapsed() < limit);
    a.put("shared/plain", b"plain").await;
    a.space().await.set_online(true);
    b.exchange().await;
    assert_eq!(b.shared_names().await, ["dir", "moved"]);
    stop_all([a, b]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_first_change_creates_the_roots_and_a_lost_one_is_repaired() {
    let lab = Lab::new(0xA8).await;
    let hosts: [Host; 3] = hosts(&lab).await;
    assert_eq!(lab.keys("roots/").await, Vec::<String>::new());
    contend(&hosts, |_| ("shared/first".to_owned(), None)).await;
    assert_eq!(lab.keys("roots/").await.len(), 2);
    assert_eq!(lab.recover_check().await, []);
    for host in &hosts {
        host.exchange().await;
    }
    lab.delete(COORD).await;
    hosts[0].ask(Ask::MakeDir("shared/second")).await.unwrap();
    assert_eq!(
        hosts[1].ask(Ask::MakeDir("shared/first")).await,
        Err(NfsStat3::Exist)
    );
    hosts[1].exchange().await;
    assert_eq!(hosts[1].shared_names().await, ["first", "second"]);
    stop_all(hosts).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_host_that_is_limited_to_workspaces_changes_no_name() {
    let lab = Lab::new(0xA9).await;
    let owner = lab.host().await;
    owner.ask(Ask::MakeDir("shared/dir")).await.unwrap();
    owner.put("shared/file", b"file").await;
    owner.exchange().await;
    let mut limited = lab.idle_host().await;
    limited.limited_to = vec![lab.ws.clone()];
    limited.start().await;
    limited.exchange().await;
    let root = lab.root(SharedSlice::Coord).await;
    limited.line.clear();
    for ask in [
        Ask::Create("shared/new"),
        Ask::MakeDir("shared/new"),
        Ask::Symlink("shared/new"),
        Ask::Link("shared/file", "shared/new"),
        Ask::Rename("shared/file", "shared/new"),
        Ask::Remove("shared/file"),
        Ask::RemoveDir("shared/dir"),
    ] {
        assert_eq!(limited.ask(ask).await, Err(NfsStat3::RoFs), "{ask:?}");
    }
    assert_eq!(limited.line.requests(), []);
    assert_eq!(lab.root(SharedSlice::Coord).await, root);
    stop_all([owner, limited]).await;
}

/// A client gives an open file that is removed another name until it is closed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_that_is_removed_while_open_goes_from_all_hosts() {
    const HIDDEN: &str = "shared/.nfs000000000000002a00000001";
    let lab = Lab::new(0xAA).await;
    let [a, b] = hosts(&lab).await;
    a.put("shared/open", b"open").await;
    a.exchange().await;
    b.exchange().await;
    a.ask(Ask::Rename("shared/open", HIDDEN)).await.unwrap();
    b.ask(Ask::Create("shared/open")).await.unwrap();
    a.exchange().await;
    b.exchange().await;
    assert_eq!(a.content_at(HIDDEN).await, Some(b"open".to_vec()));
    assert_eq!(b.shared_names().await, ["open"]);
    a.line.clear();
    a.ask(Ask::Remove(HIDDEN)).await.unwrap();
    assert_eq!(a.line.requests(), []);
    assert_eq!(a.shared_files().await, b.shared_files().await);
    stop_all([a, b]).await;
}

/// Roots that replace each other within one second have the same date. If each had to be later than
/// the one before, they would soon be dated further ahead than any host accepts.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn names_change_faster_than_the_clock() {
    const CHANGES: u64 = 10;
    let lab = Lab::new(0xAB).await;
    let host = lab.host().await;
    let began = lab.clock.now_unix();
    for _ in 0..CHANGES / 2 {
        host.ask(Ask::MakeDir("shared/lock")).await.unwrap();
        host.ask(Ask::RemoveDir("shared/lock")).await.unwrap();
    }
    assert_eq!(lab.clock.now_unix(), began);
    let root = lab.root(SharedSlice::Coord).await;
    assert!(root.seq > CHANGES && root.updated_at == began);
    host.stop().await;
}

/// A host that hangs after the store has decided does not hold up the others.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_change_whose_answer_is_slow_is_seen_by_others() {
    let lab = Lab::new(0xAC).await;
    let [a, b] = hosts(&lab).await;
    a.exchange().await;
    b.ask(Ask::MakeDir("shared/before")).await.unwrap();
    let is_first = Arc::new(AtomicBool::new(true));
    a.line.before_each(move |request| {
        let is_slow = request.is(Op::Put, COORD) && is_first.swap(false, Ordering::SeqCst);
        async move {
            if is_slow {
                Act::AnswerAfter(2)
            } else {
                Act::Go
            }
        }
    });
    let before = lab.root(SharedSlice::Coord).await;
    let others = async {
        while lab.root(SharedSlice::Coord).await == before {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let taken = b.ask(Ask::MakeDir("shared/dir")).await;
        assert_eq!(taken, Err(NfsStat3::Exist));
        b.ask(Ask::Rename("shared/dir", "shared/taken"))
            .await
            .unwrap();
    };
    let (made, ()) = tokio::join!(a.ask(Ask::MakeDir("shared/dir")), others);
    assert_eq!(made, Ok(()));
    a.exchange().await;
    b.exchange().await;
    assert_eq!(a.shared_names().await, ["before", "taken"]);
    assert_eq!(b.shared_names().await, ["before", "taken"]);
    stop_all([a, b]).await;
}

/// Another host has written one of the first two roots. Programs wait for the second one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_change_waits_while_another_host_writes_the_first_roots() {
    let lab = Lab::new(0xAD).await;
    let [a, b] = hosts(&lab).await;
    let other = Arc::clone(&b.line);
    a.line.before_each(move |request| {
        let other = Arc::clone(&other);
        async move {
            // The other host has then tried at least twice.
            while request.is(Op::Put, COORD) && other.count(Op::Get, COORD) < 6 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            Act::Go
        }
    });
    let second = async {
        while lab.keys("roots/").await.is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        b.line.clear();
        b.ask(Ask::MakeDir("shared/second")).await
    };
    let (first, second) = tokio::join!(a.ask(Ask::MakeDir("shared/first")), second);
    assert_eq!((first, second), (Ok(()), Ok(())));
    a.exchange().await;
    b.exchange().await;
    assert_eq!(a.shared_names().await, ["first", "second"]);
    assert_eq!(b.shared_names().await, ["first", "second"]);
    stop_all([a, b]).await;
}

/// Another host has made a file of a directory. What a program puts into the directory while this
/// host applies that is in nobody's listing yet, and must not go with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_that_comes_into_a_replaced_directory_is_kept() {
    let lab = Lab::new(0x59).await;
    let (a, b) = (lab.host().await, lab.host().await);
    a.put("shared/d/old", b"old").await;
    a.exchange().await;
    b.exchange().await;
    a.ask(Ask::Remove("shared/d/old")).await.unwrap();
    a.ask(Ask::RemoveDir("shared/d")).await.unwrap();
    a.put("shared/d", b"a file now").await;
    a.exchange().await;

    // `b` has something to publish, so it writes the root between its capture and its changes.
    b.put("shared/other", b"of b").await;
    let vfs = b.daemon().daemon().vfs().await.unwrap();
    let hook = move |request: Request| {
        let vfs = Arc::clone(&vfs);
        Box::pin(async move {
            let is_root = request.key == SharedSlice::Coord.root_key();
            if is_root && matches!(request.op, Op::Put) {
                let dir = vfs.lookup_rel_path("shared/d").unwrap().unwrap();
                if vfs.lookup(dir, "new").is_err() {
                    let how = CreateHow3::Unchecked(SAttr3::default());
                    let new = vfs.create(dir, "new", how).await.unwrap().ino;
                    vfs.write(new, 0, b"just written").await.unwrap();
                }
            }
            Act::Go
        }) as Step
    };
    *b.line.hook.lock().unwrap() = Some(Arc::new(hook));
    // It may ask for another pass.
    let _ = Box::pin(b.daemon().daemon().publish_shared()).await;
    *b.line.hook.lock().unwrap() = None;
    b.exchange().await;
    let found = b.shared_files().await;
    let written = Some(b"just written".to_vec());
    assert!(found.values().any(|it| *it == written), "{found:?}");
    a.stop().await;
    b.stop().await;
}
