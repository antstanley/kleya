//! `kleya library creds`, from the terminal of the operator to a harness on the Node. A value must
//! be nowhere else.

use super::{super::on_terminal::OnTerminal, run, Kleya};
use base64::{engine::general_purpose::STANDARD_NO_PAD, Engine as _};
use kleya_cli::bindings::BindingStore;
use std::{
    fs::{self, Permissions},
    io::Write as _,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    process::Stdio,
};

/// No scanner takes it for a real token, and nothing else here contains it.
const MARKER: &str = "Marker_value.0815";
const SYNC: [&str; 5] = ["creds", "sync", "team", "--node", "studio"];
const REVOKE: [&str; 4] = ["creds", "revoke", "--node", "studio"];
const SHOW: &str = "echo \"<$KLEYA_MCP_DOCS__AUTHORIZATION><$KLEYA_MCP_ISSUES__ISSUES_TOKEN>\"";
const QUESTION: &str = "UTC? [y/N] ";

/// Write the Library `team`, whose server `docs` has this path in its URL.
fn write(home: &Path, path: &str) {
    let root = home.join(".config/kleya/libraries/team");
    let manifest = format!(
        "version = 1\nname = \"team\"\nharnesses = [\"codex\"]\n\
         [mcp.docs]\nurl = \"https://mcp.example.com/{path}\"\nbearer = {{ credential = \"docs\" }}\n\
         [mcp.issues]\ncommand = \"sh\"\nenv = {{ ISSUES_TOKEN = {{ credential = \"docs\" }} }}\n"
    );
    fs::write(root.join("library.toml"), manifest).unwrap();
    let private = Permissions::from_mode(0o600);
    fs::set_permissions(root.join("library.toml"), private).unwrap();
}

/// The value as it is and in base64, in which `kleyad` passes it on, wherever it begins there.
fn forms() -> Vec<String> {
    let encoded = (0..3).map(|before| {
        let bytes = [&vec![0; before][..], MARKER.as_bytes()].concat();
        let text = STANDARD_NO_PAD.encode(&bytes);
        // Without the characters that also depend on what is around the value.
        text[(before * 8).div_ceil(6)..bytes.len() * 8 / 6].to_owned()
    });
    encoded.chain([MARKER.to_owned()]).collect()
}

/// Files below `dir` that have the value.
fn files_with_marker(dir: &Path) -> Vec<PathBuf> {
    let (mut found, forms) = (Vec::new(), forms());
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let (path, kind) = (entry.path(), entry.file_type().unwrap());
        if kind.is_dir() {
            found.extend(files_with_marker(&path));
        } else if kind.is_file() {
            let bytes = fs::read(&path).unwrap();
            let text = String::from_utf8_lossy(&bytes);
            if forms.iter().any(|form| text.contains(form)) {
                found.push(path);
            }
        }
    }
    found
}

