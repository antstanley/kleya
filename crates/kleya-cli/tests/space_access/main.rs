//! `kleya space members`, `revoke`, `rotate-keys` and `recover --lost-record` with the real
//! worker: exit codes, what is left after an interruption at any request, and what a repeated
//! command makes of it.

#![allow(missing_docs, clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod begin;
mod bench;
mod builds;
#[cfg(target_os = "linux")]
mod copies;
mod formats;
mod grants;
mod hints;
mod hosts;
mod init;
mod interrupted;
mod lost;
#[path = "../../../space-nfs/tests/support/mod.rs"]
mod nfs_client;
mod node_revoke;
mod on_node;
#[path = "../on_terminal/mod.rs"]
mod on_terminal;
#[path = "../open_home/mod.rs"]
mod open_home;
#[path = "../own_config/mod.rs"]
mod own_config;
mod place;
mod start;
mod store_move;
mod unanswered;

use bench::{Bench, Fate, Machine, Out, When, DAY};
use kleya_ipc::HostBindingState;
pub use rustix::process::Signal;
use rustix::process::{kill_process_group, Pid};
use space_core::{
    access::{AccessChange, AccessHeads, AccessReading, NextAccess, VerifiedAccess},
    crypto::s3_keys,
    limits::{ACCESS_ATTEMPTS_MAX, ACCESS_HELD_MAX, KEY_GENERATIONS_MAX},
    model::{Blake3Digest, KeyId},
    ports::ObjectStore as _,
};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

fn kill_group(group: u32, signal: Signal) {
    let group = Pid::from_raw(i32::try_from(group).unwrap()).unwrap();
    kill_process_group(group, signal).unwrap();
}

const ROTATE: [&str; 3] = ["rotate-keys", "alpha", "--yes"];

/// Arguments that revoke the endpoint `hex`.
fn revoke(hex: &str) -> [&str; 5] {
    ["revoke", "alpha", "--member", hex, "--yes"]
}

