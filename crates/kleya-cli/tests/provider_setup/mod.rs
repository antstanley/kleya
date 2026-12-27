//! `kleya node provider setup` and `teardown` with a plugin that answers from files.

use crate::{
    kleya_bin,
    on_terminal::{OnTerminal, PATIENCE},
    setup_env_dir, write_exec,
};
use serde_json::{json, Value};
use std::{
    fs,
    path::PathBuf,
    process::{Command, Output, Stdio},
    time::{Duration, Instant},
};

const PIN: [&str; 2] = ["--account", "111122223333"];

/// Keeps every request, and answers a request for the step `x` with the file `x`.
const PLUGIN: &str = r#"
while IFS= read -r line; do
  printf '%s\n' "$line" >> "$DIR/requests"
  id=$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')
  case "$line" in
    *'"setup-plan"'*) answer="$DIR/plan" ;;
    *'"setup-step"'*)
      step=$(printf '%s' "$line" | sed 's/.*"step":"\([a-z0-9-]*\)".*/\1/')
      answer="$DIR/$step"
      ;;
    *) exit 0 ;;
  esac
  while [ -e "$answer.wait" ]; do sleep 0.05; done
  sed "s/ID/$id/" "$answer"
done
"#;

struct Lab {
    dir: tempfile::TempDir,
    run_dir: PathBuf,
    config: PathBuf,
}

fn step(id: &str, action: &str) -> Value {
    let detail = format!("what {id} is for");
    json!({"id": id, "action": action, "resource": "thing", "name": format!("kleya-{id}"),
        "detail": detail})
}

impl Lab {
    /// A provider whose plan has these steps, each of which is done at once.
    fn new(steps: &[Value]) -> Self {
        let (dir, bin_dir, run_dir, config) = setup_env_dir();
        let script = PLUGIN.replace("$DIR", dir.path().to_str().unwrap());
        write_exec(&bin_dir.join("kleya-node-mock"), &script);
        let lab = Self {
            dir,
            run_dir,
            config,
        };
        lab.answer(
            "plan",
            json!({"kind": "setup-plan", "plan": {
            "scope": "111122223333/lab-1", "caller": "operator", "steps": steps,
            "next": ["then run: kleya launch"]}}),
        );
        for step in steps {
            let id = step["id"].as_str().unwrap();
            let outcome = json!({"id": id, "state": "done"});
            lab.answer(id, json!({"kind": "setup-step", "outcome": outcome}));
        }
        lab
    }

    fn answer(&self, file: &str, mut reply: Value) {
        reply["id"] = json!("ID");
        let line = reply.to_string().replace("\"ID\"", "ID") + "\n";
        fs::write(self.dir.path().join(file), line).unwrap();
    }

    fn fail(&self, step: &str, code: &str, message: &str) {
        self.answer(
            step,
            json!({"kind": "error", "code": code, "message": message}),
        );
    }

    fn command(&self, args: &[&str]) -> Command {
        self.command_to("setup", args)
    }

    fn command_to(&self, verb: &str, args: &[&str]) -> Command {
        let mut command = Command::new(kleya_bin());
        command
            .env("HOME", self.dir.path())
            .env("KLEYA_RUNTIME_DIR", &self.run_dir)
            .args(["--config", self.config.to_str().unwrap()])
            .args(["node", "provider", verb, "mock"])
            .args(args);
        command
    }

    fn run(&self, args: &[&str]) -> (i32, String, String) {
        Self::end_of(self.command(args))
    }

    fn tear_down(&self, args: &[&str]) -> (i32, String, String) {
        Self::end_of(self.command_to("teardown", args))
    }

    fn end_of(mut command: Command) -> (i32, String, String) {
        let out: Output = command.stdin(Stdio::null()).output().unwrap();
        let text = |bytes| String::from_utf8(bytes).unwrap();
        (
            out.status.code().unwrap(),
            text(out.stdout),
            text(out.stderr),
        )
    }

