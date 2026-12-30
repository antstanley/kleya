//! Grants for a Node: what is signed for it, and when it keeps the one that it has.

use super::{
    bench::{Member, DAY},
    hosts::{not_attached, reply, said, Asked, FakeNode},
    revoke, Bench, Out,
};
use kleya_ipc::{BusErrorCode, BusResponse, CoreErrorCode, CoreFrame, HostBindingState};
use space_core::{
    model::{
        DurabilityStatus, LeaseMode, SharedPublicationState, SharedPublicationStatus, SpaceGrant,
        SpaceIpcErrorCode, SpaceIpcResponse, SpaceName, UnrestoredQuarantines, WorkspaceDurability,
        WorkspaceFlushState, WorkspaceName,
    },
    ports::Clock as _,
};

const ATTACH: [&str; 5] = ["space", "attach", "alpha", "--node", "box-1"];
/// The grant that a Node has, what it holds, the flags, and what is then to be attached.
type Kept<'a> = (
    &'a SpaceGrant,
    &'a [&'a str],
    &'a [&'a str],
    Option<&'a str>,
);

/// How a Node can change a workspace again that its grant leaves out.
const GO_ON: &str = "to let the node go on there";
const NOT_STORED: &str = "node 'box-1' has branches, commits or artifacts that are not stored yet";
const HARNESS: [&str; 5] = ["node", "harness", "box-1", "--space", "alpha"];

fn ws(name: &str) -> WorkspaceName {
    WorkspaceName::new(name).unwrap()
}

fn names(names: &[&str]) -> Vec<WorkspaceName> {
    names.iter().map(|name| ws(name)).collect()
}

/// The status of a Node whose Space waits for a grant. It cannot say more without one.
fn suspended(bench: &Bench) -> BusResponse {
    said(&SpaceIpcResponse::Status {
        stuck_mount: None,
        lost_writes: None,
        refused_writes: Vec::new(),
        refused_writes_left_out: 0,
        copy: None,
        manifest_missing: false,
        space_name: SpaceName::new("alpha").unwrap(),
        space_id: bench.config.space_id,
        mounted: false,
        mountpoint: None,
        leased_workspaces: vec![],
        online_peers: 0,
        store_retained: true,
        durability: None,
        hydration: None,
        host_files: Vec::new(),
        grant: None,
        store_dir: None,
        quarantines: None,
    })
}

/// The status of a Node that holds the workspaces `held` under `grant`. Those in `edited` have
/// edits that are not stored.
fn status_of(
    bench: &Bench,
    grant: Option<SpaceGrant>,
    held: &[&str],
    edited: &[&str],
) -> BusResponse {
    said(&space_status(bench, grant, held, edited))
}

fn space_status(
    bench: &Bench,
    grant: Option<SpaceGrant>,
    held: &[&str],
    edited: &[&str],
) -> SpaceIpcResponse {
    let workspaces = held.iter().map(|name| WorkspaceDurability {
        workspace: ws(name),
        state: if edited.contains(name) {
            WorkspaceFlushState::Pending
        } else {
            WorkspaceFlushState::Clean
        },
        unflushed_files: 0,
        unflushed_bytes: 0,
        last_flush_at: None,
        last_error: None,
    });
    SpaceIpcResponse::Status {
        stuck_mount: None,
        lost_writes: None,
        refused_writes: Vec::new(),
        refused_writes_left_out: 0,
        copy: None,
        manifest_missing: false,
        space_name: SpaceName::new("alpha").unwrap(),
        space_id: bench.config.space_id,
        mounted: true,
        mountpoint: Some("/home/dev/space".into()),
        leased_workspaces: names(held),
        online_peers: 0,
        store_retained: false,
        durability: Some(DurabilityStatus {
            workspaces: workspaces.collect(),
            unpublished_areas: vec![],
            shared: SharedPublicationStatus {
                // The commits wait with the edits.
                state: if edited.is_empty() {
                    SharedPublicationState::Clean
                } else {
                    SharedPublicationState::Pending
                },
                ..SharedPublicationStatus::default()
            },
        }),
        hydration: None,
        host_files: Vec::new(),
        grant: grant.map(Box::new),
        store_dir: None,
        quarantines: None,
    }
}

