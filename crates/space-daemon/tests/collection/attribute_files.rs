//! Files `._<name>`, in which macOS keeps the extended attributes of `<name>` on a mount. They
//! stay on the host that made them. A file of the user can have such a name as well, and reaches
//! the others.

use super::{names::Ask, *};
use space_core::attribute_files::ATTRIBUTE_MAGIC;

/// What the kernel of macOS writes, of which `seed` changes the attributes.
fn attributes(seed: u8) -> Vec<u8> {
    let mut content = vec![seed; 4_096];
    content[..ATTRIBUTE_MAGIC.len()].copy_from_slice(&ATTRIBUTE_MAGIC);
    content
}

fn files(entries: &[(&str, &[u8])]) -> Files {
    let entries = entries.iter();
    entries
        .map(|(path, content)| ((*path).to_owned(), content.to_vec()))
        .collect()
}

/// A host that has not read any of these files yet, which another one has stored.
async fn host_with(lab: &Arc<Lab>, stored: &[(&str, &[u8])]) -> Host {
    let root_snapshot = lab.put_snapshot(&lab.draft(1, stored)).await;
    let mark = LeaseMark {
        epoch: 1,
        updated_at: lab.clock.now_unix(),
        root_snapshot,
    };
    let options = Options {
        mark: Some(mark),
        ..Options::default()
    };
    lab.repair(options).await.unwrap();
    let host = lab.host().await;
    host.hold(true).await;
    host
}

async fn assert_nothing_is_retained(host: &Host) {
    let ended = host.unmount().await;
    let SpaceIpcResponse::Unmounted { store_retained, .. } = ended else {
        panic!("not unmounted: {ended:?}");
    };
    assert!(!store_retained);
}

/// Names in every directory of the stored root of a slice.
async fn stored_names(lab: &Lab, slice: SharedSlice) -> Vec<String> {
    let root = lab.root_snapshot(slice).await;
    let entries = root.directories.into_values().flatten();
    let mut names: Vec<String> = entries.map(|entry| entry.name).collect();
    names.sort_unstable();
    names
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workspace_is_stored_without_the_attributes_of_its_files() {
    let lab = Lab::new(0x51).await;
    // No pattern brings them back.
    lab.put_manifest(vec!["target/".into(), "!._*".into()])
        .await;
    let host = lab.host().await;
    host.hold(false).await;
    for (path, content) in [
        ("a", b"content".to_vec()),
        ("._a", attributes(0)),
        ("._empty", Vec::new()),
        ("._mine", b"mine".to_vec()),
        ("._dir/b", b"content".to_vec()),
        ("._dir/._b", attributes(0)),
    ] {
        host.write(&format!("agent-1/{path}"), &content).await;
    }
    host.flush().await.unwrap();
    let expected = files(&[
        ("a", b"content"),
        ("._empty", b""),
        ("._mine", b"mine"),
        ("._dir/b", b"content"),
    ]);
    assert_eq!(lab.committed_files().await, Ok(expected.clone()));

    // A new one is empty first, and the next flush finds nothing to store.
    host.write("agent-1/._new", &attributes(1)).await;
    host.flush().await.unwrap();
    assert_eq!(lab.committed_files().await, Ok(expected.clone()));
    // They are still there, and changing them is no edit.
    assert_eq!(host.state().await, Some(WorkspaceFlushState::Clean));
    host.overwrite("agent-1/._a", &attributes(1)).await;
    host.rename("agent-1/._new", "agent-1/._newer").await;
    host.remove("agent-1/._newer").await;
    assert_eq!(host.state().await, Some(WorkspaceFlushState::Clean));
    assert_eq!(host.read("agent-1/._a").await, Some(attributes(1)));
    // It is empty for a moment, and an empty file is one of the user.
    host.write("agent-1/._a", b"mine now").await;
    assert_eq!(host.state().await, Some(WorkspaceFlushState::Pending));
    host.flush().await.unwrap();
    let stored = lab.committed_files().await.unwrap();
    assert_eq!(stored["._a"], b"mine now");

    host.write("agent-1/._b", &attributes(1)).await;
    assert_nothing_is_retained(&host).await;
    host.stop().await;
}

/// An older version stores them like any file. This one shows what it finds.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stored_attributes_are_shown_and_left_out_by_the_next_flush() {
    let lab = Lab::new(0x52).await;
    let (attributes, large) = (attributes(0), content(1));
    let stored: [(&str, &[u8]); 4] = [
        ("._a", &attributes),
        ("._mine", b"mine"),
        ("._much", &large),
        ("a", b"content"),
    ];
    let host = host_with(&lab, &stored).await;
    assert_eq!(host.read("agent-1/a").await, Some(b"content".to_vec()));
    host.write("agent-1/b", b"later").await;
    // Nobody has read them yet, so the flush has to.
    host.flush().await.unwrap();
    let expected = files(&[
        ("._mine", b"mine"),
        ("._much", &large),
        ("a", b"content"),
        ("b", b"later"),
    ]);
    assert_eq!(lab.committed_files().await, Ok(expected));
    assert_eq!(host.read("agent-1/._a").await, Some(attributes));
    host.stop().await;
}

