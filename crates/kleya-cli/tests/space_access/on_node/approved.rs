//! What an approval in advance covers, with a real Node: the program gets the secret although
//! nobody is there to agree, and everything else still asks or is refused.

use super::{
    super::on_terminal::OnTerminal,
    programs::{question, with_adapter},
    stored::{Setting, MARKER},
    *,
};
use std::{io::Write as _, process::ExitStatus};

const SHOW: &str = "echo \"<$NPM_TOKEN>\"";
const EXEC: [&str; 9] = [
    "node", "exec", "studio", "--preset", "npm", "--", "/bin/sh", "-c", SHOW,
];
const SYNC: [&str; 8] = [
    "space", "creds", "sync", "alpha", "--preset", "npm", "--node", "studio",
];
const HOUR: u64 = 3_600;
const SENDING: &str = "to node 'studio' (studio) without asking: approved until ";

fn now() -> u64 {
    let now = std::time::SystemTime::now();
    now.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()
}

impl Setting {
    fn approval(&self) -> PathBuf {
        let creds = self.bench.machine.path(".config/kleya/creds");
        creds.join("approvals/npm.json")
    }

    /// Have an approval of `npm` in the file, for the time from `given` to `expires`.
    async fn approved(&self, given: u64, expires: u64) {
        let status = self.kleya(&["creds", "status", "npm", "--json"]).await;
        let status: serde_json::Value = serde_json::from_str(&status.stdout).unwrap();
        let approval = serde_json::json!({
            "version": "1", "given": given, "expires": expires,
            "fingerprint": status["data"]["secrets"][0]["fingerprint"],
        });
        let path = self.approval();
        let dir = path.parent().unwrap();
        fs::create_dir_all(dir).unwrap();
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(&path, approval.to_string()).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    }

