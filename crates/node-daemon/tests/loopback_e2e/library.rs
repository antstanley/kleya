//! Requests about the Library of a Node, over the real transport.

use super::*;
use kleya_core::Blake3Digest;
use library_store::{HomeLock, Locking};
use node_core::library::{
    assemble, Library, LibraryFile, LibraryItemState, LibraryLabel, LibraryOutcome, LibraryPayload,
    LibraryReport, LibrarySources, LibraryTree,
};
use std::path::{Path, PathBuf};

const CONFIG: &str = "# mine\nmodel = \"x\"\n";

/// A Node with its two daemons, and the host that controls it.
struct Loopback {
    _root: tempfile::TempDir,
    home: PathBuf,
    state: PathBuf,
    node: iroh::Endpoint,
    controller: iroh::Endpoint,
    _paired: (CoreRegistration, iroh::endpoint::Connection),
    cancel: CancellationToken,
}

type Session = (
    iroh::endpoint::Connection,
    iroh::endpoint::SendStream,
    iroh::endpoint::RecvStream,
);

impl Loopback {
    async fn start() -> Self {
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let (home, state) = (root.path().join("home"), root.path().join("state"));
        fs::create_dir_all(home.join(".codex")).unwrap();
        fs::write(home.join(".codex/config.toml"), CONFIG).unwrap();
        let id = Arc::new(HostIdentity::generate_ephemeral().unwrap());
        let node = bind_peer(&id).await;
        let router = BusRouter::new(node.clone(), id, LOCAL_REVISION.into());
        let router = Arc::new(router);
        let server = BusServer::bind(&root.path().join("run"), Arc::clone(&router), None).unwrap();
        let cancel = CancellationToken::new();
        let options = NodeDaemonOptions {
            readiness: NodeReadinessProbe::Immediate,
            state_dir: state.clone(),
            home_dir: home.clone(),
            kleyad_socket: Some(server.control_socket_path()),
            run_dir: None,
            system_node: false,
            helper: Some(env!("CARGO_BIN_EXE_kleya-noded").into()),
            task_starter: node_daemon::tasks::launch::TaskStarter::Process(
                env!("CARGO_BIN_EXE_kleya-noded").into(),
            ),
        };
        tokio::spawn(server.run(cancel.clone()));
        tokio::spawn(run_node_daemon(options, cancel.clone()));
        wait_for_nodes_registered(&router, "library").await;
        let controller = bind_peer(&HostIdentity::generate_ephemeral().unwrap()).await;
        let paired = hold_role(&router, &controller, PeerRole::Controller).await;
        Self {
            _root: root,
            home,
            state,
            node,
            controller,
            _paired: paired,
            cancel,
        }
    }

    async fn session(&self) -> Session {
        open_ready_session(&self.controller, self.node.addr()).await
    }

    /// One request in a session of its own.
    async fn ask(&self, id: u64, request: NodeRequest, stream: Option<&[u8]>) -> NodeFrame {
        let mut session = self.session().await;
        let answer = ask(&mut session, id, request, stream).await.unwrap();
        session.0.close(0u32.into(), b"done");
        answer
    }

    fn config(&self) -> String {
        fs::read_to_string(self.home.join(".codex/config.toml")).unwrap()
    }

    async fn stop(self) {
        self.cancel.cancel();
        close_endpoint(&self.controller).await;
        close_endpoint(&self.node).await;
    }
}

async fn ask(
    (conn, tx, rx): &mut Session,
    id: u64,
    request: NodeRequest,
    stream: Option<&[u8]>,
) -> kleya_core::Result<NodeFrame> {
    let role = match request {
        NodeRequest::Configure { .. } => StreamRole::Machine,
        _ => StreamRole::Library,
    };
    let start = NodeFrame::Start {
        id: op_id(id),
        request,
        ignore_readiness: false,
    };
    write_frame(tx, &start).await?;
    if let Some(bytes) = stream {
        // The Node closes the connection when it refuses the request, and stops reading a stream
        // that is longer than it was said to be. Its answer, if any, is what counts.
        if let Ok(mut out) = conn.open_uni().await {
            let _ = out.write_u8(role.as_u8()).await;
            let _ = out.write_all(bytes).await;
            let _ = out.finish();
        }
    }
    let answer = tokio::time::timeout(Duration::from_secs(20), read_frame(rx));
    answer.await.expect("the Node answers")
}

