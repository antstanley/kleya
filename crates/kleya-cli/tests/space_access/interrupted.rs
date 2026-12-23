//! The worker or `kleya` ends at any point, and the command is repeated.

use super::{revoke, Bench, Fate, Machine, Out, Signal, When, DAY, ROTATE};
use crate::bench::Member;
use kleya_core::CapabilityName;
use kleya_ipc::{capability_socket_path, read_frame, PrivateUnixListener};
use space_core::model::{KeyId, SpaceIpcRequest};
use std::{sync::Arc, time::Duration};
use tokio::sync::Notify;

/// A Space with a member that stays, and one with two workspaces that is to be revoked.
struct Scene {
    bench: Bench,
    alice: Member,
    bob: Member,
    hex: String,
}

impl Scene {
    async fn new() -> Self {
        let bench = Bench::new().await;
        let (alice, bob) = (bench.member().await, bench.member().await);
        bench.lease(&bob, "agent-1", 1).await;
        bench.lease(&bob, "agent-2", 1).await;
        bench.lease(&alice, "agent-3", 1).await;
        let hex = bob.endpoint.to_hex();
        Self {
            bench,
            alice,
            bob,
            hex,
        }
    }

    async fn revoke_on(&self, machine: &Machine) -> Out {
        machine.run(&revoke(&self.hex)).await
    }

    async fn is_free(&self, workspace: &str) -> bool {
        let lease = self.bench.stored_lease(workspace).await;
        lease.is_some_and(|lease| lease.holder.is_none())
    }

    async fn is_done(&self) -> bool {
        self.bench.is_ended(&self.bob).await
            && self.bench.is_served(&self.alice).await
            && self.is_free("agent-1").await
            && self.is_free("agent-2").await
    }

    /// Nothing but a finished change may exit with 0, and stdout tells whether it is in force.
    async fn judge(&self, out: &Out, at: &str) {
        let in_force = self.bench.is_ended(&self.bob).await;
        assert_eq!(
            out.stdout.starts_with("revoked "),
            in_force,
            "{at}: {out:#?}"
        );
        match out.code {
            Some(0) => assert!(self.is_done().await, "{at}: {out:#?}"),
            Some(1) => assert!(in_force, "{at}: {out:#?}"),
            Some(74) => assert!(!in_force, "{at}: {out:#?}"),
            _ => panic!("{at}: {out:#?}"),
        }
    }

    /// The same command, or the same on a new machine, finishes everything.
    async fn repeat(&self, on_other: bool, at: &str) {
        self.bench.clear();
        let other = self.bench.other_machine();
        let machine = if on_other {
            &other
        } else {
            &self.bench.machine
        };
        let out = self.revoke_on(machine).await;
        assert_eq!(out.code, Some(0), "{at}, repeated: {out:#?}");
        assert!(self.is_done().await, "{at}, repeated: {out:#?}");
        let stored = self.bench.record().await.unwrap().encode().unwrap();
        assert_eq!(machine.copy(), Some(stored), "{at}");
    }
}

