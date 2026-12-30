//! The place of the local store as a user sees it: `kleya` with a real daemon, whose mounts are
//! not real.

use crate::{
    bench::{finish, Bench, Fate, Out},
    nfs_client::RpcClient,
    on_terminal::OnTerminal,
    store_move::{read, write},
};
use async_trait::async_trait;
use kleya_core::util::shell_word;
use kleya_core::CapabilityName;
use kleya_ipc::{
    capability_socket_path, read_frame, store_place::LEASE_MARKS_FILE, write_frame,
    PrivateUnixListener,
};
use kleya_net::{bind_endpoint, BusRouter, BusServer, HostIdentity};
use space_core::{
    model::{SpaceIpcErrorCode, SpaceIpcRequest, SpaceIpcResponse, SpaceName},
    ports::SystemClock,
    Result,
};
use space_daemon::{
    bus::KleyadSockets,
    limits::LAST_WRITE_BACK_TIMEOUT,
    os_mount::{OsMounts, SystemMounts, WrittenBack},
    run::{start, RunningDaemon},
    service::DaemonOptions,
};
use space_nfs::{MountRequest, NfsAddress, NfsEndpoint, OwnMount, StuckMount};
use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

/// Mounts that always work. No kernel sees them, and nobody uses them.
pub struct NoMounts;

#[async_trait]
impl OsMounts for NoMounts {
    fn endpoint(&self, run_dir: &Path, space: &SpaceName) -> Result<NfsEndpoint> {
        SystemMounts.endpoint(run_dir, space)
    }

    async fn mount(&self, address: &NfsAddress, request: MountRequest<'_>) -> Result<()> {
        // What the mount command of a system does.
        let mut client = RpcClient::connect(address).await;
        let path = format!("/{}/{}", request.space, request.token);
        assert_eq!(client.mnt(&path).await.0, 0);
        Ok(())
    }

    async fn write_back(&self, _mountpoint: &Path) -> Result<WrittenBack> {
        Ok(WrittenBack::Stored)
    }

    async fn unmount(&self, _mountpoint: &Path, _limit: Duration) -> Result<()> {
        Ok(())
    }

    async fn force_unmount(
        &self,
        _mount: OwnMount<'_>,
        _limit: Duration,
    ) -> Result<Option<StuckMount>> {
        Ok(None)
    }
}

/// One machine with the Space `alpha` and two disks. A blank and a quote in the path show whether
/// what is printed can be pasted into a shell.
pub struct Site {
    pub bench: Bench,
    disks: tempfile::TempDir,
    cancel: CancellationToken,
    pub daemon: Option<RunningDaemon>,
}

pub const DISKS: [&str; 2] = ["usb's disk", "other"];

impl Site {
    pub async fn new() -> Self {
        let bench = Bench::new().await;
        // Not in `/tmp`, which is a `tmpfs` on many hosts.
        let disks = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        for disk in DISKS {
            fs::create_dir(disks.path().join(disk)).unwrap();
        }
        let cancel = CancellationToken::new();
        let identity = Arc::new(HostIdentity::generate_ephemeral().unwrap());
        let endpoint = bind_endpoint(identity.transport.clone(), vec![], true).await;
        let router = Arc::new(BusRouter::new(endpoint.unwrap(), identity, "test".into()));
        let server = BusServer::bind(&bench.machine.path("run"), router, None).unwrap();
        tokio::spawn(server.run(cancel.clone()));
        let mut site = Self {
            bench,
            disks,
            cancel,
            daemon: None,
        };
        site.serve();
        site
    }

    pub fn state(&self) -> PathBuf {
        self.bench.machine.path(".config/kleya/spaces")
    }

    pub fn disk(&self, at: usize) -> PathBuf {
        fs::canonicalize(self.disks.path()).unwrap().join(DISKS[at])
    }

    /// Start the daemon, as `kleya` does if none runs.
    pub fn serve(&mut self) {
        assert!(self.daemon.is_none());
        self.daemon = Some(start(self.options(), CancellationToken::new()).unwrap());
    }

