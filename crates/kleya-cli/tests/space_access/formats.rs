//! The format of the shared data of a Space: what `kleya` does before it signs a grant, and before
//! it stores signed records itself.

use super::{
    bench::Member,
    hosts::{local_daemon, mount, not_attached, said, FakeNode},
    revoke, Bench, Fate, Out, ROTATE,
};
use space_core::{
    crypto::{s3_keys, sign_space_format},
    format::{Outdated, VerifiedFormat},
    limits::SPACE_FORMAT,
    model::{
        KeyId, SharedPublicationState, SharedPublicationStatus, SpaceIpcErrorCode,
        SpaceIpcResponse, SpaceName,
    },
    ports::{ObjectStore as _, PutCondition},
};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

const ATTACH: [&str; 7] = [
    "space", "attach", "alpha", "--node", "box-1", "--ws", "main",
];
const NODE_COMMANDS: &str =
    "`kleya cap update spaces --node box-1`, then `kleya node exec box-1 -- kleya space unmount \
     alpha`, then `kleya space attach alpha --node box-1` with each --ws";

impl Bench {
    async fn format(&self) -> Option<u32> {
        let stored = self.disk.get(s3_keys::format_record()).await.unwrap()?;
        let (id, root) = (&self.config.space_id, self.root.signer.public_key());
        let record = VerifiedFormat::decode(&stored.bytes, id, root).unwrap();
        Some(record.number())
    }

    async fn put_format(&self, format: u32) {
        let record = sign_space_format(&self.root.signer, format).unwrap();
        let bytes = serde_json::to_vec(&record).unwrap();
        self.put(s3_keys::format_record(), bytes).await;
    }

    async fn member_with(&self, format: Option<u32>) -> Member {
        let mut member = self.member().await;
        member.format = format;
        member
    }
}

/// Give `member` access, on this host or on a Node. Returns the number of grants that it got.
async fn give(bench: &Bench, member: &Member, on_node: bool) -> (Out, usize) {
    if on_node {
        let node = FakeNode::new(not_attached());
        let (out, asked) = node.run(bench, member, &ATTACH).await;
        return (out, asked.grants.len());
    }
    let (out, grants) = mount(bench, member, 0, || async {}).await;
    (out, grants.len())
}

#[track_caller]
fn has(out: &Out, parts: &[&str]) {
    for part in parts {
        assert!(out.stderr.contains(part), "no {part} in {out:#?}");
    }
}

/// Each row of the table, as `(daemon, stored before)` to `(exit, grants, stored after)`.
#[tokio::test(flavor = "multi_thread")]
async fn the_format_is_raised_before_a_grant_or_the_grant_is_refused() {
    const NEWER: u32 = SPACE_FORMAT + 1;
    for on_node in [false, true] {
        for ((daemon, before), (code, grants, after)) in [
            ((Some(SPACE_FORMAT), None), (0, 1, Some(SPACE_FORMAT))),
            (
                (Some(SPACE_FORMAT), Some(SPACE_FORMAT)),
                (0, 1, Some(SPACE_FORMAT)),
            ),
            // It gets one, because edits wait there.
            ((Some(SPACE_FORMAT), Some(NEWER)), (0, 1, Some(NEWER))),
            // A Node could name any number.
            ((Some(NEWER), None), (2, 0, None)),
            (
                (Some(u32::MAX), Some(SPACE_FORMAT)),
                (2, 0, Some(SPACE_FORMAT)),
            ),
            // From before format 2.
            ((None, None), (0, 1, None)),
            ((None, Some(SPACE_FORMAT)), (2, 0, Some(SPACE_FORMAT))),
        ] {
            let bench = Bench::new().await;
            if let Some(before) = before {
                bench.put_format(before).await;
            }
            let member = bench.member_with(daemon).await;
            let (out, given) = give(&bench, &member, on_node).await;
            let out = out.exits(code);
            let case = format!("{daemon:?} {before:?} {on_node}: {out:#?}");
            assert_eq!((given, bench.format().await), (grants, after), "{case}");
            let place = if on_node { " on node 'box-1'" } else { "" };
            match daemon {
                Some(format) if format > SPACE_FORMAT => has(
                    &out,
                    &[
                        &format!("kleya-spaced of space 'alpha'{place} is newer than this kleya"),
                        "First update this one with `kleya update`",
                    ],
                ),
                Some(_) if before == Some(NEWER) => {
                    has(&out, &[&format!("space 'alpha'{place}: this host is outd")]);
                    let numbers = format!("(format {NEWER}, this host has {SPACE_FORMAT})");
                    has(&out, &[&numbers]);
                }
                None if before.is_some() => {
                    has(&out, &["is older than what the Space is used with"]);
                    // What helps if its access has ended while edits were waiting.
                    has(&out, &["repeat it with --offline"]);
                }
                _ => assert!(!out.stderr.contains("outdated"), "{case}"),
            }
            if on_node && (daemon.is_none() == (code == 2)) && before.is_some() {
                let names_commands = out.stderr.contains(NODE_COMMANDS);
                let needs_them = code == 2 || before == Some(NEWER);
                assert_eq!(names_commands, needs_them, "{case}");
            }
        }
    }
}

