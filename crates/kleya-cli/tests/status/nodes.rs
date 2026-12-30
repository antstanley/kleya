//! What scripted Nodes say, and what becomes of it.

use super::*;
use space_core::model::{RefusedWrite, RefusedWriteReason};
use std::sync::Mutex;

/// `dev` has a Space that ends soon, `dev-2` is well, and `dev-3` does not answer.
fn three_nodes(host: &str, frame: &CoreFrame) -> Answer {
    match (host, frame) {
        ("dev-3", _) => fails(BusErrorCode::NoAnswer, "no route"),
        ("dev", CoreFrame::ListCapabilities) => has_spaces(&["work"]),
        ("dev", CoreFrame::CapabilityControl { .. }) => {
            space_says(&space_status("work", 6_000 + 50))
        }
        (_, frame) => well(frame),
    }
}

#[tokio::test]
async fn problems_come_first_and_then_what_is_unknown_the_hosts_and_the_spaces() {
    let user = User::new();
    user.pair(&["dev", "dev-2", "dev-3"]);
    user.configure_space("work");
    let _kleyad = user.kleyad(three_nodes);
    let out = user.status(&["dev-3", "dev", "dev-2"]).await;
    assert_eq!(out.code, 1, "{out:?}");
    let expected = "\
        problem\tdev\tspace 'work': access ends in 1h 40m. Before that, run kleya space attach \
        work --node dev with every --ws, or the --shared-write, that it should have\n\
        unknown\tdev-3\tdid not answer within 0 s. It may be starting, stopped or gone. 'kleya \
        terminate dev-3 --provider mock' with the --region and --profile of its launch removes the record if it is \
        gone, and asks before it ends one that is not\n\
        host\tdev\tproblem\t-\t-\t-\t-\n\
        host\tdev-2\tok\t-\t-\t-\t-\n\
        host\tdev-3\tunknown\t-\t-\t-\t-\n\
        space\tdev\twork\t1h 40m left\tmain clean\n";
    assert_eq!(out.stdout, expected);
    assert_eq!(out.stderr, "");
}

#[tokio::test]
async fn the_exit_code_and_the_document_say_the_same() {
    let user = User::new();
    user.pair(&["dev", "dev-2", "dev-3"]);
    user.configure_space("work");
    let _kleyad = user.kleyad(three_nodes);
    for (handles, code, states) in [
        (&["dev-2"][..], 0, &["ok"][..]),
        (&["dev"], 1, &["problem"]),
        (&["dev-3"], 74, &["unknown"]),
        (&["dev-3", "dev-2"], 74, &["ok", "unknown"]),
        (&["dev-3", "dev"], 1, &["problem", "unknown"]),
    ] {
        for logging in [&[][..], &["-vv", "--log-format", "json"]] {
            let args = [handles, &["--json"], logging].concat();
            let out = user.status(&args).await;
            assert_eq!(out.code, code, "{handles:?}: {out:?}");
            let items = out.items();
            let found: Vec<_> = items
                .iter()
                .map(|it| it["state"].as_str().unwrap())
                .collect();
            assert_eq!(found, states, "{handles:?}");
        }
        assert_eq!(user.status(handles).await.code, code, "{handles:?}");
    }
    let out = user.status(&["dev", "--json"]).await;
    let dev = &out.items()[0];
    assert_eq!(kinds(dev), ["access-ends"]);
    assert_eq!(dev["problems"][0]["space"], "work");
    assert_eq!(
        (&dev["host"], &dev["host_id"]),
        (&"dev".into(), &"dev".into())
    );
    assert_eq!(dev["kleyad_revision"], LOCAL_REVISION);
    assert_eq!(dev["noded_revision"], LOCAL_REVISION);
    let space = &dev["spaces"][0];
    assert!(space["expires_at"].as_u64().unwrap() > now());
    assert_eq!(space["durability"]["workspaces"][0]["workspace"], "main");
    assert!(
        dev.get("health").is_none(),
        "a Node does not measure itself yet"
    );
}