    pub fn options(&self) -> DaemonOptions {
        let run_dir = self.bench.machine.path("run");
        DaemonOptions {
            space: SpaceName::new("alpha").unwrap(),
            sockets: KleyadSockets::in_run_dir(&run_dir),
            run_dir,
            state_dir: self.state(),
            home_dir: None,
            config_home: None,
            object_store_override: Some(self.bench.disk.clone()),
            cache_max_bytes_override: None,
            os_mounts: Arc::new(NoMounts),
            clock: Arc::new(SystemClock),
            last_write_back_timeout: LAST_WRITE_BACK_TIMEOUT,
            heartbeats_on_request: false,
            flushes_in_background: false,
            follows_contributions: false,
            space_format: space_core::limits::SPACE_FORMAT,
            cache_home: None,
        }
    }

    /// Wait for the end of a daemon that was asked to end, and start the next one.
    pub async fn restart(&mut self) {
        self.daemon.take().unwrap().wait().await.unwrap();
        self.serve();
    }

    /// Write the settings of `[spaces]`.
    pub fn set(&self, lines: &str) {
        let path = self.config();
        let text = fs::read_to_string(&path).unwrap();
        let kept = text.split("[spaces").next().unwrap();
        fs::write(path, format!("{kept}{lines}")).unwrap();
    }

    pub fn set_dir(&self, dir: &Path) {
        self.set(&format!("[spaces]\nstore_dir = \"{}\"\n", dir.display()));
    }

    pub fn config(&self) -> PathBuf {
        self.bench.machine.path("config.toml")
    }

    pub async fn run(&self, args: &[&str]) -> Out {
        self.bench.machine.run(args).await
    }

    pub async fn mount(&self) -> Out {
        let mountpoint = self.bench.machine.path("mnt").display().to_string();
        let args = [
            "mount",
            "alpha",
            "--ws",
            "main",
            "--mountpoint",
            &mountpoint,
        ];
        self.run(&args).await
    }

    /// End the daemon, and leave the store.
    pub async fn unmount_offline(&mut self) {
        self.run(&["unmount", "alpha", "--offline"]).await.exits(0);
        self.restart().await;
    }

    /// Mount, and leave a store at the place that the configuration names.
    pub async fn leave_store(&mut self) {
        self.mount().await.exits(0);
        self.unmount_offline().await;
    }

    /// Everything on both disks and in the state directory of the Space.
    pub fn listing(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut found = BTreeMap::new();
        let mut dirs = vec![self.disks.path().to_path_buf(), self.state()];
        while let Some(dir) = dirs.pop() {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                let bytes = if path.is_dir() {
                    dirs.push(path.clone());
                    Vec::new()
                } else {
                    fs::read(&path).unwrap()
                };
                found.insert(path, bytes);
            }
        }
        found
    }

    /// What `status` prints, whether or not there is a store.
    pub async fn status_text(&self) -> String {
        let out = self.run(&["status", "alpha"]).await;
        format!("{}{}", out.stdout, out.stderr)
    }

    pub async fn status(&self) -> serde_json::Value {
        let out = self.run(&["status", "alpha", "--json"]).await.exits(0);
        serde_json::from_str::<serde_json::Value>(&out.stdout).unwrap()["data"].take()
    }
}