/// End the worker of `kind` at each of its store requests in turn. Returns how many it makes.
async fn end_everywhere(kind: &'static str, when: When) -> usize {
    for number in 0..200 {
        let scene = Scene::new().await;
        let at = format!("{kind} {when:?} request {number}");
        scene.bench.once(kind, Fate::EndAt(number, when));
        let out = scene.revoke_on(&scene.bench.machine).await;
        if !scene.bench.was_ended() {
            assert_eq!(out.code, Some(0), "{out:#?}");
            return number;
        }
        assert_ne!(out.code, Some(0), "{at}: {out:#?}");
        scene.judge(&out, &at).await;
        scene.repeat(number % 2 == 1, &at).await;
    }
    panic!("the worker makes more requests than expected");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_worker_that_ends_before_any_request_leaves_nothing_that_a_repetition_cannot_finish() {
    assert!(end_everywhere("access-replace", When::Before).await > 10);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_worker_that_ends_after_any_request_leaves_nothing_that_a_repetition_cannot_finish() {
    assert!(end_everywhere("access-replace", When::After).await > 10);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_worker_that_ends_while_it_reads_changes_nothing() {
    assert!(end_everywhere("access-read", When::Before).await > 5);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_answer_is_looked_up_in_the_store() {
    let scene = Scene::new().await;
    scene.bench.once("access-replace", Fate::LoseAnswer);
    let out = scene.revoke_on(&scene.bench.machine).await.exits(1);
    assert!(out.stderr.contains("the worker ended early"), "{out:?}");
    assert!(scene.is_done().await);
    scene.repeat(true, "lost answer").await;
}

/// The store has the new record, but the worker is told that something else came first.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_that_the_store_does_not_confirm_is_not_called_void() {
    for revokes in [true, false] {
        for can_look in [true, false] {
            let scene = Scene::new().await;
            let (bench, revoke) = (&scene.bench, revoke(&scene.hex));
            let args = if revokes { &revoke[..] } else { &ROTATE };
            bench.leave_unconfirmed(can_look);
            let out = bench.machine.run(args).await;
            let record = bench.record().await.unwrap().record().clone();
            assert_eq!(record.replaces, [KeyId::FIRST], "{out:#?}");
            assert_eq!(bench.is_ended(&scene.bob).await, revokes);
            assert!(!out.stderr.contains("nothing was changed"), "{out:#?}");
            if can_look {
                let out = out.exits(1);
                let done = if revokes {
                    "revoked "
                } else {
                    "changed the keys "
                };
                assert!(out.stdout.starts_with(done), "{out:#?}");
            } else {
                let out = out.exits(74);
                assert_eq!(out.stdout, "");
                let unknown = "it is not known whether the change is in force";
                assert!(out.stderr.contains(unknown), "{out:#?}");
            }
            scene.repeat(can_look, "unconfirmed").await;
        }
    }
}

/// Stop `kleya` when the worker of `kind` starts, and let the worker go on a little later.
async fn stop_at(scene: &Scene, kind: &'static str, signal: Signal) -> Out {
    let reached = Arc::new(Notify::new());
    let begun = Arc::clone(&reached);
    scene.bench.before_each(move |turn| {
        let begun = Arc::clone(&begun);
        async move {
            if turn.kind == kind {
                begun.notify_one();
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
            Fate::Answer
        }
    });
    let args = revoke(&scene.hex);
    let machine = &scene.bench.machine;
    machine.stop(&args, signal, reached.notified()).await
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupt_before_the_write_changes_nothing() {
    let scene = Scene::new().await;
    let out = stop_at(&scene, "access-read", Signal::INT).await.exits(130);
    assert!(out.stderr.contains("interrupted; nothing was changed"));
    assert!(scene.bench.record().await.is_none() && scene.bench.machine.copy().is_none());
    scene.repeat(false, "interrupted read").await;
}

/// Ctrl-C ends the worker too, which `kleya` can notice before its own signal.
#[tokio::test(flavor = "multi_thread")]
async fn a_worker_that_the_interrupt_ends_first_is_not_a_failure() {
    let scene = Scene::new().await;
    let reached = Arc::new(Notify::new());
    let begun = Arc::clone(&reached);
    scene.bench.before_each(move |_| {
        begun.notify_one();
        std::future::pending()
    });
    let args = revoke(&scene.hex);
    let machine = &scene.bench.machine;
    let out = machine.interrupt_worker_first(&args, reached.notified());
    let out = out.await.exits(130);
    assert!(out.stderr.contains("interrupted; nothing was changed"));
    assert!(scene.bench.record().await.is_none() && machine.copy().is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupt_during_the_write_does_not_end_the_worker() {
    let scene = Scene::new().await;
    let out = stop_at(&scene, "access-replace", Signal::INT)
        .await
        .exits(1);
    assert!(out.stdout.starts_with("revoked "));
    assert!(out.stderr.contains("the hosts were not told"), "{out:?}");
    assert!(scene.is_done().await);
    let stored = scene.bench.record().await.unwrap().encode().unwrap();
    assert_eq!(scene.bench.machine.copy(), Some(stored));
    scene.repeat(true, "interrupted write").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_killed_kleya_leaves_nothing_that_a_repetition_cannot_finish() {
    for kind in ["access-read", "access-replace"] {
        for on_other in [false, true] {
            let scene = Scene::new().await;
            let out = stop_at(&scene, kind, Signal::KILL).await;
            assert_eq!(out.code, None);
            // The worker outlives `kleya` during the write.
            tokio::time::sleep(Duration::from_secs(1)).await;
            let was_written = scene.bench.record().await.is_some();
            assert_eq!(was_written, kind == "access-replace");
            assert!(scene.bench.machine.copy().is_none());
            scene.repeat(on_other, kind).await;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupt_while_hosts_are_told_is_reported() {
    for (signal, code) in [(Signal::INT, Some(1)), (Signal::KILL, None)] {
        let scene = Scene::new().await;
        let machine = &scene.bench.machine;
        let spaces = CapabilityName::new("spaces").unwrap();
        let path = capability_socket_path(&machine.path("run"), &spaces, "alpha").unwrap();
        // A daemon that reads the request and does not answer.
        let listener = PrivateUnixListener::bind(path).unwrap();
        let asked = async {
            let mut stream = listener.accept().await;
            let request: SpaceIpcRequest = read_frame(&mut stream).await.unwrap();
            assert!(matches!(request, SpaceIpcRequest::RefreshAccess { .. }));
            stream
        };
        let args = revoke(&scene.hex);
        let out = machine.stop(&args, signal, asked).await;
        assert_eq!(out.code, code, "{out:#?}");
        assert!(scene.is_done().await && machine.copy().is_some());
        drop(listener);
    }
}

/// Split the `recover` command that a message gives.
fn printed_repair(out: &Out) -> Vec<String> {
    let (_, command) = out.stderr.split_once("run: kleya space ").unwrap();
    let command = command.lines().next().unwrap();
    command.split(' ').map(str::to_owned).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lease_after_the_revocation_is_reported_until_it_is_repaired_as_printed() {
    for on_other in [false, true] {
        let scene = Scene::new().await;
        let bench = &scene.bench;
        bench.once("access-replace", Fate::LoseAnswer);
        let first = scene.revoke_on(&bench.machine).await;
        assert_eq!(first.code, Some(1));
        bench.clear();
        // The member still has the keys of the first generation and its access to the bucket.
        bench.clock.advance(2);
        let lease = bench.lease_under(&scene.bob, "agent-1", 7, KeyId::FIRST);
        lease.await;
        let other = bench.other_machine();
        let machine = if on_other { &other } else { &bench.machine };
        let mut out = None;
        for args in [&revoke(&scene.hex)[..], &ROTATE] {
            let again = machine.run(args).await.exits(1);
            assert!(again.stderr.contains("workspace 'agent-1' fails: revoked"));
            out = Some(again);
        }
        let repair = printed_repair(&out.unwrap());
        assert_eq!(repair, ["recover", "alpha", "--ws", "agent-1"]);
        let repair: Vec<&str> = repair.iter().map(String::as_str).collect();
        machine.run_with(&repair, "y\n").await.exits(0);
        assert!(scene.is_free("agent-1").await);
        scene.revoke_on(machine).await.exits(0);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_workspace_of_a_former_member_is_reported_with_its_object() {
    let scene = Scene::new().await;
    let bench = &scene.bench;
    scene.revoke_on(&bench.machine).await.exits(0);
    bench.clock.advance(2);
    let lease = bench.lease_under(&scene.bob, "agent-9", 1, KeyId::FIRST);
    lease.await;
    let key = bench.lease_key("agent-9");
    let out = scene.revoke_on(&bench.machine).await.exits(1);
    assert!(
        out.stderr.contains("no last good lease is known"),
        "{out:?}"
    );
    assert!(out.stderr.contains(&format!("delete the object '{key}'")));
    bench.delete(&key).await;
    scene.revoke_on(&bench.machine).await.exits(0);
    assert!(DAY > 2 && scene.is_done().await);
}