#[tokio::test]
async fn a_node_that_cannot_be_asked_is_unknown_with_a_step_that_helps() {
    for (code, plugin, parts) in [
        (
            BusErrorCode::NoAnswer,
            false,
            &[
                "did not answer",
                "'kleya terminate dev --provider mock' with",
            ][..],
        ),
        (
            BusErrorCode::NoAnswer,
            true,
            &["'kleya list --provider mock' shows its state"],
        ),
        (
            BusErrorCode::Io,
            true,
            &["could not be asked: why", "'kleya list --provider mock'"],
        ),
        (
            BusErrorCode::Unauthorized,
            true,
            &["does not accept this host: why", "enroll"],
        ),
        (BusErrorCode::Busy, true, &["could not be asked: why"]),
    ] {
        let user = User::new();
        user.pair(&["dev"]);
        if plugin {
            // It would never end, so it is not asked.
            user.executable("kleya-node-mock", "exec sleep 600");
        }
        let _kleyad = user.kleyad(move |_, _| fails(code, "why"));
        let out = user.status(&["dev"]).await;
        assert_eq!(out.code, 74, "{out:?}");
        let unknown = &out.lines()[0];
        assert_eq!(unknown[..2], ["unknown", "dev"]);
        for part in parts {
            assert!(unknown[2].contains(part), "no {part} in {unknown:?}");
        }
        assert_eq!(
            unknown[2].contains("kleya list"),
            plugin && code != BusErrorCode::Unauthorized
        );
    }
}

#[tokio::test]
async fn a_machine_with_two_names_is_shown_once_under_the_one_that_works() {
    let user = User::new();
    user.save(&binding("i-1", 1), Some("old"));
    user.save(&binding("i-2", 1), Some("renamed"));
    let asked = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&asked);
    let _kleyad = user.kleyad(move |host, frame| {
        log.lock().unwrap().push(host.to_owned());
        if host == "i-1" {
            return fails(BusErrorCode::Unauthorized, "replaced");
        }
        well(frame)
    });
    for args in [
        &["--json", "old"][..],
        &["--json", "renamed"],
        &["--json", "old", "i-2"],
    ] {
        let out = user.status(args).await;
        assert_eq!(out.code, 0, "{out:?}");
        let items = out.items();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["host"], "renamed");
        assert_eq!(items[0]["other_names"], serde_json::json!(["old"]));
    }
    let asked = asked.lock().unwrap().join(" ");
    assert_eq!(asked, "i-1 i-2 i-2 i-2 i-2 i-1 i-2 i-2");
}

#[tokio::test]
async fn a_node_of_another_build_is_a_problem_and_is_asked_nothing_more() {
    let user = User::new();
    user.pair(&["dev"]);
    let _kleyad = user.kleyad(|_, frame| {
        assert_eq!(*frame, CoreFrame::Park);
        of_build(CoreFrame::Parked, "0123456789ab")
    });
    let out = user.status(&["dev"]).await;
    assert_eq!(out.code, 1);
    let problem = out.lines()[0][2];
    assert!(
        problem.contains("kleyad is of build 0123456789ab"),
        "{problem}"
    );
    assert!(problem.ends_with("run kleya node update dev"), "{problem}");
}

#[tokio::test]
async fn a_node_without_its_daemon_or_with_an_old_one_is_a_problem() {
    let user = User::new();
    user.pair(&["bare", "old"]);
    let _kleyad = user.kleyad(|host, frame| match (host, frame) {
        ("bare", CoreFrame::ListCapabilities) => says(CoreFrame::Capabilities {
            capabilities: Vec::new(),
        }),
        ("old", CoreFrame::ListCapabilities) => says(CoreFrame::Capabilities {
            capabilities: vec![CapabilityDescriptor {
                revision: "0123456789ab".into(),
                ..capability("nodes", "default")
            }],
        }),
        (_, frame) => well(frame),
    });
    let out = user.status(&["bare", "old", "--json"]).await;
    assert_eq!(out.code, 1);
    let items = out.items();
    assert_eq!(
        (kinds(&items[0]), kinds(&items[1])),
        (vec!["nodes-stopped"], vec!["revision"])
    );
    let step = |index: usize| items[index]["problems"][0]["text"].as_str().unwrap();
    assert!(
        step(0).ends_with("Run kleya cap enable nodes --node bare"),
        "{}",
        step(0)
    );
    assert!(
        step(1).ends_with("run kleya node update old"),
        "{}",
        step(1)
    );
}

/// Text of a Node that would do harm on a terminal or as a command.
const HOSTILE: &str = "x\n\u{1b}[2Jproblem\tdev-9\t\u{202e}run kleya terminate";