/// Whoever has a daemon of a newer format would store data that nobody is warned of.
#[tokio::test(flavor = "multi_thread")]
async fn a_format_that_cannot_be_stored_gives_no_grant() {
    let bench = Bench::new().await;
    let member = bench.member().await;
    bench.once("raise-format", Fate::Offline);
    let (out, grants) = give(&bench, &member, false).await;
    assert_eq!((out.exits(74).code, grants), (Some(74), 0));
    assert_eq!(bench.format().await, None);
    // The command can be repeated.
    let (out, grants) = give(&bench, &member, false).await;
    assert_eq!((out.exits(0).code, grants), (Some(0), 1));
    assert_eq!(bench.format().await, Some(SPACE_FORMAT));
}

/// In a bucket without anything of the Space, nothing is stored before the attach. If that
/// succeeds, the daemon has stored something, and the format is raised right after it.
#[tokio::test(flavor = "multi_thread")]
async fn in_an_empty_bucket_the_format_is_raised_after_the_attach() {
    for (format, asked) in [(Some(SPACE_FORMAT), 2), (None, 1)] {
        let bench = Bench::new().await;
        let member = bench.member_with(format).await;
        for (key, ..) in bench.objects().await {
            bench.delete(&key).await;
        }
        let (disk, raises) = (Arc::clone(&bench.disk), Arc::new(AtomicUsize::new(0)));
        let counted = Arc::clone(&raises);
        bench.before_each(move |turn| {
            let is_raise = turn.kind == "raise-format";
            let number = counted.fetch_add(usize::from(is_raise), Ordering::SeqCst);
            let disk = Arc::clone(&disk);
            async move {
                if is_raise && number > 0 {
                    // What the daemon has stored during the attach.
                    let any = PutCondition::Unconditional;
                    disk.put("peers/new.sealed", vec![1], any).await.unwrap();
                }
                Fate::Answer
            }
        });
        let (out, grants) = give(&bench, &member, false).await;
        assert_eq!((out.exits(0).code, grants), (Some(0), 1));
        assert_eq!(raises.load(Ordering::SeqCst), asked, "{format:?}");
        assert_eq!(bench.format().await, format);
    }
}

/// `kleya` stores signed records too, which hosts of an older format may not understand.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_of_the_keys_raises_the_format_or_is_refused() {
    let bench = Bench::new().await;
    let member = bench.member().await;
    bench.once("raise-format", Fate::Offline);
    let before = bench.objects().await;
    bench.machine.run(&ROTATE).await.exits(74);
    assert_eq!(bench.objects().await, before);
    bench.clear();
    bench.machine.run(&ROTATE).await.exits(0);
    assert_eq!(bench.format().await, Some(SPACE_FORMAT));

    bench.put_format(SPACE_FORMAT + 1).await;
    let before = bench.objects().await;
    let hex = member.endpoint.to_hex();
    for args in [&ROTATE[..], &revoke(&hex), &["gc", "alpha"]] {
        let out = bench.machine.run(args).await.exits(2);
        has(&out, &["this kleya is outdated", "Nothing was changed"]);
        has(&out, &["`kleya update`"]);
        assert_eq!(out.stdout, "");
    }
    assert!(bench.objects().await == before, "something was changed");
}

/// What an older `kleya` cannot read is not to be deleted.
#[tokio::test(flavor = "multi_thread")]
async fn what_an_outdated_kleya_cannot_read_may_be_newer() {
    let bench = Bench::new().await;
    bench.member().await;
    // Without a manifest there is nothing to check the records by.
    for (args, code) in [(["members", "alpha"], 0), (["recover", "alpha"], 0)] {
        bench.delete(s3_keys::format_record()).await;
        let out = bench.machine.run(&args).await.exits(code);
        assert!(!out.stderr.contains("may be newer"), "{out:#?}");
        assert_eq!(bench.format().await, None, "only a look");
        bench.put_format(SPACE_FORMAT + 1).await;
        let out = bench.machine.run(&args).await.exits(code);
        has(&out, &["may be newer and not damaged", "delete nothing"]);
    }
}

fn outdated(changes_wait: bool) -> String {
    let outdated = Outdated {
        space: SpaceName::new("alpha").unwrap(),
        format: SPACE_FORMAT + 1,
        known: SPACE_FORMAT,
        changes_wait,
    };
    outdated.to_string()
}

