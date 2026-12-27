//! What `kleya status` says of the host that runs it. Its disk and memory are those of the machine
//! that runs the tests, so nothing here depends on whether they are full.

use super::*;
use kleya_ipc::{
    capability_socket_path,
    store_place::{
        ChosenPlace, StoreLocation, StorePlace, StorePlaceMarker, STORE_LOCATION_FILE,
        STORE_PLACE_FILE,
    },
};
use space_core::model::{LocalCopyRecord, LocalStoreRecord, SpaceIpcErrorCode, SpaceIpcRequest};
use std::path::Path;

/// Let the daemon of the Space `name` answer every request. `None` is silence.
fn space(user: &User, name: &str, answer: Option<SpaceIpcResponse>) -> Kleyad {
    let spaces = CapabilityName::new("spaces").unwrap();
    let path = capability_socket_path(&user.path("run"), &spaces, name).unwrap();
    let listener = PrivateUnixListener::bind(path).unwrap();
    Kleyad(tokio::spawn(async move {
        loop {
            let mut stream = listener.accept().await;
            let request: SpaceIpcRequest = read_frame(&mut stream).await.unwrap();
            assert!(
                matches!(request, SpaceIpcRequest::Status { .. }),
                "it changes nothing"
            );
            match &answer {
                Some(answer) => write_frame(&mut stream, answer).await.unwrap(),
                None => {
                    let _ = stream.read_u8().await;
                }
            }
        }
    }))
}

/// Where the command has the state of Spaces, below its home directory.
const STATE: &str = ".config/kleya/spaces";

/// Leave the record of a local store, as a daemon that has ended does.
fn store(user: &User, name: &str, flushed: bool) {
    store_at(&user.path(STATE).join(name), flushed);
}

/// Leave the record of a local store in `place`.
fn store_at(place: &Path, flushed: bool) {
    let dir = place.join("store");
    fs::create_dir_all(&dir).unwrap();
    let record = LocalStoreRecord {
        version: 1,
        space_id: SpaceId::from_raw_pubkeys(&[1; 1952], &[2; 32]),
        local_disk_salt_b64: B64.encode([5; 32]),
        flushed,
    };
    let record = serde_json::to_vec(&record).unwrap();
    fs::write(dir.join("store.json"), record).unwrap();
}

/// The item of this host, and its problems apart from those of the machine.
async fn look(user: &User) -> (Out, Value, Vec<String>) {
    let out = user.status(&["--json"]).await;
    let host = out.items()[0].clone();
    assert_eq!(
        (&host["host"], &host["is_this_host"]),
        (&"this-host".into(), &true.into())
    );
    let problems = host["problems"].as_array().unwrap().iter();
    let of_kleya = problems.filter(|it| !matches!(it["kind"].as_str(), Some("disk" | "memory")));
    let texts = of_kleya
        .map(|it| it["text"].as_str().unwrap().to_owned())
        .collect();
    (out, host, texts)
}

fn entries(dir: &Path) -> Vec<String> {
    let entries = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name());
    let mut names: Vec<_> = entries.map(|name| name.into_string().unwrap()).collect();
    names.sort();
    names
}

#[tokio::test]
async fn a_host_without_nodes_starts_no_kleyad_and_changes_nothing() {
    let user = User::new();
    let mark = user.path("started");
    user.executable("kleyad", &format!(": >'{}'", mark.display()));
    let (out, host, problems) = look(&user).await;
    assert!(problems.is_empty(), "{out:?}");
    assert!(!mark.exists(), "it has started a kleyad");
    assert_eq!(entries(user.tmp.path()), ["bin", "config.toml", "run"]);
    assert_eq!(entries(&user.path("run")), [""; 0]);
    let health = &host["health"];
    assert!(health["memory"]["limit_bytes"].as_u64().unwrap() > 0);
    assert!(health["volumes"][0]["total_bytes"].as_u64().unwrap() > 0);
    assert!(host.get("kleyad_revision").is_none());

    let rows = user.status(&[]).await;
    let row = rows
        .lines()
        .into_iter()
        .find(|line| line[0] == "host")
        .unwrap();
    assert_eq!(row.len(), 7);
    assert_eq!((row[1], row[6]), ("this-host", "-"));
    assert!(
        row[3].starts_with("disk ") && row[4].starts_with("memory "),
        "{row:?}"
    );
}