    /// Nothing is sent, and without a terminal the command says why.
    async fn refuses(&self, args: &[&str], code: i32, why: &str) {
        let listed = fs::read(self.list()).unwrap_or_default();
        let out = self.kleya(args).await.exits(code);
        assert!(out.stderr.contains(why), "{why}: {out:?}");
        assert!(!format!("{out:?}").contains(MARKER), "{out:?}");
        assert!(!out.stderr.contains("without asking"), "{out:?}");
        assert_eq!(fs::read(self.list()).unwrap_or_default(), listed);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_command_sends_an_approved_secret_with_nobody_there() {
    let setting = Setting::enrolled(Enrollment::Secret).await;
    let mut approve = setting.on_terminal(&["creds", "approve", "npm", "--hours", "2"]);
    approve.wait_for("(60 s, then no) ").await;
    approve.enter("y\n");
    let (code, _, screen) = approve.end().await;
    assert_eq!(code, 0, "{screen}");

    let tmp = setting.bench.machine.path("documents");
    fs::create_dir(&tmp).unwrap();
    let write = |name: &str, text: &str| {
        fs::write(tmp.join(name), text).unwrap();
        tmp.join(name).to_str().unwrap().to_owned()
    };
    let machine = write("machine.json", &with_adapter());
    let configure = ["node", "configure", "studio", &machine];
    setting.kleya(&configure).await.exits(0);
    let job = serde_json::json!({"version": 1, "commands": [["/bin/sh", "-c", SHOW]]});
    let job = write("job.json", &job.to_string());
    let with = |verb| {
        let mut args = EXEC;
        args[1] = verb;
        args.to_vec()
    };
    let apply = vec!["node", "apply", "studio", &job, "--preset", "npm"];
    for args in [with("exec"), with("harness"), with("terminal"), apply] {
        let out = setting.kleya(&args).await.exits(0);
        assert_eq!(out.stdout, format!("<{MARKER}>\n"), "{args:?}: {out:?}");
        assert_eq!(out.stderr.matches(SENDING).count(), 1, "{args:?}: {out:?}");
        assert!(!out.stderr.contains(MARKER) && !out.stderr.contains("[y/N]"));
    }
    let zshrc = setting.node.tmp.path().join("home/.zshrc");
    fs::write(zshrc, "unsetopt ZLE PROMPT_SP\n").unwrap();
    let args = ["connect", "studio", "--preset", "npm=NODE_AUTH_TOKEN"];
    let mut shell = OnTerminal::start_whole(setting.command(&args).into_std());
    shell.wait_for("sending npm as NODE_AUTH_TOKEN (").await;
    shell.enter("echo \"got:${NODE_AUTH_TOKEN}:\"; exit 5\n");
    shell.wait_for(&format!("got:{MARKER}:")).await;
    let (code, _, screen) = shell.end().await;
    assert_eq!(code, 5);
    assert!(!screen.contains("[y/N]"), "{screen}");

    // Two at once, one of them for all programs in the Space.
    let (one, all) = tokio::join!(setting.kleya(&EXEC), setting.kleya(&SYNC));
    assert!(one.exits(0).stderr.contains(SENDING));
    assert!(all.exits(0).stderr.contains(SENDING));
    assert_eq!(setting.on_node("NPM_TOKEN").await.as_deref(), Some(MARKER));

    let lines = fs::read_to_string(setting.list()).unwrap();
    assert_eq!(lines.matches("\"approved\":true").count(), 7, "{lines}");
    assert!(!lines.contains("\"approved\":false"), "{lines}");
    let text = setting.kleya(&["creds", "status"]).await.exits(0).stdout;
    assert!(text.contains("\tapproved\tcopy until "), "{text}");
    assert!(text.lines().next().unwrap().contains("\tapproved until "));
    setting.node.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_that_was_enrolled_by_hand_is_not_covered() {
    let setting = Setting::new().await;
    let now = now();
    let by_hand = "studio' (studio): the Node was enrolled by hand";
    setting.approved(now, now + HOUR).await;
    setting.refuses(&EXEC, 10, by_hand).await;
    setting.refuses(&SYNC, 10, by_hand).await;
    let mut asked = setting.on_terminal(&EXEC);
    asked
        .wait_for("needs an answer: the Node was enrolled")
        .await;
    asked.wait_for(&question("one program")).await;
    asked.enter("n\n");
    assert_eq!(asked.end().await.0, 10);
    setting.node.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_the_approval_does_not_cover_is_not_sent() {
    let setting = Setting::enrolled(Enrollment::Secret).await;
    let now = now();
    let help = "at a terminal: kleya creds approve npm";
    for (given, expires, why) in [
        (now - 2 * HOUR, now - HOUR, "its approval ended at "),
        (now + HOUR, now + 3 * HOUR, "shows a time before"),
        (now, now + 169 * HOUR, "approvals/npm.json' is not used"),
        (now, now, "approvals/npm.json' is not used"),
    ] {
        setting.approved(given, expires).await;
        setting.refuses(&EXEC, 10, why).await;
        setting.refuses(&EXEC, 10, help).await;
    }
    fs::remove_file(setting.approval()).unwrap();
    setting
        .refuses(&EXEC, 10, "there is no approval for it")
        .await;

    setting.approved(now, now + HOUR).await;
    let copy = [&SYNC[..], &["--ttl-hours", "25"]].concat();
    setting.refuses(&copy, 10, "at most 24 hours").await;
    let here = &SYNC[..6];
    setting.refuses(here, 10, "and not this machine").await;
    setting.store("docs", "DOCS_TOKEN", "other").await;
    let both = [&EXEC[..5], &["--preset", "docs"], &EXEC[5..]].concat();
    setting.refuses(&both, 10, "docs (").await;
    let copy = [&SYNC[..], &["--ttl-hours", "24"]].concat();
    setting.kleya(&copy).await.exits(0);

    // Another value under the same name.
    setting.store("npm", "NPM_TOKEN", MARKER).await;
    setting.refuses(&EXEC, 10, "stored again or removed").await;
    setting.approved(now, now + HOUR).await;
    let bindings = setting.bench.machine.bindings();
    let mut revoked = bindings.read_by_id("studio").unwrap().unwrap();
    revoked.state = HostBindingState::Revoked;
    bindings.save(&revoked, None).unwrap();
    setting.refuses(&EXEC, 2, "revoked").await;
    bindings.remove("studio").unwrap();
    setting.refuses(&EXEC, 2, "no compute provider").await;
    setting.node.end().await;
}

/// Run `args` with a stderr that takes nothing, as a paused terminal does. Once the list has an
/// entry, do `meanwhile`, and then read stderr. Returns the status, stdout and stderr.
async fn while_stderr_is_stuck(
    setting: &Setting,
    args: &[&str],
    meanwhile: impl FnOnce(),
) -> (ExitStatus, String, String) {
    let (mut from, to) = std::io::pipe().unwrap();
    let mut filler = to.try_clone().unwrap();
    // More than a pipe holds, so that this waits for a reader too.
    std::thread::spawn(move || filler.write_all(&vec![b'.'; 4 << 20]));
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut command = setting.command(args).into_std();
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(to);
    let child = command.spawn().unwrap();
    drop(command);
    tokio::time::timeout(Duration::from_secs(30), async {
        while !setting.list().exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("stuck before the entry");
    tokio::time::sleep(Duration::from_millis(300)).await;
    meanwhile();
    let ended = tokio::task::spawn_blocking(move || {
        let mut stderr = String::new();
        from.read_to_string(&mut stderr).unwrap();
        (child.wait_with_output().unwrap(), stderr)
    });
    let (out, stderr) = ended.await.unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    (
        out.status,
        stdout,
        stderr.trim_start_matches('.').to_owned(),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_approval_that_ends_while_a_terminal_is_paused_sends_nothing() {
    let setting = Setting::enrolled(Enrollment::Secret).await;
    let now = now();
    for (args, left_undone) in [
        (&EXEC[..], "No program was started"),
        (&SYNC[..], "Nothing was sent"),
    ] {
        let _ = fs::remove_file(setting.list());
        setting.approved(now, now + HOUR).await;
        let ends = || fs::remove_file(setting.approval()).unwrap();
        let (status, stdout, stderr) = while_stderr_is_stuck(&setting, args, ends).await;
        assert_eq!(status.code(), Some(10), "{stderr}");
        assert_eq!(stdout, "");
        let why = format!("there is no approval for it. {left_undone}");
        assert!(stderr.contains(&why), "{stderr}");
        assert_eq!(setting.on_node("NPM_TOKEN").await, None);
    }
    setting.node.end().await;
}
