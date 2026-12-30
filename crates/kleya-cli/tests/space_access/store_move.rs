//! `kleya space store move` with a real daemon, whose mounts are not real.

use crate::{
    bench::{finish, Out},
    place::{has, has_store, older_status, private, quoted, run_with_state, stop, Site},
};
use kleya_core::util::shell_word;
use kleya_core::CapabilityName;
use kleya_ipc::{
    capability_socket_path, read_frame, store_place::LEASE_MARKS_FILE, write_frame,
    PrivateUnixListener,
};
use rustix::process::Signal;
use space_core::model::{
    SpaceIpcErrorCode, SpaceIpcRequest, SpaceIpcResponse, StoreMoveState, StoreVolume,
};
use space_nfs::proto::{CreateHow3, SAttr3};
use std::{
    fs,
    path::Path,
    sync::{
        atomic::{AtomicU32, Ordering},
        Arc,
    },
    time::Duration,
};

const MOVE: [&str; 3] = ["store", "move", "alpha"];

/// The words that a shell makes of a line which `kleya` has printed, without `kleya` itself.
fn words(line: &str) -> Vec<String> {
    let script = format!("printf '%s\\n' {line}");
    let split = std::process::Command::new("sh")
        .args(["-c", &script])
        .output();
    let split = String::from_utf8(split.unwrap().stdout).unwrap();
    let mut words = split.lines().map(str::to_owned);
    assert_eq!(words.next().as_deref(), Some("kleya"));
    words.collect()
}

async fn run_printed(site: &Site, line: &str) -> Out {
    let words = words(line);
    let mut words: Vec<&str> = words.iter().map(String::as_str).collect();
    // The harness gives the option already.
    if words[0] == "--config" {
        let config = words.drain(..2).nth(1).unwrap();
        assert_eq!(Path::new(config), site.config());
    }
    finish(site.bench.machine.kleya(&words).spawn().unwrap()).await
}

/// The commands that a message has in lines of their own.
fn commands(out: &Out) -> Vec<&str> {
    let lines = out.printed.lines().map(str::trim_start);
    lines.filter(|line| line.starts_with("kleya ")).collect()
}

pub async fn write(site: &Site, path: &str, bytes: &[u8]) {
    let vfs = site.daemon.as_ref().unwrap().daemon().vfs().await.unwrap();
    let (dir, name) = path.rsplit_once('/').unwrap();
    let dir = vfs.lookup_rel_path(dir).unwrap().unwrap();
    let how = CreateHow3::Unchecked(SAttr3::default());
    let file = vfs.create(dir, name, how).await.unwrap();
    vfs.write(file.ino, 0, bytes).await.unwrap();
}

pub async fn read(site: &Site, path: &str) -> Vec<u8> {
    let vfs = site.daemon.as_ref().unwrap().daemon().vfs().await.unwrap();
    let ino = vfs.lookup_rel_path(path).unwrap().unwrap();
    vfs.read(ino, 0, 1_024).await.unwrap().data
}