#[tokio::test]
async fn a_space_that_has_not_reached_its_bucket_for_an_hour_is_a_problem() {
    let user = User::new();
    let mut status = space_status("work", 10 * HOUR);
    if let SpaceIpcResponse::Status {
        durability: Some(durability),
        ..
    } = &mut status
    {
        durability.shared.last_applied_at = Some(now() - HOUR - 50);
        durability.shared.last_error = Some("storage adapter s3: dispatch failure".into());
    }
    let _space = space(&user, "work", Some(status));
    let (out, host, problems) = look(&user).await;
    assert_eq!(out.code, 1);
    assert_eq!(host["spaces"][0]["durability"]["shared"]["state"], "clean");
    let [problem] = &problems[..] else {
        panic!("{problems:?}");
    };
    for part in ["since 20", "(1h 0m)", "dispatch failure", "'aws sso login'"] {
        assert!(problem.contains(part), "no {part} in {problem}");
    }
}

#[tokio::test]
async fn a_space_without_its_daemon_is_judged_by_its_store() {
    let user = User::new();
    user.configure_space("kept");
    store(&user, "kept", false);
    store(&user, "done", true);
    // A daemon that was killed leaves its socket, and nothing else says that it had a Space.
    let dead = space(&user, "dead", None);
    dead.0.abort();
    // Until its socket is closed, it could still be asked.
    while !dead.0.is_finished() {
        tokio::task::yield_now().await;
    }
    let (_, host, problems) = look(&user).await;
    let [problem] = &problems[..] else {
        panic!("{problems:?}");
    };
    assert!(
        problem.starts_with("space 'kept': its local store may have edits"),
        "{problem}"
    );
    assert!(problem.ends_with("run kleya space mount kept"), "{problem}");
    let spaces: Vec<_> = host["spaces"].as_array().unwrap().iter().collect();
    let names: Vec<_> = spaces
        .iter()
        .map(|it| it["space"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["done", "kept"]);
    assert!(spaces
        .iter()
        .all(|it| it["running"] == false && it["store_retained"] == true));

    let damaged = user.path(STATE).join("done/store/store.json");
    fs::write(damaged, "{").unwrap();
    let (_, host, _) = look(&user).await;
    let unknown = host["unknown"].to_string();
    assert!(
        unknown.contains("space 'done': its local store cannot be read"),
        "{unknown}"
    );
}

/// No daemon runs, so only the record says that the files are there.
#[tokio::test]
async fn files_that_a_local_copy_has_left_are_a_problem_without_a_daemon() {
    let user = User::new();
    user.configure_space("work");
    store(&user, "work", false);
    let boot = "0c0de000-0000-4000-8000-000000000000".to_owned();
    let space_id = SpaceId::from_raw_pubkeys(&[1; 1952], &[2; 32]);
    let record = LocalCopyRecord::new(space_id, "/home/me/space/work".into(), boot).unwrap();
    let place = user.path(STATE).join("work").join(LocalCopyRecord::FILE);
    for written in [serde_json::to_vec(&record).unwrap(), b"{".to_vec()] {
        fs::write(&place, written).unwrap();
        let (_, _, problems) = look(&user).await;
        let [problem] = &problems[..] else {
            panic!("{problems:?}");
        };
        let expected = "space 'work': files of a local copy that was not ended are left";
        assert!(problem.starts_with(expected), "{problem}");
        assert!(problem.contains("run kleya space mount work with --copy"));
    }
}

#[tokio::test]
async fn a_store_on_a_chosen_disk_counts_also_while_the_disk_is_away() {
    let user = User::new();
    user.configure_space("kept");
    // What the daemon records when the user has chosen a place. Its path has no symbolic link.
    let disk = fs::canonicalize(user.tmp.path()).unwrap().join("disk");
    let place = disk.join("kept");
    store_at(&place, false);
    fs::set_permissions(&place, fs::Permissions::from_mode(0o700)).unwrap();
    let marker = serde_json::to_vec(&StorePlaceMarker::new(digest('7'))).unwrap();
    fs::write(place.join(STORE_PLACE_FILE), marker).unwrap();
    let location = StoreLocation::new(StorePlace::Chosen(ChosenPlace {
        path: place.to_str().unwrap().into(),
        place_id: digest('7'),
    }));
    let state = user.path(STATE).join("kept");
    fs::create_dir_all(&state).unwrap();
    let location = serde_json::to_vec(&location).unwrap();
    fs::write(state.join(STORE_LOCATION_FILE), location).unwrap();

    let (out, host, problems) = look(&user).await;
    let [problem] = &problems[..] else {
        panic!("{out:?}");
    };
    let expected = "space 'kept': its local store may have edits that are stored nowhere else";
    assert!(problem.starts_with(expected), "{problem}");
    assert_eq!(host["spaces"][0]["store_retained"], true);

    fs::rename(&disk, user.path("away")).unwrap();
    let (out, host, problems) = look(&user).await;
    assert_ne!(out.code, 0, "{out:?}");
    assert!(problems.is_empty(), "nobody knows what is in it: {out:?}");
    let unknown = host["unknown"].as_array().unwrap().iter();
    let unknown: Vec<&str> = unknown.map(|it| it.as_str().unwrap()).collect();
    let of_kept = "space 'kept': its local store cannot be read: the local store of";
    let line = unknown.iter().find(|line| line.starts_with(of_kept));
    let line = line.unwrap_or_else(|| panic!("{out:?}"));
    assert!(line.contains("Connect the disk"), "{line}");
    assert_eq!(host["spaces"][0]["space"], "kept");
}

#[tokio::test]
async fn a_daemon_that_is_silent_or_answers_nonsense_is_unknown() {
    let user = User::new();
    let failing = SpaceIpcResponse::Error {
        code: SpaceIpcErrorCode::Io,
        reason: "disk is broken".into(),
    };
    let idle = SpaceIpcResponse::Error {
        code: SpaceIpcErrorCode::NotFound,
        reason: "attached space 'idle'".into(),
    };
    let _spaces = [
        space(&user, "failing", Some(failing)),
        space(&user, "idle", Some(idle)),
        space(&user, "other", Some(space_status("work", HOUR))),
        space(&user, "silent", None),
        space(&user, "wrong", Some(SpaceIpcResponse::Ok)),
    ];
    let (out, host, problems) = look(&user).await;
    assert!(problems.is_empty(), "{out:?}");
    let unknown: Vec<&str> = host["unknown"]
        .as_array()
        .unwrap()
        .iter()
        .map(|it| it.as_str().unwrap())
        .collect();
    let of_spaces: Vec<&&str> = unknown
        .iter()
        .filter(|it| it.starts_with("space "))
        .collect();
    let expected = [
        "space 'failing': disk is broken",
        "space 'other': its daemon has answered for another Space",
        "space 'silent': its daemon did not answer within 15 s",
        "space 'wrong': its daemon has sent another answer than its status",
    ];
    assert_eq!(of_spaces, expected.iter().collect::<Vec<_>>());
    assert_eq!(
        host["spaces"].as_array().unwrap().len(),
        5,
        "each has its line"
    );
}

#[tokio::test]
async fn a_kleyad_of_another_build_is_named_and_asks_no_node() {
    let user = User::new();
    user.pair(&["dev"]);
    let _kleyad = user.kleyad_with("0123456789ab", Vec::new(), |_, _| {
        unreachable!("the Node was asked")
    });
    let out = user.status(&["--json"]).await;
    assert_eq!(out.code, 1, "{out:?}");
    let items = out.items();
    assert!(kinds(&items[0]).contains(&"revision"), "{out:?}");
    let node = items[1]["unknown"][0].as_str().unwrap();
    assert!(
        node.starts_with("was not asked, because the kleyad of this host"),
        "{node}"
    );
    assert!(node.contains("Run kleya daemon stop"), "{node}");
    assert_eq!(user.status(&["dev"]).await.code, 74);
}

#[tokio::test]
async fn a_kleyad_that_does_not_start_hides_neither_this_host_nor_the_nodes() {
    let user = User::new();
    user.pair(&["dev"]);
    user.executable("kleyad", "exit 3");
    let out = user.status(&["--json"]).await;
    let items = out.items();
    assert_eq!(items.len(), 2);
    assert!(items[0]["health"]["memory"].is_object());
    for item in &items {
        let unknown = item["unknown"].to_string();
        assert!(unknown.contains("exit status: 3"), "{unknown}");
        assert!(unknown.contains("kleyad serve"), "{unknown}");
    }
}

#[tokio::test]
async fn a_handle_that_is_not_paired_prints_nothing() {
    let user = User::new();
    for with_store in [false, true] {
        if with_store {
            user.pair(&["dev"]);
        }
        let out = user.status(&["nobody", "--json"]).await;
        assert_eq!((out.code, out.stdout.as_str()), (3, ""), "{out:?}");
    }
}