#[tokio::test(flavor = "multi_thread")]
async fn revoke_ends_one_members_access_and_reports_it() {
    let bench = Bench::new().await;
    let (alice, mut bob) = (bench.member().await, bench.member().await);
    bench.lease(&bob, "agent-1", 1).await;
    bench.lease(&alice, "agent-2", 1).await;
    let hex = bob.endpoint.to_hex();
    let out = bench.machine.run(&revoke(&hex)).await.exits(0);
    let expected = format!(
        "revoked {hex} from Space 'alpha' (key generation 2)\nreleased workspace 'agent-1'\n\
         new keys for 1 member\n"
    );
    assert_eq!(out.stdout, expected);
    assert!(out.stderr.contains("remove its access to the bucket"));
    assert!(bench.is_served(&alice).await && !bench.is_served(&bob).await);
    assert!(bench.is_ended(&bob).await && !bench.is_ended(&alice).await);
    let lease = bench.stored_lease("agent-1").await.unwrap();
    assert_eq!((lease.holder, lease.epoch), (None, 2));
    let lease = bench.stored_lease("agent-2").await.unwrap();
    assert_eq!(lease.holder, Some(alice.endpoint));
    let record = bench.record().await.unwrap();
    assert_eq!(bench.machine.copy(), Some(record.encode().unwrap()));

    // It can be attached again, and revoked again, and the keys can change without that.
    bench.clock.advance(1);
    bench.attach(&mut bob).await;
    assert!(!bench.is_ended(&bob).await);
    let out = bench.machine.run(&ROTATE).await.exits(0);
    assert_eq!(
        out.stdout,
        "changed the keys of Space 'alpha' (key generation 3)\nnew keys for 2 members\n"
    );
    assert!(bench.is_served(&bob).await && !bench.is_ended(&bob).await);
    for generation in [4, 5] {
        let out = bench.machine.run(&revoke(&hex)).await.exits(0);
        assert!(out
            .stdout
            .contains(&format!("(key generation {generation})")));
        assert!(bench.is_ended(&bob).await && bench.is_served(&alice).await);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_is_revoked_by_name_whether_it_is_trusted_or_not() {
    let bench = Bench::new().await;
    let (alice, bob) = (bench.member().await, bench.member().await);
    bench.machine.bind("box-1", &bob, HostBindingState::Revoked);
    let args = ["revoke", "alpha", "--node", "box-1", "--yes"];
    let out = bench.machine.run(&args).await.exits(0);
    assert!(out
        .stdout
        .starts_with(&format!("revoked {} ", bob.endpoint)));
    assert!(bench.is_ended(&bob).await && bench.is_served(&alice).await);

    let refused = [
        &["revoke", "alpha", "--node", "box-2", "--yes"][..],
        &["revoke", "alpha", "--member", "abcd", "--yes"],
        &["revoke", "beta", "--node", "box-1", "--yes"],
        &["revoke", "alpha", "--yes"],
        &[
            "revoke", "alpha", "--node", "box-1", "--member", "ab", "--yes",
        ],
        &["rotate-keys", "beta", "--yes"],
        &["members", "beta"],
    ];
    for args in refused {
        let out = bench.machine.run(args).await.exits(2);
        assert_eq!(out.stdout, "", "{args:?}");
    }
    assert_eq!(bench.record().await.unwrap().generation(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn members_lists_who_has_access_and_saves_the_newest_record() {
    let bench = Bench::new().await;
    let (alice, bob, carol) = (
        bench.member().await,
        bench.member().await,
        bench.member().await,
    );
    let hex = carol.endpoint.to_hex();
    bench.machine.run(&revoke(&hex)).await.exits(0);
    bench.announce(&alice, bench.state().await.key_id()).await;
    bench.delete(&bench.presence_key(&carol)).await;

    let other = bench.other_machine();
    other.bind("box-1", &alice, HostBindingState::Paired);
    let out = other.run(&["members", "alpha"]).await.exits(0);
    assert_eq!(other.copy(), bench.machine.copy());
    let line = |hex: &str| {
        let mut lines = out.stdout.lines();
        lines.find(|line| line.contains(hex)).unwrap().to_owned()
    };
    let of_alice = line(&alice.endpoint.to_hex());
    assert!(of_alice.contains("node=box-1 role=writer workspaces=shared-write expires="));
    assert!(of_alice.ends_with("current_keys=true build=build-of-2 format=2"));
    let of_bob = line(&bob.endpoint.to_hex());
    assert!(of_bob.contains("node=- ") && of_bob.contains("current_keys=false"));
    assert!(out.stdout.ends_with("members=2 listed=2\n"));

    let out = other.run(&["members", "alpha", "--json"]).await.exits(0);
    let json: serde_json::Value = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(json["version"], "1");
    let items = json["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    let item = |hex: String| {
        let mut items = items.iter();
        items.find(|item| item["endpoint_id"] == hex).unwrap()
    };
    let of_alice = item(alice.endpoint.to_hex());
    assert_eq!(of_alice["node"], "box-1");
    assert_eq!(of_alice["current_keys"], true);
    assert_eq!(of_alice["shared_write"], true);
    assert_eq!(item(bob.endpoint.to_hex())["node"], serde_json::Value::Null);

    // A record that may belong to a member and cannot be read is named, and changes the exit.
    bench.put("peers/unreadable.sealed", b"{}".to_vec()).await;
    let out = other.run(&["members", "alpha"]).await.exits(1);
    assert!(out
        .stderr
        .contains("unreadable at 'peers/unreadable.sealed'"));
    assert!(out.stdout.ends_with("members=2 listed=2\n"));
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_changes_without_a_yes() {
    let bench = Bench::new().await;
    let bob = bench.member().await;
    let hex = bob.endpoint.to_hex();
    let ask = ["revoke", "alpha", "--member", &hex];
    let rotate = ["rotate-keys", "alpha"];
    for args in [&ask[..], &rotate[..]] {
        bench.machine.run(args).await.exits(10);
        let out = bench.machine.run_with(args, "n\n").await.exits(10);
        assert!(out.stderr.contains("Space 'alpha'"), "{out:?}");
        let out = bench.machine.interrupt_question(args).await.exits(130);
        assert!(out.stderr.contains("interrupted; nothing was changed"));
    }
    assert!(bench.record().await.is_none() && bench.machine.copy().is_none());
    let out = bench.machine.run_with(&ask, "y\n").await.exits(0);
    assert!(out.stderr.contains(&hex));
    assert!(bench.is_ended(&bob).await);
}

/// Every command that needs the root key, with arguments that pass.
fn root_key_commands(machine: &Machine) -> Vec<Vec<String>> {
    let mount = machine.path("mount").display().to_string();
    let commands = [
        "members alpha",
        "rotate-keys alpha --yes",
        "gc alpha --dry-run",
        "gc alpha",
        "recover alpha",
        "recover alpha --copied",
        "recover alpha --lost-record --dry-run",
        "recover alpha --ws agent-1",
        "creds sync alpha --preset git",
    ];
    let split = |line: &str| line.split(' ').map(str::to_owned).collect::<Vec<_>>();
    let mut commands: Vec<_> = commands.into_iter().map(split).collect();
    let hex = "ab".repeat(32);
    commands.push(revoke(&hex).map(str::to_owned).to_vec());
    commands.push(split(&format!("mount alpha --mountpoint {mount}")));
    commands
}

#[tokio::test(flavor = "multi_thread")]
async fn a_copy_that_cannot_be_used_stops_every_command_that_uses_the_root_key() {
    let bench = Bench::new().await;
    let foreign = Bench::new().await;
    foreign.machine.run(&ROTATE).await.exits(0);
    bench.machine.run(&ROTATE).await.exits(0);
    let good = bench.machine.copy().unwrap();
    let record = bench.record().await;
    // A mount looks where its store has to be before it needs the key.
    let daemon = hosts::placing_daemon(&bench.machine);
    let mut damaged = good.clone();
    let middle = damaged.len() / 2;
    damaged[middle] ^= 1;
    for copy in [damaged, foreign.machine.copy().unwrap(), Vec::new()] {
        bench.machine.put_copy(&copy);
        for args in root_key_commands(&bench.machine) {
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            let out = bench.machine.run(&args).await;
            assert_eq!(out.code, Some(2), "{args:?}: {out:#?}");
            assert!(out.stderr.contains("alpha.access"), "{args:?}: {out:#?}");
            assert!(out.stderr.contains("A damaged local copy"), "{out:#?}");
        }
        assert_eq!(bench.machine.copy(), Some(copy));
        assert_eq!(bench.record().await, record);
    }
    assert!(!daemon.is_finished());
    daemon.abort();
    // Without the file, the newest record comes from the store.
    std::fs::remove_file(bench.machine.path("spaces/alpha.access")).unwrap();
    bench.machine.run(&["members", "alpha"]).await.exits(0);
    assert_eq!(bench.machine.copy(), Some(good));
}

#[tokio::test(flavor = "multi_thread")]
async fn after_the_newest_record_is_lost_a_member_can_be_revoked_again() {
    let bench = Bench::new().await;
    let (alice, bob) = (bench.member().await, bench.member().await);
    let hex = bob.endpoint.to_hex();
    bench.machine.run(&revoke(&hex)).await.exits(0);
    // Neither the store nor a machine has the record any more.
    bench.delete(s3_keys::access()).await;
    bench.delete(&bench.presence_key(&bob)).await;
    let other = bench.other_machine();
    let out = other.run(&["members", "alpha"]).await.exits(0);
    assert!(!out.stdout.contains(&hex) && !bench.is_ended(&bob).await);
    other.run(&revoke(&hex)).await.exits(0);
    assert!(bench.is_ended(&bob).await && bench.is_served(&alice).await);

    // The machine that has the lost record finds the conflict, and the next change ends it.
    let out = bench.machine.run(&["members", "alpha"]).await.exits(2);
    assert!(out.stderr.contains("rotate-keys"), "{out:?}");
    bench.machine.run(&ROTATE).await.exits(0);
    assert!(bench.is_ended(&bob).await && bench.is_served(&alice).await);
    other.run(&["members", "alpha"]).await.exits(0);
    assert_eq!(other.copy(), bench.machine.copy());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_member_that_only_one_of_two_records_in_conflict_revokes_is_named() {
    let bench = Bench::new().await;
    let (alice, bob) = (bench.member().await, bench.member().await);
    let hex = bob.endpoint.to_hex();
    bench.machine.run(&revoke(&hex)).await.exits(0);
    // A machine that has never seen this record makes another one, which delivers to both.
    bench.delete(s3_keys::access()).await;
    bench.other_machine().run(&ROTATE).await.exits(0);
    assert!(bench.is_served(&bob).await && bench.is_served(&alice).await);

    let said = "one of the access records in conflict revokes this member";
    assert!(!bench.worker_log().contains(said));
    bench.machine.run(&ROTATE).await.exits(0);
    let log = bench.worker_log();
    let named: Vec<&str> = log.lines().filter(|line| line.contains(said)).collect();
    assert_eq!(named.len(), 1, "{log}");
    assert!(named[0].contains(&hex), "{log}");
    assert!(bench.is_ended(&bob).await && bench.is_served(&alice).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_member_that_cannot_get_keys_stops_the_change_unless_that_is_allowed() {
    let bench = Bench::new().await;
    let (mut alice, bob) = (bench.member().await, bench.member().await);
    bench.lease(&alice, "agent-1", 1).await;
    bench.delete(&bench.presence_key(&alice)).await;
    let hex = bob.endpoint.to_hex();
    let out = bench.machine.run(&revoke(&hex)).await.exits(2);
    let named = format!("no keys for {}: no-presence at", alice.endpoint);
    assert!(out.stderr.contains(&named), "{out:?}");
    assert!(out.stderr.contains("nothing was changed") && out.stdout.is_empty());
    assert!(bench.record().await.is_none());

    let allowed = [&revoke(&hex)[..], &["--allow-undelivered"]].concat();
    let out = bench.machine.run(&allowed).await.exits(1);
    assert!(out.stdout.starts_with("revoked "));
    assert!(out.stderr.contains(&named) && bench.is_ended(&bob).await);
    bench.attach(&mut alice).await;
    bench.machine.run(&revoke(&hex)).await.exits(0);
    assert!(bench.is_served(&alice).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_whose_result_nobody_reads_is_finished() {
    let bench = Bench::new().await;
    let (alice, bob) = (bench.member().await, bench.member().await);
    bench.lease(&bob, "agent-1", 1).await;
    let hex = bob.endpoint.to_hex();
    let out = bench.machine.run_unread(&revoke(&hex)).await.exits(74);
    assert!(out.stderr.contains("cannot write the output"), "{out:?}");
    assert!(out.stderr.contains("remove its access to the bucket"));
    assert!(bench.is_ended(&bob).await && bench.is_served(&alice).await);
    let stored = bench.record().await.unwrap().encode().unwrap();
    assert_eq!(bench.machine.copy(), Some(stored));

    // A step that is left counts for more. Its key comes from the bucket and cannot control the
    // terminal.
    bench.put("peers/\u{1b}[2J.sealed", b"{}".to_vec()).await;
    let allowed = [&revoke(&hex)[..], &["--allow-undelivered"]].concat();
    let out = bench.machine.run_unread(&allowed).await.exits(1);
    assert!(out.stderr.contains("'peers/\\u001b[2J.sealed'"), "{out:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_presence_that_disappears_during_the_change_is_still_something_left() {
    let bench = Bench::new().await;
    let bob = bench.member().await;
    bench.put("peers/unreadable.sealed", b"{}".to_vec()).await;
    let disk = Arc::clone(&bench.disk);
    bench.before_each(move |turn| {
        let disk = Arc::clone(&disk);
        async move {
            if turn.kind == "access-replace" {
                disk.delete("peers/unreadable.sealed").await.unwrap();
            }
            Fate::Answer
        }
    });
    let hex = bob.endpoint.to_hex();
    let allowed = [&revoke(&hex)[..], &["--allow-undelivered"]].concat();
    let out = bench.machine.run(&allowed).await.exits(1);
    assert!(out.stdout.starts_with("revoked "));
    assert!(out
        .stderr
        .contains("unreadable at 'peers/unreadable.sealed'"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_by_another_machine_leads_to_another_attempt_at_most_three_times() {
    for (changes, code) in [
        (1, 0),
        (ACCESS_ATTEMPTS_MAX - 1, 0),
        (ACCESS_ATTEMPTS_MAX, 74),
    ] {
        let bench = Bench::new().await;
        let (alice, bob) = (bench.member().await, bench.member().await);
        let other = Arc::new(bench.other_machine());
        let (asking, count) = (bench.machine.path(""), Arc::new(AtomicUsize::new(0)));
        bench.before_each(move |turn| {
            let is_due = turn.kind == "access-replace" && turn.machine == asking;
            let is_due = is_due && count.fetch_add(1, Ordering::SeqCst) < changes as usize;
            let other = Arc::clone(&other);
            async move {
                if is_due {
                    other.run(&ROTATE).await.exits(0);
                }
                Fate::Answer
            }
        });
        let out = bench.machine.run(&revoke(&bob.endpoint.to_hex())).await;
        let out = out.exits(code);
        let revoked = code == 0;
        assert_eq!(bench.is_ended(&bob).await, revoked, "{out:?}");
        assert_eq!(out.stdout.is_empty(), !revoked);
        assert_eq!(out.stderr.contains("nothing was changed"), !revoked);
        let generations = changes as usize + usize::from(revoked) + 1;
        assert_eq!(bench.record().await.unwrap().generation(), generations);
        assert!(bench.is_served(&alice).await);
    }
}

/// What `access-read` finds beside `records` in a bucket without members.
fn empty_reading(bench: &Bench, records: &[VerifiedAccess]) -> AccessReading {
    AccessReading {
        records: records.iter().map(|r| r.record().clone()).collect(),
        etag: None,
        store_time: space_core::ports::Clock::now_unix(bench.clock.as_ref()),
        members: vec![],
        members_total: 0,
        undelivered: vec![],
        undelivered_total: 0,
        leases: vec![],
    }
}

/// Sign a record that follows `before`.
fn follow(bench: &Bench, before: Option<&VerifiedAccess>) -> VerifiedAccess {
    let keys = bench.keys(KeyId::FIRST);
    let heads = AccessHeads::join(None, before, &[], &keys);
    let reading = empty_reading(bench, heads.records());
    let (id, master) = (bench.config.space_id, &bench.root.master_key);
    let change = AccessChange {
        revoked: None,
        allow_undelivered: false,
    };
    let next = NextAccess::prepare(id, master, &heads, &reading, change);
    next.unwrap().sign(&bench.root.signer).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_space_with_all_its_generations_and_too_many_held_records_are_refused() {
    let bench = Bench::new().await;
    let mut record = follow(&bench, None);
    while record.generation() < KEY_GENERATIONS_MAX - 1 {
        record = follow(&bench, Some(&record));
    }
    bench.put(s3_keys::access(), record.encode().unwrap()).await;
    bench.machine.run(&ROTATE).await.exits(0);
    let last = bench.record().await.unwrap();
    assert_eq!(last.generation(), KEY_GENERATIONS_MAX);
    let out = bench.machine.run(&ROTATE).await.exits(2);
    assert!(out.stderr.contains("new Space"), "{out:?}");
    assert_eq!(bench.record().await.unwrap(), last);

    for number in 0..=ACCESS_HELD_MAX {
        let digest = Blake3Digest::hash(&number.to_be_bytes());
        let id = KeyId::from_bytes(digest.as_bytes()[..16].try_into().unwrap());
        bench.put(&s3_keys::access_held(&id), b"{}".to_vec()).await;
    }
    let out = bench.machine.run(&["members", "alpha"]).await.exits(2);
    assert!(out.stderr.contains("access-held/"), "{out:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn more_records_in_conflict_than_one_can_replace_need_another_change() {
    for (records, code) in [(8, 0), (9, 1)] {
        let bench = Bench::new().await;
        let first = follow(&bench, None);
        bench.put(s3_keys::access(), first.encode().unwrap()).await;
        for _ in 1..records {
            let held = follow(&bench, None);
            let key = s3_keys::access_held(&held.key_id());
            bench.put(&key, held.encode().unwrap()).await;
        }
        let out = bench.machine.run(&ROTATE).await.exits(code);
        let is_left = out.stderr.contains("still in conflict");
        assert_eq!(is_left, code == 1, "{out:?}");
        bench.machine.run(&ROTATE).await.exits(0);
        bench.machine.run(&["members", "alpha"]).await.exits(0);
        bench
            .other_machine()
            .run(&["members", "alpha"])
            .await
            .exits(0);
    }
}
