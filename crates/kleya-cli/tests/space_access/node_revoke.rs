//! `kleya node revoke` with the Spaces of this host: the question, `--spaces`, and what one
//! outcome means for the others.

use super::{
    bench::{finish, Bench, Fate, Machine, Member, Out},
    kill_group,
    on_terminal::{OnTerminal, PATIENCE},
    revoke, Signal, ROTATE,
};
use clap::Parser as _;
use kleya_cli::{
    bindings::BindingStore,
    clap_args, config_loader,
    envelope::{NodeRevocation, SpaceRevocation, SpaceRevocationOutcome as Outcome},
    exit_code, node_revoke,
};
use kleya_ipc::{
    read_frame, write_frame, BusErrorCode, BusHello, BusRequest, BusResponse, CoreErrorCode,
    CoreFrame, HostBindingState, PrivateUnixListener, KLEYAD_SOCKET_NAME,
};
use space_core::{crypto::s3_keys, model::KeyId, ports::ObjectStore as _};
use std::{
    fs,
    os::unix::fs::PermissionsExt as _,
    process::Stdio,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

mod daemons;

const NODE: &str = "box-1";
const REVOKE: [&str; 3] = ["node", "revoke", NODE];
const BOTH_LINES: &str =
    "revoked node 'box-1' (closed 1 sessions)\nnode acknowledged the revocation\n";
const QUESTION: &str = "will not be accepted. [y/N] (60 s, then no) ";

/// How the local `kleyad` of a test answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Core {
    /// The Node acknowledges its revocation.
    Tells,
    /// The Node is not there.
    CannotTell,
    /// It cannot store the revocation.
    Fails,
    /// It has never paired the Node.
    Unpaired,
    /// Like [`Core::Tells`], but it never answers what is sent to another Node.
    Stalls,
}

fn answer(core: Core, request: BusRequest) -> BusResponse {
    let fails = |code, reason: &str| BusResponse::Error {
        code,
        reason: reason.into(),
    };
    let told = |frame, binding| BusResponse::RemoteCoreReply {
        frame,
        node_revision: "rev".into(),
        binding,
    };
    match request {
        BusRequest::RevokeHost { .. } if core == Core::Fails => {
            fails(BusErrorCode::Io, "read-only")
        }
        BusRequest::RevokeHost { .. } if core == Core::Unpaired => {
            fails(BusErrorCode::Invalid, "never paired")
        }
        BusRequest::RevokeHost { mut binding, .. } => {
            binding.state = HostBindingState::Revoked;
            BusResponse::HostRevoked {
                binding,
                closed_sessions: 1,
            }
        }
        BusRequest::RemoteCoreRequest {
            frame: CoreFrame::Revoke,
            mut binding,
            ..
        } => {
            if core == Core::CannotTell {
                return fails(BusErrorCode::Io, "no route");
            }
            binding.revoke_acknowledged = true;
            told(CoreFrame::Ok, Some(binding))
        }
        // The notice about new keys, for the other Nodes.
        BusRequest::RemoteCoreRequest { binding, .. } => {
            assert_ne!(binding.host_id, NODE);
            let not_attached = CoreFrame::Error {
                code: CoreErrorCode::NotFound,
                reason: "not attached".into(),
            };
            told(not_attached, None)
        }
        other => panic!("unexpected request {other:?}"),
    }
}