    /// Every request of the plugin, by its kind or the step that it names.
    fn requests(&self) -> Vec<Value> {
        let all = fs::read_to_string(self.dir.path().join("requests")).unwrap_or_default();
        all.lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn asked(&self) -> Vec<String> {
        let name = |request: &Value| {
            let step = request["step"].as_str();
            step.or(request["kind"].as_str()).unwrap().to_owned()
        };
        self.requests().iter().map(name).collect()
    }
}

fn three() -> Lab {
    Lab::new(&[
        step("key", "create"),
        step("role", "keep"),
        step("profile", "update"),
    ])
}

fn states(report: &Value) -> Vec<(&str, &str)> {
    let outcomes = report["data"]["outcomes"].as_array().unwrap();
    outcomes
        .iter()
        .map(|o| (o["id"].as_str().unwrap(), o["state"].as_str().unwrap()))
        .collect()
}

#[test]
fn a_pinned_setup_applies_the_plan_in_order_without_asking() {
    let lab = three();
    let (code, stdout, stderr) = lab.run(&[&PIN[..], &["--yes"]].concat());
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(
        stdout,
        "provider 'mock' is set up in 111122223333/lab-1: 2 changes made\n"
    );
    for part in [
        "setup of provider 'mock' in 111122223333/lab-1, as operator",
        "  create  thing  kleya-key      what key is for",
        "  keep    thing  kleya-role     what role is for",
        "[1/2] create thing kleya-key: done",
        "[2/2] update thing kleya-profile: done",
        "then run: kleya launch",
    ] {
        assert!(stderr.contains(part), "{part}: {stderr}");
    }
    assert_eq!(lab.asked(), ["setup-plan", "key", "profile"]);
    let spec = &lab.requests()[0]["spec"];
    assert_eq!(spec["direction"], "setup");
    assert_eq!(spec["account"], PIN[1]);
    assert_eq!(spec["release_artifacts"], json!([]));
}

#[test]
fn the_end_names_the_configuration_file_that_is_used() {
    let lab = three();
    let apply = [&PIN[..], &["--yes"]].concat();
    let named = |stderr: &str| {
        let line = stderr
            .lines()
            .find(|l| l.contains("the configuration file"));
        line.unwrap_or_else(|| panic!("{stderr}")).to_owned()
    };
    let used = |file: &str| format!("the configuration file of kleya is '{file}'");

    // By the option, in a place that no other command looks at by itself.
    let config = lab.config.to_str().unwrap();
    let elsewhere = format!(
        "{}, which other commands read only with --config '{config}' or KLEYA_CONFIG",
        used(config)
    );
    let (code, _, stderr) = lab.run(&apply);
    assert_eq!((code, named(&stderr)), (0, elsewhere.clone()));
    let at = |part| stderr.find(part).unwrap();
    assert!(at("the configuration file") < at("then run:"), "{stderr}");

    // By the environment, and then in the usual place.
    let setup = |file: Option<&str>| {
        let mut command = Command::new(kleya_bin());
        command.env("HOME", lab.dir.path());
        command.env("KLEYA_RUNTIME_DIR", &lab.run_dir);
        command.env_remove("KLEYA_CONFIG");
        command.envs(file.map(|file| ("KLEYA_CONFIG", file)));
        command
            .args(["node", "provider", "setup", "mock"])
            .args(&apply);
        let out = command.stdin(Stdio::null()).output().unwrap();
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert_eq!(out.status.code(), Some(0), "{stderr}");
        named(&stderr)
    };
    assert_eq!(setup(Some(config)), elsewhere);
    let usual = lab.dir.path().join(".config/kleya/config.yaml");
    fs::create_dir_all(usual.parent().unwrap()).unwrap();
    let bin_dir = lab.dir.path().join("bin");
    let yaml = format!("capabilities: {{bin_dir: {}}}\n", bin_dir.display());
    fs::write(&usual, yaml).unwrap();
    assert_eq!(setup(None), used(usual.to_str().unwrap()));
}

#[test]
fn a_plan_that_stops_does_not_name_the_configuration_file() {
    let lab = three();
    lab.fail("key", "provider", "access denied");
    let apply = [&PIN[..], &["--yes"]].concat();
    for args in [&apply[..], &["--dry-run"]] {
        let (_, _, stderr) = lab.run(args);
        assert!(!stderr.contains("the configuration file"), "{stderr}");
    }
}

#[test]
fn a_dry_run_shows_the_plan_on_stdout_and_changes_nothing() {
    let lab = three();
    // --yes says nothing here, so it needs no account.
    let (code, stdout, stderr) = lab.run(&["--dry-run", "--yes", "--backend", "ec2"]);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(stdout.lines().count(), 4, "{stdout}");
    assert!(stdout.contains("create") && stderr.contains("nothing was changed"));
    assert_eq!(lab.asked(), ["setup-plan"]);
    let spec = &lab.requests()[0]["spec"];
    assert_eq!(spec["backends"], json!(["ec2"]));
    assert!(spec.get("account").is_none());

    let (code, stdout, stderr) = lab.run(&["--dry-run", "--json"]);
    assert_eq!(code, 0);
    let report: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(report["version"], "1");
    assert_eq!(report["data"]["result"], "planned");
    assert_eq!(report["data"]["dry_run"], true);
    let waiting = [("key", "not-started"), ("profile", "not-started")];
    assert_eq!(states(&report), waiting);
    assert!(stderr.contains("kleya-role"), "{stderr}");
}

#[test]
fn the_options_for_spaces_reach_the_provider() {
    let lab = three();
    let args = "--dry-run --space work --space play --space-region us-east-1 \
        --space-access my-bucket/team/work --space-access other/dev";
    let (code, _, stderr) = lab.run(&args.split_whitespace().collect::<Vec<_>>());
    assert_eq!(code, 0, "{stderr}");
    let spec = &lab.requests()[0]["spec"];
    assert_eq!(spec["spaces"], json!(["work", "play"]));
    assert_eq!(spec["space_region"], "us-east-1");
    let access = json!([
        {"bucket": "my-bucket", "prefix": "team/work"},
        {"bucket": "other", "prefix": "dev"},
    ]);
    assert_eq!(spec["space_access"], access);
}

#[test]
fn a_name_that_could_widen_a_policy_never_reaches_the_provider() {
    for args in [
        ["--space-access", "my-bucket"],
        ["--space-access", "my-bucket/"],
        ["--space-access", "my-bucket/*"],
        ["--space-access", "my-*/work"],
        ["--space-access", "my-bucket/w?rk"],
        ["--space-access", "my-bucket/${aws:username}"],
        ["--space-access", "my-bucket/wo\"rk"],
        ["--space-access", "s3://my-bucket/work"],
        ["--space", "*"],
        ["--space", "team/work"],
    ] {
        let lab = three();
        let (code, stdout, stderr) = lab.run(&args);
        assert_eq!((code, stdout.as_str()), (2, ""), "{args:?}: {stderr}");
        assert_eq!(lab.asked(), [] as [String; 0], "{args:?}");
    }
}

#[test]
fn a_plan_without_changes_asks_nothing() {
    let lab = Lab::new(&[step("key", "keep")]);
    let (code, stdout, stderr) = lab.run(&[]);
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains("nothing was changed"), "{stdout}");
    assert_eq!(lab.asked(), ["setup-plan"]);
}