fn library(name: &str, body: &str) -> Library {
    let text = format!("---\nname: review\ndescription: d\n---\n{body}\n");
    let file = LibraryFile {
        contents: text.into_bytes(),
        executable: false,
    };
    let mut sources = LibrarySources::default();
    let label = LibraryLabel::new("review").unwrap();
    let files = LibraryTree::from([("SKILL.md".to_owned(), file)]);
    sources.skills.insert(label, files);
    let manifest = serde_json::json!({
        "version": 1,
        "name": name,
        "harnesses": ["codex"],
        "skills": { "review": { "path": "review" } },
        "mcp": {
            "docs": { "url": format!("https://example.com/{name}") },
            "local": { "command": "no-such-program" },
        },
    });
    let manifest = serde_json::from_value(manifest).unwrap();
    assemble(&manifest, sources).unwrap().0
}

fn attach(library: &Library) -> NodeRequest {
    NodeRequest::LibraryAttach {
        bundle: library.payload(),
        dry_run: false,
        force: false,
    }
}

const DETACH: NodeRequest = NodeRequest::LibraryDetach {
    dry_run: false,
    force: false,
};

fn report(answer: NodeFrame) -> LibraryReport {
    let NodeFrame::Library { report } = answer else {
        panic!("{answer:?}");
    };
    report.validate().unwrap();
    report
}

