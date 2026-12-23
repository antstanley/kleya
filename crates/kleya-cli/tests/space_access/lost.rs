//! `recover --lost-record`: the bucket and every machine have lost the access record.

use super::{revoke, Bench, Fate, HostBindingState, Machine, Out, Signal, When, ROTATE};
use crate::bench::Member;
use kleya_core::CapabilityName;
use kleya_ipc::{capability_socket_path, read_frame, write_frame, PrivateUnixListener};
use space_core::{
    crypto::s3_keys,
    limits::ACCESS_UNLISTED_MAX,
    model::{KeyId, LeaseMark, SpaceIpcRequest, SpaceIpcResponse},
    ports::{Clock as _, ObjectStore as _},
};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

const RECOVER: [&str; 3] = ["recover", "alpha", "--lost-record"];
const LOOK: [&str; 4] = ["recover", "alpha", "--lost-record", "--dry-run"];

/// A Space with three generations and a workspace of each. The access of one member ended with
/// the second one. `machine` has the root key and no copy of the access record.
struct Scene {
    bench: Bench,
    machine: Machine,
    alice: Member,
    bob: Member,
    revoked_at: u64,
    lost: [KeyId; 2],
}

impl Scene {
    async fn new() -> Self {
        let bench = Bench::new().await;
        let (alice, bob) = (bench.member().await, bench.member().await);
        bench.lease(&alice, "agent-1", 1).await;
        let hex = bob.endpoint.to_hex();
        bench.machine.run(&revoke(&hex)).await.exits(0);
        let revoked_at = bench.clock.now_unix();
        let second = bench.state().await.key_id();
        bench.announce(&alice, second).await;
        bench.lease(&alice, "agent-2", 1).await;
        bench.clock.advance(5);
        bench.machine.run(&ROTATE).await.exits(0);
        let third = bench.state().await.key_id();
        bench.lease(&alice, "agent-3", 1).await;
        bench.clock.advance(5);
        Self {
            machine: bench.other_machine(),
            bench,
            alice,
            bob,
            revoked_at,
            lost: [second, third],
        }
    }

    /// The same after the loss.
    async fn lost() -> Self {
        let scene = Self::new().await;
        scene.bench.lose_record().await;
        scene
    }

    /// `args`, with the decision that everything alice has stored counts. Two records are lost, so
    /// nothing shows that she had access until the end.
    fn keeping_alice(&self, args: &[&str]) -> Vec<String> {
        let mut args: Vec<String> = args.iter().map(ToString::to_string).collect();
        args.extend(["--keep".to_owned(), self.alice.endpoint.to_hex()]);
        args
    }

    async fn agree(&self) -> Out {
        let args = self.keeping_alice(&RECOVER);
        self.machine.run_with(&strs(&args), "y\n").await
    }

    /// Every generation is known again, every grant has ended, and nobody holds a workspace.
    async fn is_recovered(&self) -> bool {
        let Some(record) = self.bench.record().await else {
            return false;
        };
        let mut is_done = self.lost.iter().all(|key_id| record.includes(key_id));
        for member in [&self.alice, &self.bob] {
            is_done &= self.bench.is_ended(member).await && !self.bench.is_served(member).await;
        }
        for workspace in ["agent-1", "agent-2", "agent-3"] {
            let lease = self.bench.stored_lease(workspace).await;
            is_done &= lease.is_some_and(|lease| lease.holder.is_none());
        }
        is_done
    }

    /// Store an object that names `key_id`, which was never a generation of the Space.
    async fn plant(&self, key_id: KeyId, number: usize) {
        let sealed = self.bench.disk.get(&self.bench.lease_key("agent-1")).await;
        let sealed = String::from_utf8(sealed.unwrap().unwrap().bytes).unwrap();
        let named = sealed.replace(&KeyId::FIRST.to_hex(), &key_id.to_hex());
        assert_ne!(named, sealed);
        let key = format!("quarantine/{number:064x}.sealed");
        self.bench.put(&key, named.into_bytes()).await;
    }
}

fn strs(args: &[String]) -> Vec<&str> {
    args.iter().map(String::as_str).collect()
}