#[test]
fn a_conflict_stops_everything() {
    let lab = Lab::new(&[step("key", "create"), step("role", "conflict")]);
    let args = [&PIN[..], &["--yes", "--json"]].concat();
    let (code, stdout, stderr) = lab.run(&args);
    assert_eq!(code, 2, "{stderr}");
    assert!(stderr.contains("conflict  thing  kleya-role  what role is for"));
    assert!(stderr.contains("the plan has 1 conflict"), "{stderr}");
    let report: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(report["data"]["result"], "conflict");
    assert_eq!(states(&report), [("key", "not-started")]);
    let (code, _, _) = lab.run(&["--dry-run"]);
    assert_eq!(code, 2);
    assert_eq!(lab.asked(), ["setup-plan", "setup-plan"]);
}

#[test]
fn yes_needs_a_pinned_account_and_nobody_can_be_asked_without_a_terminal() {
    let lab = three();
    let (code, stdout, stderr) = lab.run(&["--yes"]);
    assert_eq!((code, stdout.as_str()), (2, ""));
    assert!(stderr.contains("--account"), "{stderr}");
    assert_eq!(
        lab.asked(),
        [] as [String; 0],
        "the plugin is not even asked"
    );

    let (code, stdout, stderr) = lab.run(&["--json"]);
    assert_eq!(code, 2);
    assert!(stderr.contains("without a terminal"), "{stderr}");
    let report: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(report["data"]["result"], "planned");
    assert_eq!(lab.asked(), ["setup-plan"]);
}

#[test]
fn an_account_in_the_configuration_is_a_pin() {
    let lab = three();
    let config = fs::read_to_string(&lab.config).unwrap();
    fs::write(&lab.config, config + "account_id = \"111122223333\"\n").unwrap();
    let (code, _, stderr) = lab.run(&["--yes"]);
    assert_eq!(code, 0, "{stderr}");
    let (code, _, stderr) = lab.run(&["--yes", "--account", "444455556666"]);
    assert_eq!(code, 2);
    assert!(stderr.contains("444455556666"), "{stderr}");
    assert_eq!(lab.asked().len(), 3);
}