async fn scene() -> (Bench, Member) {
    let bench = Bench::new().await;
    let member = bench.member().await;
    (bench, member)
}

/// Run `kleya node harness` with `flags` on a Node that answers `status` first.
async fn harness(
    bench: &Bench,
    member: &Member,
    status: BusResponse,
    flags: &[&str],
) -> (Out, Asked) {
    let args = [&HARNESS[..], flags, &["--", "true"]].concat();
    FakeNode::new(status).run(bench, member, &args).await
}

#[tokio::test(flavor = "multi_thread")]
async fn an_attach_that_names_no_workspace_signs_nothing() {
    let (bench, member) = scene().await;
    let unreachable = BusResponse::Error {
        code: BusErrorCode::Io,
        reason: "no route".into(),
    };
    let cases = [
        (
            status_of(&bench, None, &["agent-1", "main"], &[]),
            "node 'box-1' says that it holds 'agent-1', 'main'",
        ),
        (
            status_of(&bench, None, &[], &[]),
            "node 'box-1' holds no workspace",
        ),
        (suspended(&bench), "node 'box-1' may have edits"),
        (not_attached(), "the Space is not attached there"),
        (unreachable, "does not say what it holds: no route"),
        (reply(CoreFrame::Ok), "the answer cannot be read"),
    ];
    for (status, message) in cases {
        let (out, asked) = FakeNode::new(status).run(&bench, &member, &ATTACH).await;
        let out = out.exits(2);
        assert_eq!(asked.requests, ["status"], "{out:?}");
        assert!(out.stderr.contains(message), "{out:?}");
        assert!(out.stderr.contains("--ws") && out.stderr.contains("--shared-write"));
    }

    // A Node can name any number of them.
    let many: Vec<String> = (0..18).map(|number| format!("w-{number}")).collect();
    let many: Vec<&str> = many.iter().map(String::as_str).collect();
    for (held, last) in [
        (16, "'w-15'"),
        (17, "'w-15' and 1 more"),
        (18, "'w-15' and 2 more"),
    ] {
        let node = FakeNode::new(status_of(&bench, None, &many[..held], &[]));
        let out = node.run(&bench, &member, &ATTACH).await.0.exits(2);
        assert!(out.stderr.trim_end().ends_with(last), "{out:?}");
    }

    // The command is wrong, whether or not the Node can be asked.
    let machine = &bench.machine;
    machine.bind("box-1", &member, HostBindingState::Paired);
    let out = machine.run(&ATTACH[1..]).await.exits(2);
    assert!(out.stderr.contains("does not say what it holds"), "{out:?}");
}