impl Drop for Site {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// `path` as one word for a shell.
pub fn quoted(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', r"'\''"))
}

pub fn has(out: &Out, parts: &[&str]) {
    for part in parts {
        let is_said = out.stderr.contains(part) || out.printed.contains(part);
        assert!(is_said, "no '{part}' in {out:#?}");
    }
}

pub fn has_store(place: &Path) -> bool {
    place.join("alpha/store/store.json").exists()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_store_is_named() {
    let mut site = Site::new().await;
    let made = "made a new local store for space 'alpha' at ";
    let out = site.mount().await.exits(0);
    assert_eq!(out.stdout.lines().count(), 1, "{out:?}");
    let place = quoted(&site.state().join("alpha"));
    has(&out, &[&format!("{made}{place} (volume '"), " free)\n"]);
    let earlier = "set spaces.alpha.store_dir to '<XDG_STATE_HOME>/kleya/spaces'";
    has(&out, &[earlier]);

    // To renew the grant makes nothing, and neither does a mount that goes on with a store.
    let out = site.mount().await.exits(0);
    assert!(!out.stderr.contains("local store"), "{out:?}");
    site.unmount_offline().await;
    let out = site.mount().await.exits(0);
    assert!(!out.stderr.contains("local store"), "{out:?}");

    // The next new one says nothing of an earlier version, because a place is recorded.
    site.run(&["unmount", "alpha", "--discard", "--yes"])
        .await
        .exits(0);
    site.restart().await;
    site.set_dir(&site.disk(0));
    let out = site.mount().await.exits(0);
    let place = quoted(&site.disk(0).join("alpha"));
    has(&out, &[&format!("{made}{place} (volume '")]);
    assert!(!out.stderr.contains("XDG_STATE_HOME"), "{out:?}");
    assert!(has_store(&site.disk(0)) && !has_store(&site.state()));
}

/// The store of an earlier version is found only after a new one has taken the workspace. The user
/// follows what is printed, and nothing else.
#[tokio::test(flavor = "multi_thread")]
async fn edits_that_a_mount_finds_in_quarantine_are_named_until_they_are_back() {
    let mut site = Site::new().await;
    site.mount().await.exits(0);
    write(&site, "ws/main/edit.txt", b"mine").await;
    site.unmount_offline().await;
    stop(&mut site).await;
    let below = as_earlier_version(&site).join("kleya/spaces");
    site.serve();
    let out = site.mount().await.exits(0);
    let ways = [
        "does not have are then in quarantine",
        "`kleya space quarantine list alpha`",
        "`kleya space quarantine restore alpha <QUARANTINE>`",
    ];
    has(&out, &ways);
    assert_eq!(site.status().await["quarantines"]["count"], 0);
    site.run(&["unmount", "alpha"]).await.exits(0);
    site.restart().await;

    site.set_dir(&below);
    let name = "main@epoch-1";
    let restore = format!("to bring '{name}' back: `kleya space quarantine restore alpha {name}`");
    let lines = [
        "space 'alpha' has edits in quarantine that are not restored: 'main@epoch-1'. ",
        "`kleya space quarantine list alpha`",
        &restore,
    ];
    let out = site.mount().await.exits(0);
    has(&out, &["goes on with what an earlier version"]);
    has(&out, &lines);
    assert_eq!(out.stdout.lines().count(), 1, "{out:?}");
    // Also by a mount that finds it there, by an attach, and by a status.
    has(&site.mount().await.exits(0), &lines);
    has(
        &site.run(&["ws", "attach", "alpha", "main"]).await.exits(0),
        &lines,
    );
    has(&site.run(&["status", "alpha"]).await.exits(0), &lines);
    let known = &site.status().await["quarantines"];
    assert_eq!(*known, serde_json::json!({ "names": [name], "count": 1 }));

    let args = ["quarantine", "restore", "alpha", name];
    site.run(&args).await.exits(0);
    assert_eq!(read(&site, "ws/main/edit.txt").await, b"mine");
    let out = site.mount().await.exits(0);
    assert!(!out.stderr.contains("quarantine"), "{out:?}");
    assert_eq!(site.status().await["quarantines"]["count"], 0);
}

/// Something in a daemon that has ended can still be running, for example a thread that waits for a
/// disk that was pulled out. The next daemon gets the store of an earlier version all the same.
#[tokio::test(flavor = "multi_thread")]
async fn a_daemon_that_has_ended_gives_up_the_place_of_an_earlier_version() {
    let mut site = Site::new().await;
    site.leave_store().await;
    stop(&mut site).await;
    let below = as_earlier_version(&site).join("kleya/spaces");
    site.set_dir(&below);
    site.serve();
    let out = site.mount().await.exits(0);
    has(&out, &["goes on with what an earlier version"]);
    let rest = Arc::clone(site.daemon.as_ref().unwrap().daemon());
    site.unmount_offline().await;
    site.mount().await.exits(0);
    drop(rest);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_difference_stops_a_mount() {
    let mut site = Site::new().await;
    site.leave_store().await;
    site.set_dir(&site.disk(0));
    let before = site.listing();
    let out = site.mount().await.exits(2);
    let config = shell_word(&site.config().to_string_lossy());
    let expected = format!(
        "the local store of space 'alpha' is not where the configuration says. Nothing was \
         mounted or changed.\n  \
           it is at:            {}\n  \
           it should be at:     {} (spaces.store_dir in {})\n\
         to move it there:      kleya --config {config} space store move alpha\n\
         to leave it there:     set spaces.alpha.store_dir to {}\n",
        quoted(&site.state().join("alpha")),
        quoted(&site.disk(0).join("alpha")),
        quoted(&site.config()),
        quoted(&site.state()),
    );
    assert_eq!((out.stdout.as_str(), out.printed), ("", expected));
    assert_eq!(site.listing(), before);

    // The way to leave it there, as printed.
    let (all, own) = (site.disk(0), site.state());
    let both = format!(
        "[spaces]\nstore_dir = \"{}\"\n[spaces.alpha]\nstore_dir = \"{}\"\n",
        all.display(),
        own.display()
    );
    site.set(&both);
    site.mount().await.exits(0);
    site.unmount_offline().await;

    // A line that was removed is a difference too, and so is a file without one.
    site.run(&["unmount", "alpha", "--discard", "--yes"])
        .await
        .exits(0);
    site.restart().await;
    site.set_dir(&site.disk(0));
    site.leave_store().await;
    site.set("");
    let before = site.listing();
    let out = site.mount().await.exits(2);
    let state = quoted(&site.state().join("alpha"));
    has(
        &out,
        &[
            &format!("{state} (no store_dir in {})", quoted(&site.config())),
            "usb",
        ],
    );
    assert_eq!(site.listing(), before);
}

/// The store that counts is open, so the grant is renewed, and the next real mount stops.
#[tokio::test(flavor = "multi_thread")]
async fn a_difference_does_not_stop_a_mount_that_only_renews_a_grant() {
    let mut site = Site::new().await;
    site.mount().await.exits(0);
    let issued = |status: &serde_json::Value| status["grant"]["issued_at"].as_u64().unwrap();
    let before = issued(&site.status().await);
    site.set_dir(&site.disk(0));
    tokio::time::sleep(std::time::Duration::from_millis(1_100)).await;
    let out = site.mount().await.exits(0);
    let config = shell_word(&site.config().to_string_lossy());
    has(
        &out,
        &[
            "The Space stays mounted with it, and only its grant is renewed.",
            "run these and repeat the command:\n",
            &format!("  kleya --config {config} space unmount alpha --offline\n"),
            &format!("  kleya --config {config} space store move alpha\n"),
        ],
    );
    let status = site.status().await;
    assert_eq!(status["mounted"], true);
    assert!(issued(&status) > before);
    // An unmount compares nothing.
    site.unmount_offline().await;
    assert!(has_store(&site.state()) && !site.disk(0).join("alpha").exists());
    let out = site.mount().await.exits(2);
    has(
        &out,
        &["Nothing was mounted or changed.", "to move it there:"],
    );
}

/// `kleya` reads the root key and the bucket between its question to the daemon and the attach.
#[tokio::test(flavor = "multi_thread")]
async fn a_renewal_opens_no_store_if_the_space_was_unmounted_meanwhile() {
    for unmount in [
        &["unmount", "alpha", "--offline"][..],
        &["unmount", "alpha"],
    ] {
        let mut site = Site::new().await;
        site.mount().await.exits(0);
        site.set_dir(&site.disk(0));
        let (reached, go_on) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let held = (Arc::clone(&reached), Arc::clone(&go_on));
        site.bench.before_each(move |_| {
            let (reached, go_on) = held.clone();
            async move {
                reached.notify_one();
                go_on.notified().await;
                Fate::Answer
            }
        });
        let args = ["mount", "alpha", "--ws", "main"];
        let renewal = site.bench.machine.command(&args).spawn().unwrap();
        let renewal = tokio::spawn(finish(renewal));
        let limit = Duration::from_secs(20);
        let is_held = tokio::time::timeout(limit, reached.notified()).await;
        is_held.expect("the mount has not read the bucket");
        site.run(unmount).await.exits(0);
        site.restart().await;
        let before = site.listing();
        site.bench.clear();
        go_on.notify_one();
        let out = renewal.await.unwrap().exits(2);
        has(&out, &["is not mounted any more", "repeat the command"]);
        assert_eq!(out.stdout, "");
        assert_eq!(site.listing(), before, "{unmount:?}");
    }
}

/// A Space of which nothing is anywhere is refused after its place was chosen. That leaves no
/// store, and the mount that follows makes one there and says so.
#[tokio::test(flavor = "multi_thread")]
async fn a_mount_that_finds_nothing_of_the_space_leaves_a_place_without_a_store() {
    let mut site = Site::new().await;
    let objects = site.bench.objects().await;
    let empty = || async {
        for (key, _, _) in site.bench.objects().await {
            site.bench.delete(&key).await;
        }
    };
    empty().await;
    site.set_dir(&site.disk(0));
    let nothing = "there is nothing of the Space 'alpha'";
    for _ in 0..2 {
        let out = site.mount().await.exits(2);
        has(&out, &[nothing]);
        assert!(!out.stderr.contains("made a new"), "{out:?}");
        assert!(!has_store(&site.disk(0)) && !has_store(&site.state()));
        assert_eq!(site.bench.objects().await.len(), 0);
    }
    // The place that holds no store binds nobody.
    site.set_dir(&site.disk(1));
    has(&site.mount().await.exits(2), &[nothing]);
    assert!(!site.disk(0).join("alpha").exists());

    for (key, _, bytes) in objects {
        site.bench.put(&key, bytes).await;
    }
    let out = site.mount().await.exits(0);
    let place = quoted(&site.disk(1).join("alpha"));
    let made = format!("made a new local store for space 'alpha' at {place}");
    has(&out, &[&made]);
    site.unmount_offline().await;

    // A store at a chosen place is something of the Space, and one that is away may be.
    for (key, _, _) in site.bench.objects().await {
        site.bench.delete(&key).await;
    }
    let away = site.disks.path().join("away");
    fs::rename(site.disk(1), &away).unwrap();
    let out = site.mount().await.exits(2);
    has(&out, &["which is not there"]);
    assert!(!out.stderr.contains(nothing), "{out:?}");
    fs::rename(&away, site.disk(1)).unwrap();
    // It is attached, and then it turns out that the bucket has lost the lease.
    let out = site.mount().await.exits(2);
    has(&out, &["the stored lease of workspace 'main' is missing"]);
    assert!(!out.stderr.contains(nothing), "{out:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn status_shows_both_places() {
    let mut site = Site::new().await;
    site.leave_store().await;
    let place = site.state().join("alpha").display().to_string();
    for _ in 0..2 {
        let status = site.status().await;
        assert_eq!(status["store_dir"], place.as_str());
        assert_eq!(status["configured_store_dir"], place.as_str());
        let out = site.run(&["status", "alpha"]).await.exits(0);
        assert!(out.stdout.contains(&format!(" store_dir={place}\n")));
        assert_eq!(out.stderr, "");

        site.set_dir(&site.disk(1));
        let configured = site.disk(1).join("alpha").display().to_string();
        let status = site.status().await;
        assert_eq!(status["store_dir"], place.as_str());
        assert_eq!(status["configured_store_dir"], configured.as_str());
        let out = site.run(&["status", "alpha"]).await.exits(0);
        let both = format!(" store_dir={place} configured_store_dir={configured}\n");
        assert!(out.stdout.contains(&both), "{out:?}");
        has(&out, &["space store move alpha"]);
        site.set("");
        // The second time without a daemon.
        if let Some(daemon) = site.daemon.take() {
            daemon.shutdown().await.unwrap();
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_place_stops_every_command_and_can_be_given_up() {
    let mut site = Site::new().await;
    site.set_dir(&site.disk(0));
    site.leave_store().await;
    let away = site.disks.path().join("away");
    fs::rename(site.disk(0), &away).unwrap();
    let place = quoted(&site.disk(0).join("alpha"));
    let before = site.listing();
    for lines in ["", "[spaces.alpha]\nstore_dir = \"/nowhere\"\n"] {
        site.set(lines);
        for args in [
            &["mount", "alpha"][..],
            &["status", "alpha"],
            &["unmount", "alpha"],
        ] {
            let out = site.run(args).await.exits(2);
            let what = format!("the local store of space 'alpha' is at {place}, which is not");
            has(&out, &[&what, "Connect the disk", "--discard"]);
        }
    }
    assert_eq!(site.listing(), before);
    // The daemon can be ended all the same, and then `kleya` itself says what is wrong.
    site.run(&["unmount", "alpha", "--offline"]).await.exits(0);
    site.daemon.take().unwrap().wait().await.unwrap();
    let out = site.run(&["status", "alpha"]).await.exits(2);
    has(&out, &[&place]);
    assert_eq!(site.listing(), before);
    site.serve();

    let discard = ["unmount", "alpha", "--discard"];
    let out = site.bench.machine.run_with(&discard, "n\n").await.exits(10);
    has(
        &out,
        &["give up the local store", "nothing there is deleted"],
    );
    assert_eq!(site.listing(), before);
    let out = site.bench.machine.run_with(&discard, "y\n").await.exits(0);
    let done = format!("unmounted space 'alpha' and gave up its local store at {place}\n");
    assert_eq!(out.stdout, done);
    site.restart().await;
    assert!(has_store(&away));

    // The setting still names the disk that is gone.
    site.set_dir(&site.disk(0));
    let out = site.mount().await.exits(2);
    has(
        &out,
        &["the directory does not exist", "Nothing was changed"],
    );
    site.set("");
    let out = site.mount().await.exits(0);
    has(&out, &["made a new local store"]);

    // The disk is back, and it is not this host's any more.
    site.unmount_offline().await;
    fs::rename(&away, site.disk(0)).unwrap();
    site.run(&discard_now()).await.exits(0);
    site.restart().await;
    site.set_dir(&site.disk(0));
    let out = site.mount().await.exits(2);
    has(&out, &["place.json"]);
    fs::remove_file(site.disk(0).join("alpha/place.json")).unwrap();
    let out = site.mount().await.exits(0);
    has(&out, &["goes on with what an earlier version"]);
}

fn discard_now() -> [&'static str; 4] {
    ["unmount", "alpha", "--discard", "--yes"]
}

#[tokio::test(flavor = "multi_thread")]
async fn two_stores_are_shown_in_lines_and_neither_is_discarded() {
    let mut site = Site::new().await;
    site.set_dir(&site.disk(0));
    site.leave_store().await;
    // An older version makes one at the default place.
    let own = site.state().join("alpha/store");
    let copied = std::process::Command::new("cp")
        .arg("-Rp")
        .args([site.disk(0).join("alpha/store"), own.clone()])
        .status();
    assert!(copied.unwrap().success());
    let before = site.listing();
    let out = site.mount().await.exits(2);
    has(&out, &["has two local stores", "\n  the one in use: '"]);
    let out = site.run(&discard_now()).await.exits(2);
    has(&out, &["\n  the other one:  '"]);
    assert_eq!(site.listing(), before);

    // The steps of the message, as printed.
    let steps: Vec<&str> = out
        .stderr
        .lines()
        .filter_map(|line| line.strip_prefix("  mv "))
        .collect();
    let [aside, back] = steps[..] else {
        panic!("{out:#?}");
    };
    let shell = |step: &str| {
        let status = std::process::Command::new("sh")
            .args(["-c", &format!("mv {step}")])
            .status();
        assert!(status.unwrap().success(), "{step}");
    };
    shell(aside);
    site.mount().await.exits(0);
    site.run(&["unmount", "alpha"]).await.exits(0);
    site.restart().await;
    assert!(!has_store(&site.disk(0)));
    shell(back);
    let out = site.mount().await.exits(2);
    has(&out, &["to move it there"]);
    assert!(has_store(&site.state()));
}

/// Run `kleya space <args>` with `XDG_STATE_HOME`.
pub async fn run_with_state(site: &Site, state: &Path, args: &[&str]) -> Out {
    let mut command = site.bench.machine.command(args);
    command.env("XDG_STATE_HOME", state);
    finish(command.spawn().unwrap()).await
}

pub fn private(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
}

/// Keep what `site` has at the default place where an earlier version did with
/// `XDG_STATE_HOME`. Returns the value of that variable.
fn as_earlier_version(site: &Site) -> PathBuf {
    let base = site.disk(1).join("state");
    let place = base.join("kleya/spaces/alpha");
    private(&place);
    fs::write(place.join("lock"), "").unwrap();
    for name in ["store", LEASE_MARKS_FILE, "access.signed"] {
        let from = site.state().join("alpha").join(name);
        if from.exists() {
            let copied = std::process::Command::new("cp")
                .arg("-Rp")
                .args([from, place.join(name)])
                .status();
            assert!(copied.unwrap().success());
        }
    }
    fs::remove_dir_all(site.state().join("alpha")).unwrap();
    base
}

const NEED_MARKS: [&[&str]; 3] = [
    &["gc", "alpha", "--dry-run"],
    &["recover", "alpha"],
    &["recover", "alpha", "--copied"],
];

#[tokio::test(flavor = "multi_thread")]
async fn a_store_below_xdg_state_home_is_not_overlooked() {
    let mut site = Site::new().await;
    site.leave_store().await;
    stop(&mut site).await;
    let base = as_earlier_version(&site);
    let below = base.join("kleya/spaces");
    let before = site.listing();
    let line = format!(
        "set spaces.store_dir to {} in {}",
        quoted(&below),
        quoted(&site.config())
    );
    for args in [&["mount", "alpha"][..]].into_iter().chain(NEED_MARKS) {
        // No daemon runs, and none could be started here.
        let out = run_with_state(&site, &base, args).await.exits(2);
        has(&out, &["earlier version of Kleya has kept", &line]);
    }
    // A setting for all Spaces stays as it is.
    site.set_dir(&site.disk(0));
    let out = run_with_state(&site, &base, &["mount", "alpha"]).await;
    has(&out.exits(2), &["set spaces.alpha.store_dir to '"]);
    assert_eq!(site.listing(), before);

    // With the line, what needs the marks waits until a daemon has brought them.
    site.set_dir(&below);
    for args in NEED_MARKS {
        for out in [
            site.run(args).await.exits(2),
            run_with_state(&site, &base, args).await.exits(2),
        ] {
            has(&out, &["lease marks", "space store move alpha` first"]);
        }
    }
    assert_eq!(site.listing(), before);
    site.serve();
    let out = site.mount().await.exits(0);
    has(&out, &["goes on with what an earlier version"]);
    assert!(!out.stderr.contains("made a new"), "{out:?}");
    assert!(site.state().join("alpha").join(LEASE_MARKS_FILE).exists());
    site.run(NEED_MARKS[0]).await.exits(0);
    let out = run_with_state(&site, &base, NEED_MARKS[0]).await.exits(0);
    assert!(!out.stderr.contains("XDG_STATE_HOME"), "{out:?}");
}

pub async fn stop(site: &mut Site) {
    let daemon = site.daemon.take().unwrap();
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_state_directory_that_is_not_there_is_not_overlooked() {
    let mut site = Site::new().await;
    let gone = site.disk(0).join("gone");
    let out = run_with_state(&site, &gone, &["mount", "alpha"]).await;
    let words = format!(
        "`env -u XDG_STATE_HOME kleya --config {} space mount alpha`",
        shell_word(&site.config().to_string_lossy())
    );
    has(
        &out.exits(2),
        &[&quoted(&gone), "Nothing was changed", &words],
    );
    // A place that is recorded is found without the variable.
    site.leave_store().await;
    run_with_state(&site, &gone, &["mount", "alpha"])
        .await
        .exits(0);
    // Beside a store that counts, an older one is only named.
    let place = site.disk(1).join("kleya/spaces/alpha");
    private(&place);
    fs::write(place.join(LEASE_MARKS_FILE), "{}").unwrap();
    let out = run_with_state(&site, &site.disk(1), &["mount", "alpha"]).await;
    has(&out.exits(0), &["has also kept data", "it is not used"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_older_daemon_is_not_given_a_first_store() {
    let mut site = Site::new().await;
    stop(&mut site).await;
    let spaces = CapabilityName::new("spaces").unwrap();
    let socket = capability_socket_path(&site.bench.machine.path("run"), &spaces, "alpha");
    let socket = socket.unwrap();
    for (status, code, says) in [
        (
            SpaceIpcErrorCode::NotFound,
            2,
            "run `kleya space daemon stop alpha`",
        ),
        // It has a store, so the mount goes on, up to the grant.
        (SpaceIpcErrorCode::Io, 74, "takes effect after an unmount"),
    ] {
        let listener = PrivateUnixListener::bind(socket.clone()).unwrap();
        let older = tokio::spawn(async move {
            loop {
                let mut stream = listener.accept().await;
                let error = |code, reason: &str| SpaceIpcResponse::Error {
                    code,
                    reason: reason.into(),
                };
                let request = read_frame::<_, SpaceIpcRequest>(&mut stream).await;
                let answer = match request.unwrap() {
                    SpaceIpcRequest::UseStoreDir { .. } => error(
                        SpaceIpcErrorCode::Invalid,
                        "invalid SpaceIpcRequest JSON: unknown variant `use-store-dir`, expected \
                         one of `enroll-info`, `attach-grant`",
                    ),
                    SpaceIpcRequest::Status { .. } if status == SpaceIpcErrorCode::Io => {
                        older_status()
                    }
                    SpaceIpcRequest::Status { .. } => error(status, "not attached"),
                    _ => error(SpaceIpcErrorCode::Io, "asked for more"),
                };
                write_frame(&mut stream, &answer).await.unwrap();
            }
        });
        has(&site.mount().await.exits(code), &[says]);
        older.abort();
        assert!(older.await.unwrap_err().is_cancelled());
    }
}

/// What a daemon says that has found a store and knows no place.
pub fn older_status() -> SpaceIpcResponse {
    SpaceIpcResponse::Status {
        space_name: SpaceName::new("alpha").unwrap(),
        space_id: space_core::model::SpaceId::from_raw_pubkeys(&[1; 1952], &[2; 32]),
        mounted: false,
        mountpoint: None,
        leased_workspaces: Vec::new(),
        online_peers: 0,
        store_retained: true,
        durability: None,
        hydration: None,
        host_files: Vec::new(),
        grant: None,
        stuck_mount: None,
        lost_writes: None,
        refused_writes: Vec::new(),
        refused_writes_left_out: 0,
        copy: None,
        store_dir: None,
        quarantines: None,
        manifest_missing: false,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_setting_that_cannot_be_used_is_refused_before_a_daemon_starts() {
    let mut site = Site::new().await;
    stop(&mut site).await;
    for dir in [format!("/{}", "d".repeat(1_024)), "relative".into()] {
        site.set_dir(Path::new(&dir));
        let out = site.mount().await.exits(2);
        assert!(!out.stderr.contains("did not start"), "{out:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_answer_counts_only_for_the_disk_that_the_question_was_about() {
    let mut site = Site::new().await;
    site.set_dir(&site.disk(0));
    site.leave_store().await;
    let away = site.disks.path().join("away");
    let (there, gone) = (site.disk(0), away.as_path());
    // It is given up without being deleted, so it must not be there when the answer comes. Nor
    // must one that is to be deleted be gone by then.
    for (before, after, question) in [
        (gone, there.as_path(), "give up the local store"),
        (there.as_path(), gone, "delete the local store"),
    ] {
        if !before.exists() {
            fs::rename(after, before).unwrap();
        }
        let command = site
            .bench
            .machine
            .command(&["unmount", "alpha", "--discard"]);
        let mut asked = OnTerminal::start(command.into_std(), "");
        asked.wait_for(question).await;
        fs::rename(before, after).unwrap();
        let listing = site.listing();
        asked.enter("y\n");
        let (code, _, screen) = asked.end().await;
        assert_eq!(code, 2, "{screen}");
        assert!(screen.contains("since the question"), "{screen}");
        assert_eq!(site.listing(), listing);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_store_of_an_older_version_beside_an_empty_place_is_shown() {
    let mut site = Site::new().await;
    site.leave_store().await;
    let (own, aside) = (
        site.state().join("alpha/store"),
        site.state().join("alpha/aside"),
    );
    fs::rename(&own, &aside).unwrap();
    site.set_dir(&site.disk(0));
    site.mount().await.exits(0);
    site.run(&["unmount", "alpha"]).await.exits(0);
    site.restart().await;
    fs::rename(&aside, &own).unwrap();

    let place = site.state().join("alpha").display().to_string();
    for _ in 0..2 {
        let status = site.status().await;
        assert_eq!(status["store_retained"], true);
        assert_eq!(status["store_dir"], place.as_str());
        if let Some(daemon) = site.daemon.take() {
            daemon.shutdown().await.unwrap();
        }
    }
    site.serve();
    let out = site.run(&["unmount", "alpha", "--offline"]).await.exits(0);
    has(&out, &["the local store of space 'alpha' is kept"]);
}
