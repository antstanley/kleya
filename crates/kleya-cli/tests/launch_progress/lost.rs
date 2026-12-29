//! What a command says of a Node whose connection it has lost, if the provider knows more.

use super::{hex, rename_paired, serve, Host, Script, SOON};
use crate::write_exec;
use kleya_cli::bindings::BindingStore;
use kleya_core::PluginName;
use node_core::NodeFrame;
use serde_json::json;
use std::{
    fs,
    process::Stdio,
    sync::{Arc, Mutex},
};

/// A Node that closes the session if it does not `configure`.
fn ready(configures: bool) -> Script {
    let mut script = Script::new([NodeFrame::ready()]);
    script.configures = configures;
    script
}

/// Run `kleya node configure` on the Node of `script`. Its provider answers `described`. Returns the
/// exit code, stderr and how often the provider was run.
async fn configure(
    script: Script,
    provider: &str,
    described: &serde_json::Value,
) -> (Option<i32>, String, usize) {
    let host = Host::new();
    rename_paired(&host);
    let store = BindingStore::open_at(host.tmp.path().join("bindings")).unwrap();
    let mut binding = store.resolve("new").unwrap().unwrap();
    binding.provider = PluginName::new(provider).unwrap();
    store.save(&binding, Some("new")).unwrap();
    let asked = host.tmp.path().join("asked");
    let plugin = format!(
        "echo run >> '{}'\nread -r line\necho '{described}'\nread -r line",
        asked.display()
    );
    write_exec(
        &host.bin_dir.join(format!("kleya-node-{provider}")),
        &plugin,
    );

    let (stdout, machine) = (host.tmp.path().join("out"), host.tmp.path().join("m.json"));
    fs::write(&stdout, "").unwrap();
    fs::write(
        &machine,
        json!({"version": 1, "env": {"A": hex("1")}}).to_string(),
    )
    .unwrap();
    let mut command = host.command(&["node", "configure", "new"]);
    command.arg(&machine).stdout(Stdio::null());
    command.stderr(Stdio::piped());
    let kleyad = serve(&host, Arc::new(Mutex::new(script)), stdout);
    let child = tokio::process::Command::from(command).spawn().unwrap();
    let done = tokio::select! {
        done = tokio::time::timeout(SOON, child.wait_with_output()) => done.unwrap().unwrap(),
        () = kleyad => unreachable!(),
    };
    let runs = fs::read_to_string(asked).map_or(0, |text| text.lines().count());
    let stderr = String::from_utf8(done.stderr).unwrap();
    (done.status.code(), stderr, runs)
}

fn node(state: &str, reclaimed: bool) -> serde_json::Value {
    let mut node = json!({
        "provider": "mock", "scope": "lab", "node_id": "new-1", "name": "new", "state": state,
        "managed": true, "backend": "metal", "node_kind": "bare-metal",
    });
    if reclaimed {
        node["reclaimed"] = true.into();
    }
    json!({"kind": "node", "id": 1, "node": node})
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_node_is_called_what_its_provider_says() {
    const LOST: &str = "the connection to Node 'new' ended before it answered";
    const SPOT: &str = "because the provider has taken its spot capacity back";
    const GUESS: &str = "may have restarted there";
    for (state, reclaimed, told) in [
        (
            "terminated",
            true,
            "mock says that the Node was terminated, ",
        ),
        (
            "terminating",
            false,
            "mock says that the Node is being terminated",
        ),
        ("stopped", false, "mock says that the Node was stopped"),
        ("running", false, GUESS),
    ] {
        let (code, stderr, runs) = configure(ready(false), "mock", &node(state, reclaimed)).await;
        assert_eq!((code, runs), (Some(74), 1), "{stderr}");
        assert!(stderr.contains(LOST) && stderr.contains(told), "{stderr}");
        assert_eq!(stderr.contains(SPOT), reclaimed, "{stderr}");
        assert_eq!(stderr.contains(GUESS), state == "running", "{stderr}");
    }
    // An answer about another Node says nothing about this one.
    let mut other = node("terminated", false);
    other["node"]["node_id"] = "new-2".into();
    let (code, stderr, runs) = configure(ready(false), "mock", &other).await;
    assert_eq!((code, runs), (Some(74), 1), "{stderr}");
    assert!(stderr.contains(GUESS), "{stderr}");
    let unknown = json!({"kind": "error", "id": 1, "code": "provider", "message": "no login"});
    let (code, stderr, runs) = configure(ready(false), "mock", &unknown).await;
    assert_eq!((code, runs), (Some(74), 1), "{stderr}");
    assert!(
        stderr.contains(GUESS) && !stderr.contains("no login"),
        "{stderr}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_provider_is_asked_only_about_a_node_of_its_own_that_was_lost() {
    let gone = node("terminated", true);
    let (code, stderr, runs) = configure(ready(true), "mock", &gone).await;
    assert_eq!((code, runs), (Some(0), 0), "{stderr}");
    let (code, stderr, runs) = configure(ready(false), "manual", &gone).await;
    assert_eq!((code, runs), (Some(74), 0), "{stderr}");
}

/// A Node can also go away while the session is opened.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_is_lost_before_it_is_ready_is_named_as_well() {
    let gone = node("terminated", true);
    let (code, stderr, runs) = configure(Script::new([]), "mock", &gone).await;
    assert_eq!((code, runs), (Some(74), 1), "{stderr}");
    let told = "the connection to Node 'new' ended before it answered: mock says that the Node \
                was terminated, because";
    assert!(stderr.contains(told), "{stderr}");
    let (_, stderr, runs) = configure(Script::new([]), "manual", &gone).await;
    assert_eq!(runs, 0, "{stderr}");
    assert!(
        stderr.contains("may have restarted there") && !stderr.contains("eof"),
        "{stderr}"
    );
}