/// `kleyad` of a Node lists a daemon for a moment after it has ended, and it can end at any step.
#[tokio::test(flavor = "multi_thread")]
async fn an_attach_during_an_unmount_on_the_node_waits_for_the_next_daemon() {
    let (bench, member) = scene().await;
    let failed = |code, reason: &str| {
        let reason = reason.to_owned();
        reply(CoreFrame::Error { code, reason })
    };
    let stopping = said(&SpaceIpcResponse::Error {
        code: SpaceIpcErrorCode::Io,
        reason: "io: kleya-spaced is stopping; repeat the command".into(),
    });
    let kept = "the daemon of space 'alpha' is not running, and its local store may have edits";
    let args = [&ATTACH[..], &["--ws", "main"]].concat();
    let mut node = FakeNode::new(not_attached());
    node.ending = vec![
        failed(CoreErrorCode::Io, "connection refused"),
        failed(CoreErrorCode::Io, "entity not found"),
        failed(
            CoreErrorCode::NotFound,
            "capability spaces/alpha is not registered",
        ),
        failed(CoreErrorCode::Io, kept),
        stopping,
    ];
    let (out, asked) = node.run(&bench, &member, &args).await;
    let out = out.exits(0);
    let again = ["start", "ending"].repeat(5);
    let steps = [
        &["status"][..],
        &again,
        &["start", "enroll", "attach", "status"],
    ]
    .concat();
    assert_eq!(asked.requests, steps, "{out:?}");
    let waits = "space 'alpha' is being unmounted; waiting";
    assert_eq!(out.stderr.matches(waits).count(), 1, "{out:?}");

    // Anything else is no unmount.
    let mut node = FakeNode::new(not_attached());
    node.ending = vec![failed(
        CoreErrorCode::Io,
        "capability control socket timed out",
    )];
    let (out, asked) = node.run(&bench, &member, &args).await;
    assert!(out.exits(74).stderr.contains("timed out"));
    assert_eq!(asked.requests, ["status", "start", "ending"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_does_not_say_what_it_has_gets_a_new_grant_and_the_reason_is_told() {
    let (bench, member) = scene().await;
    let silent = || BusResponse::Error {
        code: BusErrorCode::Busy,
        reason: "another command is in the way".into(),
    };
    let (out, asked) = harness(&bench, &member, silent(), &["--ws", "main"]).await;
    let says = "does not say what it has of space 'alpha', so it gets a new grant: another";
    assert!(out.stderr.contains(says), "{out:?}");
    assert_eq!(asked.grants.len(), 1);

    // A first grant is nothing to explain, whether or not the daemon of the Space runs already.
    let without_space = said(&SpaceIpcResponse::Error {
        code: SpaceIpcErrorCode::NotFound,
        reason: "not found: 'attached space 'alpha''".into(),
    });
    for first in [not_attached(), without_space] {
        let (out, asked) = harness(&bench, &member, first, &["--ws", "main"]).await;
        assert!(!out.stderr.contains("does not say"), "{out:?}");
        assert_eq!(asked.grants.len(), 1);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_grant_is_limited_to_the_named_workspaces_unless_full_access_is_asked_for() {
    let (bench, member) = scene().await;
    let cases: [(&[&str], &[&str], Option<&str>); 4] = [
        (&["--ws", "main"], &["main"], Some("main")),
        (
            &["--ws", "b", "--ws", "a", "--ws", "b"],
            &["b", "a"],
            Some("b"),
        ),
        (&["--shared-write"], &[], None),
        (&["--shared-write", "--ws", "main"], &[], Some("main")),
    ];
    for (flags, limit, attached) in cases {
        let node = FakeNode::new(not_attached());
        let args = [&ATTACH[..], flags].concat();
        let (out, asked) = node.run(&bench, &member, &args).await;
        assert_eq!(out.exits(0).stderr, "");
        let [grant] = &asked.grants[..] else {
            panic!("expected one grant, got {asked:?}");
        };
        assert_eq!(grant.workspaces, names(limit));
        assert_eq!(grant.allows_shared_write(), limit.is_empty());
        assert_eq!(asked.attached[0].0, attached.map(ws));
    }

    let node = FakeNode::new(not_attached());
    let args = [&ATTACH[..], &["--shared-write", "--ws", "a", "--ws", "b"]].concat();
    let (out, asked) = node.run(&bench, &member, &args).await;
    assert!(out.exits(2).stderr.contains("give it once"));
    assert_eq!(asked.requests, [] as [&str; 0]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_harness_gets_a_grant_for_one_workspace() {
    let (bench, member) = scene().await;
    let cases: [(&[&str], &[&str], &str); 3] = [
        (&[], &["main"], "main"),
        (&["--ws", "agent-1"], &["agent-1"], "agent-1"),
        (&["--shared-write"], &[], "main"),
    ];
    for (flags, limit, attached) in cases {
        let (_, asked) = harness(&bench, &member, not_attached(), flags).await;
        // The Node may have had edits of other workspaces, or put some into quarantine.
        let requests = ["status", "start", "enroll", "attach", "status", "run"];
        assert_eq!(asked.requests, requests);
        assert_eq!(asked.grants[0].workspaces, names(limit));
        // It leaves a workspace that the Node holds in its mode.
        assert_eq!(asked.attached, [(Some(ws(attached)), None)]);
        assert_eq!(asked.grants[0].expires_at - asked.grants[0].issued_at, DAY);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_harness_keeps_a_live_grant_that_covers_it() {
    let (bench, member) = scene().await;
    let ends = bench.clock.now_unix() + 20 * DAY;
    let full = bench.grant(&member, &[], Some("lab"), ends).await;
    let limited = bench.grant(&member, &["agent-1", "main"], None, ends).await;
    let cases: [Kept; 6] = [
        (&full, &["main"], &[], None),
        (&full, &["main"], &["--shared-write"], None),
        (&full, &["main"], &["--site", "lab"], None),
        (&full, &["main"], &["--ws", "agent-1"], Some("agent-1")),
        (&limited, &["main"], &[], None),
        (&limited, &["main"], &["--ws", "agent-1"], Some("agent-1")),
    ];
    for (grant, held, flags, attached) in cases {
        let status = status_of(&bench, Some(grant.clone()), held, &[]);
        let (out, asked) = harness(&bench, &member, status, flags).await;
        assert!(asked.grants.is_empty(), "{flags:?}: {asked:?}");
        let (requests, workspaces): (&[&str], _) = match attached {
            Some(name) => (
                &["status", "ws attach", "run"],
                vec![(Some(ws(name)), None)],
            ),
            None => (&["status", "run"], vec![]),
        };
        assert_eq!(asked.requests, requests, "{flags:?}");
        assert_eq!(asked.attached, workspaces);
        let allowed = if grant.allows_shared_write() {
            "changing the whole Space (--shared-write)"
        } else {
            "changing 'agent-1', 'main'"
        };
        let kept = format!(
            "node 'box-1' keeps its grant for space 'alpha', which allows {allowed} and ends at"
        );
        assert!(out.stderr.contains(&kept), "{out:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_harness_names_what_its_new_grant_takes_away() {
    let (bench, member) = scene().await;
    let ends = bench.clock.now_unix() + 20 * DAY;
    let full = bench.grant(&member, &[], Some("lab"), ends).await;
    let limited = bench.grant(&member, &["agent-1"], None, ends).await;
    let cases: [(&SpaceGrant, &[&str], &[&str]); 4] = [
        (
            &full,
            &["--site", "office"],
            &["--shared-write", "'lab' (--site)"],
        ),
        (&limited, &["--ws", "main"], &["changing 'agent-1'"]),
        (
            &limited,
            &["--ws", "agent-1", "--shared-write"],
            &["it ends at"],
        ),
        (
            &limited,
            &["--ws", "agent-1", "--site", "lab"],
            &["it ends at"],
        ),
    ];
    for (grant, flags, lost) in cases {
        let status = status_of(&bench, Some(grant.clone()), &[], &[]);
        let (out, asked) = harness(&bench, &member, status, flags).await;
        assert_eq!(asked.grants.len(), 1, "{flags:?}");
        for lost in lost.iter().chain(&["takes away", "it ends at"]) {
            assert!(out.stderr.contains(lost), "{lost}: {out:?}");
        }
        assert_eq!(
            out.stderr.contains("changing 'agent-1'"),
            lost[0].contains("agent-1")
        );
        // Only the first grant allowed it.
        let had_all = grant.allows_shared_write();
        assert_eq!(out.stderr.contains("changing the whole Space"), had_all);
    }
}

/// A harness is not started in a workspace that nobody can edit without finding out why.
#[tokio::test(flavor = "multi_thread")]
async fn a_harness_attaches_a_held_workspace_again_that_was_paused_or_lost() {
    use WorkspaceFlushState::{Clean, Failing, Fenced, Flushing, Paused, Pending};
    let (bench, member) = scene().await;
    let ends = bench.clock.now_unix() + 20 * DAY;
    let held = ["main", "other"];
    let grant = bench.grant(&member, &held, None, ends).await;
    for (name, state, is_attached) in [
        ("main", Clean, false),
        ("main", Pending, false),
        ("main", Flushing, false),
        ("main", Failing, false),
        ("main", Paused, true),
        ("main", Fenced, true),
        ("other", Paused, false),
    ] {
        let mut status = space_status(&bench, Some(grant.clone()), &held, &[]);
        let SpaceIpcResponse::Status { durability, .. } = &mut status else {
            unreachable!("it is a status");
        };
        let mut known = durability.iter_mut().flat_map(|it| &mut it.workspaces);
        known.find(|it| it.workspace == ws(name)).unwrap().state = state;
        let (_, asked) = harness(&bench, &member, said(&status), &[]).await;
        let attached = asked.requests.contains(&"ws attach");
        assert_eq!(attached, is_attached, "{name} {state}: {asked:?}");
        assert_eq!(asked.grants, []);
    }
}

/// Nothing that is not certainly a grant that the Node can use now is kept, or called one.
#[tokio::test(flavor = "multi_thread")]
async fn a_harness_does_not_go_by_a_grant_that_gives_nothing() {
    let (bench, member) = scene().await;
    let now = bench.clock.now_unix();
    let ends = now + 20 * DAY;
    let expired = bench.grant(&member, &[], None, now - 1).await;
    let other = bench.member().await;
    let of_other = bench.grant(&other, &[], None, ends).await;
    let mut altered = bench.grant(&member, &["agent-1"], None, ends).await;
    altered.workspaces = vec![];
    let revoked = bench.grant(&member, &[], None, ends).await;
    let hex = member.endpoint.to_hex();
    bench.machine.run(&revoke(&hex)).await.exits(0);

    for grant in [expired, of_other, altered, revoked] {
        let status = status_of(&bench, Some(grant), &["main"], &[]);
        let (out, asked) = harness(&bench, &member, status, &[]).await;
        assert_eq!(asked.grants.len(), 1, "{out:?}");
        assert!(!out.stderr.contains("keeps its grant"), "{out:?}");
        assert!(!out.stderr.contains("takes away"), "{out:?}");
    }

    // The mount is only made again by a new grant.
    let good = bench.grant(&member, &[], None, ends).await;
    let mut unmounted = SpaceIpcResponse::Status {
        stuck_mount: None,
        lost_writes: None,
        refused_writes: Vec::new(),
        refused_writes_left_out: 0,
        copy: None,
        manifest_missing: false,
        space_name: SpaceName::new("alpha").unwrap(),
        space_id: bench.config.space_id,
        mounted: false,
        mountpoint: None,
        leased_workspaces: vec![],
        online_peers: 0,
        store_retained: false,
        durability: None,
        hydration: None,
        host_files: Vec::new(),
        grant: Some(Box::new(good)),
        store_dir: None,
        quarantines: None,
    };
    let (_, asked) = harness(&bench, &member, said(&unmounted), &["--shared-write"]).await;
    assert_eq!(asked.grants.len(), 1);
    // One that was attached without a mount says that it is as it was asked to be.
    if let SpaceIpcResponse::Status { mounted, .. } = &mut unmounted {
        *mounted = true;
    }
    let (_, asked) = harness(&bench, &member, said(&unmounted), &["--shared-write"]).await;
    assert_eq!(asked.grants.len(), 1);
    if let SpaceIpcResponse::Status { mountpoint, .. } = &mut unmounted {
        *mountpoint = Some("/home/dev/space".into());
    }
    let (_, asked) = harness(&bench, &member, said(&unmounted), &["--shared-write"]).await;
    assert_eq!(asked.requests, ["status", "ws attach", "run"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_attach_says_what_becomes_of_workspaces_that_it_leaves_out() {
    let (bench, member) = scene().await;
    let ends = bench.clock.now_unix() + DAY / 2;
    let full = bench.grant(&member, &[], None, ends).await;
    let held = ["agent-1", "agent-2", "main"];
    let before = status_of(&bench, Some(full), &held, &held);
    let after = status_of(&bench, None, &held, &["agent-2"]);
    let mut node = FakeNode::new(before);
    node.statuses.push(after);
    let args = [&ATTACH[..], &["--ws", "main"]].concat();
    let (out, asked) = node.run(&bench, &member, &args).await;
    let out = out.exits(0);
    assert_eq!(
        asked.requests,
        ["status", "start", "enroll", "attach", "status"]
    );
    assert_eq!(asked.attached[0].1, Some(LeaseMode::Strict));
    let line = |workspace: &str| {
        let start = format!("workspace '{workspace}' is read-only on node 'box-1' now; ");
        let mut lines = out.stderr.lines();
        lines.find_map(|line| line.strip_prefix(start.as_str()))
    };
    assert_eq!(line("agent-1"), Some("all edits of its files are stored"));
    assert!(line("agent-2").is_some_and(|line| line.contains("stored nowhere else")));
    assert_eq!(line("main"), None);
    assert!(out.stderr.contains("--shared-write"), "{out:?}");
    // The last grant is verified, but no hint gives the Node full access again.
    let go_on = out.stderr.lines().find(|line| line.contains(GO_ON));
    assert!(
        go_on.is_some_and(|it| it.contains("a --ws for each") && !it.contains("--shared-write")),
        "{out:?}"
    );
    assert!(out.stderr.contains(NOT_STORED), "{out:?}");
    assert!(
        !out.stderr.contains("it ends at"),
        "the new one lasts longer: {out:?}"
    );

    // A verified grant for workspaces makes the command whole.
    let limited = bench.grant(&member, &["agent-1", "main"], None, ends).await;
    let mut node = FakeNode::new(status_of(&bench, Some(limited), &held[..1], &held[..1]));
    node.statuses.push(status_of(&bench, None, &held[..1], &[]));
    let (out, _) = node.run(&bench, &member, &args).await;
    let out = out.exits(0);
    let command = " space attach alpha --node box-1 --ws main --ws agent-1\n";
    let go_on = out.stderr.find(GO_ON).map(|at| &out.stderr[at..]);
    assert!(go_on.is_some_and(|it| it.contains(command)), "{out:?}");
}

/// What a Node said before it got the new grant is not repeated as if it were still so.
#[tokio::test(flavor = "multi_thread")]
async fn an_attach_does_not_say_more_of_left_out_workspaces_than_it_knows() {
    let (bench, member) = scene().await;
    let left_out = "workspace 'agent-1' is read-only on node 'box-1' now; ";
    let is_stored = "all edits of its files are stored";
    let held = || status_of(&bench, None, &["agent-1"], &[]);
    let cases = [
        // It answers no more.
        (held(), not_attached(), Some("is not known")),
        // Only the grant lets it say what it holds.
        (suspended(&bench), held(), Some(is_stored)),
        (
            suspended(&bench),
            status_of(&bench, None, &["main"], &[]),
            None,
        ),
    ];
    for (before, after, told) in cases {
        let mut node = FakeNode::new(before);
        node.statuses.push(after);
        let args = [&ATTACH[..], &["--ws", "main"]].concat();
        let (out, asked) = node.run(&bench, &member, &args).await;
        let out = out.exits(0);
        assert_eq!(asked.requests.last(), Some(&"status"));
        let said = out
            .stderr
            .lines()
            .find_map(|line| line.strip_prefix(left_out));
        assert_eq!(said.is_some(), told.is_some(), "{out:?}");
        assert!(
            told.is_none_or(|told| said.unwrap().contains(told)),
            "{out:?}"
        );
        assert_eq!(out.stderr.contains(GO_ON), told.is_some(), "{out:?}");
        let repeats = "a --ws for each workspace that it is to change, also for those of this";
        assert_eq!(out.stderr.contains(repeats), told.is_some(), "{out:?}");
        assert!(!out.stderr.contains(NOT_STORED), "{out:?}");
    }

    // Nothing is left out, so there is nothing to say.
    let node = FakeNode::new(status_of(&bench, None, &["main"], &["main"]));
    let args = [&ATTACH[..], &["--ws", "main"]].concat();
    let (out, asked) = node.run(&bench, &member, &args).await;
    assert_eq!(
        asked.requests,
        ["status", "start", "enroll", "attach", "status"]
    );
    assert_eq!(out.exits(0).stderr, "");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_launched_node_gets_a_grant_for_one_workspace() {
    let (bench, member) = scene().await;
    let cases: [(&[&str], &[&str], &str); 3] = [
        (&[], &["main"], "main"),
        (
            &["--ws", "agent-1", "--site", "lab"],
            &["agent-1"],
            "agent-1",
        ),
        (&["--ws", "agent-1", "--shared-write"], &[], "agent-1"),
    ];
    for (flags, limit, attached) in cases {
        let flags = [&["--space", "alpha"], flags].concat();
        let node = FakeNode::new(not_attached());
        let (out, asked) = node.launch(&bench, &member, &flags).await;
        let out = out.exits(0);
        assert!(out.stdout.contains("ready: id=box-2"), "{out:?}");
        assert_eq!(asked.requests, ["start", "enroll", "attach"], "{out:?}");
        assert_eq!(asked.grants[0].workspaces, names(limit));
        assert_eq!(asked.grants[0].allows_shared_write(), limit.is_empty());
        assert_eq!(asked.grants[0].site.is_some(), flags.contains(&"--site"));
        let strict = Some(LeaseMode::Strict);
        assert_eq!(asked.attached, [(Some(ws(attached)), strict)]);
    }
}

/// The edits are on the Node, and so are the commands that bring them back.
#[tokio::test(flavor = "multi_thread")]
async fn an_attach_names_quarantines_of_the_node() {
    let (bench, member) = scene().await;
    let ends = bench.clock.now_unix() + 20 * DAY;
    let grant = bench.grant(&member, &["main"], None, ends).await;
    let mut status = space_status(&bench, Some(grant), &["main"], &[]);
    let SpaceIpcResponse::Status { quarantines, .. } = &mut status else {
        unreachable!("it is a status");
    };
    *quarantines = Some(UnrestoredQuarantines {
        names: vec![
            "main@epoch-3".parse().unwrap(),
            "old@epoch-1".parse().unwrap(),
        ],
        count: 5,
    });
    let lines = [
        "space 'alpha' on node 'box-1' has edits in quarantine that are not restored: \
         'main@epoch-3', 'old@epoch-1' and 3 more. ",
        "`kleya space quarantine list alpha` there",
        "to bring 'main@epoch-3' back: `kleya space quarantine restore alpha main@epoch-3` there",
        "to bring 'old@epoch-1' back: attach 'old' to node 'box-1', then `kleya space quarantine \
         restore alpha old@epoch-1` there",
    ];
    let mut node = FakeNode::new(status_of(&bench, None, &[], &[]));
    node.statuses.push(said(&status));
    let args = [&ATTACH[..], &["--ws", "main"]].concat();
    let (out, _) = node.run(&bench, &member, &args).await;
    let out = out.exits(0);
    for line in lines {
        assert!(out.stderr.contains(line), "no '{line}' in {out:#?}");
    }
    // Also if the Node keeps the grant that it has.
    let (out, asked) = harness(&bench, &member, said(&status), &[]).await;
    assert_eq!(asked.grants, []);
    for line in lines {
        assert!(out.stderr.contains(line), "no '{line}' in {out:#?}");
    }
}