fn kleyad(machine: &Machine, core: Core) {
    let path = machine.path("run").join(KLEYAD_SOCKET_NAME);
    let listener = PrivateUnixListener::bind(path).unwrap();
    tokio::spawn(async move {
        loop {
            let mut stream = listener.accept().await;
            tokio::spawn(async move {
                let _hello: BusHello = read_frame(&mut stream).await.unwrap();
                while let Ok(request) = read_frame::<_, BusRequest>(&mut stream).await {
                    let is_other = matches!(
                        &request,
                        BusRequest::RemoteCoreRequest { binding, .. } if binding.host_id != NODE
                    );
                    if core == Core::Stalls && is_other {
                        std::future::pending::<()>().await;
                    }
                    let answer = answer(core, request);
                    if write_frame(&mut stream, &answer).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
}

/// Spaces of one machine. The Node and another host have access to each.
struct Scene {
    spaces: Vec<Bench>,
    /// The Node as each Space knows it.
    node: Vec<Member>,
    others: Vec<Member>,
}

impl Scene {
    async fn new(core: Core, names: &[&str]) -> Self {
        let first = Bench::new().await;
        let node = first.member().await;
        let endpoint = node.endpoint;
        first.machine.bind(NODE, &node, HostBindingState::Paired);
        kleyad(&first.machine, core);
        let mut scene = Self {
            others: vec![first.member().await],
            spaces: vec![first],
            node: vec![node],
        };
        for name in names {
            let space = scene.spaces[0].sibling(name).await;
            scene.node.push(space.member_at(endpoint).await);
            scene.others.push(space.member().await);
            scene.spaces.push(space);
        }
        scene
    }

    fn machine(&self) -> &Machine {
        &self.spaces[0].machine
    }

    async fn run(&self, options: &[&str]) -> Out {
        let args = [&REVOKE[..], options].concat();
        finish(self.machine().kleya(&args).spawn().unwrap()).await
    }

    fn on_terminal(&self, typed_ahead: &str) -> OnTerminal {
        let command = self.machine().kleya(&REVOKE).into_std();
        OnTerminal::start(command, typed_ahead)
    }

    /// Whether the Node's access to each Space has ended. Where it has not, nothing else has
    /// changed either.
    async fn ended(&self) -> Vec<bool> {
        let mut all = Vec::new();
        for ((space, node), other) in self.spaces.iter().zip(&self.node).zip(&self.others) {
            let ended = space.is_ended(node).await;
            assert_eq!(space.record().await.is_some(), ended);
            assert!(!space.is_ended(other).await);
            all.push(ended);
        }
        all
    }

    fn binding_is_revoked(&self) -> bool {
        let binding = self.machine().bindings().resolve(NODE).unwrap().unwrap();
        binding.state == HostBindingState::Revoked
    }
}

fn command_for(space: &str) -> String {
    format!("run: kleya space revoke {space} --node {NODE}")
}

/// The JSON document of a command, and the outcome in each Space.
fn document(out: &Out) -> (NodeRevocation, Vec<(String, Outcome)>) {
    let json: serde_json::Value = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(json["version"], "1");
    let data: NodeRevocation = serde_json::from_value(json["data"].clone()).unwrap();
    let outcome = |space: &SpaceRevocation| {
        let says_all = matches!(space.outcome, Outcome::Revoked | Outcome::NotListed);
        assert_eq!(space.reason.is_none(), says_all, "{space:?}");
        (space.space.to_string(), space.outcome)
    };
    let spaces = data.spaces.iter().flatten().map(outcome).collect();
    (data, spaces)
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_yes_on_the_terminal_ends_the_access_too() {
    for (entered, agreed) in [
        ("y\n", true),
        ("yes\n", true),
        ("n\n", false),
        ("\n", false),
        ("yep\n", false),
        ("\u{4}", false),
    ] {
        let scene = Scene::new(Core::Tells, &["beta"]).await;
        // An answer from before the question does not count.
        let mut run = scene.on_terminal("y\nyes\n");
        run.wait_for(QUESTION).await;
        assert!(scene.binding_is_revoked());
        assert_eq!(scene.ended().await, [false, false]);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(run.child.try_wait().unwrap().is_none());
        run.enter(entered);
        let (code, stdout, screen) = run.end().await;
        assert_eq!(code, 0, "{entered:?}: {screen}");
        let endpoint = scene.node[0].endpoint.to_hex();
        let question = format!(
            "node 'box-1' ({endpoint}) still has access to Spaces 'alpha', 'beta'. End that and \
             change the keys of each? Edits that the Node has not stored {QUESTION}"
        );
        assert!(screen.contains(&question), "{screen}");
        assert!(stdout.starts_with(BOTH_LINES));
        assert_eq!(scene.ended().await, [agreed, agreed]);
        for space in ["alpha", "beta"] {
            let done = format!("revoked {endpoint} from Space '{space}' (key generation 2)\n");
            assert_eq!(stdout.contains(&done), agreed, "{stdout}");
            assert_eq!(screen.contains(&command_for(space)), !agreed, "{screen}");
        }
        assert_eq!(stdout == BOTH_LINES, !agreed);
        assert_eq!(screen.contains("declined"), !agreed, "{screen}");
        for (space, other) in scene.spaces.iter().zip(&scene.others) {
            assert!(!agreed || space.is_served(other).await);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn without_a_terminal_or_with_json_no_space_is_looked_at() {
    let scene = Scene::new(Core::Tells, &[]).await;
    scene.spaces[0].before_each(|turn| async move { panic!("unexpected {turn:?}") });
    let hint = "for each Space, run: kleya space revoke <space> --node box-1";
    let out = scene.run(&[]).await.exits(0);
    assert_eq!(out.stdout, BOTH_LINES);
    assert!(out.stderr.contains(hint) && out.stderr.contains("--spaces"));
    let out = scene.run(&["--json"]).await.exits(0);
    assert_eq!(document(&out).0.spaces, None);
    assert!(out.stderr.contains(hint));

    // `--json` asks nothing on a terminal either, and stdin alone is not one.
    let command = scene.machine().kleya(&[&REVOKE[..], &["--json"]].concat());
    let (code, stdout, screen) = OnTerminal::start(command.into_std(), "").end().await;
    assert_eq!(code, 0);
    assert!(stdout.contains("\"spaces\": null") && !screen.contains("[y/N]"));
    let pty = nix::pty::openpty(None, None).unwrap();
    let mut command = scene.machine().kleya(&REVOKE);
    command.stdin(Stdio::from(pty.slave));
    let out = finish(command.spawn().unwrap()).await.exits(0);
    assert!(out.stderr.contains(hint) && !out.stderr.contains("[y/N]"));
    assert_eq!(scene.ended().await, [false]);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_flag_replaces_the_question() {
    let scene = Scene::new(Core::Tells, &["beta"]).await;
    let out = scene.run(&["--spaces"]).await.exits(0);
    assert_eq!(scene.ended().await, [true, true]);
    let endpoint = scene.node[0].endpoint;
    let expected = format!(
        "{BOTH_LINES}revoked {endpoint} from Space 'alpha' (key generation 2)\n\
         new keys for 1 member\n\
         revoked {endpoint} from Space 'beta' (key generation 2)\nnew keys for 1 member\n"
    );
    assert_eq!(out.stdout, expected);
    assert!(!out.stderr.contains("run: kleya") && !out.stderr.contains("[y/N]"));

    // Repeated, it finds the Node nowhere and leaves the keys as they are.
    let out = scene.run(&["--spaces", "--json"]).await.exits(0);
    let (data, spaces) = document(&out);
    assert!(data.node_acknowledged && data.reason.is_none());
    let not_listed = |space: &str| (space.to_owned(), Outcome::NotListed);
    assert_eq!(spaces, ["alpha", "beta"].map(not_listed));
    for space in &scene.spaces {
        assert_eq!(space.record().await.unwrap().generation(), 2);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_is_not_listed_is_named_with_the_command_and_changes_no_keys() {
    let scene = Scene::new(Core::Tells, &["beta"]).await;
    let beta = &scene.spaces[1];
    // It has unmounted the Space and still holds its grant.
    beta.delete(&beta.presence_key(&scene.node[1])).await;
    let mut run = scene.on_terminal("");
    run.wait_for(QUESTION).await;
    let screen = run.screen();
    assert!(screen.contains("access to Space 'alpha'. End that and change its keys?"));
    let not_listed = screen
        .find("space 'beta': node 'box-1' is not listed")
        .unwrap();
    assert!(not_listed < screen.find("still has access").unwrap());
    run.enter("y\n");
    let (code, stdout, screen) = run.end().await;
    assert_eq!(code, 0, "{screen}");
    assert!(stdout.contains("from Space 'alpha'") && !stdout.contains("'beta'"));
    assert!(screen.contains(&command_for("beta")) && !screen.contains(&command_for("alpha")));
    assert_eq!(scene.ended().await, [true, false]);
}

/// Keep the Node from getting anywhere in `space`: another host cannot get new keys.
async fn hold_up(space: &Bench, other: &Member) {
    space.lease(other, "agent-1", 1).await;
    space.delete(&space.presence_key(other)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_space_that_fails_does_not_stop_the_others() {
    for (core, code) in [(Core::Tells, 1), (Core::CannotTell, 76), (Core::Fails, 74)] {
        let names = ["beta", "delta", "gamma", "omega"];
        let scene = Scene::new(core, &names).await;
        fs::remove_file(scene.machine().path("spaces/beta.key")).unwrap();
        hold_up(&scene.spaces[2], &scene.others[2]).await;
        scene.spaces[0].before_each(|turn| async move {
            match turn.bucket.as_str() {
                "gamma-bucket" => Fate::LoseAnswer,
                _ => Fate::Answer,
            }
        });
        let out = scene.run(&["--spaces", "--json"]).await.exits(code);
        assert_eq!(scene.ended().await, [true, false, false, false, true]);
        for space in names.iter().filter(|name| **name != "omega") {
            assert!(out.stderr.contains(&command_for(space)), "{out:#?}");
        }
        assert!(out.stderr.contains("no keys for ") && out.stderr.contains("no-presence"));
        // Without a complete revocation there is no document. What became of the Spaces is on
        // stderr in any case.
        assert!(out.stderr.contains("from Space 'omega' (key generation 2)"));
        if core == Core::Fails {
            assert_eq!(out.stdout, "");
            assert!(out.stderr.contains("did not confirm"), "{out:#?}");
            continue;
        }
        let (data, spaces) = document(&out);
        assert_eq!(data.node_acknowledged, core == Core::Tells);
        let expected = [
            ("alpha", Outcome::Revoked),
            ("beta", Outcome::Unchecked),
            ("delta", Outcome::NotRevoked),
            ("gamma", Outcome::Unchecked),
            ("omega", Outcome::Revoked),
        ];
        assert_eq!(
            spaces,
            expected.map(|(name, outcome)| (name.to_owned(), outcome))
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn after_a_yes_a_space_that_was_not_checked_changes_the_exit_code() {
    for (entered, code) in [("y\n", 1), ("n\n", 0)] {
        let scene = Scene::new(Core::Tells, &["beta"]).await;
        let unreadable = "peers/unreadable.sealed";
        scene.spaces[1].put(unreadable, b"{}".to_vec()).await;
        scene.spaces[1]
            .delete(&scene.spaces[1].presence_key(&scene.node[1]))
            .await;
        let mut run = scene.on_terminal("");
        run.wait_for(QUESTION).await;
        run.enter(entered);
        let (exit, _, screen) = run.end().await;
        assert_eq!(exit, code, "{screen}");
        assert!(screen.contains("space 'beta': whether node 'box-1' has access is not known"));
        assert!(screen.contains(unreadable) && screen.contains(&command_for("beta")));
        assert_eq!(scene.ended().await, [code == 1, false]);
    }
    // If no Space can be checked, nothing is asked and nothing was wanted.
    let scene = Scene::new(Core::Tells, &[]).await;
    fs::remove_file(scene.machine().path("spaces/alpha.key")).unwrap();
    let (code, stdout, screen) = scene.on_terminal("").end().await;
    assert_eq!((code, stdout.as_str()), (0, BOTH_LINES), "{screen}");
    assert!(!screen.contains("[y/N]") && screen.contains(&command_for("alpha")));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_with_a_step_left_exits_with_1_and_names_the_command() {
    let scene = Scene::new(Core::Tells, &["beta"]).await;
    scene.spaces[0].once("access-replace", Fate::LoseAnswer);
    let out = scene.run(&["--spaces", "--json"]).await.exits(1);
    let (_, spaces) = document(&out);
    let outcomes: Vec<Outcome> = spaces.into_iter().map(|(_, outcome)| outcome).collect();
    assert_eq!(outcomes, [Outcome::StepsLeft, Outcome::Revoked]);
    assert!(out
        .stderr
        .contains("; repeat: kleya space revoke alpha --node box-1"));
    assert_eq!(scene.ended().await, [true, true]);
}

#[tokio::test(flavor = "multi_thread")]
async fn records_in_conflict_do_not_hold_up_the_node() {
    let bench = Bench::new().await;
    let (node, alice) = (bench.member().await, bench.member().await);
    let carol = bench.member().await;
    bench.machine.bind(NODE, &node, HostBindingState::Paired);
    kleyad(&bench.machine, Core::Tells);
    let hex = carol.endpoint.to_hex();
    bench.machine.run(&revoke(&hex)).await.exits(0);
    // A machine that has never seen this record makes another one.
    bench.delete(s3_keys::access()).await;
    bench.other_machine().run(&ROTATE).await.exits(0);
    bench.machine.run(&["members", "alpha"]).await.exits(2);
    let args = [&REVOKE[..], &["--spaces"]].concat();
    let out = finish(bench.machine.kleya(&args).spawn().unwrap()).await;
    out.exits(0);
    for (member, ended) in [(&node, true), (&carol, true), (&alice, false)] {
        assert_eq!(bench.is_ended(member).await, ended);
    }
    bench.machine.run(&["members", "alpha"]).await.exits(0);
}

/// While the access record is lost, nobody can say whether the Node has access. The record that
/// replaces it ends the Node's access, until the Node is attached again.
#[tokio::test(flavor = "multi_thread")]
async fn a_lost_access_record_leaves_the_node_unchecked_until_it_is_replaced() {
    let mut scene = Scene::new(Core::Tells, &[]).await;
    let bench = &scene.spaces[0];
    bench.other_machine().run(&ROTATE).await.exits(0);
    let lost = bench.state().await.key_id();
    bench.announce(&scene.node[0], lost).await;
    bench.lose_record().await;
    let options = ["--spaces", "--json"];

    let (data, _) = document(&scene.run(&options).await.exits(1));
    let [space] = data.spaces.as_deref().unwrap() else {
        panic!("expected one Space, got {data:?}");
    };
    assert_eq!(space.outcome, Outcome::Unchecked);
    assert!(space.reason.as_ref().unwrap().contains("unknown-key at"));
    assert!(bench.record().await.is_none());

    bench.clock.advance(5);
    let recover = ["recover", "alpha", "--lost-record"];
    let out = scene.machine().run_with(&recover, "y\n").await.exits(0);
    // The handle of a revoked Node still gives its endpoint a name.
    let had = format!("had access: {} (node '{NODE}')", scene.node[0].endpoint);
    assert!(out.stderr.contains(&had), "{out:#?}");
    for member in [&scene.node[0], &scene.others[0]] {
        assert!(bench.is_ended(member).await);
    }
    let recovered = bench.record().await.unwrap();
    let (_, spaces) = document(&scene.run(&options).await.exits(0));
    assert_eq!(spaces, [("alpha".to_owned(), Outcome::NotListed)]);
    assert_eq!(bench.record().await.unwrap(), recovered);

    // The entry for everybody does not hide a later grant.
    bench.clock.advance(1);
    for member in [&mut scene.node[0], &mut scene.others[0]] {
        bench.attach(member).await;
    }
    let out = scene.run(&options).await.exits(0);
    let (_, spaces) = document(&out);
    assert_eq!(spaces, [("alpha".to_owned(), Outcome::Revoked)]);
    assert!(out.stderr.contains("new keys for 1 member"), "{out:#?}");
    assert!(bench.is_ended(&scene.node[0]).await);
    assert!(bench.is_served(&scene.others[0]).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_without_a_known_endpoint_is_looked_for_nowhere() {
    for (core, code) in [(Core::Unpaired, 2), (Core::Fails, 74)] {
        let scene = Scene::new(core, &[]).await;
        scene.spaces[0].before_each(|turn| async move { panic!("unexpected {turn:?}") });
        let store = scene.machine().bindings();
        let mut binding = store.resolve(NODE).unwrap().unwrap();
        binding.state = HostBindingState::Pending;
        (binding.node_endpoint, binding.node_pqc) = (None, None);
        binding.pairing_key = None;
        store.save(&binding, None).unwrap();
        let out = scene.run(&["--spaces"]).await.exits(code);
        assert_eq!(out.stdout, "");
        // If it was never paired, it can have no access either.
        let named = out.stderr.contains(&command_for("alpha"));
        assert_eq!(named, core == Core::Fails, "{out:#?}");
        assert_eq!(scene.ended().await, [false]);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_result_that_nobody_reads_does_not_stop_the_command() {
    let scene = Scene::new(Core::Tells, &["beta"]).await;
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let mut command = scene
        .machine()
        .kleya(&[&REVOKE[..], &["--spaces"]].concat());
    command.stdout(Stdio::from(writer));
    let done = command.spawn().unwrap().wait_with_output().await.unwrap();
    let said = String::from_utf8(done.stderr).unwrap();
    assert_eq!(done.status.code(), Some(74), "{said}");
    assert!(said.contains("cannot write the output"), "{said}");
    assert_eq!(scene.ended().await, [true, true]);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupt_at_the_question_means_no() {
    for (core, code) in [(Core::Tells, 0), (Core::CannotTell, 76)] {
        let scene = Scene::new(core, &["beta"]).await;
        let run = scene.on_terminal("");
        run.wait_for(QUESTION).await;
        kill_group(run.child.id(), Signal::INT);
        let (exit, stdout, screen) = run.end().await;
        assert_eq!(exit, code, "{screen}");
        assert!(stdout.starts_with("revoked node 'box-1'"));
        for space in ["alpha", "beta"] {
            assert!(screen.contains(&command_for(space)), "{screen}");
        }
        assert!(screen.contains("interrupted"), "{screen}");
        if core == Core::CannotTell {
            let told = screen.find("did not acknowledge").unwrap();
            assert!(told < screen.find("still has access").unwrap(), "{screen}");
        }
        assert!(scene.binding_is_revoked());
        assert_eq!(scene.ended().await, [false, false]);
    }
}

/// Wait until `count` is no longer zero.
async fn reached(count: &AtomicUsize) {
    let started = Instant::now();
    while count.load(Ordering::SeqCst) == 0 {
        assert!(started.elapsed() < PATIENCE);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupt_keeps_what_is_done_and_starts_nothing_new() {
    // While the change of the first Space is on its way.
    let scene = Scene::new(Core::Tells, &["beta"]).await;
    let started = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&started);
    scene.spaces[0].before_each(move |turn| {
        let count = Arc::clone(&count);
        async move {
            if turn.kind == "access-replace" {
                count.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            Fate::Answer
        }
    });
    let args = [&REVOKE[..], &["--spaces", "--json"]].concat();
    let child = scene.machine().kleya(&args).spawn().unwrap();
    let group = child.id().unwrap();
    let (out, ()) = tokio::join!(finish(child), async {
        reached(&started).await;
        kill_group(group, Signal::INT);
    });
    let (_, spaces) = document(&out);
    let outcomes: Vec<Outcome> = spaces.into_iter().map(|(_, outcome)| outcome).collect();
    assert_eq!(outcomes, [Outcome::StepsLeft, Outcome::NotRevoked]);
    assert_eq!(scene.ended().await, [true, false]);
    out.exits(1);

    // While the Node is looked for.
    let scene = Scene::new(Core::Tells, &["beta"]).await;
    let started = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&started);
    scene.spaces[0].before_each(move |_| {
        count.fetch_add(1, Ordering::SeqCst);
        std::future::pending()
    });
    let run = scene.on_terminal("");
    reached(&started).await;
    let interrupted_at = Instant::now();
    kill_group(run.child.id(), Signal::INT);
    let (code, stdout, screen) = run.end().await;
    assert!(interrupted_at.elapsed() < Duration::from_secs(5));
    assert_eq!((code, stdout.as_str()), (0, BOTH_LINES), "{screen}");
    assert_eq!(started.load(Ordering::SeqCst), 1);
    assert!(!screen.contains("[y/N]") && screen.contains(&command_for("beta")));
}

/// Let the root key of `space` be in 1Password, which waits for its user.
fn lock(scene: &Scene, space: &str) -> String {
    let machine = scene.machine();
    let path = machine.path(&format!("spaces/{space}.json"));
    let mut config: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    config["key_store"] = "op".into();
    config["key_selector"] = "op://vault/item/field".into();
    fs::write(&path, config.to_string()).unwrap();
    let tools = machine.path("tools");
    fs::create_dir(&tools).unwrap();
    let op = tools.join("op");
    fs::write(&op, "#!/bin/sh\nexec sleep 20\n").unwrap();
    fs::set_permissions(&op, fs::Permissions::from_mode(0o700)).unwrap();
    let path = std::env::var("PATH").unwrap();
    format!("{}:{path}", tools.display())
}

const LIMITED: &str = "KLEYA_TEST_LIMITED_REVOKE";
const LIMIT: Duration = Duration::from_secs(3);

/// `kleya node revoke` with short limits. The test below runs it as a process of its own.
#[test]
#[ignore = "started by node_revoke::every_wait_has_an_end"]
fn revoke_with_short_limits() {
    let args = std::env::var(LIMITED).unwrap();
    let args: Vec<String> = serde_json::from_str(&args).unwrap();
    let cli = clap_args::Cli::parse_from(args);
    let cfg = config_loader::load(cli.config.as_deref()).unwrap();
    let clap_args::Cmd::Node {
        action:
            clap_args::NodeCommand::Revoke {
                handle,
                spaces,
                json,
            },
    } = cli.command
    else {
        unreachable!("only node revoke is run here");
    };
    let store = BindingStore::open_default().unwrap();
    let binding = store.resolve(&handle).unwrap().unwrap();
    let limits = node_revoke::Limits {
        check: LIMIT,
        answer: LIMIT,
        change: LIMIT,
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let cancel = tokio_util::sync::CancellationToken::new();
    let options = node_revoke::Options { spaces, json };
    let run = node_revoke::run_within(&cfg, &binding, options, &cancel, limits);
    let code = runtime
        .block_on(run)
        .unwrap_or_else(|err| exit_code::code_for(&err));
    std::process::exit(code);
}

impl Scene {
    fn limited(&self, options: &[&str]) -> tokio::process::Command {
        let args = [&REVOKE[..], options].concat();
        // The environment of `kleya` for another program.
        let kleya = self.machine().kleya(&args);
        let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", "node_revoke::revoke_with_short_limits"])
            .args(["--ignored", "--nocapture"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        let std = kleya.as_std();
        for (name, value) in std.get_envs() {
            match value {
                Some(value) => command.env(name, value),
                None => command.env_remove(name),
            };
        }
        let args = std.get_args().map(|arg| arg.to_str().unwrap());
        let args: Vec<&str> = ["kleya"].into_iter().chain(args).collect();
        command.env(LIMITED, serde_json::to_string(&args).unwrap());
        command
    }
}

/// Run a command until it ends itself. A worker that it has given up may live on and keep its
/// stderr open.
async fn finish_alone(scene: &Scene, mut command: tokio::process::Command) -> Out {
    let paths = ["stdout", "stderr"].map(|name| scene.machine().path(name));
    let files = paths.clone().map(|path| fs::File::create(path).unwrap());
    let [stdout, stderr] = files.map(Stdio::from);
    let mut child = command.stdout(stdout).stderr(stderr).spawn().unwrap();
    let status = tokio::time::timeout(PATIENCE, child.wait()).await;
    let [stdout, stderr] = paths.map(|path| fs::read_to_string(path).unwrap());
    let code = status.unwrap().unwrap().code();
    Out {
        code,
        stdout,
        stderr,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn every_wait_has_an_end() {
    // For the key store of the first Space, and for the worker of the second to look.
    let scene = Scene::new(Core::Tells, &["beta", "gamma"]).await;
    let path = lock(&scene, "alpha");
    scene.spaces[0].before_each(|turn| async move {
        if turn.bucket == "beta-bucket" {
            std::future::pending::<()>().await;
        }
        Fate::Answer
    });
    let mut command = scene.limited(&["--spaces"]);
    let started = Instant::now();
    command.env("PATH", &path);
    let out = finish_alone(&scene, command).await;
    assert!(started.elapsed() < Duration::from_secs(15));
    let out = out.exits(1);
    let late = "has access is not known: no result within 3 s";
    assert_eq!(out.stderr.matches(late).count(), 2, "{out:#?}");
    assert_eq!(scene.ended().await, [false, false, true]);

    // For the worker that stores the change, which may still do it.
    let scene = Scene::new(Core::Tells, &["beta"]).await;
    scene.spaces[0].before_each(|turn| async move {
        if turn.kind == "access-replace" && turn.bucket == "alpha-bucket" {
            std::future::pending::<()>().await;
        }
        Fate::Answer
    });
    let out = finish_alone(&scene, scene.limited(&["--spaces"])).await;
    let out = out.exits(1);
    let late = "no result within 3 s; it is not known whether the change is in force";
    assert!(out.stderr.contains(late), "{out:#?}");
    let lost = "space 'alpha': whether node 'box-1' has lost its access is not known";
    assert!(out.stderr.contains(lost), "{out:#?}");
    assert!(out.stderr.contains(&command_for("alpha")), "{out:#?}");
    assert_eq!(scene.ended().await, [false, true]);

    // For the answer.
    let scene = Scene::new(Core::Tells, &[]).await;
    let run = OnTerminal::start(scene.limited(&[]).into_std(), "");
    run.wait_for("[y/N] (3 s, then no)").await;
    let (code, _, screen) = run.end().await;
    assert_eq!(code, 0, "{screen}");
    assert!(
        screen.contains("was not revoked: no answer within 3 s"),
        "{screen}"
    );
    assert_eq!(scene.ended().await, [false]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_that_is_cut_off_says_what_is_known() {
    // Before anything is stored: the worker of the first Space does not answer again once the
    // search is over.
    let scene = Scene::new(Core::Tells, &["beta"]).await;
    let searched = Arc::new(AtomicUsize::new(0));
    scene.spaces[0].before_each(move |turn| {
        let searched = Arc::clone(&searched);
        async move {
            if turn.bucket == "beta-bucket" {
                searched.fetch_add(1, Ordering::SeqCst);
            } else if searched.load(Ordering::SeqCst) > 0 {
                std::future::pending::<()>().await;
            }
            Fate::Answer
        }
    });
    let out = finish_alone(&scene, scene.limited(&["--spaces"])).await;
    let out = out.exits(1);
    let late = "space 'alpha': node 'box-1' was not revoked: ";
    assert!(out.stderr.contains(late), "{out:#?}");
    assert!(out
        .stderr
        .contains("no result within 3 s; nothing was changed"));
    assert_eq!(scene.ended().await, [false, true]);

    // After it: a host is slow to answer the notice.
    let scene = Scene::new(Core::Stalls, &[]).await;
    let machine = scene.machine();
    machine.bind("box-2", &scene.others[0], HostBindingState::Paired);
    let out = finish_alone(&scene, scene.limited(&["--spaces"])).await;
    let out = out.exits(1);
    let left = "space 'alpha': node 'box-1' has no access any more, but the steps named above";
    assert!(out.stderr.contains(left), "{out:#?}");
    assert!(out
        .stderr
        .contains("no result within 3 s; some hosts may not have been told"));
    assert!(!out.stderr.contains("not known"), "{out:#?}");
    assert!(out.stdout.contains("from Space 'alpha' (key generation 2)"));
    assert_eq!(scene.ended().await, [true]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_yes_counts_for_exactly_the_spaces_that_the_question_named() {
    let scene = Scene::new(Core::Tells, &["beta"]).await;
    let [alpha, beta] = &scene.spaces[..] else {
        panic!("there are two Spaces");
    };
    let presence = beta.presence_key(&scene.node[1]);
    let stored = beta.disk.get(&presence).await.unwrap().unwrap();
    beta.delete(&presence).await;
    let mut run = scene.on_terminal("");
    run.wait_for(QUESTION).await;
    assert!(run.screen().contains("access to Space 'alpha'. End that"));
    // Meanwhile the Node leaves the one Space, where it keeps its grant, and enters the other.
    alpha.delete(&alpha.presence_key(&scene.node[0])).await;
    beta.put(&presence, stored.bytes).await;
    run.enter("y\n");
    let (code, _, screen) = run.end().await;
    assert_eq!(code, 0, "{screen}");
    assert_eq!(scene.ended().await, [true, false]);
    assert!(screen.contains(&command_for("beta")), "{screen}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_copy_of_a_space_config_does_not_change_the_space_under_another_name() {
    let scene = Scene::new(Core::Tells, &[]).await;
    let machine = scene.machine();
    let config = machine.path("spaces/alpha.json");
    fs::copy(config, machine.path("spaces/alpha-old.json")).unwrap();
    let out = scene.run(&["--spaces", "--json"]).await.exits(1);
    let (_, spaces) = document(&out);
    let expected = [
        ("alpha", Outcome::Revoked),
        ("alpha-old", Outcome::Unchecked),
    ];
    let expected = expected.map(|(name, outcome)| (name.to_owned(), outcome));
    assert_eq!(spaces, expected);
    assert!(out.stderr.contains("is that of Space 'alpha'"), "{out:#?}");
    let hex = scene.node[0].endpoint.to_hex();
    let revoke = ["revoke", "alpha-old", "--member", &hex, "--yes"];
    machine.run(&revoke).await.exits(2);
    let record = scene.spaces[0].record().await.unwrap();
    assert_eq!(record.generation(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupt_ends_the_wait_for_a_key_store() {
    let scene = Scene::new(Core::Tells, &[]).await;
    let path = lock(&scene, "alpha");
    let mut command = scene.machine().kleya(&REVOKE);
    command.env("PATH", path);
    let run = OnTerminal::start(command.into_std(), "");
    run.wait_for("looking for node 'box-1' in 1 Space ").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let interrupted_at = Instant::now();
    // The key store ignores it, as one with a window of its own would.
    run.interrupt();
    let (code, stdout, screen) = run.end().await;
    assert!(interrupted_at.elapsed() < Duration::from_secs(5));
    assert_eq!((code, stdout.as_str()), (0, BOTH_LINES), "{screen}");
    assert!(screen.contains("is not known: interrupted"), "{screen}");
}

#[tokio::test(flavor = "multi_thread")]
async fn spaces_that_cannot_be_listed_are_not_passed_over() {
    let scene = Scene::new(Core::Tells, &[]).await;
    let spaces = scene.machine().path("spaces");
    fs::rename(&spaces, scene.machine().path("moved")).unwrap();
    fs::write(&spaces, b"").unwrap();
    let out = scene.run(&["--spaces", "--json"]).await.exits(1);
    assert_eq!(document(&out).0.spaces, None);
    assert!(out.stderr.contains("cannot be listed"), "{out:#?}");
    assert!(scene.binding_is_revoked());
    let (state, first) = (scene.spaces[0].state().await, KeyId::FIRST);
    assert_eq!(state.key_id(), first);
}
