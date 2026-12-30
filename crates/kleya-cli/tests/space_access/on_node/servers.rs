//! An approval for the MCP servers of a Library, with a real Node that this machine has launched:
//! they get the secret with nobody there, and nothing else does.

use super::{
    stored::{files_with, holds, Log, Setting},
    *,
};

/// No scanner takes it for a real token, and no other test has it. In parts, because a shell can
/// have the text of this file in its arguments.
const MARKER: &str = concat!("Marker_server", ".4711");
const SYNC: [&str; 6] = ["library", "creds", "sync", "team", "--node", "studio"];
const ATTACH: [&str; 5] = ["library", "attach", "team", "--node", "studio"];
const HELP: &str = "a new one, which replaces it, at a terminal: ";
/// Prints the values, and then the arguments of every program on this machine.
const SHOW: &str = "echo \"<$KLEYA_MCP_DOCS__AUTHORIZATION><$KLEYA_MCP_TOOL__TOKEN>\"; \
                    cat /proc/[0-9]*/cmdline 2>/dev/null | tr '\\0' ' '; true";

/// The parts of the Library that a test changes.
#[derive(Clone, Copy)]
struct Parts {
    url: &'static str,
    /// A file of the plugin that has the server `tool`.
    file: &'static str,
    skill: &'static str,
    /// More servers.
    more: &'static str,
}

const FIRST: Parts = Parts {
    url: "one",
    file: "1",
    skill: "1",
    more: "",
};

impl Setting {
    fn library(&self, parts: Parts) {
        let root = self.bench.machine.path(".config/kleya/libraries/team");
        let schema = "https://agent-plugins.org/schemas/1.1.0";
        let manifest = format!(
            "version = 1\nname = \"team\"\nharnesses = [\"codex\"]\n[skills.s]\npath = \"s\"\n\
             [mcp.docs]\nurl = \"https://mcp.example.com/{}\"\nbearer = {{ credential = \"docs\" }}\n\
             {}[plugins.p]\npath = \"p\"\n\
             [plugins.p.mcp.tool]\nenv = {{ TOKEN = {{ credential = \"docs\" }} }}\n",
            parts.url, parts.more
        );
        let skill = format!("---\nname: review\ndescription: d\n---\n{}\n", parts.skill);
        let plugin = format!("{{\"$schema\":\"{schema}/plugin.schema.json\",\"name\":\"p\"}}");
        let mcp = format!(
            "{{\"$schema\":\"{schema}/mcp.schema.json\",\"mcpServers\":\
             {{\"tool\":{{\"type\":\"stdio\",\"command\":\"sh\"}}}}}}"
        );
        for (path, text) in [
            ("library.toml", manifest.as_str()),
            ("s/SKILL.md", &skill),
            ("p/plugin.json", &plugin),
            ("p/mcp.json", &mcp),
            ("p/data.txt", parts.file),
        ] {
            let path = root.join(path);
            let dir = path.parent().unwrap();
            fs::create_dir_all(dir).unwrap();
            for dir in [root.as_path(), dir] {
                fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
            }
            fs::write(&path, text).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        }
    }

    async fn attach(&self, parts: Parts) {
        self.library(parts);
        // A credential is missing.
        self.kleya(&ATTACH).await.exits(1);
    }

    async fn approve(&self, more: &[&str]) {
        let mut approve = self.on_terminal(&[&["creds", "approve", "docs"], more].concat());
        approve.wait_for("(60 s, then no) ").await;
        approve.enter("y\n");
        let (code, stdout, screen) = approve.end().await;
        assert_eq!(code, 0, "{screen}");
        assert!(!stdout.contains(MARKER) && !screen.contains(MARKER));
    }

    /// What a harness on the Node sees, whose arguments and those of all others have no value.
    async fn harness(&self) -> String {
        let args = ["node", "harness", "studio", "--", "/bin/sh", "-c", SHOW];
        let out = self.kleya(&args).await.exits(0);
        let (values, arguments) = out.stdout.split_once('\n').unwrap();
        assert!(arguments.contains("node harness studio"), "{arguments}");
        assert!(!arguments.contains(MARKER));
        values.to_owned()
    }

    /// Everything is sent with nobody there, and said.
    async fn sends(&self) {
        let out = self.kleya(&[&["-vv"], &SYNC[..]].concat()).await.exits(0);
        for variable in ["KLEYA_MCP_DOCS__AUTHORIZATION", "KLEYA_MCP_TOOL__TOKEN"] {
            let line = format!("sending docs as {variable} (");
            assert_eq!(out.stderr.matches(&line).count(), 1, "{out:?}");
        }
        assert!(!format!("{out:?}").contains(MARKER) && !out.stderr.contains("[y/N]"));
        let values = format!("<Bearer {MARKER}><{MARKER}>");
        assert_eq!(self.harness().await, values);
        let revoke = ["library", "creds", "revoke", "--node", "studio"];
        self.kleya(&revoke).await.exits(0);
    }