#[tokio::test]
async fn a_node_cannot_forge_lines_or_hide_behind_a_broken_answer() {
    let user = User::new();
    user.pair(&["dev"]);
    user.configure_space("stored");
    let _kleyad = user.kleyad(|_, frame| match frame {
        CoreFrame::ListCapabilities => has_spaces(&["gone", "huge", "loud", "other", "work"]),
        CoreFrame::CapabilityControl { instance, .. } => match instance.as_str() {
            "gone" => says(CoreFrame::Error {
                code: CoreErrorCode::NotFound,
                reason: "not registered".into(),
            }),
            "huge" => says(CoreFrame::CapabilityControlReply {
                payload_b64: B64.encode(vec![b' '; 40_000]),
            }),
            "loud" => space_says(&hostile_space()),
            // The daemon of `stored` does not run, and has left a store.
            "other" | "stored" => says(CoreFrame::Error {
                code: CoreErrorCode::Io,
                reason: HOSTILE.into(),
            }),
            "work" => space_says(&space_status("elsewhere", HOUR)),
            other => unreachable!("{other}"),
        },
        frame => well(frame),
    });
    let out = user.status(&["dev"]).await;
    assert_eq!(out.code, 1, "{out:?}");
    let has_control = |c: char| c.is_control() && !matches!(c, '\n' | '\t');
    assert!(!out.stdout.contains(has_control), "{out:?}");
    assert!(!out.stdout.contains('\u{202e}'));
    for line in out.lines() {
        assert_eq!(line[1], "dev", "a forged line: {line:?}");
        let columns = match line[0] {
            "problem" | "unknown" => 3,
            "host" => 7,
            "space" => 5,
            other => unreachable!("{other}"),
        };
        assert_eq!(line.len(), columns, "{line:?}");
    }
    // Neither what the grant claims to allow, nor a Space that only the Node names.
    assert!(!out.stdout.contains("claimed"), "{out:?}");
    for command in ["--node dev", "node exec dev"] {
        for line in out.stdout.lines().filter(|line| line.contains(command)) {
            assert!(line.contains("space 'stored'"), "{line}");
        }
    }
    let items = user.status(&["dev", "--json"]).await.items();
    let unknown = items[0]["unknown"].as_array().unwrap();
    for space in ["gone", "huge", "other", "work"] {
        let label = format!("space '{space}': ");
        let is_named = |it: &Value| it.as_str().unwrap().starts_with(&label);
        assert_eq!(
            unknown.iter().filter(|it| is_named(it)).count(),
            1,
            "{space}"
        );
    }
    // Only the number of the files, and where to see their names.
    let refused = "1 file may lack something that programs have written, which was refused. '";
    let is_refused = |line: &&str| line.contains(refused) && line.contains("kleya space status");
    assert_eq!(out.stdout.lines().filter(is_refused).count(), 1, "{out:?}");
    for problem in items[0]["problems"].as_array().unwrap() {
        assert!(
            problem["text"].as_str().unwrap().chars().count() < 600,
            "{problem}"
        );
    }
}

/// A Space with long and hostile texts wherever a daemon can put one.
fn hostile_space() -> SpaceIpcResponse {
    let text = format!("{HOSTILE}{}", "é".repeat(5_000));
    let mut status = space_status("loud", 60);
    if let SpaceIpcResponse::Status {
        durability: Some(durability),
        stuck_mount,
        lost_writes,
        refused_writes,
        ..
    } = &mut status
    {
        let mut failing = held("main", WorkspaceFlushState::Failing, 1);
        failing.last_error = Some(text.clone());
        durability.workspaces = vec![failing];
        durability.shared.last_applied_at = Some(1);
        durability.shared.last_error = Some(text.clone());
        *stuck_mount = Some(text.clone());
        *lost_writes = Some(text);
        *refused_writes = vec![RefusedWrite {
            path: format!("ws/main/{HOSTILE}"),
            workspace: None,
            reason: RefusedWriteReason::Failed,
            count: 1,
            first_at: 1,
            last_at: 1,
        }];
    }
    status
}

#[tokio::test]
async fn sixteen_spaces_of_a_node_are_asked_and_the_others_are_not_forgotten() {
    for (count, code) in [(16, 0), (17, 74)] {
        let user = User::new();
        user.pair(&["dev"]);
        let names: Vec<String> = (0..count).map(|i| format!("s-{i:02}")).collect();
        let _kleyad = user.kleyad(move |_, frame| match frame {
            CoreFrame::ListCapabilities => {
                has_spaces(&names.iter().map(String::as_str).collect::<Vec<_>>())
            }
            CoreFrame::CapabilityControl { instance, .. } => {
                space_says(&space_status(instance, 5 * HOUR))
            }
            frame => well(frame),
        });
        let out = user.status(&["dev", "--json"]).await;
        assert_eq!(out.code, code, "{out:?}");
        let dev = &out.items()[0];
        assert_eq!(dev["spaces"].as_array().unwrap().len(), 16);
        let left_out = dev["unknown"].as_array().unwrap();
        assert_eq!(left_out.len(), count - 16, "{left_out:?}");
        for line in left_out {
            assert_eq!(line, "1 more Spaces, which were not asked");
        }
    }
}