fn configure(document: &[u8]) -> NodeRequest {
    NodeRequest::Configure {
        document: Payload::from_bytes(document).unwrap(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_library_is_attached_replaced_and_detached() {
    let node = Loopback::start().await;
    let (one, two) = (library("one", "1"), library("two", "2"));
    // Three requests of one session, because a `Library` frame does not end it.
    let mut session = node.session().await;
    let mut planned = attach(&one);
    if let NodeRequest::LibraryAttach { dry_run, .. } = &mut planned {
        *dry_run = true;
    }
    let planned = ask(&mut session, 1, planned, Some(one.bundle())).await;
    let planned = report(planned.unwrap());
    assert_eq!(
        (planned.outcome, planned.name),
        (LibraryOutcome::Planned, None)
    );
    assert_eq!(node.config(), CONFIG);
    let first = ask(&mut session, 2, attach(&one), Some(one.bundle())).await;
    let first = report(first.unwrap());
    assert_eq!(first.outcome, LibraryOutcome::Changed);
    assert_eq!(first.items, planned.items);
    assert_eq!(first.missing_commands[0].as_str(), "local");
    let same = ask(&mut session, 3, attach(&one), Some(one.bundle())).await;
    assert_eq!(report(same.unwrap()).outcome, LibraryOutcome::Unchanged);

    // A refused request does not end the session either.
    let skill = node.home.join(".agents/skills/review/SKILL.md");
    fs::write(&skill, "mine").unwrap();
    let mut session = node.session().await;
    let refused = ask(&mut session, 4, attach(&two), Some(two.bundle())).await;
    let refused = report(refused.unwrap());
    assert_eq!(refused.outcome, LibraryOutcome::Refused);
    assert_eq!(refused.items[0].state, LibraryItemState::Modified);
    let status = ask(&mut session, 5, NodeRequest::LibraryStatus, None).await;
    assert_eq!(report(status.unwrap()).items, refused.items);
    let mut forced = attach(&two);
    if let NodeRequest::LibraryAttach { force, .. } = &mut forced {
        *force = true;
    }
    let forced = report(
        ask(&mut session, 6, forced, Some(two.bundle()))
            .await
            .unwrap(),
    );
    assert_eq!(forced.digest.as_ref(), Some(two.digest()));
    assert!(node.config().contains("https://example.com/two"));

    assert_eq!(
        report(node.ask(7, DETACH, None).await).outcome,
        LibraryOutcome::Changed
    );
    assert_eq!((node.config().as_str(), skill.exists()), (CONFIG, false));
    assert_eq!(
        report(node.ask(8, DETACH, None).await).outcome,
        LibraryOutcome::Unchanged
    );
    node.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_the_bundle_that_was_named_is_attached() {
    let node = Loopback::start().await;
    let (one, two) = (library("one", "1"), library("two", "2"));
    let named = |size, blake3: &Blake3Digest| NodeRequest::LibraryAttach {
        bundle: LibraryPayload {
            size,
            blake3: blake3.clone(),
        },
        dry_run: false,
        force: true,
    };
    let bytes = one.bundle();
    let longer = [bytes, b"x"].concat();
    let junk = b"\0\0\0\x02{}";
    for (id, request, sent) in [
        (1, named(bytes.len(), two.digest()), bytes),
        (2, named(bytes.len() + 1, one.digest()), bytes),
        (3, named(bytes.len(), one.digest()), longer.as_slice()),
        (
            4,
            named(
                junk.len(),
                &Blake3Digest::from_bytes(blake3::hash(junk).as_bytes()),
            ),
            junk,
        ),
    ] {
        let answer = node.ask(id, request, Some(sent)).await;
        assert!(
            matches!(answer, NodeFrame::Invalid { .. }),
            "{id}: {answer:?}"
        );
    }
    assert_eq!(node.config(), CONFIG);

    // An identifier counts once the bundle has arrived, and not for a status.
    report(node.ask(5, attach(&one), Some(bytes)).await);
    let mut session = node.session().await;
    ask(&mut session, 5, attach(&one), Some(bytes))
        .await
        .unwrap_err();
    report(node.ask(6, NodeRequest::LibraryStatus, None).await);
    report(node.ask(6, NodeRequest::LibraryStatus, None).await);
    report(node.ask(7, DETACH, None).await);
    let mut session = node.session().await;
    ask(&mut session, 7, DETACH, None).await.unwrap_err();
    node.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_attaches_at_once_follow_one_another() {
    let node = Loopback::start().await;
    let (one, two) = (library("one", "1"), library("two", "2"));
    for round in 0..5 {
        let (first, second, status) = tokio::join!(
            node.ask(round * 10, attach(&one), Some(one.bundle())),
            node.ask(round * 10 + 1, attach(&two), Some(two.bundle())),
            node.ask(round * 10 + 2, NodeRequest::LibraryStatus, None),
        );
        for (library, answer) in [(&one, first), (&two, second)] {
            let report = report(answer);
            assert_eq!(report.digest.as_ref(), Some(library.digest()));
            assert_ne!(report.outcome, LibraryOutcome::Refused);
        }
        assert_eq!(report(status).items, []);
        let last = report(
            node.ask(round * 10 + 3, NodeRequest::LibraryStatus, None)
                .await,
        );
        assert_eq!(last.items, []);
        let name = last.name.unwrap();
        let url = format!("url = \"https://example.com/{name}\"");
        assert_eq!(node.config().matches("https://").count(), 1);
        assert!(node.config().contains(&url), "{}", node.config());
    }
    report(node.ask(90, DETACH, None).await);
    assert_eq!(node.config(), CONFIG);
    node.stop().await;
}

/// The output of `echo` on the Node.
async fn echo(node: &Loopback, id: u64) -> String {
    let (conn, mut tx, mut rx) = node.session().await;
    let (_input, mut output) = start_on_terminal(&conn, &mut tx, (id, "echo works")).await;
    let printed = output.read_to_end(1024).await.unwrap();
    let finished = NodeFrame::finished(0);
    assert_eq!(read_frame::<_, NodeFrame>(&mut rx).await.unwrap(), finished);
    String::from_utf8(printed).unwrap()
}

/// Bring the Node into the state that a stop after the first write leaves behind.
fn interrupt(state: &Path) {
    let record = fs::read_to_string(state.join("library.json")).unwrap();
    let journal =
        format!("{{\"version\":1,\"next\":{record},\"seen\":{{\"files\":{{}},\"entries\":{{}}}}}}");
    fs::write(state.join("pending-library.json"), journal).unwrap();
    fs::remove_file(state.join("library.json")).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn any_request_completes_a_change_that_was_stopped() {
    let node = Loopback::start().await;
    let one = library("one", "1");
    report(node.ask(1, attach(&one), Some(one.bundle())).await);
    let attached = node.config();
    let config = node.home.join(".codex/config.toml");
    interrupt(&node.state);
    fs::write(&config, CONFIG).unwrap();
    assert_eq!(echo(&node, 2).await.trim(), "works");
    assert!(!node.state.join("pending-library.json").exists());
    assert_eq!(node.config(), attached);

    // A recovery that is not possible now only stops requests about the Library.
    interrupt(&node.state);
    fs::write(&config, "broken =").unwrap();
    assert_eq!(echo(&node, 3).await.trim(), "works");
    for (id, request, stream) in [
        (4, NodeRequest::LibraryStatus, None),
        (5, attach(&one), Some(one.bundle())),
        (6, DETACH, None),
    ] {
        let answer = node.ask(id, request, stream).await;
        let NodeFrame::Failed { reason } = answer else {
            panic!("{answer:?}");
        };
        assert!(
            reason.contains(".codex/config.toml cannot be parsed"),
            "{reason}"
        );
    }
    assert_eq!(node.config(), "broken =");
    fs::write(&config, CONFIG).unwrap();
    let status = report(node.ask(7, NodeRequest::LibraryStatus, None).await);
    assert_eq!((status.items, node.config()), (Vec::new(), attached));
    node.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn machine_settings_do_not_move_an_attached_library() {
    let node = Loopback::start().await;
    let one = library("one", "1");
    let moved = br#"{"version":1,"env":{"CODEX_HOME":"/elsewhere"}}"#;
    let other = br#"{"version":1,"env":{"PATH":"/nowhere"},"files":{".config/a":"b"}}"#;
    report(node.ask(1, attach(&one), Some(one.bundle())).await);
    let refused = node.ask(2, configure(moved), Some(moved)).await;
    let NodeFrame::Invalid { reason } = refused else {
        panic!("{refused:?}");
    };
    assert!(reason.contains("CODEX_HOME"), "{reason}");
    assert!(!node.state.join("machine.json").exists());
    let finished = NodeFrame::finished(0);
    assert_eq!(node.ask(3, configure(other), Some(other)).await, finished);
    let status = report(node.ask(4, NodeRequest::LibraryStatus, None).await);
    assert_eq!(status.items, []);
    report(node.ask(5, DETACH, None).await);
    assert_eq!(node.ask(6, configure(moved), Some(moved)).await, finished);
    let refused = report(node.ask(7, attach(&one), Some(one.bundle())).await);
    assert_eq!(refused.outcome, LibraryOutcome::Refused);
    assert_eq!(refused.items[0].item, "CODEX_HOME");
    assert_eq!(node.config(), CONFIG);
    node.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn another_program_of_the_user_keeps_only_library_requests_waiting() {
    let node = Loopback::start().await;
    let one = library("one", "1");
    report(node.ask(1, attach(&one), Some(one.bundle())).await);
    interrupt(&node.state);
    let pending = node.state.join("pending-library.json");
    let lock = HomeLock::attempt(&node.home).unwrap();
    assert!(matches!(lock, Locking::Held(_)));
    // At the same time, so that the program runs while a request waits for the lock.
    let (refused, printed) = tokio::join!(
        node.ask(2, NodeRequest::LibraryStatus, None),
        echo(&node, 3)
    );
    assert_eq!(printed.trim(), "works");
    let NodeFrame::Failed { reason } = refused else {
        panic!("{refused:?}");
    };
    assert!(reason.contains("another program is changing"), "{reason}");
    assert!(pending.exists());

    // One that waits goes on as soon as it can.
    let release = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(pending.exists());
        drop(lock);
    };
    let (status, ()) = tokio::join!(node.ask(4, NodeRequest::LibraryStatus, None), release);
    assert_eq!(report(status).items, []);
    assert!(!pending.exists());
    node.stop().await;
}