fn made_up(number: usize) -> KeyId {
    KeyId::from_bytes((number as u128 + 1).to_be_bytes())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_space_whose_access_record_is_lost_everywhere_can_be_recovered() {
    let mut scene = Scene::lost().await;
    let paired = HostBindingState::Paired;
    scene.machine.bind("box-1", &scene.alice, paired);
    let out = scene.agree().await.exits(0);
    for key_id in scene.lost {
        assert!(out
            .stdout
            .contains(&format!("lost generation={key_id} objects=")));
    }
    let alice = scene.alice.endpoint;
    for workspace in ["agent-1", "agent-2", "agent-3"] {
        let line = format!("lease workspace={workspace} writer={alice} node=box-1 stored=");
        assert!(out.stdout.contains(&line), "{out:#?}");
        assert!(out
            .stdout
            .contains(&format!("released workspace '{workspace}'\n")));
    }
    assert!(out
        .stdout
        .contains("recover lost=2 unopened=0 unreadable=0 writings=3 hosts="));
    let done = "recovered 2 lost key generations of Space 'alpha' (key generation 4)\n";
    assert!(out.stdout.contains(done), "{out:#?}");
    assert!(!out.stdout.contains("new keys for"), "{out:#?}");
    // It says who has to be attached again, and that everybody has lost access.
    assert!(
        out.stderr.contains("Every host has lost access"),
        "{out:#?}"
    );
    assert!(out.stderr.contains(&format!("host endpoint={alice}")) || out.stdout.contains("box-1"));
    assert!(scene.is_recovered().await);
    let stored = scene.bench.record().await.unwrap().encode().unwrap();
    assert_eq!(scene.machine.copy(), Some(stored));

    // Only who is attached again has access, and the next change keeps it that way.
    scene.bench.clock.advance(1);
    scene.bench.attach(&mut scene.alice).await;
    assert!(!scene.bench.is_ended(&scene.alice).await);
    scene.machine.run(&ROTATE).await.exits(0);
    assert!(scene.bench.is_served(&scene.alice).await);
    assert!(scene.bench.is_ended(&scene.bob).await && !scene.bench.is_served(&scene.bob).await);

    let before = scene.bench.objects().await;
    let again = scene.machine.run(&RECOVER).await.exits(0);
    assert!(again
        .stdout
        .contains("no lost key generation of Space 'alpha' was found"));
    assert_eq!(scene.bench.objects().await, before);
    scene.machine.run(&["recover", "alpha"]).await.exits(0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_look_and_a_no_change_nothing() {
    let scene = Scene::new().await;
    // Nothing is lost while one machine or the bucket has the record.
    scene.machine.run(&LOOK).await.exits(0);
    scene.bench.lose_record().await;
    let before = scene.bench.objects().await;
    let other = scene.bench.other_machine();
    let out = other.run(&LOOK).await.exits(1);
    assert!(out.stdout.contains("recover lost=2 ") && out.stderr.contains("Nothing was changed"));
    assert!(!out.stderr.contains("[y/N]"), "{out:#?}");
    let args = scene.keeping_alice(&RECOVER);
    let args = strs(&args);
    let out = other.run(&args).await.exits(10);
    assert!(out.stdout.contains("recover lost=2 "));
    let out = other.run_with(&args, "n\n").await.exits(10);
    assert!(out.stderr.contains("Every host loses access"), "{out:#?}");
    assert!(out
        .stderr
        .contains("no other machine with the root key has the records"));
    assert!(out.stderr.contains("What hosts have stored so far counts"));
    other.run_with(&args, "\n").await.exits(10);
    let out = other.interrupt_question(&args).await.exits(130);
    assert!(out.stderr.contains("interrupted; nothing was changed"));
    assert_eq!(scene.bench.objects().await, before);
    assert!(other.copy().is_none());

    // The machine that still has the last record puts it back, and nothing is lost any more.
    let out = scene.bench.machine.run(&LOOK).await.exits(0);
    assert!(out.stdout.contains("no lost key generation"));
    assert_eq!(scene.bench.record().await.unwrap().key_id(), scene.lost[1]);
}

#[tokio::test(flavor = "multi_thread")]
async fn arguments_that_do_not_go_together_are_refused() {
    let bench = Bench::new().await;
    let hex = "ab".repeat(32);
    let now = bench.clock.now_unix();
    let member = |time: &str| format!("{hex}@{time}");
    let bad = [
        "--ws agent-1".to_owned(),
        "--copied".to_owned(),
        format!("--revoked {hex}"),
        format!("--revoked abcd@{now}"),
        format!("--revoked {}", member("yesterday")),
        format!("--revoked {}", member("-5")),
        format!("--revoked {0} --revoked {0}", member("5")),
        format!("--revoked {} --keep {hex}", member("5")),
        "--keep abcd".to_owned(),
        // The store cannot have a later time than its own.
        format!("--revoked {}", member("2999-01-01T00:00:00Z")),
    ];
    for args in bad {
        let args: Vec<&str> = LOOK.into_iter().chain(args.split(' ')).collect();
        let out = bench.machine.run(&args).await.exits(2);
        assert_eq!(out.stdout, "", "{args:?}");
    }
    bench
        .machine
        .run(&["recover", "alpha", "--dry-run"])
        .await
        .exits(2);
    let named = member("5");
    for option in [["--revoked", &named], ["--keep", &hex]] {
        let args = [&["recover", "alpha"], &option[..]].concat();
        bench.machine.run(&args).await.exits(2);
    }
    for time in ["5", "2026-01-02T03:04:05Z"] {
        let named = member(time);
        let args = [&LOOK[..], &["--revoked", &named]].concat();
        bench.machine.run(&args).await.exits(0);
    }
}

/// What a member stored after its access had ended is shown, and does not count once the owner
/// has named it with the arguments that the command gives.
#[tokio::test(flavor = "multi_thread")]
async fn a_former_members_late_lease_is_shown_and_can_be_repaired() {
    let scene = Scene::lost().await;
    let bench = &scene.bench;
    let good = LeaseMark::of(&bench.stored_lease("agent-1").await.unwrap()).to_string();
    // Longer than any write can have been on its way.
    bench.clock.advance(1_000);
    bench
        .lease_under(&scene.bob, "agent-1", 7, KeyId::FIRST)
        .await;
    bench.clock.advance(1);
    let bob = scene.bob.endpoint;
    let out = scene.machine.run(&LOOK).await.exits(1);
    let line = format!("lease workspace=agent-1 writer={bob} node=- stored=");
    let line = out.stdout.lines().find(|l| l.starts_with(&line)).unwrap();
    assert!(line.contains(" epoch=7 snapshot=") && line.contains(" result=passes "));
    assert!(out.stdout.contains("undecided=2\n"), "{out:#?}");
    let (_, advice) = out.stderr.split_once(&format!("--revoked {bob}@")).unwrap();
    let advice = format!("{bob}@{}", advice.split_whitespace().next().unwrap());

    // Neither bob nor alice counts, or stops counting, without a word of the owner.
    let before = bench.objects().await;
    for args in [
        RECOVER.map(str::to_owned).to_vec(),
        scene.keeping_alice(&RECOVER),
    ] {
        let out = scene.machine.run_with(&strs(&args), "y\n").await.exits(2);
        assert!(out
            .stdout
            .contains(&format!("undecided writer={bob} node=- records=1 last=")));
        assert!(out
            .stderr
            .contains("whether it had access, with --keep or --revoked"));
        assert!(!out.stderr.contains("[y/N]"), "{out:#?}");
    }
    assert_eq!(bench.objects().await, before);

    let args = [&RECOVER[..], &["--revoked", &advice]].concat();
    let args = scene.keeping_alice(&args);
    let out = scene.machine.run_with(&strs(&args), "y\n").await.exits(1);
    assert!(out.stdout.contains("result=revoked"), "{out:#?}");
    assert!(out.stdout.contains("undecided=0\n"), "{out:#?}");
    let left = "the lease of workspace 'agent-1' fails: revoked, and no last good lease is known";
    assert!(out.stderr.contains(left), "{out:#?}");
    assert!(
        !out.stderr.contains(&format!("had access: {bob}")),
        "{out:#?}"
    );
    assert!(bench.is_ended(&scene.bob).await && bench.is_ended(&scene.alice).await);
    bench.clock.advance(1);
    let repair = ["recover", "alpha", "--ws", "agent-1", "--mark", &good];
    scene.machine.run_with(&repair, "y\n").await.exits(0);
    scene.machine.run(&["recover", "alpha"]).await.exits(0);
    scene.machine.run(&ROTATE).await.exits(0);
    assert!(scene.is_recovered().await && scene.revoked_at < bench.clock.now_unix());
}

#[tokio::test(flavor = "multi_thread")]
async fn planted_generations_are_named_and_never_recovered() {
    let scene = Scene::lost().await;
    for number in 0..3 {
        scene.plant(made_up(number), number).await;
    }
    let out = scene.agree().await.exits(0);
    assert!(
        out.stdout.contains("recover lost=2 unopened=3 "),
        "{out:#?}"
    );
    assert!(scene.is_recovered().await);
    let record = scene.bench.record().await.unwrap();
    assert_eq!(record.generation(), 4);
    assert!((0..3).all(|number| !record.includes(&made_up(number))));
    // They stay, and alone they are no reason to change anything.
    let out = scene.machine.run(&RECOVER).await.exits(1);
    assert!(out
        .stdout
        .contains(&format!("unopened generation={}", made_up(0))));
    assert!(out.stdout.contains("no lost key generation"));
    assert_eq!(scene.bench.record().await.unwrap(), record);
}

#[tokio::test(flavor = "multi_thread")]
async fn more_generations_than_one_run_tests_stop_it() {
    let scene = Scene::lost().await;
    for number in 0..=ACCESS_UNLISTED_MAX - 2 {
        scene.plant(made_up(number), number).await;
    }
    for number in 0..3 {
        scene.plant(made_up(0), 10_000 + number).await;
    }
    let out = scene.agree().await.exits(2);
    let said = format!(
        "{} key generations that are not known",
        ACCESS_UNLISTED_MAX + 1
    );
    assert!(out.stderr.contains(&said) && out.stderr.contains("nothing was changed"));
    assert!(scene.bench.record().await.is_none());
    // Deleting what the output names makes room, however many objects an ID has.
    let named = out
        .stdout
        .lines()
        .filter(|line| line.starts_with("unopened "));
    let named: Vec<&str> = named
        .map(|line| line.split_once(" key=").unwrap().1)
        .collect();
    // Without the two real ones and the newest one, and with three more of the first.
    assert_eq!(named.len(), ACCESS_UNLISTED_MAX - 2 + 3);
    for key in named {
        assert!(key.starts_with("quarantine/"), "{key}");
        scene.bench.delete(key).await;
    }
    scene.agree().await.exits(0);
    assert!(scene.is_recovered().await);
}

/// A daemon on this host still has the record. It is asked first and puts it back.
#[tokio::test(flavor = "multi_thread")]
async fn a_host_that_has_the_record_is_asked_before_the_search() {
    let scene = Scene::new().await;
    let bytes = scene.bench.record().await.unwrap().encode().unwrap();
    scene.bench.lose_record().await;
    let spaces = CapabilityName::new("spaces").unwrap();
    let path = capability_socket_path(&scene.machine.path("run"), &spaces, "alpha").unwrap();
    let listener = PrivateUnixListener::bind(path).unwrap();
    let answer = async {
        let mut stream = listener.accept().await;
        let request: SpaceIpcRequest = read_frame(&mut stream).await.unwrap();
        assert!(matches!(request, SpaceIpcRequest::RefreshAccess { .. }));
        scene.bench.put(s3_keys::access(), bytes).await;
        write_frame(&mut stream, &SpaceIpcResponse::Ok)
            .await
            .unwrap();
    };
    let (out, ()) = tokio::join!(scene.machine.run(&LOOK), answer);
    let out = out.exits(0);
    assert!(out.stdout.contains("no lost key generation"), "{out:#?}");
    assert_eq!(scene.bench.state().await.key_id(), scene.lost[1]);
}

/// Another member stores a lease while the question is open.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_after_the_question_is_shown_and_asked_about() {
    for (answers, code) in [("y\ny\n", 0), ("y\nn\n", 10)] {
        let scene = Arc::new(Scene::lost().await);
        let (count, seen) = (AtomicUsize::new(0), Arc::downgrade(&scene));
        scene.bench.before_each(move |turn| {
            let is_search = turn.kind == "access-search";
            // The first search needs two replies before the question.
            let is_due = is_search && count.fetch_add(1, Ordering::SeqCst) == 2;
            let scene = seen.upgrade().filter(|_| is_due);
            async move {
                if let Some(scene) = scene {
                    let under = scene.lost[1];
                    let (bench, alice) = (&scene.bench, &scene.alice);
                    bench.lease_under(alice, "agent-4", 1, under).await;
                    bench.clock.advance(1);
                }
                Fate::Answer
            }
        });
        let args = scene.keeping_alice(&RECOVER);
        let out = scene.machine.run_with(&strs(&args), answers).await;
        let out = out.exits(code);
        assert!(
            out.stderr
                .contains("The Space has changed since you were asked"),
            "{out:#?}"
        );
        assert!(out.stdout.contains("lease workspace=agent-4 "), "{out:#?}");
        assert_eq!(scene.bench.record().await.is_some(), code == 0);
    }
}

/// End the worker of `kind` at each of its store requests in turn. Returns how many it makes.
async fn end_everywhere(kind: &'static str, when: When) -> usize {
    for number in 0..400 {
        let mut scene = Scene::lost().await;
        let at = format!("{kind} {when:?} request {number}");
        scene.bench.once(kind, Fate::EndAt(number, when));
        let out = scene.agree().await;
        let was_ended = scene.bench.was_ended();
        scene.bench.clear();
        let in_force = scene.bench.record().await.is_some();
        assert_eq!(
            out.stdout.contains("\nrecovered 2 lost"),
            in_force,
            "{at}: {out:#?}"
        );
        if !was_ended {
            assert_eq!(out.code, Some(0), "{out:#?}");
            return number;
        }
        let expected = if in_force { 1 } else { 74 };
        assert_eq!(out.code, Some(expected), "{at}: {out:#?}");
        if number % 2 == 1 {
            scene.machine = scene.bench.other_machine();
        }
        // The same command goes on if nothing was stored. If something was, it says which one.
        let again = scene.agree().await;
        if again.code == Some(1) {
            assert!(
                again.stderr.contains("run `kleya space rotate-keys`"),
                "{at}: {again:#?}"
            );
            scene.machine.run(&ROTATE).await.exits(0);
        } else {
            assert_eq!(again.code, Some(0), "{at}: {again:#?}");
        }
        assert!(scene.is_recovered().await, "{at}: {again:#?}");
        scene.machine.run(&RECOVER).await.exits(0);
    }
    panic!("the worker makes more requests than expected");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_worker_that_ends_before_any_request_of_the_write_can_be_repeated() {
    assert!(end_everywhere("access-replace", When::Before).await > 10);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_worker_that_ends_after_any_request_of_the_write_can_be_repeated() {
    assert!(end_everywhere("access-replace", When::After).await > 10);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_worker_that_ends_while_it_searches_changes_nothing() {
    assert!(end_everywhere("access-search", When::Before).await > 10);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_command_that_is_stopped_can_be_repeated() {
    for kind in ["access-search", "access-replace"] {
        for signal in [Signal::INT, Signal::KILL] {
            let scene = Scene::lost().await;
            let reached = Arc::new(tokio::sync::Notify::new());
            let begun = Arc::clone(&reached);
            scene.bench.before_each(move |turn| {
                let begun = Arc::clone(&begun);
                async move {
                    if turn.kind == kind {
                        begun.notify_one();
                        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                    }
                    Fate::Answer
                }
            });
            let args = scene.keeping_alice(&RECOVER);
            let args = strs(&args);
            let machine = &scene.machine;
            let out = machine.stop_with(&args, "y\n", signal, reached.notified());
            let out = out.await;
            let code = match (signal, kind) {
                (Signal::KILL, _) => None,
                (_, "access-search") => Some(130),
                _ => Some(1),
            };
            assert_eq!(out.code, code, "{kind}: {out:#?}");
            // The worker outlives `kleya` during the write.
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            scene.bench.clear();
            let was_written = scene.bench.record().await.is_some();
            assert_eq!(was_written, kind == "access-replace");
            scene.agree().await.exits(0);
            assert!(scene.is_recovered().await);
        }
    }
}

/// Interrupt the command while the worker stores the record, which then has this fate.
async fn interrupt_the_write(scene: &Scene, fate: Fate) -> Out {
    let reached = Arc::new(tokio::sync::Notify::new());
    let begun = Arc::clone(&reached);
    scene.bench.before_each(move |turn| {
        let begun = Arc::clone(&begun);
        async move {
            if turn.kind != "access-replace" {
                return Fate::Answer;
            }
            begun.notify_one();
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            fate
        }
    });
    let args = scene.keeping_alice(&RECOVER);
    let args = strs(&args);
    let machine = &scene.machine;
    let stopped = machine.stop_with(&args, "y\n", Signal::INT, reached.notified());
    let out = stopped.await;
    scene.bench.clear();
    out
}

/// Once the worker has been asked to store the record, an interrupt does not hide that the result
/// is open.
#[tokio::test(flavor = "multi_thread")]
async fn an_interrupt_does_not_hide_that_a_result_is_open() {
    let scene = Scene::lost().await;
    let ended = Fate::EndAt(0, When::Before);
    let out = interrupt_the_write(&scene, ended).await.exits(74);
    assert!(
        out.stderr.contains("the change is not in force"),
        "{out:#?}"
    );
    assert!(!out.stderr.contains("nothing was changed"), "{out:#?}");
    assert!(scene.bench.record().await.is_none());
    scene.agree().await.exits(0);
    assert!(scene.is_recovered().await);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupt_and_a_lost_answer_do_not_hide_that_the_record_is_in_force() {
    let scene = Scene::lost().await;
    let out = interrupt_the_write(&scene, Fate::LoseAnswer).await.exits(1);
    assert!(out.stdout.contains("\nrecovered 2 lost"), "{out:#?}");
    for left in ["the worker ended early", "the hosts were not told"] {
        assert!(out.stderr.contains(left), "{out:#?}");
    }
    assert!(!out.stderr.contains("nothing was changed"), "{out:#?}");
    assert!(scene.is_recovered().await);
    scene.agree().await.exits(0);
}

/// The store has the new record, but the worker is told that something else came first.
#[tokio::test(flavor = "multi_thread")]
async fn a_recovery_that_the_store_does_not_confirm_is_not_called_void() {
    for (can_look, code) in [(true, 1), (false, 74)] {
        let scene = Scene::lost().await;
        scene.bench.leave_unconfirmed(can_look);
        let out = scene.agree().await.exits(code);
        let record = scene.bench.record().await.unwrap();
        assert!(scene.lost.iter().all(|key_id| record.includes(key_id)));
        assert!(!out.stderr.contains("nothing was changed"), "{out:#?}");
        let unknown = "it is not known whether the change is in force";
        assert_eq!(out.stderr.contains(unknown), !can_look, "{out:#?}");
        scene.bench.clear();
        scene.machine.run(&ROTATE).await.exits(0);
        assert!(scene.is_recovered().await);
    }
}

/// A key that no record has stops a change, and the message says how to go on.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_that_needs_a_lost_record_names_the_command() {
    let scene = Scene::lost().await;
    // The presence of this member is of a lost generation.
    scene.bench.announce(&scene.alice, scene.lost[0]).await;
    let hex = scene.bob.endpoint.to_hex();
    let out = scene.machine.run(&revoke(&hex)).await.exits(2);
    assert!(out.stderr.contains("unknown-key at"), "{out:#?}");
    assert!(out.stderr.contains("repeat after two minutes"), "{out:#?}");
    assert!(out
        .stderr
        .contains("kleya space recover <SPACE> --lost-record"));
    assert!(scene.bench.record().await.is_none());
}

/// The keys of the only lost record show that a host had access until the end. What a command on
/// a machine with the root key has written is the owner's.
#[tokio::test(flavor = "multi_thread")]
async fn the_owner_decides_only_about_hosts_that_nothing_shows_to_have_had_access() {
    let bench = Bench::new().await;
    let (alice, bob) = (bench.member().await, bench.member().await);
    bench.lease(&alice, "agent-1", 1).await;
    bench.lease(&bob, "agent-2", 1).await;
    bench
        .machine
        .run(&revoke(&bob.endpoint.to_hex()))
        .await
        .exits(0);
    let lost = bench.state().await.key_id();
    bench.lose_record().await;
    bench.clock.advance(5);

    let machine = bench.other_machine();
    // The release of the second workspace is the only object of the lost generation.
    let out = machine.run(&LOOK).await.exits(1);
    assert!(
        out.stdout
            .contains("lease workspace=agent-2 writer=owner node=- "),
        "{out:#?}"
    );
    assert!(
        out.stdout
            .contains(&format!("undecided writer={} ", alice.endpoint)),
        "{out:#?}"
    );
    assert!(out.stdout.contains("undecided=1\n"), "{out:#?}");
    machine.run_with(&RECOVER, "y\n").await.exits(2);

    bench.announce(&alice, lost).await;
    bench.clock.advance(5);
    let out = machine.run_with(&RECOVER, "y\n").await.exits(0);
    assert!(out.stdout.contains("undecided=0\n"), "{out:#?}");
    assert!(bench.is_ended(&alice).await && bench.is_ended(&bob).await);
}

/// A host that the lost record had revoked and that was attached again has the newest keys, but
/// what it stored in between must not count in silence.
#[tokio::test(flavor = "multi_thread")]
async fn the_owner_decides_about_a_host_that_was_revoked_and_attached_again() {
    let bench = Bench::new().await;
    let mut bob = bench.member().await;
    bench.lease(&bob, "agent-1", 1).await;
    let hex = bob.endpoint.to_hex();
    bench.machine.run(&revoke(&hex)).await.exits(0);
    bench.clock.advance(5);
    bench.lease_under(&bob, "agent-1", 9, KeyId::FIRST).await;
    bench.clock.advance(5);
    bench.attach(&mut bob).await;
    bench.lose_record().await;
    bench.clock.advance(5);

    let machine = bench.other_machine();
    let out = machine.run_with(&RECOVER, "y\n").await.exits(2);
    assert!(
        out.stdout.contains(&format!("undecided writer={hex} ")),
        "{out:#?}"
    );
    let args = [&RECOVER[..], &["--keep", &hex]].concat();
    machine.run_with(&args, "y\n").await.exits(0);
    assert!(bench.is_ended(&bob).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_owner_is_not_asked_about_their_own_commands() {
    let bench = Bench::new().await;
    let (alice, bob) = (bench.member().await, bench.member().await);
    bench.lease(&bob, "agent-1", 1).await;
    bench
        .machine
        .run(&revoke(&bob.endpoint.to_hex()))
        .await
        .exits(0);
    bench.lease(&alice, "agent-2", 1).await;
    bench.clock.advance(5);
    // With a second lost record, the keys of the first one show nothing.
    bench.machine.run(&ROTATE).await.exits(0);
    bench.lease(&alice, "agent-3", 1).await;
    bench.lose_record().await;
    bench.clock.advance(5);

    let out = bench.other_machine().run(&LOOK).await.exits(1);
    assert!(
        out.stdout.contains("lease workspace=agent-1 writer=owner "),
        "{out:#?}"
    );
    assert!(out
        .stdout
        .contains(&format!("undecided writer={} ", alice.endpoint)));
    assert!(out.stdout.contains("undecided=1\n"), "{out:#?}");
}