#[tokio::test(flavor = "multi_thread")]
async fn a_store_is_moved_to_the_place_of_the_setting_and_back() {
    let mut site = Site::new().await;
    site.mount().await.exits(0);
    write(&site, "ws/main/edit.txt", b"mine").await;
    site.unmount_offline().await;
    site.set_dir(&site.disk(0));

    let out = site.run(&MOVE).await.exits(0);
    let (old, new) = (site.state().join("alpha"), site.disk(0).join("alpha"));
    let done = format!("the local store of space 'alpha' is at {}\n", quoted(&new));
    assert_eq!(out.stdout, done);
    assert!(has_store(&site.disk(0)) && !has_store(&site.state()));

    // Again, there is nothing to do.
    let out = site.run(&MOVE).await.exits(0);
    assert_eq!((out.stdout, out.stderr), (done, String::new()));

    // The daemon was left running, and the mount goes on with the edit.
    let out = site.mount().await.exits(0);
    assert!(!out.stderr.contains("local store"), "{out:?}");
    assert_eq!(read(&site, "ws/main/edit.txt").await, b"mine");
    let status = site.status().await;
    assert_eq!(status["store_dir"], status["configured_store_dir"]);

    // Back to the default place, because the line was removed.
    site.unmount_offline().await;
    site.set("");
    let out = site.run(&[&MOVE[..], &["--json"]].concat()).await.exits(0);
    let json: serde_json::Value = serde_json::from_str(&out.stdout).unwrap();
    let data = &json["data"];
    assert_eq!(data["store_dir"], old.display().to_string());
    assert_eq!(data["space_name"], "alpha");
    assert!(data["copied_bytes"].as_u64().unwrap() > 0 && data["leftover"].is_null());
    assert!(has_store(&site.state()) && !new.exists());
    site.mount().await.exits(0);
    assert_eq!(read(&site, "ws/main/edit.txt").await, b"mine");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_commands_for_a_mounted_space_work_as_printed() {
    let mut site = Site::new().await;
    let mountpoint = site.bench.machine.path("my 'own' files");
    let shown = mountpoint.display().to_string();
    let options = ["--mountpoint", &shown, "--lease-mode", "strict"];
    let mount = [
        &["mount", "alpha", "--ws", "main", "--site", "home"],
        &options[..],
    ]
    .concat();
    site.run(&mount).await.exits(0);
    site.run(&["ws", "attach", "alpha", "other"]).await.exits(0);
    write(&site, "ws/main/a.txt", b"1").await;
    write(&site, "ws/other/b.txt", b"2").await;
    let before = site.status().await;
    site.set_dir(&site.disk(0));

    let listing = |site: &Site| {
        (
            has_store(&site.state()),
            site.disk(0).join("alpha").exists(),
        )
    };
    let out = site.run(&MOVE).await.exits(2);
    assert_eq!(listing(&site), (true, false));
    // The daemon names the commands, and does not know the option.
    let way_on = format!(
        "space 'alpha' is mounted. Its local store can be moved once it is unmounted. No edit is \
         lost by that:\n  kleya --config {} space unmount alpha --offline\n",
        shell_word(&site.config().to_string_lossy())
    );
    has(&out, &[&way_on]);
    let printed = commands(&out);
    assert_eq!(printed.len(), 3, "{out:?}");
    run_printed(&site, printed[0]).await.exits(0);
    site.restart().await;
    run_printed(&site, printed[1]).await.exits(0);
    run_printed(&site, printed[2]).await.exits(0);

    let after = site.status().await;
    for same in ["mountpoint", "leased_workspaces", "space_id"] {
        assert_eq!(after[same], before[same], "{same}");
    }
    assert_eq!(after["grant"]["site"], "home");
    assert_eq!(after["leased_workspaces"].as_array().unwrap().len(), 2);
    assert!(printed[2].contains("--lease-mode strict"), "{out:?}");
    assert_eq!(read(&site, "ws/main/a.txt").await, b"1");
    assert_eq!(read(&site, "ws/other/b.txt").await, b"2");
    assert_eq!(listing(&site), (false, true));
}

/// The way that the message about a difference names first.
#[tokio::test(flavor = "multi_thread")]
async fn the_command_for_a_difference_works_as_printed() {
    let mut site = Site::new().await;
    site.leave_store().await;
    site.set_dir(&site.disk(0));
    let out = site.mount().await.exits(2);
    let line = out.stderr.lines().find(|line| line.starts_with("to move"));
    let command = line.unwrap().split_once(": ").unwrap().1.trim_start();
    run_printed(&site, command).await.exits(0);
    site.mount().await.exits(0);
    assert!(has_store(&site.disk(0)) && !has_store(&site.state()));
}

#[tokio::test(flavor = "multi_thread")]
async fn without_a_store_the_place_is_recorded_for_the_next_mount() {
    let mut site = Site::new().await;
    site.set_dir(&site.disk(0));
    let out = site.run(&MOVE).await.exits(0);
    assert!(
        out.stdout.contains("the next mount makes it at "),
        "{out:?}"
    );
    assert!(!has_store(&site.disk(0)));
    // A daemon that starts without `kleya` goes by it.
    site.unmount_offline().await;
    site.set("");
    let out = site.status_text().await;
    assert!(!out.contains("usb"), "there is no store to show: {out}");
    site.set_dir(&site.disk(0));
    site.mount().await.exits(0);
    assert!(has_store(&site.disk(0)) && !has_store(&site.state()));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_move_that_cannot_be_made_changes_nothing() {
    let mut site = Site::new().await;
    site.set_dir(&site.disk(0));
    site.leave_store().await;
    let missing = site.disk(1).join("none");
    site.set_dir(&missing);
    let before = site.listing();
    let out = site.run(&MOVE).await.exits(2);
    has(&out, &["does not exist", &quoted(&missing)]);
    assert_eq!(site.listing(), before);

    // Its own place is gone.
    fs::rename(site.disk(0), site.disk(1).join("away")).unwrap();
    site.set_dir(&site.state());
    let out = site.run(&MOVE).await.exits(2);
    has(&out, &["which is not there", "may have edits"]);
    assert!(!has_store(&site.state()));

    let out = site.run(&["store", "move", "beta"]).await.exits(3);
    has(&out, &["beta"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn marks_of_an_earlier_version_are_brought_by_a_move() {
    let mut site = Site::new().await;
    site.leave_store().await;
    let earlier = site.disk(1).join("kleya/spaces");
    private(&earlier.join("alpha"));
    let marks = earlier.join("alpha").join(LEASE_MARKS_FILE);
    let own = site.state().join("alpha").join(LEASE_MARKS_FILE);
    fs::copy(&own, &marks).unwrap();
    site.set_dir(&earlier);
    let out = site.run(&["gc", "alpha", "--dry-run"]).await.exits(2);
    has(&out, &["store move alpha` first", &quoted(&marks)]);
    let out = run_with_state(&site, &site.disk(1), &MOVE).await;
    assert!(out
        .exits(0)
        .stdout
        .contains(&quoted(&earlier.join("alpha"))));
    assert!(!marks.exists() && has_store(&earlier));
    site.run(&["gc", "alpha", "--dry-run"]).await.exits(0);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_progress_of_a_move_goes_to_stderr() {
    let mut site = Site::new().await;
    stop(&mut site).await;
    let states = [
        StoreMoveState::Checking,
        StoreMoveState::Copying,
        StoreMoveState::Copying,
        StoreMoveState::Comparing,
        StoreMoveState::Done,
    ];
    let (daemon, _) = fake_daemon(&site, move |before, _| at(states[before as usize], None));
    let out = site.run(&MOVE).await.exits(0);
    let to = quoted(&site.state().join("alpha"));
    let copying =
        format!("copying 2 bytes from '/old/alpha' to {to} (volume '/disk', exfat, 5.0 TiB free)");
    let lines: Vec<&str> = out.stderr.lines().collect();
    assert_eq!(lines.len(), 3, "{out:?}");
    assert_eq!(
        (lines[0], lines[2]),
        (copying.as_str(), "comparing the copy")
    );
    assert!(
        lines[1].contains("volume '/disk' is exfat, on which"),
        "{out:?}"
    );
    daemon.abort();
    assert!(daemon.await.unwrap_err().is_cancelled());
}

/// Answer requests to move the store by `answer`, which gets how many there were before.
fn fake_daemon(
    site: &Site,
    answer: impl Fn(u32, bool) -> SpaceIpcResponse + Send + 'static,
) -> (tokio::task::JoinHandle<()>, Arc<AtomicU32>) {
    let spaces = CapabilityName::new("spaces").unwrap();
    let socket = capability_socket_path(&site.bench.machine.path("run"), &spaces, "alpha");
    let listener = PrivateUnixListener::bind(socket.unwrap()).unwrap();
    let asked = Arc::new(AtomicU32::new(0));
    let count = Arc::clone(&asked);
    let task = tokio::spawn(async move {
        loop {
            let mut stream = listener.accept().await;
            let request = read_frame::<_, SpaceIpcRequest>(&mut stream).await;
            let answer = match request.unwrap() {
                SpaceIpcRequest::MoveStore { cancel, .. } => {
                    answer(count.fetch_add(1, Ordering::SeqCst), cancel)
                }
                _ => older_status(),
            };
            tokio::time::sleep(Duration::from_millis(20)).await;
            let _ = write_frame(&mut stream, &answer).await;
        }
    });
    (task, asked)
}

pub fn at(state: StoreMoveState, leftover: Option<&str>) -> SpaceIpcResponse {
    SpaceIpcResponse::StoreMove {
        state,
        store_dir: "/old/alpha".into(),
        done_bytes: 1,
        total_bytes: 2,
        volume: Some(StoreVolume {
            mountpoint: "/disk".into(),
            file_system: "exfat".into(),
            available_bytes: 5 << 40,
            ignores_owners: false,
        }),
        leftover: leftover.map(str::to_owned),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupted_command_ends_the_move() {
    let mut site = Site::new().await;
    stop(&mut site).await;
    // The new place counts already, or not yet.
    for (end, code) in [(StoreMoveState::Cancelled, 130), (StoreMoveState::Done, 0)] {
        let (daemon, asked) = fake_daemon(&site, move |_, cancel| {
            at(if cancel { end } else { StoreMoveState::Copying }, None)
        });
        let is_copying = async {
            while asked.load(Ordering::SeqCst) < 3 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        let machine = &site.bench.machine;
        let out = machine.stop(&MOVE, Signal::INT, is_copying).await;
        let out = out.exits(code);
        assert_eq!(out.stdout.is_empty(), code == 130, "{out:?}");
        assert_eq!(out.stderr.contains("stays at '/old/alpha'"), code == 130);
        daemon.abort();
        assert!(daemon.await.unwrap_err().is_cancelled());
    }
}

/// The move waits for an unmount, and the daemon that has ended the Space cannot make it any more.
#[tokio::test(flavor = "multi_thread")]
async fn a_move_during_an_unmount_is_made_by_the_next_daemon() {
    let mut site = Site::new().await;
    stop(&mut site).await;
    let (daemon, asked) = fake_daemon(&site, |before, _| match before {
        0 => at(StoreMoveState::Checking, None),
        1 | 2 => SpaceIpcResponse::Error {
            code: SpaceIpcErrorCode::Io,
            reason: "io: kleya-spaced is stopping; repeat the command".into(),
        },
        _ => at(StoreMoveState::Done, None),
    });
    let out = site.run(&MOVE).await.exits(0);
    assert_eq!(asked.load(Ordering::SeqCst), 4, "{out:?}");
    has(&out, &["space 'alpha' is being unmounted; waiting"]);
    daemon.abort();
    assert!(daemon.await.unwrap_err().is_cancelled());
}

/// The daemon tells the end once, and then knows of no move that could be cancelled.
#[tokio::test(flavor = "multi_thread")]
async fn an_end_that_is_on_its_way_during_an_interrupt_is_not_lost() {
    let mut site = Site::new().await;
    stop(&mut site).await;
    let (daemon, asked) = fake_daemon(&site, |before, _| match before {
        0 | 1 => at(StoreMoveState::Comparing, None),
        2 => {
            std::thread::sleep(Duration::from_millis(400));
            at(StoreMoveState::Done, Some("/usb/alpha"))
        }
        _ => at(StoreMoveState::Cancelled, None),
    });
    let is_ending = async {
        while asked.load(Ordering::SeqCst) < 3 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let out = site.bench.machine.stop(&MOVE, Signal::INT, is_ending).await;
    let out = out.exits(0);
    has(&out, &["the old local store at '/usb/alpha'"]);
    daemon.abort();
    assert!(daemon.await.unwrap_err().is_cancelled());
}

#[tokio::test(flavor = "multi_thread")]
async fn the_end_of_a_move_is_reported_as_the_daemon_tells_it() {
    let mut site = Site::new().await;
    stop(&mut site).await;
    let error = |code, reason: &str| SpaceIpcResponse::Error {
        code,
        reason: reason.into(),
    };
    let older = "invalid SpaceIpcRequest JSON: unknown variant `move-store`, expected one of";
    let ends = [
        (
            at(StoreMoveState::Done, Some("/usb/alpha")),
            0,
            "the old local store at '/usb/alpha'",
        ),
        (
            error(SpaceIpcErrorCode::Io, "the disk is full"),
            74,
            "the disk is full",
        ),
        (
            error(SpaceIpcErrorCode::Invalid, older),
            2,
            "run `kleya space daemon stop alpha`",
        ),
    ];
    for (end, code, says) in ends {
        let (daemon, _) = fake_daemon(&site, move |before, _| {
            if before == 0 && code != 2 {
                return at(StoreMoveState::Comparing, None);
            }
            end.clone()
        });
        let out = site.run(&MOVE).await.exits(code);
        has(&out, &[says]);
        daemon.abort();
        assert!(daemon.await.unwrap_err().is_cancelled());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn two_stores_become_one_by_the_printed_steps() {
    let mut site = Site::new().await;
    site.set_dir(&site.disk(0));
    site.mount().await.exits(0);
    write(&site, "ws/main/new.txt", b"new").await;
    site.unmount_offline().await;
    // An older version, which knows no record, begins one at the default place.
    let record = site.state().join("alpha/store-location.json");
    let aside = site.bench.machine.path("record");
    fs::rename(&record, &aside).unwrap();
    site.set("");
    // In another workspace, because `main` would get a quarantine, which keeps its store.
    site.run(&["mount", "alpha", "--ws", "side"]).await.exits(0);
    write(&site, "ws/side/older.txt", b"older").await;
    site.unmount_offline().await;
    fs::rename(&aside, &record).unwrap();
    site.set_dir(&site.disk(0));

    let out = site.mount().await.exits(2);
    has(&out, &["has two local stores on this host"]);
    let steps: Vec<&str> = out
        .stderr
        .lines()
        .filter(|line| line.starts_with("  "))
        .collect();
    let steps: Vec<&str> = steps.into_iter().map(str::trim_start).collect();
    let steps: Vec<&str> = steps
        .into_iter()
        .filter(|line| line.starts_with("mv ") || line.starts_with("kleya "))
        .collect();
    assert_eq!(steps.len(), 5, "{out:?}");
    for step in steps {
        if step.starts_with("mv ") {
            let moved = std::process::Command::new("sh").args(["-c", step]).status();
            assert!(moved.unwrap().success(), "{step}");
            continue;
        }
        run_printed(&site, step).await.exits(0);
        if step.contains("unmount") {
            assert!(!has_store(&site.disk(0)), "everything is in the bucket");
            site.restart().await;
        }
    }
    assert!(has_store(&site.disk(0)) && !has_store(&site.state()));
    site.mount().await.exits(0);
    assert_eq!(read(&site, "ws/main/new.txt").await, b"new");
    assert_eq!(read(&site, "ws/side/older.txt").await, b"older");
}
