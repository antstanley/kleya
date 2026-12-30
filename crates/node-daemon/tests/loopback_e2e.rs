//! End-to-end loopback tests running a real `kleyad` (`BusServer` + `BusRouter`)
//! and a real `kleya-noded` over owner-only `AF_UNIX` sockets + loopback `iroh`.

#![allow(
    missing_docs,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines
)]

#[path = "loopback_e2e/library.rs"]
mod library;

use kleya_core::{AlpnName, CapabilityName};
use kleya_ipc::{read_frame, write_frame};
use kleya_net::{
    identity::HostIdentity,
    peers::{CoreRegistration, PeerRole},
    router::{forward_capability_control, BusRouter, BusServer},
    transport::{bind_endpoint, close_endpoint, dial_alpn},
};
use node_core::{
    blake3_hex, NodeFrame, NodeReadinessProbe, NodeRequest, Payload, RemoteArgv, StreamRole, Sum,
    TerminalSize,
};
use node_daemon::{
    bus::{run_node_daemon, NodeDaemonOptions},
    codec, LOCAL_REVISION,
};
use std::{fs, sync::Arc, time::Duration};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

mod refusals;

fn op_id(n: u64) -> String {
    format!("{n:064x}")
}

async fn send_rev(tx: &mut iroh::endpoint::SendStream, rev: &str) {
    let mut buf = Vec::with_capacity(1 + rev.len());
    buf.push(u8::try_from(rev.len()).unwrap());
    buf.extend_from_slice(rev.as_bytes());
    tx.write_all(&buf).await.unwrap();
}

async fn recv_rev(rx: &mut iroh::endpoint::RecvStream) -> String {
    let len = usize::from(rx.read_u8().await.unwrap());
    let mut buf = vec![0u8; len];
    rx.read_exact(&mut buf).await.unwrap();
    String::from_utf8(buf).unwrap()
}

async fn open_role_uni(
    conn: &iroh::endpoint::Connection,
    role: StreamRole,
) -> iroh::endpoint::SendStream {
    let mut tx = conn.open_uni().await.unwrap();
    tx.write_u8(role.as_u8()).await.unwrap();
    tx
}

async fn accept_role_uni(
    conn: &iroh::endpoint::Connection,
    expected: StreamRole,
) -> iroh::endpoint::RecvStream {
    let mut rx = conn.accept_uni().await.unwrap();
    let got = rx.read_u8().await.unwrap();
    assert_eq!(StreamRole::from_u8(got), Some(expected));
    rx
}