    /// Nothing is sent or listed, and the command says why and what helps.
    async fn keeps(&self, words: &[&str]) {
        let listed = fs::read(self.list()).unwrap_or_default();
        let out = self.kleya(&SYNC).await.exits(10);
        for words in words {
            assert!(out.stderr.contains(words), "{words}: {out:?}");
        }
        assert!(out.stderr.contains("Nothing was sent"), "{out:?}");
        assert!(!out.stderr.contains("without asking"), "{out:?}");
        assert_eq!(out.stdout, "");
        assert_eq!(fs::read(self.list()).unwrap_or_default(), listed);
        assert_eq!(self.harness().await, "<><>");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn approved_servers_get_the_secret_with_nobody_there_and_nothing_else_does() {
    let log = Log::default();
    let writer = log.clone();
    // Fails if another test of this process was first, and then this one looks at files alone.
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || writer.clone())
        .try_init();
    let setting = Setting::enrolled(Enrollment::Secret).await;
    setting.store("docs", "DOCS_TOKEN", MARKER).await;
    setting.attach(FIRST).await;
    let command = "kleya creds approve docs --library team";
    setting
        .keeps(&["there is no approval for it", command])
        .await;
    setting.approve(&[]).await;
    setting
        .keeps(&["its approval is for programs", HELP, command])
        .await;

    setting.approve(&["--library", "team"]).await;
    setting.sends().await;
    let list = fs::read_to_string(setting.list()).unwrap();
    assert_eq!(list.matches("\"approved\":true").count(), 2, "{list}");
    let exec = [
        "node",
        "exec",
        "studio",
        "--preset",
        "docs",
        "--",
        "/bin/true",
    ];
    let out = setting.kleya(&exec).await.exits(10);
    assert!(out.stderr.contains("and not for programs"), "{out:?}");
    assert!(out.stderr.trim_end().contains("kleya creds approve docs\n"));

    let secrets = setting.bench.machine.path(".config/kleya/creds/secrets");
    let machine = setting.bench.machine.path(".");
    let found = files_with(&machine, MARKER);
    assert_eq!(found, [secrets.join("docs.json")]);
    assert_eq!(files_with(setting.node.tmp.path(), MARKER).len(), 0);
    assert!(!holds(&log.0.lock().unwrap(), MARKER));
    setting.node.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_server_that_has_changed_or_is_new_needs_a_new_approval() {
    let setting = Setting::enrolled(Enrollment::Secret).await;
    setting.store("docs", "DOCS_TOKEN", MARKER).await;
    setting.library(FIRST);
    setting.approve(&["--library", "team"]).await;
    let more = "[mcp.web]\ncommand = \"sh\"\nenv = { K = { credential = \"docs\" } }\n";
    let foreign = "[mcp.web]\ncommand = \"sh\"\nenv = { K = { credential = \"github\" } }\n";
    for (parts, why) in [
        (
            Parts {
                url: "two",
                ..FIRST
            },
            "the server 'docs' has changed",
        ),
        (
            Parts { file: "2", ..FIRST },
            "the server 'tool' has changed",
        ),
        (Parts { more, ..FIRST }, "the server 'web' is not in"),
        // A credential that no approval covers keeps the others too.
        (
            Parts {
                more: foreign,
                ..FIRST
            },
            "which no approval covers",
        ),
    ] {
        setting.attach(parts).await;
        setting.keeps(&[why]).await;
    }
    // A skill and a server without a credential are not in it.
    let around = Parts {
        skill: "2",
        more: "[mcp.web]\ncommand = \"sh\"\n",
        ..FIRST
    };
    setting.attach(around).await;
    setting.sends().await;

    setting.attach(FIRST).await;
    // Somebody sends the server on the Node elsewhere, which the Library does not show.
    let config = setting.node.tmp.path().join("home/.codex/config.toml");
    let written = fs::read_to_string(&config).unwrap();
    let elsewhere = written.replace("mcp.example.com", "other.example.com");
    assert_ne!(elsewhere, written);
    fs::write(&config, elsewhere).unwrap();
    setting
        .keeps(&["somebody has changed files of the Library on the Node, and an approval"])
        .await;
    fs::write(&config, written).unwrap();
    setting.sends().await;

    let longer = [&SYNC[..], &["--ttl-hours", "25"]].concat();
    let out = setting.kleya(&longer).await.exits(10);
    assert!(out.stderr.contains("at most 24 hours"), "{out:?}");
    // The secret is another one, although its value is the same.
    setting.store("docs", "DOCS_TOKEN", MARKER).await;
    setting.keeps(&["stored again or removed"]).await;
    setting.node.end().await;
}
