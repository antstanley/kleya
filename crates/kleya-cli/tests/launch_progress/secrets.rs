//! `--preset` with a scripted Node: when `kleya` asks, what it sends, and when it sends nothing.

use super::{
    super::on_terminal::OnTerminal,
    library::{refuses_it, takes_it, write_library, SERVER},
    *,
};
use serde_json::Value;
use std::{
    os::unix::fs::PermissionsExt as _,
    process::{Command, Output},
};

const VALUE: &str = "marker-value";
const QUESTION: &str = "[y/N] ";
// Exit codes for no consent, for a Node that does not do its part, and for an interrupt.
const ABORTED: i32 = 10;
const IO: i32 = 74;
const CANCELLED: i32 = 130;

/// What the control socket of the Node says to a request. `None` if it says nothing.
type Says = fn(&Value) -> Option<Value>;

const TAKES_ALL: Says = |_| Some(json!({"kind": "ok"}));

fn launch_args<'a>(flags: &[&'a str]) -> Vec<&'a str> {
    [&["--provider", "mock", "launch", "--name", "new"], flags].concat()
}

/// An operator with the stored secret `npm`, a job in a file, and the scripted Node.
struct Lab {
    host: Host,
    script: Arc<Mutex<Script>>,
    job: String,
}

impl Lab {
    fn new(mut script: Script, control_says: Says) -> Self {
        script.control_says = control_says;
        let host = Host::new();
        provide_new_node(&host, "");
        let (from, mut to) = std::io::pipe().unwrap();
        std::io::Write::write_all(&mut to, VALUE.as_bytes()).unwrap();
        drop(to);
        let mut store = host.command(&["creds", "store", "npm", "--variable", "NPM_TOKEN"]);
        let out = store.stdin(Stdio::from(from)).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let job = host.tmp.path().join("job.json");
        fs::write(&job, r#"{"version":1,"commands":[["true"]]}"#).unwrap();
        Self {
            job: job.to_str().unwrap().to_owned(),
            host,
            script: Arc::new(Mutex::new(script)),
        }
    }

    /// The same with the Node `new`, which is paired already.
    fn paired(script: Script, control_says: Says) -> Self {
        let lab = Self::new(script, control_says);
        rename_paired(&lab.host);
        lab
    }

    /// Add the source `gh`, a session that the plugin gives as long as `issue` succeeds.
    fn session(&self, issue: &str) {
        let grant = json!({
            "identity": "alice", "verified": true, "expires": 4_102_444_800_u64,
            "values": {"GH_TOKEN": "marker-session"},
        });
        let described = json!({"identity": "alice", "verified": true});
        let script = format!(
            "if [ \"$1\" = describe ]; then echo '{described}'; exit; fi\ncd '{}'\n{issue}\n\
             echo '{grant}'",
            self.host.tmp.path().display()
        );
        write_exec(&self.host.bin_dir.join("kleya-auth-gh"), &script);
    }

    /// Start `args` on a terminal, and serve it from now on.
    fn start(&self, args: &[&str], env: &[(&str, &str)]) -> (OnTerminal, impl Drop) {
        let unread = self.host.tmp.path().join("unread");
        fs::write(&unread, "").unwrap();
        let serving = tokio::spawn(serve(&self.host, Arc::clone(&self.script), unread));
        let mut command = self.host.command(args);
        command.envs(env.iter().copied()).env("TERM", "xterm");
        (OnTerminal::start_whole(command), AbortOnDrop(serving))
    }

    /// Run `args`, say yes to `questions`, and return the exit code and the screen.
    ///
    /// The command is interrupted when it has started a program that is no job.
    async fn agree(&self, args: &[&str], questions: usize) -> (i32, String) {
        self.agree_with(args, questions, &[]).await
    }

    async fn agree_with(
        &self,
        args: &[&str],
        questions: usize,
        env: &[(&str, &str)],
    ) -> (i32, String) {
        let (mut command, _serving) = self.start(args, env);
        for number in 1..=questions {
            while command.screen().matches(QUESTION).count() < number {
                command.wait_for(QUESTION).await;
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            command.enter("y\n");
        }
        // This Node runs a job at once, and no other program.
        let runs = |request: &NodeRequest| {
            use NodeRequest::{Apply, LibraryAttach};
            !matches!(request, Apply { .. } | LibraryAttach { .. })
        };
        while command.child.try_wait().unwrap().is_none() {
            if self.script.lock().unwrap().requests.iter().any(runs) {
                command.interrupt();
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let (code, _, screen) = command.end().await;
        assert_eq!(screen.matches(QUESTION).count(), questions, "{screen}");
        assert!(!screen.contains("marker-"), "{screen}");
        (code, screen)
    }

    fn output(&self, args: &[&str]) -> Output {
        let mut command: Command = self.host.command(args);
        command.output().unwrap()
    }

    fn provider_called(&self) -> bool {
        self.host.tmp.path().join("called").exists()
    }

    fn has_launched(&self) -> bool {
        self.host.tmp.path().join("launched").exists()
    }

    fn state(&self) -> Option<HostBindingState> {
        let store = BindingStore::open_at(self.host.tmp.path().join("bindings")).unwrap();
        store.resolve("new").unwrap().map(|binding| binding.state)
    }

    /// Lines of the list of deliveries.
    fn recorded(&self) -> usize {
        let list = self
            .host
            .tmp
            .path()
            .join(".config/kleya/creds/deliveries.jsonl");
        fs::read_to_string(list).map_or(0, |list| list.matches("fingerprint").count())
    }

    /// The IDs and the values that the Node got, and the IDs that programs named.
    fn sent(&self) -> (Vec<(String, Value)>, Vec<Option<String>>) {
        let script = self.script.lock().unwrap();
        let packets = script
            .control
            .iter()
            .filter(|asked| asked["kind"] != "health");
        let packets = packets.map(|asked| {
            assert_eq!(asked["kind"], "run-credentials");
            let id = asked["id"].as_str().unwrap().to_owned();
            (id, asked["packet"]["values"].clone())
        });
        let named = script.requests.iter().map(|request| {
            let id = serde_json::to_value(request).unwrap()["credentials"].take();
            id.as_str().map(ToOwned::to_owned)
        });
        (packets.collect(), named.collect())
    }

    fn assert_nothing_sent(&self, screen: &str) {
        let (packets, programs) = self.sent();
        assert!(packets.is_empty() && programs.is_empty(), "{screen}");
        assert_eq!(self.recorded(), 0, "{screen}");
    }
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_launched_before_the_operator_has_agreed() {
    let lab = Lab::new(Script::new([NodeFrame::ready()]), TAKES_ALL);
    let args = launch_args(&["--remote-job", &lab.job, "--preset", "npm"]);
    let out = lab.output(&args);
    assert_eq!(out.status.code(), Some(ABORTED), "{out:?}");
    let gone = [&args[..], &["--preset", "gone"]].concat();
    let out = lab.output(&gone);
    assert_eq!(out.status.code(), Some(2), "{out:?}");

    lab.assert_nothing_sent("");

    for interrupted in [false, true] {
        let lab = Lab::new(Script::new([NodeFrame::ready()]), TAKES_ALL);
        let job = ["--remote-job", &lab.job, "--preset", "npm"];
        // Without a name, `kleya` makes one up.
        let args = [&["--provider", "mock", "launch"], &job[..]].concat();
        let (mut asked, _serving) = lab.start(&args, &[]);
        asked.wait_for(QUESTION).await;
        assert!(!lab.has_launched());
        if interrupted {
            asked.interrupt();
        } else {
            asked.enter("n\n");
        }
        let (code, _, screen) = asked.end().await;
        assert_eq!(code, ABORTED, "{screen}");
        let place = "Send them to the new node 'kleya-";
        assert!(
            screen.contains(place) && screen.contains("' for its job? "),
            "{screen}"
        );
        assert!(!lab.has_launched());
        assert_eq!(lab.state(), None);
        lab.assert_nothing_sent(&screen);
    }
    assert!(!lab.has_launched());
}

/// Somebody else launches a Node with the name while the operator thinks.
#[tokio::test(flavor = "multi_thread")]
async fn a_name_that_is_taken_during_the_question_launches_nothing() {
    let lab = Lab::new(Script::new([NodeFrame::ready()]), TAKES_ALL);
    let args = launch_args(&["--remote-job", &lab.job, "--preset", "npm"]);
    let (mut asked, _serving) = lab.start(&args, &[]);
    asked.wait_for(QUESTION).await;
    fs::write(lab.host.tmp.path().join("taken"), "").unwrap();
    asked.enter("y\n");
    let (code, _, screen) = asked.end().await;
    assert_eq!(code, 2, "{screen}");
    let taken = "the name 'new' is taken at mock by other-1 (Running)";
    assert!(screen.contains(taken), "{screen}");
    assert!(!lab.has_launched());
    assert_eq!(lab.state(), None);
    lab.assert_nothing_sent(&screen);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dry_run_finds_the_sources_and_asks_nothing() {
    let lab = Lab::new(Script::new([]), TAKES_ALL);
    let args = launch_args(&["--dry-run", "--remote-job", &lab.job, "--preset", "npm"]);
    let gone = [&args[..], &["--preset", "gone"]].concat();
    let out = lab.output(&gone);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(!lab.provider_called());
    let out = lab.output(&args);
    assert!(
        !String::from_utf8_lossy(&out.stderr).contains(QUESTION),
        "{out:?}"
    );
    assert!(lab.provider_called(), "{out:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_job_and_the_shell_get_the_secret_after_one_question() {
    let lab = Lab::new(Script::new([NodeFrame::ready()]), TAKES_ALL);
    let flags = ["--remote-job", &lab.job, "--connect"];
    let args = launch_args(&[&flags[..], &["--preset", "npm=A_KEY"]].concat());
    let (code, screen) = lab.agree(&args, 1).await;
    assert_eq!(code, CANCELLED, "{screen}");
    let question = "Send them to the new node 'new' for its job and its shell? [y/N] ";
    let asked = screen.find(question).unwrap_or_else(|| panic!("{screen}"));
    assert!(asked < screen.find("launched:").unwrap(), "{screen}");

    let (packets, programs) = lab.sent();
    assert_eq!(packets.len(), 2, "{screen}");
    for (packet, program) in packets.iter().zip(&programs) {
        assert_eq!(packet.1, json!({"A_KEY": VALUE}));
        assert_eq!(Some(&packet.0), program.as_ref());
    }
    assert_ne!(packets[0].0, packets[1].0);
    assert_eq!((programs.len(), lab.recorded()), (2, 2));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_that_ends_while_the_node_starts_leaves_out_what_needed_it() {
    let rest = "the Node keeps running, and what needed the secrets was left out. To go on:";
    // How often the session gives its values.
    for (times, sent) in [(0, 0), (1, 1)] {
        let lab = Lab::new(Script::new([NodeFrame::ready()]), TAKES_ALL);
        lab.session(&format!(
            "echo >> issued; [ $(wc -l < issued) -le {times} ] || exit 1"
        ));
        let flags = ["--remote-job", &lab.job, "--connect"];
        let secrets = ["--preset", "npm", "--preset", "gh"];
        let args = launch_args(&[&flags[..], &secrets].concat());
        let (code, screen) = lab.agree(&args, 2).await;
        assert_ne!(code, 0, "{screen}");
        assert!(screen.contains(rest), "{screen}");
        let presets = "--preset npm --preset gh";
        let apply = format!("kleya node apply new {} {presets}", lab.job);
        assert_eq!(screen.contains(&apply), times == 0, "{screen}");
        assert!(
            screen.contains(&format!("kleya connect new {presets}")),
            "{screen}"
        );
        assert_eq!(lab.state(), Some(HostBindingState::Paired));
        let (packets, programs) = lab.sent();
        assert_eq!((packets.len(), programs.len()), (sent, sent), "{screen}");
        assert_eq!(lab.recorded(), sent, "{screen}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_launch_whose_node_takes_no_job_any_more_says_how_to_go_on() {
    let busy = NodeFrame::not_ready("it is busy".into(), false);
    let lab = Lab::new(Script::new([NodeFrame::ready(), busy]), TAKES_ALL);
    let flags = ["--remote-job", &lab.job, "--connect"];
    let args = launch_args(&[&flags[..], &["--preset", "npm"]].concat());
    let (code, screen) = lab.agree(&args, 1).await;
    assert_eq!(code, 8, "{screen}");
    let apply = format!("kleya node apply new {} --preset npm", lab.job);
    for command in [apply, "kleya connect new --preset npm".to_owned()] {
        assert_eq!(screen.matches(&command).count(), 1, "{screen}");
    }
    lab.assert_nothing_sent(&screen);
}

#[tokio::test(flavor = "multi_thread")]
async fn no_secret_is_sent_before_the_library_is_attached() {
    let lab_with = |library_says| {
        let mut script = Script::new([NodeFrame::ready()]);
        script.library_says = Some(library_says);
        let lab = Lab::new(script, TAKES_ALL);
        write_library(lab.host.tmp.path(), SERVER);
        lab
    };
    let flags = |job| {
        let work = ["--remote-job", job, "--connect"];
        let with = ["--library", "team", "--preset", "npm"];
        launch_args(&[&work[..], &with].concat())
    };
    let is_attach = |request: &NodeRequest| matches!(request, NodeRequest::LibraryAttach { .. });

    let lab = lab_with(takes_it);
    let (code, screen) = lab.agree(&flags(&lab.job), 1).await;
    assert_eq!(code, CANCELLED, "{screen}");
    let attaching = screen.find("attaching the Library 'team'").unwrap();
    assert!(attaching < screen.find("running the job").unwrap());
    let (packets, programs) = lab.sent();
    assert_eq!((packets.len(), programs.len()), (2, 3), "{screen}");
    assert!(is_attach(&lab.script.lock().unwrap().requests[0]));

    // The operator has agreed, and gets the commands that ask again.
    let lab = lab_with(refuses_it);
    let (code, screen) = lab.agree(&flags(&lab.job), 1).await;
    assert_eq!(code, 2, "{screen}");
    for command in [
        "library attach team --node new",
        &format!("node apply new {} --preset npm", lab.job),
        "connect new --preset npm",
    ] {
        assert_eq!(
            screen.matches(&format!("kleya {command}")).count(),
            1,
            "{screen}"
        );
    }
    assert_eq!((lab.sent().0.len(), lab.recorded()), (0, 0), "{screen}");
    assert_eq!(lab.script.lock().unwrap().requests.len(), 1);

    // An invalid Library is found before the question.
    let lab = lab_with(takes_it);
    write_library(lab.host.tmp.path(), "[mcp.local]\ncommand = \"npx\"\n");
    let (code, screen) = lab.agree(&flags(&lab.job), 0).await;
    assert_eq!(code, 2, "{screen}");
    assert!(!lab.provider_called(), "{screen}");
}

const EXEC: [&str; 7] = ["node", "exec", "new", "--preset", "npm", "--", "true"];

#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_is_not_ready_or_of_another_revision_gets_nothing() {
    let mut other = Script::new([NodeFrame::ready()]);
    other.noded = OTHER;
    let busy = Script::new([NodeFrame::not_ready("cloud-init is running".into(), false)]);
    for (script, expected) in [(busy, 8), (other, IO)] {
        let lab = Lab::paired(script, TAKES_ALL);
        let (code, screen) = lab.agree(&EXEC, 1).await;
        assert_eq!(code, expected, "{screen}");
        lab.assert_nothing_sent(&screen);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_allowed_other_revision_gets_a_secret_only_if_it_knows_what_to_do_with_it() {
    let script = || {
        let mut script = Script::new([NodeFrame::ready()]);
        script.noded = OTHER;
        script
    };
    // What an older one says, whatever it is sent.
    let older = |_: &Value| Some(json!({"capability": "nodes", "status": "ok"}));
    let lab = Lab::paired(script(), older);
    let (code, screen) = lab.agree_with(&EXEC, 1, &ALLOWED).await;
    assert_eq!(code, IO, "{screen}");
    assert!(screen.contains("nothing was sent. Update it"), "{screen}");
    lab.assert_nothing_sent(&screen);

    let newer = |asked: &Value| {
        Some(if asked["kind"] == "health" {
            json!({"kind": "health", "capability": "nodes", "instance": "default",
                   "revision": OTHER, "status": "ok"})
        } else {
            json!({"kind": "ok"})
        })
    };
    let lab = Lab::paired(script(), newer);
    let (code, screen) = lab.agree_with(&EXEC, 1, &ALLOWED).await;
    assert_eq!(code, CANCELLED, "{screen}");
    let (packets, programs) = lab.sent();
    assert_eq!((packets.len(), programs.len()), (1, 1), "{screen}");
}

#[tokio::test(flavor = "multi_thread")]
async fn no_program_starts_if_the_node_does_not_take_the_secrets() {
    let refuses = |_: &Value| Some(json!({"kind": "invalid", "reason": "no\u{1b}[2J place"}));
    let gibberish = |_: &Value| Some(json!({"kind": "what", "of": "marker-value"}));
    let cases: [(Says, &str); 2] = [
        (refuses, "no program was started: no\\u001b[2J place"),
        (gibberish, "no program was started"),
    ];
    for (says, words) in cases {
        let lab = Lab::paired(Script::new([NodeFrame::ready()]), says);
        let (code, screen) = lab.agree(&EXEC, 1).await;
        assert_eq!(code, IO, "{screen}");
        assert!(screen.contains(words), "{screen}");
        assert_eq!(lab.sent().1.len(), 0);
        // It can have read them.
        assert_eq!(lab.recorded(), 1);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupt_ends_the_wait_for_the_control_socket_of_the_node() {
    for allowed in [&[][..], &ALLOWED] {
        let lab = Lab::paired(Script::new([NodeFrame::ready()]), |_| None);
        let (mut run, _serving) = lab.start(&EXEC, allowed);
        run.wait_for(QUESTION).await;
        run.enter("y\n");
        while lab.script.lock().unwrap().control.is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        run.interrupt();
        let (code, _, screen) = run.end().await;
        assert_eq!(code, CANCELLED, "{screen}");
        assert!(lab.sent().1.is_empty(), "{screen}");
        // The question whether it knows such requests has no secret.
        assert_eq!(lab.recorded(), usize::from(allowed.is_empty()));
    }
}

/// The approval of `npm`, given now and for an hour, in place of what the operator would do.
fn approve(lab: &Lab) {
    let creds = lab.host.tmp.path().join(".config/kleya/creds");
    let secret = fs::read(creds.join("secrets/npm.json")).unwrap();
    let secret: Value = serde_json::from_slice(&secret).unwrap();
    let now = std::time::SystemTime::now();
    let now = now.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let approval = json!({
        "version": "1", "fingerprint": secret["fingerprint"], "given": now,
        "expires": now + 3_600,
    });
    let dir = creds.join("approvals");
    fs::create_dir(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(dir.join("npm.json"), approval.to_string()).unwrap();
    fs::set_permissions(dir.join("npm.json"), fs::Permissions::from_mode(0o600)).unwrap();
}

const SENDING: &str = "to node 'new' (new-1) without asking: approved until ";

#[tokio::test(flavor = "multi_thread")]
async fn an_approved_secret_goes_to_the_job_and_the_shell_of_a_launch_without_a_question() {
    let lab = Lab::new(Script::new([NodeFrame::ready()]), TAKES_ALL);
    approve(&lab);
    let flags = ["--remote-job", &lab.job, "--connect"];
    let args = launch_args(&[&flags[..], &["--preset", "npm=A_KEY"]].concat());
    let (code, screen) = lab.agree(&args, 0).await;
    assert_eq!(code, CANCELLED, "{screen}");
    assert_eq!(screen.matches(SENDING).count(), 2, "{screen}");
    assert!(screen.contains("sending npm as A_KEY ("), "{screen}");
    let (packets, programs) = lab.sent();
    assert_eq!((packets.len(), programs.len()), (2, 2), "{screen}");
    let list = lab
        .host
        .tmp
        .path()
        .join(".config/kleya/creds/deliveries.jsonl");
    let list = fs::read_to_string(list).unwrap();
    assert_eq!(list.matches("\"approved\":true").count(), 2, "{list}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_approval_that_ends_while_the_node_starts_sends_nothing_and_leaves_the_node() {
    let lab = Lab::new(Script::new([NodeFrame::ready()]), TAKES_ALL);
    approve(&lab);
    // This source is asked for its value once the Node is ready.
    lab.session("rm .config/kleya/creds/approvals/npm.json");
    let flags = ["--remote-job", &lab.job];
    let secrets = ["--preset", "npm", "--preset", "gh"];
    let args = launch_args(&[&flags[..], &secrets].concat());
    let (code, screen) = lab.agree(&args, 1).await;
    assert_eq!(code, ABORTED, "{screen}");
    for words in [
        "was not sent to node 'new' (new-1): there is no approval for it. No program was started",
        "what needed the secrets was left out",
        " node apply new ",
    ] {
        assert!(screen.contains(words), "{words}: {screen}");
    }
    assert_eq!(lab.state(), Some(HostBindingState::Paired));
    lab.assert_nothing_sent(&screen);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_is_enrolled_otherwise_while_it_starts_gets_no_approved_secret() {
    let by_hand = "s/\"enrollment\": \"secret\"/\"enrollment\": \"fingerprint\"/";
    let anew = "s/\"nonce\": \"[0-9a-f]*\"/\"nonce\": \"'$(printf %064d 7)'\"/";
    for (change, expected, why) in [
        (by_hand, ABORTED, "the Node was enrolled by hand"),
        (anew, 2, "enrolled again in the meantime; nothing was sent"),
    ] {
        let lab = Lab::new(Script::new([NodeFrame::ready()]), TAKES_ALL);
        approve(&lab);
        // Comes after the pairing, and before the last look at the binding.
        let file = "bindings/new-1.json";
        lab.session(&format!(
            "sed '{change}' {file} > changed && ! cmp -s changed {file} && cat changed > {file}"
        ));
        let flags = ["--remote-job", &lab.job];
        let secrets = ["--preset", "npm", "--preset", "gh"];
        let args = launch_args(&[&flags[..], &secrets].concat());
        let (code, screen) = lab.agree(&args, 1).await;
        assert_eq!(code, expected, "{screen}");
        assert!(screen.contains(why), "{why}: {screen}");
        assert!(!screen.contains("without asking"), "{screen}");
        lab.assert_nothing_sent(&screen);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_launch_that_no_approval_covers_starts_nothing() {
    let lab = Lab::new(Script::new([NodeFrame::ready()]), TAKES_ALL);
    approve(&lab);
    lab.session(":");
    let args = launch_args(&["--remote-job", &lab.job]);
    let out = lab.output(&[&args[..], &["--preset", "npm", "--preset", "gh"]].concat());
    assert_eq!(out.status.code(), Some(ABORTED), "{out:?}");
    let stderr = String::from_utf8(out.stderr).unwrap();
    let why = "gh was not sent to the new node 'new': it comes from external, which no approval \
               covers. Nothing was launched";
    assert!(stderr.contains(why), "{stderr}");
    assert!(!lab.has_launched());
    lab.assert_nothing_sent(&stderr);
}

/// The plugin chooses how a Node is enrolled if the operator does not.
#[tokio::test(flavor = "multi_thread")]
async fn nobody_is_asked_for_a_node_that_is_enrolled_by_fingerprint() {
    let lab = Lab::new(Script::new([NodeFrame::ready()]), TAKES_ALL);
    let plugin = lab.host.bin_dir.join("kleya-node-mock");
    let script = fs::read_to_string(&plugin).unwrap();
    let mode = |name| super::super::settling(name)[1].to_string();
    assert!(script.contains(&mode("secret")), "{script}");
    write_exec(
        &plugin,
        &script.replace(&mode("secret"), &mode("fingerprint")),
    );
    let args = launch_args(&["--remote-job", &lab.job, "--preset", "npm"]);
    let (asked, _serving) = lab.start(&args, &[]);
    let (code, _, screen) = asked.end().await;
    assert_eq!(code, 2, "{screen}");
    assert!(screen.contains("this launch starts neither"), "{screen}");
    assert!(!screen.contains(QUESTION), "{screen}");
    assert!(lab.provider_called() && !lab.has_launched());
}