async fn wait_for_nodes_registered(router: &BusRouter, stage: &str) {
    let cap = CapabilityName::new("nodes").unwrap();
    for _ in 0..160 {
        if router.find_capability(&cap, "default").is_some() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("kleya-noded did not register with kleyad within 4s ({stage})");
}

/// Bind the endpoint of another host, which accepts `kleya/core/1`.
async fn bind_peer(id: &HostIdentity) -> iroh::Endpoint {
    let alpns = vec![AlpnName::core_v1().as_bytes().to_vec()];
    bind_endpoint(id.transport.clone(), alpns, true)
        .await
        .unwrap()
}

/// Open a `kleya/core/1` connection to `peer` and give the peer `role` on this host, as `kleyad`
/// does after the handshake. The role lasts as long as both returned values.
async fn hold_role(
    router: &BusRouter,
    peer: &iroh::Endpoint,
    role: PeerRole,
) -> (CoreRegistration, iroh::endpoint::Connection) {
    let core = AlpnName::core_v1();
    let (dialed, accepted) =
        tokio::join!(dial_alpn(router.endpoint(), peer.addr(), &core), async {
            peer.accept().await.unwrap().await.unwrap()
        });
    let registration = router.register_core_session(&dialed.unwrap(), role);
    (registration.unwrap(), accepted)
}

async fn open_ready_session(
    ctrl_ep: &iroh::Endpoint,
    node_addr: iroh::EndpointAddr,
) -> (
    iroh::endpoint::Connection,
    iroh::endpoint::SendStream,
    iroh::endpoint::RecvStream,
) {
    let conn = dial_alpn(ctrl_ep, node_addr, &AlpnName::node_v1())
        .await
        .expect("paired controller dials kleya/node/1");
    let (mut tx, mut rx) = conn.open_bi().await.unwrap();
    send_rev(&mut tx, LOCAL_REVISION).await;
    assert_eq!(recv_rev(&mut rx).await, LOCAL_REVISION);

    write_frame(&mut tx, &NodeFrame::Check).await.unwrap();
    let reply: NodeFrame = read_frame(&mut rx).await.unwrap();
    assert_eq!(reply, NodeFrame::ready());
    (conn, tx, rx)
}

/// Start `script` on a terminal, and return its input and output.
async fn start_on_terminal(
    conn: &iroh::endpoint::Connection,
    tx: &mut iroh::endpoint::SendStream,
    (id, script): (u64, &str),
) -> (iroh::endpoint::SendStream, iroh::endpoint::RecvStream) {
    let argv = ["/bin/sh", "-c", script].map(str::to_owned).to_vec();
    let request = NodeRequest::Run {
        argv: RemoteArgv::new(argv).unwrap(),
        pty: Some(TerminalSize { rows: 24, cols: 80 }),
        term: None,
        zstd: false,
        memory: None,
        credentials: None,
        library_env: false,
    };
    let start = NodeFrame::Start {
        id: op_id(id),
        request,
        ignore_readiness: false,
    };
    write_frame(tx, &start).await.unwrap();
    let input = open_role_uni(conn, StreamRole::Input).await;
    (input, accept_role_uni(conn, StreamRole::Output).await)
}

/// The controller does not know yet that the process has ended when its terminal changes size.
/// That must not end the session, which still has to take the next request.
async fn resize_around_the_end_of_a_process(ctrl: &iroh::Endpoint, node: iroh::EndpointAddr) {
    let (conn, mut tx, mut rx) = open_ready_session(ctrl, node).await;
    let (mut input, mut output) = start_on_terminal(&conn, &mut tx, (60, "read line")).await;
    let size = TerminalSize {
        rows: 40,
        cols: 120,
    };
    let mut resize = Vec::new();
    write_frame(&mut resize, &NodeFrame::Resize { size })
        .await
        .unwrap();
    let (first, second) = resize.split_at(7);
    tx.write_all(first).await.unwrap();
    // The node has to be waiting for the rest when the process ends.
    tokio::time::sleep(Duration::from_millis(500)).await;
    input.write_all(b"\n").await.unwrap();
    output.read_to_end(1024 * 1024).await.unwrap();
    let finished = NodeFrame::finished(0);
    assert_eq!(read_frame::<_, NodeFrame>(&mut rx).await.unwrap(), finished);

    tx.write_all(second).await.unwrap();
    let (_input, mut output) = start_on_terminal(&conn, &mut tx, (61, "echo again")).await;
    let printed = output.read_to_end(1024 * 1024).await.unwrap();
    assert!(String::from_utf8_lossy(&printed).contains("again"));
    assert_eq!(read_frame::<_, NodeFrame>(&mut rx).await.unwrap(), finished);
    conn.close(0u32.into(), b"done");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn full_loopback_kleyad_plus_noded_lifecycle() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let run_dir = tmp.path().join("run");
    let state_dir = tmp.path().join("state");
    let home_dir = tmp.path().join("home");
    fs::create_dir_all(&home_dir).unwrap();

    // 1. Start real Node kleyad (loopback iroh + AF_UNIX bus)
    let node_id = Arc::new(HostIdentity::generate_ephemeral().unwrap());
    let node_ep = bind_endpoint(
        node_id.transport.clone(),
        vec![AlpnName::core_v1().as_bytes().to_vec()],
        true,
    )
    .await
    .unwrap();
    let node_router = Arc::new(BusRouter::new(
        node_ep.clone(),
        Arc::clone(&node_id),
        LOCAL_REVISION.into(),
    ));
    let server = BusServer::bind(&run_dir, Arc::clone(&node_router), None).unwrap();
    let kleyad_sock = server.control_socket_path();
    let bus_cancel = CancellationToken::new();
    let bus_task = tokio::spawn(server.run(bus_cancel.clone()));

    // 2. Start real kleya-noded connecting over AF_UNIX
    let noded_cancel = CancellationToken::new();
    let noded_opts = NodeDaemonOptions {
        readiness: NodeReadinessProbe::Immediate,
        state_dir: state_dir.clone(),
        home_dir: home_dir.clone(),
        kleyad_socket: Some(kleyad_sock.clone()),
        run_dir: None,
        system_node: false,
        helper: Some(env!("CARGO_BIN_EXE_kleya-noded").into()),
        task_starter: node_daemon::tasks::launch::TaskStarter::Process(
            env!("CARGO_BIN_EXE_kleya-noded").into(),
        ),
    };
    let noded_task = tokio::spawn(run_node_daemon(noded_opts, noded_cancel.clone()));
    wait_for_nodes_registered(&node_router, "init").await;

    // Verify local capability control socket answers health probes
    let cap_desc = node_router
        .find_capability(&CapabilityName::new("nodes").unwrap(), "default")
        .unwrap();
    let ctrl_reply = forward_capability_control(
        std::path::Path::new(&cap_desc.control_socket),
        br#"{"kind":"health"}"#,
    )
    .await
    .unwrap();
    assert!(String::from_utf8(ctrl_reply)
        .unwrap()
        .contains(r#""status":"ok""#));

    // 3. Unpaired peer MUST be rejected by paired-controller-only enforcement
    let stranger_id = HostIdentity::generate_ephemeral().unwrap();
    let stranger_ep = bind_endpoint(stranger_id.transport.clone(), vec![], true)
        .await
        .unwrap();
    let node_addr = node_ep.addr();
    if let Ok(conn) = dial_alpn(&stranger_ep, node_addr.clone(), &AlpnName::node_v1()).await {
        // Router immediately closes unauthorized connection.
        let closed = tokio::time::timeout(Duration::from_secs(2), conn.closed()).await;
        assert!(closed.is_ok(), "unpaired peer must be disconnected");
    }
    close_endpoint(&stranger_ep).await;

    // 3b. A Node that this host controls is authenticated, but must not run programs here
    let controlled_id = HostIdentity::generate_ephemeral().unwrap();
    let controlled_ep = bind_peer(&controlled_id).await;
    let role = PeerRole::Node {
        pqc: controlled_id.pqc_digest(),
    };
    let controlled = hold_role(&node_router, &controlled_ep, role).await;
    if let Ok(conn) = dial_alpn(&controlled_ep, node_addr.clone(), &AlpnName::node_v1()).await {
        let closed = tokio::time::timeout(Duration::from_secs(2), conn.closed()).await;
        assert!(closed.is_ok(), "a controlled Node must be disconnected");
    }
    assert!(controlled.0.is_active());
    assert_eq!(node_router.active_session_count(), 0);

    // 4. Pair the controller of this host and exercise all kleya/node/1 operations
    let ctrl_id = HostIdentity::generate_ephemeral().unwrap();
    let ctrl_ep = bind_peer(&ctrl_id).await;
    let _paired = hold_role(&node_router, &ctrl_ep, PeerRole::Controller).await;

    // 4a. Configure RemoteMachine (.config/app/conf + terminal adapter)
    {
        let (conn, mut tx, mut rx) = open_ready_session(&ctrl_ep, node_addr.clone()).await;
        let machine_doc = br#"{"version":1,"env":{"KLEYA_TEST_VAR":"hello-world"},"files":{".config/app/conf":"alpha=1\n"},"terminal":{"name":"printf-term","launch":["/usr/bin/printf","%s\\n"],"result":"line"}}"#;
        let payload = Payload::from_bytes(machine_doc).unwrap();
        write_frame(
            &mut tx,
            &NodeFrame::Start {
                id: op_id(1),
                request: NodeRequest::Configure { document: payload },
                ignore_readiness: false,
            },
        )
        .await
        .unwrap();
        let mut m_tx = open_role_uni(&conn, StreamRole::Machine).await;
        m_tx.write_all(machine_doc).await.unwrap();
        m_tx.finish().unwrap();

        let done: NodeFrame = read_frame(&mut rx).await.unwrap();
        assert_eq!(done, NodeFrame::finished(0));
        assert_eq!(
            fs::read_to_string(home_dir.join(".config/app/conf")).unwrap(),
            "alpha=1\n"
        );

        // 4b. Remote TerminalAdapter invocation on the same session
        write_frame(
            &mut tx,
            &NodeFrame::Start {
                id: op_id(2),
                request: NodeRequest::Terminal {
                    argv: RemoteArgv::new(vec!["session:42".into()]).unwrap(),
                    credentials: None,
                },
                ignore_readiness: false,
            },
        )
        .await
        .unwrap();
        let created: NodeFrame = read_frame(&mut rx).await.unwrap();
        assert_eq!(
            created,
            NodeFrame::Created {
                reference: "session:42".into()
            }
        );

        // 4c. Duplicate op-ID (op_id(1)) MUST be rejected by replay ring AND close session on kleyad!
        write_frame(
            &mut tx,
            &NodeFrame::Start {
                id: op_id(1),
                request: NodeRequest::Terminal {
                    argv: RemoteArgv::new(vec!["dup".into()]).unwrap(),
                    credentials: None,
                },
                ignore_readiness: false,
            },
        )
        .await
        .unwrap();
        assert!(read_frame::<_, NodeFrame>(&mut rx).await.is_err());
        for _ in 0..40 {
            if node_router.active_session_count() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(
            node_router.active_session_count(),
            0,
            "duplicate op-ID must close the session on kleyad"
        );
        conn.close(0u32.into(), b"done");
    }

    // 4d. Stream-arrival start semantics: drop before opening INPUT -> op_id(3) NOT recorded as begun!
    {
        let (conn, mut tx, _rx) = open_ready_session(&ctrl_ep, node_addr.clone()).await;
        write_frame(
            &mut tx,
            &NodeFrame::Start {
                id: op_id(3),
                request: NodeRequest::Run {
                    argv: RemoteArgv::new(vec!["/bin/cat".into()]).unwrap(),
                    pty: None,
                    term: None,
                    zstd: false,
                    memory: None,
                    credentials: None,
                    library_env: false,
                },
                ignore_readiness: false,
            },
        )
        .await
        .unwrap();
        // Close without ever opening INPUT stream.
        tokio::time::sleep(Duration::from_millis(50)).await;
        conn.close(0u32.into(), b"aborted before input");
    }

    // Retry op_id(3) with zstd=true in pipe mode -> MUST succeed!
    {
        let (conn, mut tx, mut rx) = open_ready_session(&ctrl_ep, node_addr.clone()).await;
        write_frame(
            &mut tx,
            &NodeFrame::Start {
                id: op_id(3),
                request: NodeRequest::Run {
                    argv: RemoteArgv::new(vec![
                        "/bin/sh".into(),
                        "-c".into(),
                        "cat; echo err-line >&2; echo env=$KLEYA_TEST_VAR".into(),
                    ])
                    .unwrap(),
                    pty: None,
                    term: None,
                    zstd: true,
                    memory: None,
                    credentials: None,
                    library_env: false,
                },
                ignore_readiness: false,
            },
        )
        .await
        .unwrap();

        let in_raw = open_role_uni(&conn, StreamRole::Input).await;
        let mut in_zstd = codec::writer(in_raw, true);
        in_zstd.write_all(b"stdin-payload\n").await.unwrap();
        in_zstd.shutdown().await.unwrap();

        let mut out_bytes = Vec::new();
        let mut err_bytes = Vec::new();
        for _ in 0..2 {
            let mut uni = conn.accept_uni().await.unwrap();
            let role = StreamRole::from_u8(uni.read_u8().await.unwrap()).unwrap();
            let mut dec = codec::reader(uni, true);
            match role {
                StreamRole::Output => {
                    dec.read_to_end(&mut out_bytes).await.unwrap();
                }
                StreamRole::Stderr => {
                    dec.read_to_end(&mut err_bytes).await.unwrap();
                }
                other => panic!("unexpected stream role {other:?}"),
            }
        }
        assert_eq!(
            String::from_utf8(out_bytes).unwrap(),
            "stdin-payload\nenv=hello-world\n"
        );
        assert_eq!(String::from_utf8(err_bytes).unwrap(), "err-line\n");
        let done: NodeFrame = read_frame(&mut rx).await.unwrap();
        assert_eq!(done, NodeFrame::finished(0));
        conn.close(0u32.into(), b"done");
    }

    // 4e. RemoteJob Apply (script + direct command)
    {
        let (conn, mut tx, mut rx) = open_ready_session(&ctrl_ep, node_addr.clone()).await;
        let job_doc = br#"{"version":1,"script":"setup.sh","commands":[["/bin/echo","step-two"]]}"#;
        let script_bytes = b"echo step-one\n";
        write_frame(
            &mut tx,
            &NodeFrame::Start {
                id: op_id(4),
                request: NodeRequest::Apply {
                    document: Payload::from_bytes(job_doc).unwrap(),
                    script: Some(Payload::from_bytes(script_bytes).unwrap()),
                    memory: None,
                    credentials: None,
                },
                ignore_readiness: false,
            },
        )
        .await
        .unwrap();

        let mut j_tx = open_role_uni(&conn, StreamRole::Job).await;
        j_tx.write_all(job_doc).await.unwrap();
        j_tx.finish().unwrap();
        let mut s_tx = open_role_uni(&conn, StreamRole::Script).await;
        s_tx.write_all(script_bytes).await.unwrap();
        s_tx.finish().unwrap();

        let mut outputs = Vec::new();
        for expected_step in [1u16, 2u16] {
            let step_frame: NodeFrame = read_frame(&mut rx).await.unwrap();
            assert_eq!(
                step_frame,
                NodeFrame::Step {
                    step: expected_step
                }
            );
            let mut out_buf = Vec::new();
            for _ in 0..2 {
                let mut uni = conn.accept_uni().await.unwrap();
                let role = StreamRole::from_u8(uni.read_u8().await.unwrap()).unwrap();
                let buf = uni.read_to_end(1024 * 1024).await.unwrap();
                if role == StreamRole::Output {
                    out_buf = buf;
                }
            }
            outputs.push(String::from_utf8(out_buf).unwrap());
            let step_done: NodeFrame = read_frame(&mut rx).await.unwrap();
            assert_eq!(step_done, NodeFrame::StepDone);
            write_frame(&mut tx, &NodeFrame::Drained).await.unwrap();
        }
        assert_eq!(outputs, vec!["step-one\n", "step-two\n"]);
        assert_eq!(
            read_frame::<_, NodeFrame>(&mut rx).await.unwrap(),
            NodeFrame::finished(0)
        );
        conn.close(0u32.into(), b"done");
    }

    // 4f. PTY Run with Resize
    {
        let (conn, mut tx, mut rx) = open_ready_session(&ctrl_ep, node_addr.clone()).await;
        write_frame(
            &mut tx,
            &NodeFrame::Start {
                id: op_id(5),
                request: NodeRequest::Run {
                    argv: RemoteArgv::new(vec![
                        "/bin/sh".into(),
                        "-c".into(),
                        "echo pty-term=$TERM".into(),
                    ])
                    .unwrap(),
                    pty: Some(TerminalSize { rows: 24, cols: 80 }),
                    term: Some("xterm-256color".into()),
                    zstd: false,
                    memory: None,
                    credentials: None,
                    library_env: false,
                },
                ignore_readiness: false,
            },
        )
        .await
        .unwrap();

        let mut in_tx = open_role_uni(&conn, StreamRole::Input).await;
        write_frame(
            &mut tx,
            &NodeFrame::Resize {
                size: TerminalSize {
                    rows: 40,
                    cols: 120,
                },
            },
        )
        .await
        .unwrap();
        let mut out_rx = accept_role_uni(&conn, StreamRole::Output).await;
        let pty_out = out_rx.read_to_end(1024 * 1024).await.unwrap();
        let _ = in_tx.finish();
        assert!(
            String::from_utf8_lossy(&pty_out).contains("pty-term=xterm-256color"),
            "got: {}",
            String::from_utf8_lossy(&pty_out)
        );
        assert_eq!(
            read_frame::<_, NodeFrame>(&mut rx).await.unwrap(),
            NodeFrame::finished(0)
        );
        conn.close(0u32.into(), b"done");
    }

    // 4f2. A Resize that arrives in two parts, before and after the end of the process
    resize_around_the_end_of_a_process(&ctrl_ep, node_addr.clone()).await;

    // 4g. Store + Fetch with --resume prefix verification
    {
        let (conn, mut tx, mut rx) = open_ready_session(&ctrl_ep, node_addr.clone()).await;
        let file_bytes: Vec<u8> = (0..100_000u32)
            .map(|i| u8::try_from(i % 251).unwrap())
            .collect();
        let expected_sum = Sum {
            size: file_bytes.len() as u64,
            blake3: blake3_hex(&file_bytes),
        };

        write_frame(
            &mut tx,
            &NodeFrame::Start {
                id: op_id(6),
                request: NodeRequest::Store {
                    path: "uploaded.bin".into(),
                    name: "uploaded.bin".into(),
                    mode: 0o640,
                    force: false,
                    zstd: true,
                },
                ignore_readiness: false,
            },
        )
        .await
        .unwrap();
        assert!(matches!(
            read_frame::<_, NodeFrame>(&mut rx).await.unwrap(),
            NodeFrame::File { offset: 0, .. }
        ));
        let store_raw = open_role_uni(&conn, StreamRole::Store).await;
        let mut store_zstd = codec::writer(store_raw, true);
        store_zstd.write_all(&file_bytes).await.unwrap();
        store_zstd.shutdown().await.unwrap();
        write_frame(
            &mut tx,
            &NodeFrame::Sent {
                sum: expected_sum.clone(),
            },
        )
        .await
        .unwrap();
        assert_eq!(
            read_frame::<_, NodeFrame>(&mut rx).await.unwrap(),
            NodeFrame::finished(0)
        );
        assert_eq!(fs::read(home_dir.join("uploaded.bin")).unwrap(), file_bytes);

        // Fetch with valid 10_000-byte --resume prefix
        let prefix_len = 10_000usize;
        let resume_sum = Sum {
            size: prefix_len as u64,
            blake3: blake3_hex(&file_bytes[..prefix_len]),
        };
        write_frame(
            &mut tx,
            &NodeFrame::Start {
                id: op_id(7),
                request: NodeRequest::Fetch {
                    path: "uploaded.bin".into(),
                    resume: Some(resume_sum),
                    zstd: true,
                },
                ignore_readiness: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            read_frame::<_, NodeFrame>(&mut rx).await.unwrap(),
            NodeFrame::File {
                size: file_bytes.len() as u64,
                mode: 0o640,
                offset: prefix_len as u64,
            }
        );
        let fetch_raw = accept_role_uni(&conn, StreamRole::Fetch).await;
        let mut tail = Vec::new();
        codec::reader(fetch_raw, true)
            .read_to_end(&mut tail)
            .await
            .unwrap();
        assert_eq!(tail, file_bytes[prefix_len..]);
        assert_eq!(
            read_frame::<_, NodeFrame>(&mut rx).await.unwrap(),
            NodeFrame::Sent { sum: expected_sum }
        );
        assert_eq!(
            read_frame::<_, NodeFrame>(&mut rx).await.unwrap(),
            NodeFrame::finished(0)
        );
        conn.close(0u32.into(), b"done");
    }

    noded_cancel.cancel();
    bus_cancel.cancel();
    let _ = noded_task.await;
    let _ = bus_task.await;
    close_endpoint(&ctrl_ep).await;
    close_endpoint(&node_ep).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn noded_reregisters_automatically_after_kleyad_restart() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let run_dir = tmp.path().join("run");
    let bus1_dir = tmp.path().join("bus1");
    let state_dir = tmp.path().join("state");
    let home_dir = tmp.path().join("home");
    fs::create_dir_all(&home_dir).unwrap();

    // 1. Start kleyad #1 behind a cancellable AF_UNIX proxy at run_dir/kleyad.sock
    //    so cancelling the proxy tears down active sockets like OS process exit.
    let node_id = Arc::new(HostIdentity::generate_ephemeral().unwrap());
    let node_ep1 = bind_endpoint(
        node_id.transport.clone(),
        vec![AlpnName::core_v1().as_bytes().to_vec()],
        true,
    )
    .await
    .unwrap();
    let node_router1 = Arc::new(BusRouter::new(
        node_ep1.clone(),
        Arc::clone(&node_id),
        LOCAL_REVISION.into(),
    ));
    let server1 = BusServer::bind(&bus1_dir, Arc::clone(&node_router1), None).unwrap();
    let bus1_sock = server1.control_socket_path();
    let bus1_cancel = CancellationToken::new();
    let bus1_task = tokio::spawn(server1.run(bus1_cancel.clone()));

    let proxy_sock = run_dir.join(kleya_ipc::KLEYAD_SOCKET_NAME);
    let proxy_listener = kleya_ipc::PrivateUnixListener::bind(proxy_sock.clone()).unwrap();
    let proxy_cancel = CancellationToken::new();
    let proxy_cancel_task = proxy_cancel.clone();
    let proxy_task = tokio::spawn(async move {
        let mut active = Vec::new();
        loop {
            let mut client = tokio::select! {
                () = proxy_cancel_task.cancelled() => break,
                client = proxy_listener.accept() => client,
            };
            let mut upstream = tokio::net::UnixStream::connect(&bus1_sock).await.unwrap();
            let c = proxy_cancel_task.clone();
            active.push(tokio::spawn(async move {
                tokio::select! {
                    () = c.cancelled() => {}
                    _ = tokio::io::copy_bidirectional(&mut client, &mut upstream) => {}
                }
            }));
        }
        for handle in active {
            let _ = handle.await;
        }
    });

    // 2. Start kleya-noded and verify initial registration on kleyad #1.
    let noded_cancel = CancellationToken::new();
    let noded_opts = NodeDaemonOptions {
        readiness: NodeReadinessProbe::Immediate,
        state_dir,
        home_dir,
        kleyad_socket: Some(proxy_sock),
        run_dir: None,
        system_node: false,
        helper: Some(env!("CARGO_BIN_EXE_kleya-noded").into()),
        task_starter: node_daemon::tasks::launch::TaskStarter::Process(
            env!("CARGO_BIN_EXE_kleya-noded").into(),
        ),
    };
    let noded_task = tokio::spawn(run_node_daemon(noded_opts, noded_cancel.clone()));
    wait_for_nodes_registered(&node_router1, "pre").await;

    // 3. Simulate kleyad #1 process exit (socket EOF + unlink) while kleya-noded stays alive.
    proxy_cancel.cancel();
    let _ = proxy_task.await;
    bus1_cancel.cancel();
    let _ = bus1_task.await;
    close_endpoint(&node_ep1).await;

    // Exercise reconnect backoff while kleyad.sock is absent.
    tokio::time::sleep(Duration::from_millis(100)).await;

    // 4. Start kleyad #2 directly on run_dir and confirm automatic re-registration + live session.
    let node_ep2 = bind_endpoint(
        node_id.transport.clone(),
        vec![AlpnName::core_v1().as_bytes().to_vec()],
        true,
    )
    .await
    .unwrap();
    let node_router2 = Arc::new(BusRouter::new(
        node_ep2.clone(),
        Arc::clone(&node_id),
        LOCAL_REVISION.into(),
    ));
    let server2 = BusServer::bind(&run_dir, Arc::clone(&node_router2), None).unwrap();
    let bus2_cancel = CancellationToken::new();
    let bus2_task = tokio::spawn(server2.run(bus2_cancel.clone()));

    wait_for_nodes_registered(&node_router2, "post").await;

    let ctrl_id = HostIdentity::generate_ephemeral().unwrap();
    let ctrl_ep = bind_peer(&ctrl_id).await;
    let _paired = hold_role(&node_router2, &ctrl_ep, PeerRole::Controller).await;
    let (conn, _tx, _rx) = open_ready_session(&ctrl_ep, node_ep2.addr()).await;
    conn.close(0u32.into(), b"done");

    noded_cancel.cancel();
    bus2_cancel.cancel();
    let _ = noded_task.await;
    let _ = bus2_task.await;
    close_endpoint(&ctrl_ep).await;
    close_endpoint(&node_ep2).await;
}

#[test]
fn kleya_noded_answers_version_with_its_name_and_package_version() {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_kleya-noded"))
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert!(out.status.success());
    let line = format!("kleya-noded {}\n", env!("CARGO_PKG_VERSION"));
    assert_eq!(String::from_utf8(out.stdout).unwrap(), line);
}
