//! `--preset` of the commands that start a program on a Node: a value is in the environment of that
//! one program, and nowhere else.

use super::{
    super::on_terminal::OnTerminal,
    stored::{files_with, holds, wait_until, Log, Setting, INTERRUPT_MAX, MARKER},
    *,
};
use std::{os::unix::fs::PermissionsExt as _, time::Instant};

const SHOW: &str = "echo \"<$NPM_TOKEN>\"";
const SHELL: [&str; 4] = ["--", "/bin/sh", "-c", SHOW];
const EXEC: [&str; 5] = ["node", "exec", "studio", "--preset", "npm"];

fn exec() -> Vec<&'static str> {
    [&EXEC[..], &SHELL].concat()
}

/// Answer the question of `args`, and return stdout and all that the terminal showed.
pub(super) async fn agree(setting: &Setting, args: &[&str], what: &str) -> (i32, String, String) {
    let mut command = setting.on_terminal(args);
    command.wait_for(&question(what)).await;
    command.enter("y\n");
    command.end().await
}

pub(super) fn question(what: &str) -> String {
    format!("Send them to node 'studio' (studio) for {what}? [y/N] ")
}

/// Machine settings with an adapter that runs a program and prints its first line.
pub(super) fn with_adapter() -> String {
    let adapter = serde_json::json!({"name": "t", "launch": ["/usr/bin/env"], "result": "line"});
    serde_json::json!({"version": 1, "terminal": adapter, "env": {"NPM_TOKEN": "machine"}})
        .to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_command_gives_its_program_the_secret_and_only_that() {
    let log = Log::default();
    let writer = log.clone();
    // Fails if another test of this process was first, and then this one looks at files alone.
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || writer.clone())
        .try_init();
    let setting = Setting::new().await;
    let tmp = setting.bench.machine.path("documents");
    fs::create_dir(&tmp).unwrap();
    let write = |name: &str, text: &str| {
        fs::write(tmp.join(name), text).unwrap();
        tmp.join(name).to_str().unwrap().to_owned()
    };
    let machine = write("machine.json", &with_adapter());
    setting
        .kleya(&["node", "configure", "studio", &machine])
        .await
        .exits(0);
    write("job.sh", SHOW);
    let steps = [["/bin/sh", "-c", SHOW]; 2];
    let job = serde_json::json!({"version": 1, "script": "job.sh", "commands": steps});
    let job = write("job.json", &job.to_string());

    let preset = ["--preset", "npm"];
    let harness = [&["node", "harness", "studio"][..], &preset, &SHELL].concat();
    let terminal = [&["node", "terminal", "studio"][..], &preset, &SHELL].concat();
    let apply = ["node", "apply", "studio", &job, "--preset", "npm"];
    let got = format!("<{MARKER}>\n");
    for (args, what, shown) in [
        ([&["-vv"][..], &exec()].concat(), "one program", got.clone()),
        (harness, "one program", got.clone()),
        (terminal, "one program", got.clone()),
        (apply.to_vec(), "one job", got.repeat(3)),
    ] {
        let (code, stdout, screen) = agree(&setting, &args, what).await;
        assert_eq!((code, &stdout), (0, &shown), "{args:?}: {screen}");
        assert!(!screen.contains(MARKER), "{screen}");
    }

    // The next command has the variable of the machine settings again.
    let without = [&["node", "exec", "studio"][..], &SHELL].concat();
    let out = setting.kleya(&without).await.exits(0);
    assert_eq!(out.stdout, "<machine>\n");

    let status = setting.status(0).await;
    let sent = status["deliveries"].as_array().unwrap();
    assert_eq!(sent.len(), 1, "one line for the same value: {status}");
    assert_eq!(sent[0]["variable"], "NPM_TOKEN");
    assert_eq!(sent[0]["copy_until"], serde_json::Value::Null);
    let lines = fs::read_to_string(setting.list()).unwrap();
    assert_eq!(lines.matches("npm").count(), 4, "{lines}");
    let text = setting.kleya(&["creds", "status"]).await.exits(0);
    assert!(text.stdout.contains("one program"), "{text:?}");

    let store = setting
        .bench
        .machine
        .path(".config/kleya/creds/secrets/npm.json");
    assert_eq!(
        files_with(&setting.bench.machine.path("."), MARKER),
        [store]
    );
    assert_eq!(files_with(setting.node.tmp.path(), MARKER).len(), 0);
    assert!(!holds(&log.0.lock().unwrap(), MARKER));
    setting.node.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_shell_has_the_secret_and_the_question_comes_before_it() {
    let setting = Setting::new().await;
    // Without the file zsh asks a new user questions, and its editor crashes on a terminal of 0x0.
    let zshrc = setting.node.tmp.path().join("home/.zshrc");
    fs::write(zshrc, "unsetopt ZLE PROMPT_SP\n").unwrap();
    let args = ["connect", "studio", "--preset", "npm=NODE_AUTH_TOKEN"];
    let mut shell = OnTerminal::start_whole(setting.command(&args).into_std());
    shell.wait_for("npm  NODE_AUTH_TOKEN").await;
    shell.wait_for(&question("one shell")).await;
    shell.enter("y\n");
    // In two parts, because the terminal shows what is entered.
    shell.enter("echo \"got:${NODE_AUTH_TOKEN}:\"; exit 5\n");
    shell.wait_for(&format!("got:{MARKER}:")).await;
    assert_eq!(shell.end().await.0, 5);

    // The same terminal as that of the program, which is raw by then.
    let args = ["node", "harness", "studio", "--pty", "--preset", "npm"];
    let args = [&args[..], &SHELL].concat();
    let mut harness = OnTerminal::start_whole(setting.command(&args).into_std());
    harness.wait_for(&question("one program")).await;
    harness.enter("y\n");
    let (code, _, screen) = harness.end().await;
    assert_eq!(code, 0, "{screen}");
    assert!(screen.contains(&format!("<{MARKER}>")), "{screen}");
    setting.node.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_consent_no_program_starts() {
    let setting = Setting::new().await;
    setting.store("docs", "DOCS_TOKEN", "other").await;
    let started = setting.node.tmp.path().join("started");
    let touch = ["--", "/usr/bin/touch", started.to_str().unwrap()];
    let both = [&EXEC[..], &["--preset", "docs"], &touch].concat();
    let out = setting.kleya(&both).await.exits(10);
    let words = "was not sent to node 'studio' (studio): the Node was enrolled by hand";
    assert_eq!(out.stderr.matches(words).count(), 2, "{out:?}");
    assert!(out.stderr.contains("No program was started"), "{out:?}");

    // One question for both.
    let mut declined = setting.on_terminal(&both);
    declined.wait_for(&question("one program")).await;
    let screen = declined.screen();
    assert!(
        screen.contains("npm") && screen.contains("DOCS_TOKEN"),
        "{screen}"
    );
    assert_eq!(screen.matches("[y/N]").count(), 1, "{screen}");
    declined.enter("n\n");
    assert_eq!(declined.end().await.0, 10);
    let asked = setting.on_terminal(&both);
    asked.wait_for(&question("one program")).await;
    asked.interrupt();
    assert_eq!(asked.end().await.0, 10);

    // Refused before anything is asked.
    let many: Vec<String> = (0..17).map(|number| format!("npm=A{number}_KEY")).collect();
    let many = many.iter().flat_map(|it| ["--preset", it.as_str()]);
    let many: Vec<_> = many.collect();
    for (more, words) in [
        (&["--preset", "gone"][..], "kleya creds store gone"),
        (&["--preset", "docs=NPM_TOKEN"], "both set NPM_TOKEN"),
        (&["--preset", "docs=PATH"], "is not repeated"),
        (&["--preset", "docs=LD_PRELOAD"], "is not repeated"),
        (&many, "at most 16 secrets"),
    ] {
        let args = [&EXEC[..], more, &touch].concat();
        let (code, _, screen) = setting.on_terminal(&args).end().await;
        assert_eq!(code, 2, "{more:?}: {screen}");
        assert!(screen.contains(words), "{more:?}: {screen}");
        assert!(!screen.contains("[y/N]"), "{screen}");
    }
    assert!(!started.exists() && !setting.list().exists());
    setting.node.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn secrets_that_do_not_fit_one_program_are_not_sent() {
    let setting = Setting::new().await;
    let long = "x".repeat(8_192);
    let mut args = vec!["node", "exec", "studio"];
    let names = ["a", "b", "c", "d"];
    for name in names {
        let variable = format!("{}_KEY", name.to_uppercase());
        setting.store(name, &variable, &long).await;
        args.extend(["--preset", name]);
    }
    args.extend(["--", "true"]);
    let (code, _, screen) = agree(&setting, &args, "one program").await;
    assert_eq!(code, 2, "{screen}");
    assert!(
        screen.contains("at most 32768 bytes; nothing was sent"),
        "{screen}"
    );
    assert!(!setting.list().exists());
    setting.node.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_node_that_was_asked_about_runs_the_program_or_nobody() {
    let setting = Setting::new().await;
    let bindings = setting.bench.machine.bindings();
    let asked = bindings.read_by_id("studio").unwrap().unwrap();
    let mut again = asked.clone();
    again.nonce = kleya_core::Blake3Digest::new("7".repeat(64)).unwrap();
    let mut revoked = asked.clone();
    revoked.state = HostBindingState::Revoked;
    for changed in [Some(again), None, Some(revoked)] {
        let mut run = setting.on_terminal(&exec());
        run.wait_for(&question("one program")).await;
        bindings.remove("studio").unwrap();
        if let Some(changed) = &changed {
            bindings.save(changed, None).unwrap();
        }
        run.enter("y\n");
        let (code, stdout, screen) = run.end().await;
        assert_eq!((code, stdout.as_str()), (2, ""), "{changed:?}: {screen}");
        assert!(screen.contains("nothing was sent"), "{screen}");
        assert!(!setting.list().exists());
        bindings.remove("studio").unwrap();
        bindings.save(&asked, None).unwrap();
    }
    setting.node.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_local_adapter_gets_the_names_and_no_value() {
    let setting = Setting::new().await;
    let dir = setting.bench.machine.path("adapter");
    fs::create_dir(&dir).unwrap();
    let program = dir.join("run");
    let script = format!("#!/bin/sh\nshift\necho \"$*\" >'{}'\necho opened\n", {
        dir.join("line").display()
    });
    fs::write(&program, script).unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
    let adapter = serde_json::json!({"name": "t", "launch": [program], "result": "line"});
    let file = dir.join("adapter.json");
    fs::write(&file, adapter.to_string()).unwrap();
    let args = [
        "node",
        "terminal",
        "studio",
        "--local-adapter",
        file.to_str().unwrap(),
    ];
    let missing = [&args[..], &["--preset", "gone", "--", "x"]].concat();
    setting.kleya(&missing).await.exits(2);
    assert!(!dir.join("line").exists());

    let named = [&args[..], &["--preset", "npm=A_KEY", "--", "x"]].concat();
    let out = setting.kleya(&named).await.exits(0);
    assert_eq!(out.stdout, "opened\n");
    let line = fs::read_to_string(dir.join("line")).unwrap();
    let expected = "node harness --pty --preset npm=A_KEY studio -- x\n";
    assert!(line.ends_with(expected), "{line}");
    assert!(!setting.list().exists());
    setting.node.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_interrupt_after_the_answer_is_one_of_the_wait_for_the_node() {
    let setting = Setting::new().await;
    let begun = setting.node.tmp.path().join("begun");
    let script = format!(
        "echo $$ >'{0}.new'; mv '{0}.new' '{0}'; exec sleep 60",
        begun.display()
    );
    let args = [&EXEC[..], &["--", "/bin/sh", "-c", &script]].concat();
    let mut run = setting.on_terminal(&args);
    run.wait_for(&question("one program")).await;
    run.enter("y\n");
    wait_until(|| begun.exists()).await;
    let interrupted = Instant::now();
    run.interrupt();
    assert_eq!(run.end().await.0, 130);
    assert!(interrupted.elapsed() < INTERRUPT_MAX);
    // The list has the delivery, because the program had the secret.
    let status = setting.status(0).await;
    assert_eq!(status["deliveries"].as_array().unwrap().len(), 1);
    setting.node.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn in_a_space_the_secret_of_the_run_wins() {
    if !can_mount() {
        return;
    }
    let setting = Setting::new().await;
    let _guard = MountGuard::new(&setting.node.mountpoint());
    setting
        .store("agent", "CLAUDE_CODE_OAUTH_TOKEN", "own-login")
        .await;
    let detach = ["space", "unmount", "alpha", "--node", "studio"];
    setting.kleya(&detach).await;
    let show = "echo \"$NPM_TOKEN,$CODEX_API_KEY,$CLAUDE_CODE_OAUTH_TOKEN,$GH_TOKEN\"";
    let plain = [&HARNESS[..], &["--", "/bin/sh", "-c", show]].concat();
    setting.kleya(&plain).await.exits(0);
    setting
        .node
        .sync(&setting.bench, "CODEX_API_KEY", "space-login")
        .await;
    let out = setting.kleya(&plain).await.exits(0);
    assert_eq!(out.stdout, ",space-login,,\n");

    let presets = ["--preset", "npm", "--preset", "agent"];
    let args = [&HARNESS[..], &presets, &["--", "/bin/sh", "-c", show]].concat();
    let (code, stdout, screen) = agree(&setting, &args, "one program").await;
    assert_eq!(code, 0, "{screen}");
    assert_eq!(stdout, format!("{MARKER},,own-login,\n"), "{screen}");
    setting.node.end().await;
}