#[test]
fn a_failed_step_names_what_is_there_and_the_way_on() {
    for (code, exit) in [("provider", 70), ("conflict", 2)] {
        let lab = three();
        lab.fail("profile", code, "access denied");
        let args = [&PIN[..], &["--yes", "--json"]].concat();
        let (status, stdout, stderr) = lab.run(&args);
        assert_eq!(status, exit, "{stderr}");
        for part in [
            "[2/2] thing kleya-profile failed",
            "1 of 2 changes are made, and they stay",
            "node provider setup mock --account 111122223333 --yes --json",
            "access denied",
        ] {
            assert!(stderr.contains(part), "{part}: {stderr}");
        }
        let report: Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(report["data"]["result"], "failed");
        assert_eq!(states(&report), [("key", "done"), ("profile", "failed")]);
        let detail = report["data"]["outcomes"][1]["detail"].as_str().unwrap();
        assert!(detail.contains("access denied"), "{detail}");
    }
}

#[test]
fn without_a_plan_there_is_no_report() {
    let lab = three();
    lab.fail("plan", "config-invalid", "this provider has no setup");
    let (code, stdout, stderr) = lab.run(&["--json"]);
    assert_eq!((code, stdout.as_str()), (2, ""));
    assert!(stderr.contains("no setup"), "{stderr}");
}

#[test]
fn a_plugin_that_ends_during_a_step_leaves_it_open() {
    let lab = three();
    fs::write(lab.dir.path().join("key"), "no answer\n").unwrap();
    let args = [&PIN[..], &["--yes", "--json"]].concat();
    let (code, stdout, stderr) = lab.run(&args);
    assert_eq!(code, 74, "{stderr}");
    assert!(stderr.contains("may have been carried out all the same"));
    let report: Value = serde_json::from_str(&stdout).unwrap();
    let left = [("key", "pending"), ("profile", "not-started")];
    assert_eq!(states(&report), left);
}

#[tokio::test]
async fn on_a_terminal_only_a_new_yes_is_consent() {
    let question = "make 2 changes in 111122223333/lab-1 with provider 'mock'? [y/N]";
    for (typed, code) in [("y\n", 0), ("n\n", 10), ("\n", 10)] {
        let lab = three();
        // Hold the plan back, so that the first line is typed before the question.
        let wait = lab.dir.path().join("plan.wait");
        fs::write(&wait, "").unwrap();
        let mut command = lab.command(&["--json"]);
        command.stdout(Stdio::piped());
        let mut terminal = OnTerminal::start(command, "y\n");
        fs::remove_file(&wait).unwrap();
        terminal.wait_for(question).await;
        assert_eq!(lab.asked(), ["setup-plan"]);
        terminal.enter(typed);
        let (status, stdout, screen) = terminal.end().await;
        assert_eq!(status, code, "{screen}");
        let report: Value = serde_json::from_str(&stdout).unwrap();
        let (result, requests) = if code == 0 {
            ("done", 3)
        } else {
            ("declined", 1)
        };
        assert_eq!(report["data"]["result"], result);
        assert_eq!(lab.asked().len(), requests);
    }
}

#[tokio::test]
async fn an_interrupt_at_the_question_changes_nothing() {
    let lab = three();
    let mut command = lab.command(&["--json"]);
    command.stdout(Stdio::piped());
    let terminal = OnTerminal::start(command, "");
    terminal.wait_for("[y/N]").await;
    terminal.interrupt();
    let (status, stdout, screen) = terminal.end().await;
    assert_eq!(status, 130, "{screen}");
    let report: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(report["data"]["result"], "cancelled");
    assert_eq!(lab.asked(), ["setup-plan"]);
}