/// If the bucket does not give the content away, the file may be one of the user.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stored_file_that_cannot_be_read_stays_in_the_snapshot() {
    let lab = Lab::new(0x53).await;
    let attributes = attributes(0);
    let stored: [(&str, &[u8]); 2] = [("._a", &attributes), ("a", b"content")];
    let host = host_with(&lab, &stored).await;
    host.write("agent-1/b", b"later").await;
    let hook = |request: Request| {
        let is_read = matches!(request.op, Op::Get | Op::Range);
        let act = if is_read && request.key.starts_with("packlets/") {
            Act::Fail
        } else {
            Act::Go
        };
        Box::pin(std::future::ready(act)) as Step
    };
    *host.line.hook.lock().unwrap() = Some(Arc::new(hook));
    host.flush().await.unwrap();
    *host.line.hook.lock().unwrap() = None;
    let stored = lab.committed_files().await.unwrap();
    assert_eq!(stored.keys().collect::<Vec<_>>(), ["._a", "a", "b"]);
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shared_files_reach_the_other_hosts_without_their_attributes() {
    let lab = Lab::new(0x54).await;
    let (a, b) = (lab.host().await, lab.host().await);
    for (host, seed) in [(&a, 1), (&b, 2)] {
        host.put("shared/._doc", &attributes(seed)).await;
        host.put("artifacts/._out", &attributes(seed)).await;
    }
    for path in [
        "shared/doc",
        "artifacts/out",
        "shared/._mine",
        "artifacts/._mine",
    ] {
        a.put(path, b"of a").await;
    }
    for _ in 0..2 {
        a.exchange().await;
        b.exchange().await;
    }
    for (slice, name) in [(SharedSlice::Coord, "doc"), (SharedSlice::UnionCas, "out")] {
        let names = stored_names(&lab, slice).await;
        assert!(names.iter().any(|stored| stored == name), "{names:?}");
        let mut like_attributes = names.iter().filter(|name| name.starts_with("._"));
        assert_eq!(like_attributes.next().unwrap(), "._mine");
        assert_eq!(like_attributes.next(), None);
    }
    for (host, seed) in [(&a, 1), (&b, 2)] {
        for path in [
            "shared/doc",
            "artifacts/out",
            "shared/._mine",
            "artifacts/._mine",
        ] {
            assert_eq!(
                host.content_at(path).await,
                Some(b"of a".to_vec()),
                "{path}"
            );
        }
        for path in ["shared/._doc", "artifacts/._out"] {
            assert_eq!(
                host.content_at(path).await,
                Some(attributes(seed)),
                "{path}"
            );
        }
        let status = host.publication().await;
        assert!(!status.is_pending(), "{status:?}");
        assert!(status.unpublished.is_empty(), "{status:?}");
    }

    // Both change the file at once. The copy of one of them gets no attributes.
    for (host, by) in [(&a, 1), (&b, 2)] {
        host.put("shared/doc", &[by]).await;
        host.put("shared/._doc", &attributes(by + 2)).await;
    }
    for _ in 0..2 {
        a.exchange().await;
        b.exchange().await;
    }
    for host in [&a, &b] {
        let names = host.shared_names().await;
        assert_eq!(names.len(), 4, "{names:?}");
        assert!(names[3].starts_with("doc.conflict-"), "{names:?}");
    }
    for host in [a, b] {
        assert_nothing_is_retained(&host).await;
        host.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attributes_give_way_to_what_the_store_has() {
    let lab = Lab::new(0x55).await;
    let (a, b) = (lab.host().await, lab.host().await);
    for path in ["shared/dir/doc", "shared/._kept"] {
        a.put(path, b"of a").await;
    }
    a.exchange().await;
    b.exchange().await;
    b.put("shared/dir/._doc", &attributes(2)).await;
    b.put("shared/._file", &attributes(2)).await;
    b.put("shared/._tree", &attributes(2)).await;
    // `b` has made a file of the user into one for attributes, so it is gone for all.
    b.put("shared/._kept", &attributes(2)).await;
    b.exchange().await;
    a.exchange().await;
    let left = a.shared_names().await;
    assert_eq!(left, ["dir", "dir/doc"]);

    a.put("shared/._file", b"of a").await;
    a.put("shared/._tree/doc", b"of a").await;
    a.ask(Ask::Remove("shared/dir/doc")).await.unwrap();
    a.ask(Ask::RemoveDir("shared/dir")).await.unwrap();
    a.exchange().await;
    b.exchange().await;
    let of_a = Some(b"of a".to_vec());
    assert_eq!(b.content_at("shared/._file").await, of_a);
    assert_eq!(b.content_at("shared/._tree/doc").await, of_a);
    // With the file that they were for, the attributes were the last ones in the directory.
    let names = b.shared_names().await;
    assert_eq!(names, ["._file", "._kept", "._tree", "._tree/doc"]);
    a.stop().await;
    b.stop().await;
}

/// Each open of a file on macOS can create, rename or remove attributes. None of that may ask the
/// store, or fail without it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn names_of_attribute_files_are_decided_without_the_store() {
    let lab = Lab::new(0x56).await;
    let (a, b) = (lab.host().await, lab.host().await);
    a.put("shared/doc", b"of a").await;
    a.exchange().await;
    let hook = |_| Box::pin(std::future::ready(Act::Fail)) as Step;
    *a.line.hook.lock().unwrap() = Some(Arc::new(hook));
    a.ask(Ask::Create("shared/._doc")).await.unwrap();
    a.put("shared/._doc", &attributes(1)).await;
    a.ask(Ask::Rename("shared/._doc", "shared/._other"))
        .await
        .unwrap();
    a.ask(Ask::Link("shared/._other", "shared/._doc"))
        .await
        .unwrap();
    a.ask(Ask::Remove("shared/._other")).await.unwrap();
    // What is not one, or does not stay one, needs the store as before.
    a.put("shared/._mine", b"mine").await;
    // Each of them waits for some seconds, so they are made at once.
    let asks = [
        Ask::Rename("shared/._doc", "shared/new"),
        Ask::Rename("shared/doc", "shared/._doc"),
        Ask::Link("shared/._mine", "shared/._too"),
        Ask::Remove("shared/._mine"),
        Ask::MakeDir("shared/._dir"),
        Ask::Symlink("shared/._link"),
    ];
    let outcomes = super::claims::all_at_once(asks.map(|ask| a.ask(ask))).await;
    for (ask, outcome) in asks.iter().zip(outcomes) {
        assert!(outcome.is_err(), "{ask:?}");
    }
    *a.line.hook.lock().unwrap() = None;
    a.ask(Ask::MakeDir("shared/._dir")).await.unwrap();
    let taken = b.ask(Ask::MakeDir("shared/._dir")).await;
    assert_eq!(taken, Err(space_nfs::proto::NfsStat3::Exist));
    // An attribute file that becomes one of the user is a new name for the others.
    a.ask(Ask::Rename("shared/._doc", "shared/new"))
        .await
        .unwrap();
    b.exchange().await;
    assert_eq!(b.content_at("shared/new").await, Some(attributes(1)));
    a.stop().await;
    b.stop().await;
}

/// An earlier version has published attributes. A host that may not remove them there has nothing
/// of its own that the others lack.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_limited_host_does_not_name_stored_attributes_as_its_own() {
    let lab = Lab::new(0x57).await;
    let (a, b) = (lab.host().await, lab.host().await);
    a.put("shared/x", &attributes(1)).await;
    a.exchange().await;
    b.exchange().await;
    // `b` has not read the content, so it cannot tell, and shares the file as before.
    b.ask(Ask::Rename("shared/x", "shared/._x")).await.unwrap();
    let names = stored_names(&lab, SharedSlice::Coord).await;
    assert!(names.contains(&"._x".to_owned()), "{names:?}");

    let mut limited = lab.idle_host().await;
    limited.limited_to = vec![lab.ws.clone()];
    limited.start().await;
    limited.exchange().await;
    assert_eq!(limited.content_at("shared/._x").await, Some(attributes(1)));
    // The root has to be another one, or nothing is compared.
    b.ask(Ask::MakeDir("shared/dir")).await.unwrap();
    limited.exchange().await;
    limited.exchange().await;
    let unpublished = limited.publication().await.unpublished;
    assert_eq!(unpublished, Vec::<String>::new());
    for host in [a, b, limited] {
        host.stop().await;
    }
}

