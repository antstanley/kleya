//! An interrupt while `kleya` waits for a daemon that runs and does not answer, or for the user of
//! a key store.

use crate::{
    bench::{Bench, Machine},
    hosts::placing_daemon,
    on_terminal::OnTerminal,
    revoke, Signal,
};
use kleya_core::CapabilityName;
use kleya_ipc::{capability_socket_path, PrivateUnixListener};
use rustix::process::{test_kill_process, Pid};
use std::{
    fs,
    os::unix::fs::PermissionsExt as _,
    time::{Duration, Instant},
};

/// Time for a command to end after an interrupt.
const END_LIMIT: Duration = Duration::from_secs(5);

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupt_ends_the_first_question_to_a_daemon_that_does_not_answer() {
    let bench = Bench::new().await;
    let machine = &bench.machine;
    let spaces = CapabilityName::new("spaces").unwrap();
    let path = capability_socket_path(&machine.path("run"), &spaces, "alpha").unwrap();
    // The first word that has to be said is what the daemon can still finish.
    for (args, says) in [
        (&["mount", "alpha"][..], "cancelled: space 'alpha'"),
        (&["status", "alpha"], "cancelled: space 'alpha'"),
        (&["ws", "list", "alpha"], "cancelled: space 'alpha'"),
        (&["ws", "attach", "alpha", "main"], "the workspace attach"),
        (&["ws", "release", "alpha", "main"], "the workspace release"),
        (&["scratch", "path", "alpha"], "cancelled: space 'alpha'"),
        (&["artifact", "list", "alpha"], "cancelled: space 'alpha'"),
        (
            &["exec", "alpha", "--ws", "main", "--", "true"],
            "cancelled: space 'alpha'",
        ),
        (&["verify-commit", "alpha", "@"], "cancelled: space 'alpha'"),
        (&["daemon", "status", "alpha"], "cancelled: space 'alpha'"),
        (&["daemon", "stop", "alpha"], "finish the unmount"),
        (&["unmount", "alpha"], "finish the unmount"),
        (
            &["unmount", "alpha", "--discard", "--yes"],
            "cancelled: space 'alpha'",
        ),
        (&["store", "move", "alpha"], "does not answer"),
    ] {
        let listener = PrivateUnixListener::bind(path.clone()).unwrap();
        let stopped = machine.stop(args, Signal::INT, listener.accept());
        let out = tokio::time::timeout(END_LIMIT, stopped).await;
        let out = out
            .unwrap_or_else(|_| panic!("{args:?} goes on"))
            .exits(130);
        assert_eq!(out.stdout, "", "{args:?}");
        assert!(out.stderr.contains(says), "{args:?}: {out:#?}");
    }
}

/// Let the root key be in 1Password, whose program notes its process in `op.pid` and then waits
/// for its user. Returns the search path with that program.
fn lock(machine: &Machine) -> String {
    let path = machine.path("spaces/alpha.json");
    let mut config: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    config["key_store"] = "op".into();
    config["key_selector"] = "op://vault/item/field".into();
    fs::write(&path, config.to_string()).unwrap();
    let (tools, pid) = (machine.path("tools"), machine.path("op.pid"));
    fs::create_dir(&tools).unwrap();
    let noted = pid.with_extension("new");
    let script = format!(
        "#!/bin/sh\necho $$ > '{0}'\nmv '{0}' '{1}'\nexec sleep 30\n",
        noted.display(),
        pid.display()
    );
    fs::write(tools.join("op"), script).unwrap();
    fs::set_permissions(tools.join("op"), fs::Permissions::from_mode(0o700)).unwrap();
    format!("{}:{}", tools.display(), std::env::var("PATH").unwrap())
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupt_ends_the_wait_for_a_key_store() {
    let bench = Bench::new().await;
    let machine = &bench.machine;
    let path = lock(machine);
    let member = bench.member().await.endpoint.to_hex();
    let daemon = placing_daemon(machine);
    let rotate = ["rotate-keys", "alpha", "--yes"];
    for args in [
        &["mount", "alpha"][..],
        &revoke(&member),
        &rotate,
        &["members", "alpha"],
        &["gc", "alpha"],
    ] {
        let mut command = machine.command(args);
        command.env("PATH", &path);
        let run = OnTerminal::start(command.into_std(), "");
        let noted = machine.path("op.pid");
        let started = Instant::now();
        while !noted.exists() {
            assert!(started.elapsed() < END_LIMIT, "{}", run.screen());
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let interrupted_at = Instant::now();
        // Only `kleya` itself: `op` can ignore it, as one with a window of its own would.
        run.interrupt();
        // This also compares the settings of the terminal.
        let (code, stdout, screen) = run.end().await;
        assert_eq!((code, stdout.as_str()), (130, ""), "{args:?}: {screen}");
        assert!(interrupted_at.elapsed() < END_LIMIT, "{args:?}");
        let op = fs::read_to_string(&noted).unwrap().trim().parse().unwrap();
        let op = Pid::from_raw(op).unwrap();
        assert!(test_kill_process(op).is_err(), "{args:?}: op still runs");
        fs::remove_file(noted).unwrap();
    }
    assert!(bench.record().await.is_none(), "nothing was changed");
    daemon.abort();
}