#[tokio::test]
async fn an_interrupt_during_a_step_starts_no_other() {
    let lab = three();
    let wait = lab.dir.path().join("profile.wait");
    fs::write(&wait, "").unwrap();
    let mut command = lab.command(&[&PIN[..], &["--yes", "--json"]].concat());
    command.stdout(Stdio::piped());
    let terminal = OnTerminal::start(command, "");
    let started = Instant::now();
    while lab.asked().len() < 3 {
        assert!(started.elapsed() < PATIENCE, "{}", terminal.screen());
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    terminal.interrupt();
    let (status, stdout, screen) = terminal.end().await;
    assert_eq!(status, 130, "{screen}");
    assert!(screen.contains("1 of 2 changes are made"), "{screen}");
    let report: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(report["data"]["result"], "cancelled");
    assert_eq!(states(&report), [("key", "done"), ("profile", "pending")]);
}

fn removable() -> Lab {
    Lab::new(&[
        step("policy", "delete"),
        step("role", "delete"),
        step("key", "keep"),
    ])
}

#[test]
fn a_teardown_removes_in_order_and_names_what_stays() {
    let lab = removable();
    let (code, stdout, stderr) = lab.tear_down(&[&PIN[..], &["--yes"]].concat());
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(
        stdout,
        "teardown of provider 'mock' in 111122223333/lab-1: 2 resources removed\n"
    );
    for part in [
        "teardown of provider 'mock' in 111122223333/lab-1, as operator",
        "  delete  thing  kleya-policy  what policy is for",
        "  keep    thing  kleya-key     what key is for",
        "[1/2] delete thing kleya-policy: done",
        "[2/2] delete thing kleya-role: done",
        "not removed: thing kleya-key: what key is for",
        "then run: kleya launch",
    ] {
        assert!(stderr.contains(part), "{part}: {stderr}");
    }
    assert_eq!(lab.asked(), ["setup-plan", "policy", "role"]);
    let spec = &lab.requests()[0]["spec"];
    // Its lines on what to do next have nothing for that file.
    assert!(!stderr.contains("the configuration file"), "{stderr}");
    assert_eq!(spec["direction"], "teardown");
    assert_eq!(spec["account"], PIN[1]);
    // --yes stands for neither.
    assert_eq!(spec["delete_enrollment_key"], false);
    assert!(spec.get("delete_space_bucket").is_none(), "{spec}");
}

#[test]
fn the_options_of_a_teardown_reach_the_provider() {
    let lab = removable();
    let args = ["--dry-run", "--json", "--delete-enrollment-key"];
    let bucket = ["--delete-space-bucket", "kleya-spaces-lab-1-0123456789ab"];
    let (code, stdout, stderr) = lab.tear_down(&[&args[..], &bucket].concat());
    assert_eq!(code, 0, "{stderr}");
    let report: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(report["data"]["direction"], "teardown");
    assert_eq!(report["data"]["result"], "planned");
    let spec = &lab.requests()[0]["spec"];
    assert_eq!(spec["delete_enrollment_key"], true);
    assert_eq!(spec["delete_space_bucket"], bucket[1]);
    assert_eq!(lab.asked(), ["setup-plan"]);

    let (code, _, stderr) = lab.tear_down(&["--dry-run", "--space-access", "my-bucket/work"]);
    assert_eq!(code, 0, "{stderr}");
    let access = json!([{"bucket": "my-bucket", "prefix": "work"}]);
    assert_eq!(lab.requests()[1]["spec"]["space_access"], access);
}

#[test]
fn a_teardown_that_is_unclear_never_reaches_the_provider() {
    let access = ["--space-access", "my-bucket/work"];
    for args in [
        [&access[..], &["--delete-enrollment-key"]].concat(),
        [&access[..], &["--delete-space-bucket", "my-bucket"]].concat(),
        vec!["--space-access", "my-bucket"],
        vec!["--space-access", "my-bucket/*"],
        vec!["--delete-space-bucket", "*"],
        vec!["--delete-space-bucket", "a/b"],
        vec!["--delete-space-bucket"],
        vec!["--space", "work"],
        vec!["--backend", "ec2"],
        vec!["--yes"],
    ] {
        let lab = removable();
        let (code, stdout, stderr) = lab.tear_down(&args);
        assert_eq!((code, stdout.as_str()), (2, ""), "{args:?}: {stderr}");
        assert_eq!(lab.asked(), [] as [String; 0], "{args:?}");
    }
}

#[test]
fn a_provider_cannot_delete_in_a_setup_or_make_something_in_a_teardown() {
    let (code, stdout, stderr) = removable().run(&[&PIN[..], &["--yes"]].concat());
    assert_eq!((code, stdout.as_str()), (2, ""), "{stderr}");
    assert!(
        stderr.contains("would delete kleya-policy in a setup"),
        "{stderr}"
    );
    let lab = three();
    let (code, _, stderr) = lab.tear_down(&[&PIN[..], &["--yes"]].concat());
    assert_eq!(code, 2, "{stderr}");
    assert_eq!(lab.asked(), ["setup-plan"]);
}

#[test]
fn a_teardown_that_fails_says_what_is_gone_and_how_to_go_on() {
    let lab = removable();
    lab.fail("role", "provider", "access denied");
    let args = [&PIN[..], &["--yes", "--json", "--delete-enrollment-key"]].concat();
    let (code, stdout, stderr) = lab.tear_down(&args);
    assert_eq!(code, 70, "{stderr}");
    for part in [
        "[2/2] thing kleya-role failed",
        "1 of 2 resources are removed",
        "node provider teardown mock --delete-enrollment-key --account 111122223333 --yes --json",
    ] {
        assert!(stderr.contains(part), "{part}: {stderr}");
    }
    assert!(
        !stderr.contains("not removed:"),
        "only at the end: {stderr}"
    );
    // The next plan has no trace of what is gone.
    assert!(stderr.contains("then run: kleya launch"), "{stderr}");
    let report: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(states(&report), [("policy", "done"), ("role", "failed")]);

    let lab = removable();
    lab.fail("policy", "provider", "access denied");
    let (_, _, stderr) = lab.tear_down(&[&PIN[..], &["--yes"]].concat());
    let back = stderr.contains("then run: kleya launch");
    assert!(!back, "nothing is gone: {stderr}");
}

/// The provider may have removed it before its answer was lost, and no later plan would show it.
#[test]
fn a_first_step_without_an_answer_names_the_way_back() {
    let lab = removable();
    // The plugin ends instead of an answer.
    let script = PLUGIN
        .replace("$DIR", lab.dir.path().to_str().unwrap())
        .replace("  sed ", "  [ -e \"$answer\" ] || exit 0\n  sed ");
    write_exec(&lab.dir.path().join("bin/kleya-node-mock"), &script);
    fs::remove_file(lab.dir.path().join("policy")).unwrap();
    let (code, _, stderr) = lab.tear_down(&[&PIN[..], &["--yes"]].concat());
    assert_eq!(code, 74, "{stderr}");
    assert!(stderr.contains("0 of 2 resources are removed"), "{stderr}");
    assert!(stderr.contains("then run: kleya launch"), "{stderr}");
}

#[test]
fn a_teardown_with_nothing_left_asks_nothing() {
    let lab = Lab::new(&[step("key", "keep")]);
    let (code, stdout, stderr) = lab.tear_down(&[]);
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains("there was nothing to remove"), "{stdout}");
    assert!(stderr.contains("not removed: thing kleya-key"), "{stderr}");
}