/// A large tree has one such file for almost every other one, so they are not read one by one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stored_attributes_are_read_at_the_same_time() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    const FILES: u8 = 24;
    let lab = Lab::new(0x58).await;
    let stored: Vec<(String, Vec<u8>)> = (0..FILES)
        .map(|seed| (format!("._{seed:02}"), attributes(seed)))
        .collect();
    let stored: Vec<(&str, &[u8])> = stored
        .iter()
        .map(|(name, content)| (name.as_str(), content.as_slice()))
        .collect();
    let host = host_with(&lab, &stored).await;
    host.write("agent-1/a", b"content").await;
    let (now, most) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let seen = Arc::clone(&most);
    let hook = move |request: Request| {
        let is_read = matches!(request.op, Op::Get | Op::Range);
        let (now, most) = (Arc::clone(&now), Arc::clone(&seen));
        Box::pin(async move {
            if is_read && request.key.starts_with("packlets/") {
                most.fetch_max(now.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                now.fetch_sub(1, Ordering::SeqCst);
            }
            Act::Go
        }) as Step
    };
    *host.line.hook.lock().unwrap() = Some(Arc::new(hook));
    host.flush().await.unwrap();
    *host.line.hook.lock().unwrap() = None;
    let expected = files(&[("a", b"content")]);
    assert_eq!(lab.committed_files().await, Ok(expected));
    let most = most.load(Ordering::SeqCst);
    assert!(most >= 4, "only {most} at the same time");
    host.stop().await;
}