#[tokio::test]
async fn a_node_that_says_nothing_with_its_warnings_does_not_end_the_report() {
    let user = User::new();
    user.pair(&["blank", "dev-3"]);
    let _kleyad = user.kleyad(|host, frame| match (host, frame) {
        ("blank", CoreFrame::ListCapabilities) => has_spaces(&["work"]),
        ("blank", CoreFrame::CapabilityControl { .. }) => {
            let mut status = space_status("work", 9 * HOUR);
            if let SpaceIpcResponse::Status {
                durability: Some(durability),
                stuck_mount,
                lost_writes,
                ..
            } = &mut status
            {
                durability.shared.last_applied_at = Some(1);
                durability.shared.last_error = Some(" ".into());
                *stuck_mount = Some(" \n".into());
                *lost_writes = Some(String::new());
            }
            space_says(&status)
        }
        ("dev-3", _) => fails(BusErrorCode::NoAnswer, "no route"),
        (_, frame) => well(frame),
    });
    let out = user.status(&["blank", "dev-3", "--json"]).await;
    assert_eq!(out.code, 1, "{out:?}");
    let items = out.items();
    assert_eq!(kinds(&items[0]), ["mount", "bucket", "edits"]);
    let texts = items[0]["problems"].to_string();
    assert_eq!(texts.matches("no reason given").count(), 2, "{texts}");
    assert_eq!(items[1]["state"], "unknown");
}

/// Whatever a Node writes is marked as its words, because agents follow what these lines advise.
#[tokio::test]
async fn a_text_of_a_node_is_never_the_whole_advice() {
    let user = User::new();
    user.pair(&["dev"]);
    let _kleyad = user.kleyad(|_, frame| match frame {
        CoreFrame::ListCapabilities => has_spaces(&["loud"]),
        CoreFrame::CapabilityControl { .. } => space_says(&hostile_space()),
        frame => well(frame),
    });
    let items = user.status(&["dev", "--json"]).await.items();
    for problem in items[0]["problems"].as_array().unwrap() {
        let text = problem["text"].as_str().unwrap();
        assert!(!text.starts_with("space 'loud': x"), "{text}");
    }
}

#[tokio::test]
async fn only_a_node_that_does_not_answer_is_to_be_forgotten() {
    for (code, may_be_gone) in [
        (BusErrorCode::NoAnswer, true),
        (BusErrorCode::Io, false),
        (BusErrorCode::Stale, false),
        (BusErrorCode::Busy, false),
        (BusErrorCode::Invalid, false),
        (BusErrorCode::Unauthorized, false),
    ] {
        for (provider, forget) in [("mock", "kleya terminate"), ("manual", "node revoke")] {
            let user = User::new();
            let mut node = binding("dev", 0);
            node.provider = kleya_core::PluginName::new(provider).unwrap();
            user.save(&node, None);
            let _kleyad = user.kleyad(move |_, _| fails(code, "why"));
            let out = user.status(&["dev"]).await;
            assert_eq!(out.code, 74, "{out:?}");
            assert_eq!(out.stdout.contains(forget), may_be_gone, "{out:?}");
            let is_final = may_be_gone && provider == "manual";
            assert_eq!(out.stdout.contains("cannot be undone"), is_final);
        }
    }
    // The `kleyad` of this host leaves in the middle, which says nothing about the Node.
    let user = User::new();
    user.pair(&["dev"]);
    let _kleyad = user.kleyad(|_, _| Answer::Leave);
    let out = user.status(&["dev"]).await;
    assert_eq!(out.code, 74, "{out:?}");
    for forget in ["node revoke", "kleya terminate"] {
        assert!(!out.stdout.contains(forget), "{out:?}");
    }
    assert!(out.stdout.contains("the kleyad of this host"), "{out:?}");
}

#[tokio::test]
async fn a_command_never_names_another_node() {
    let user = User::new();
    // `i-1` got the name `box`, and then a machine was enrolled under that very host ID.
    user.save(&binding("i-1", 1), Some("box"));
    user.save(&binding("box", 2), None);
    let _kleyad = user.kleyad(|host, frame| match host {
        "i-1" => fails(BusErrorCode::NoAnswer, "no route"),
        _ => well(frame),
    });
    let items = user.status(&["--json"]).await.items();
    let hosts: Vec<_> = items[1..].iter().map(|it| &it["host"]).collect();
    assert_eq!(hosts, ["box", "i-1"]);
    let text = items[2]["unknown"][0].as_str().unwrap();
    assert!(
        text.contains("'kleya terminate i-1 --provider mock' with"),
        "{text}"
    );
}