#[tokio::test]
async fn a_teardown_asks_with_its_verb_place_and_count() {
    for (typed, code, requests) in [("n\n", 10, 1), ("y\n", 0, 3)] {
        let lab = removable();
        let terminal = OnTerminal::start(lab.command_to("teardown", &[]), "");
        terminal
            .wait_for("remove 2 resources in 111122223333/lab-1 with provider 'mock'? [y/N]")
            .await;
        let mut terminal = terminal;
        terminal.enter(typed);
        let (status, _, screen) = terminal.end().await;
        assert_eq!(status, code, "{screen}");
        assert_eq!(lab.asked().len(), requests);
    }
}

/// Ends a step that is interrupted as `kleya-node-aws` does: first the answer to `cancel`, then
/// that to the step.
const INTERRUPTED: &str = r#"
while IFS= read -r line; do
  printf '%s\n' "$line" >> "$DIR/requests"
  case "$line" in
    *'"setup-plan"'*) sed 's/ID/1/' "$DIR/plan" ;;
    *'"setup-step"'*) ;;
    *'"cancel"'*)
      echo '{"kind":"ok","id":3}'
      sed 's/ID/2/' "$DIR/key"
      ;;
  esac
done
"#;

#[tokio::test]
async fn what_the_provider_says_about_an_interrupted_step_is_shown() {
    let lab = three();
    let script = INTERRUPTED.replace("$DIR", lab.dir.path().to_str().unwrap());
    write_exec(&lab.dir.path().join("bin/kleya-node-mock"), &script);
    lab.fail("key", "cancelled", "the spare key-2 costs money");
    let mut command = lab.command(&[&PIN[..], &["--yes", "--json"]].concat());
    command.stdout(Stdio::piped());
    let terminal = OnTerminal::start(command, "");
    let started = Instant::now();
    while lab.asked().len() < 2 {
        assert!(started.elapsed() < PATIENCE, "{}", terminal.screen());
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    terminal.interrupt();
    let (status, stdout, screen) = terminal.end().await;
    assert_eq!(status, 130, "{screen}");
    let words = screen.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(words.contains("the spare key-2 costs money"), "{screen}");
    let report: Value = serde_json::from_str(&stdout).unwrap();
    let left = [("key", "pending"), ("profile", "not-started")];
    assert_eq!(states(&report), left);
}