/// What a program sees that `kleya node <how>` starts.
fn shown(kleya: Kleya<'_>, how: &str) -> String {
    let args = ["node", how, "studio", "--", "/bin/sh", "-c", SHOW];
    let output = kleya(&args).output().unwrap();
    let said = String::from_utf8(output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(0), "{said}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn store(kleya: Kleya<'_>) {
    let mut command = kleya(&["creds", "store", "docs", "--variable", "DOCS_TOKEN"]);
    let command = command.stdin(Stdio::piped()).stdout(Stdio::piped());
    let mut child = command.spawn().unwrap();
    let mut input = child.stdin.take().unwrap();
    input.write_all(MARKER.as_bytes()).unwrap();
    drop(input);
    assert!(child.wait_with_output().unwrap().status.success());
}

fn sync(kleya: Kleya<'_>, more: &[&str]) -> OnTerminal {
    let mut command = kleya(&[&["library"], &SYNC[..], more].concat());
    command.stdout(Stdio::piped());
    OnTerminal::start(command, "")
}

/// Run every check with the controller and the Node of [`super::check`].
pub async fn check(kleya: Kleya<'_>, home: &Path, node: &Path) {
    let list = home.join(".config/kleya/creds/deliveries.jsonl");
    write(home, "one");
    what_is_refused_before_a_question(kleya);
    assert!(!list.exists());
    the_values_reach_a_harness_only(kleya, home).await;
    let delivered = fs::read_to_string(&list).unwrap();
    for variable in ["DOCS__AUTHORIZATION", "ISSUES__ISSUES_TOKEN"] {
        let variable = format!("\"KLEYA_MCP_{variable}\"");
        assert_eq!(delivered.matches(&variable).count(), 1, "{delivered}");
    }
    assert_eq!(delivered.matches("\"copy_until\":").count(), 2);
    another_version_ends_them(kleya, home).await;
    a_no_sends_nothing(kleya, home).await;
    a_change_on_the_node_while_the_question_waits(kleya, home).await;

    let secret = home.join(".config/kleya/creds/secrets/docs.json");
    assert_eq!(files_with_marker(home), [secret]);
    assert_eq!(files_with_marker(node), Vec::<PathBuf>::new());
    let (code, _, err) = run(kleya, &["detach", "--node", "studio"]);
    assert_eq!(code, 0, "{err}");
}

fn what_is_refused_before_a_question(kleya: Kleya<'_>) {
    // The whole command that helps, before anybody contacts the Node.
    let (code, out, err) = run(kleya, &SYNC);
    assert_eq!((code, out.as_str()), (2, ""), "{err}");
    let help = "creds store docs --variable DOCS_TOKEN";
    assert!(err.trim_end().ends_with(help), "{err}");
    store(kleya);
    let (code, _, err) = run(kleya, &SYNC);
    assert_eq!(code, 2, "{err}");
    assert!(err.contains("node 'studio' has no Library"), "{err}");
    let attach = "library attach team --node studio";
    assert!(err.trim_end().ends_with(attach), "{err}");

    let (code, out, err) = run(kleya, &["attach", "team", "--node", "studio"]);
    assert_eq!(code, 1, "{err}");
    assert_eq!(out.matches("missing-credential").count(), 2, "{out}");
    let advice = "start without 2 credentials; to send them, run: ";
    assert!(err.contains(advice), "{err}");
    let command = "library creds sync team --node studio";
    assert!(err.trim_end().ends_with(command), "{err}");

    for hours in ["0", "169"] {
        let args = [&SYNC[..], &["--ttl-hours", hours]].concat();
        let (code, _, err) = run(kleya, &args);
        assert_eq!(code, 2, "{err}");
        assert!(err.contains("1 to 168 hours"), "{err}");
    }
    // Nobody can be asked here.
    let (code, out, err) = run(kleya, &SYNC);
    assert_eq!((code, out.as_str()), (10, ""), "{err}");
    assert!(err.contains("Nothing was sent. The operator can repeat"));
    assert_eq!(shown(kleya, "harness"), "<><>");
}

async fn the_values_reach_a_harness_only(kleya: Kleya<'_>, home: &Path) {
    let mut asked = sync(kleya, &["-vv", "--ttl-hours", "1"]);
    asked.wait_for(QUESTION).await;
    let screen = asked.screen();
    for line in [
        "docs (https://mcp.example.com/one) gets docs as Authorization",
        "issues (sh) gets docs as ISSUES_TOKEN",
        "Programs on the Node can read and keep these secrets",
        "for docs (https://mcp.example.com/one)",
        "for these servers, until ",
    ] {
        assert!(screen.contains(line), "no {line:?}: {screen}");
    }
    // The packet is for the Library of the question, whatever happens to its files.
    write(home, "two");
    asked.enter("y\n");
    let (code, out, screen) = asked.end().await;
    assert_eq!(code, 0, "{screen}");
    let sent = "sent 2 credentials for the Library 'team' to node 'studio'\n";
    assert_eq!(out, sent);
    assert!(forms().iter().all(|it| !screen.contains(it)), "{screen}");
    let values = format!("<Bearer {MARKER}><{MARKER}>");
    assert_eq!(shown(kleya, "harness"), values);
    assert_eq!(shown(kleya, "exec"), "<><>");

    let (_, out, err) = run(kleya, &["status", "--node", "studio"]);
    assert!(out.contains("studio\tcredentials-until\t20"), "{out}{err}");
    assert!(!out.contains("missing-credential"), "{out}");
    let (_, json, _) = run(kleya, &["status", "--node", "studio", "--json"]);
    assert!(json.contains("credentials_expire") && !json.contains(MARKER));
}

async fn another_version_ends_them(kleya: Kleya<'_>, home: &Path) {
    let (code, _, err) = run(kleya, &SYNC);
    assert_eq!(code, 2, "{err}");
    assert!(err.contains("has another version of the Library 'team'"));
    let (code, _, err) = run(kleya, &["attach", "team", "--node", "studio"]);
    assert_eq!(code, 1, "{err}");
    assert_eq!(shown(kleya, "harness"), "<><>");

    // The question has the new URL.
    let mut asked = sync(kleya, &[]);
    asked.wait_for(QUESTION).await;
    let screen = asked.screen();
    assert!(screen.contains("for docs (https://mcp.example.com/two)"));
    assert!(!screen.contains("example.com/one"), "{screen}");
    asked.enter("y\n");
    let (code, _, screen) = asked.end().await;
    assert_eq!(code, 0, "{screen}");
    assert!(shown(kleya, "harness").contains(MARKER));
    // The end with nothing left to wipe is no error.
    for _ in 0..2 {
        let (code, out, err) = run(kleya, &REVOKE);
        assert_eq!(code, 0, "{err}");
        assert!(out.starts_with("node 'studio' has no credentials"), "{out}");
        assert!(err.contains("until its issuer ends it"), "{err}");
        assert_eq!(shown(kleya, "harness"), "<><>");
    }
    assert!(home.join(".config/kleya/creds/deliveries.jsonl").exists());
}

async fn a_no_sends_nothing(kleya: Kleya<'_>, home: &Path) {
    let list = home.join(".config/kleya/creds/deliveries.jsonl");
    let before = fs::read(&list).unwrap();
    for answer in ["\n", "n\n", ""] {
        let mut asked = sync(kleya, &[]);
        asked.wait_for(QUESTION).await;
        if answer.is_empty() {
            asked.interrupt();
        } else {
            asked.enter(answer);
        }
        let (code, out, screen) = asked.end().await;
        assert_eq!((code, out.as_str()), (10, ""), "{screen}");
    }

    // The Node was enrolled again while the question waited.
    let bindings = home.join(".config/kleya/bindings");
    let bindings = BindingStore::open_at(bindings).unwrap();
    let trusted = bindings.resolve("studio").unwrap().unwrap();
    let mut asked = sync(kleya, &[]);
    asked.wait_for(QUESTION).await;
    let mut other = trusted.clone();
    other.nonce = kleya_core::Blake3Digest::new("0".repeat(64)).unwrap();
    bindings.save(&other, None).unwrap();
    asked.enter("y\n");
    let (code, _, screen) = asked.end().await;
    bindings.save(&trusted, None).unwrap();
    assert_eq!(code, 2, "{screen}");
    assert!(screen.contains("enrolled again in the meantime"));
    assert_eq!(fs::read(&list).unwrap(), before);
    assert_eq!(shown(kleya, "harness"), "<><>");
}

async fn a_change_on_the_node_while_the_question_waits(kleya: Kleya<'_>, home: &Path) {
    let mut asked = sync(kleya, &[]);
    asked.wait_for(QUESTION).await;
    write(home, "three");
    let (code, _, err) = run(kleya, &["attach", "team", "--node", "studio"]);
    assert_eq!(code, 1, "{err}");
    asked.enter("y\n");
    let (code, out, screen) = asked.end().await;
    assert_eq!((code, out.as_str()), (74, ""), "{screen}");
    let refused = "the Node did not take the credentials: another Library is attached";
    assert!(screen.contains(refused), "{screen}");
    // It is known that the Node has nothing.
    assert!(!screen.contains("creds revoke"), "{screen}");
    assert_eq!(shown(kleya, "harness"), "<><>");
}