/// A Node can only say what to run where it is. Its owner cannot mount anything there.
#[tokio::test(flavor = "multi_thread")]
async fn the_message_of_a_node_gets_the_commands_of_its_owner() {
    let bench = Bench::new().await;
    let member = bench.member().await;
    for changes_wait in [false, true] {
        let mut node = FakeNode::new(not_attached());
        let refusal = SpaceIpcResponse::Error {
            code: SpaceIpcErrorCode::Invalid,
            reason: outdated(changes_wait),
        };
        node.ending = vec![said(&refusal)];
        let (out, _) = node.run(&bench, &member, &ATTACH).await;
        let out = out.exits(2);
        assert!(!out.stderr.contains("Update Kleya here"), "{out:#?}");
        let option = if changes_wait { " --offline" } else { "" };
        let commands = NODE_COMMANDS.replace("unmount alpha", &format!("unmount alpha{option}"));
        has(&out, &["Your edits and commits here are kept.", &commands]);
    }
}

/// `kleya space status` shows the state and the reason as the daemon gives them.
#[tokio::test(flavor = "multi_thread")]
async fn the_status_on_this_host_names_the_commands_for_it() {
    let bench = Bench::new().await;
    let shared = SharedPublicationStatus {
        state: SharedPublicationState::Outdated,
        last_error: Some(outdated(true)),
        ..SharedPublicationStatus::default()
    };
    let status = serde_json::from_value(serde_json::json!({
        "kind": "status", "space_name": "alpha", "space_id": bench.config.space_id,
        "mounted": false, "leased_workspaces": [], "online_peers": 0, "store_retained": false,
        "durability": {"workspaces": [], "unpublished_areas": [], "shared": shared},
    }));
    let daemon = local_daemon(&bench.machine, status.unwrap());
    let out = bench.machine.run(&["status", "alpha"]).await.exits(0);
    assert!(out.stdout.contains("shared state=outdated"), "{out:#?}");
    let ends = "kleya space unmount alpha --offline, and mount it again\n";
    assert!(out.stdout.contains(ends), "{out:#?}");

    // A Node cannot mount the Space itself, so only its owner can run what helps.
    std::fs::remove_file(bench.machine.path("spaces/alpha.json")).unwrap();
    let out = bench.machine.run(&["status", "alpha"]).await.exits(0);
    daemon.abort();
    assert!(!out.stdout.contains("mount it again"), "{out:#?}");
    let commands =
        "run on the machine of its owner: `kleya cap update spaces --node <NODE>`, then \
                    `kleya node exec <NODE> -- kleya space unmount alpha --offline`";
    assert!(out.stdout.contains(commands), "{out:#?}");
}

/// What each host says about its `kleya-spaced`. One from before format 2 says nothing, and gets
/// new keys all the same.
#[tokio::test(flavor = "multi_thread")]
async fn members_shows_which_hosts_are_outdated() {
    let bench = Bench::new().await;
    let current = bench.member().await;
    let mut earlier = bench.member().await;
    earlier.format = None;
    bench.announce(&earlier, KeyId::FIRST).await;
    let line = |out: &Out, member: &Member| {
        let hex = member.endpoint.to_hex();
        let mut lines = out.stdout.lines();
        lines.find(|line| line.contains(&hex)).unwrap().to_owned()
    };
    let show = || async { bench.machine.run(&["members", "alpha"]).await.exits(0) };

    // Without a record the Space has format 1, which every host knows.
    let out = show().await;
    assert!(line(&out, &earlier).ends_with("current_keys=true build=- format=1"));
    assert!(line(&out, &current).ends_with(" build=build-of-2 format=2"));

    bench.put_format(SPACE_FORMAT).await;
    let rotated = bench.machine.run(&["rotate-keys", "alpha", "--yes"]).await;
    rotated.exits(0);
    let state = bench.state().await;
    let record = state.record().unwrap();
    assert_eq!(
        record.record().deliveries.len(),
        2,
        "each host gets the new keys"
    );
    let out = show().await;
    assert!(!out.stderr.contains("outdated"), "this kleya knows it");
    assert!(line(&out, &earlier).ends_with(" build=- format=1 outdated"));
    assert!(line(&out, &current).ends_with(" build=build-of-2 format=2"));

    let out = bench.machine.run(&["members", "alpha", "--json"]).await;
    let json: serde_json::Value = serde_json::from_str(&out.exits(0).stdout).unwrap();
    for (member, revision, format, outdated) in [
        (&earlier, serde_json::Value::Null, 1, true),
        (&current, "build-of-2".into(), 2, false),
    ] {
        let mut items = json["items"].as_array().unwrap().iter();
        let hex = member.endpoint.to_hex();
        let item = items.find(|item| item["endpoint_id"] == hex).unwrap();
        assert_eq!(item["revision"], revision);
        assert_eq!(item["format"], format);
        assert_eq!(item["outdated"], outdated);
    }
}
