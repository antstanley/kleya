//! Clients of the bus that leave before their request is answered.

use super::{many_nodes::SilentNode, *};

/// Longer than `kleyad` needs to see that a client has left. On a machine where it is too short,
/// a test may miss a fault, but it does not fail without one.
const NOTICED: Duration = Duration::from_millis(300);

/// What no request without a client may reach: a Node that is silent keeps one for 25 s.
const _: () = assert!(LAB_LIMIT.as_secs() < 25);

fn hello() -> BusHello {
    BusHello {
        ipc_version: IpcVersion::V1,
        client_kind: BusClientKind::Cli,
        revision: LOCAL_REVISION.to_owned(),
    }
}

fn remote(binding: &HostBinding, frame: CoreFrame, options: RemoteCoreOptions) -> BusRequest {
    BusRequest::RemoteCoreRequest {
        binding: Box::new(binding.clone()),
        frame,
        options: Box::new(options),
    }
}

impl Daemon {
    /// A client that has sent `request` and does not wait for the answer yet.
    async fn client(&self, request: &BusRequest) -> BusClient {
        let mut client = BusClient::connect(&self.socket, &hello()).await.unwrap();
        client.send(request).await.unwrap();
        client
    }

    /// Wait until no request and no client is left, and nothing that they had opened.
    async fn is_left_alone(&self) {
        self.is_asked(0, 0).await;
        eventually("a client is still served", || {
            self.router.active_bus_client_count() == 0
        })
        .await;
    }
}

/// Where a request is when its client leaves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Waiting {
    /// For a machine that is gone to answer the dial.
    Dial,
    /// For the Node to greet.
    Greeting,
    /// For the answer to a question.
    Answer,
    /// For the Node to dial in.
    Arrival,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn request_ends_with_its_client_wherever_it_waits() -> Result<()> {
    let waiting = [
        Waiting::Dial,
        Waiting::Greeting,
        Waiting::Answer,
        Waiting::Arrival,
    ];
    for waits in waiting {
        let lab = Lab::new()?;
        let ctrl = lab.controller().await?;
        let (endpoint, addrs) = lab.node_endpoint().await?;
        let nobody = std::net::UdpSocket::bind("127.0.0.1:0")?;
        let direct_addrs = match waits {
            Waiting::Dial => vec![nobody.local_addr()?.to_string()],
            Waiting::Greeting | Waiting::Answer => addrs,
            Waiting::Arrival => vec![],
        };
        let options = RemoteCoreOptions {
            direct_addrs,
            ..RemoteCoreOptions::default()
        };
        let frame = CoreFrame::ListCapabilities;
        let client = ctrl.client(&remote(&lab.binding, frame, options)).await;
        let reached = match waits {
            Waiting::Greeting => Some(endpoint.accept().await.unwrap().await.unwrap()),
            Waiting::Answer => {
                let (conn, mut control) = lab.scripted_node(&endpoint).await?;
                assert_eq!(control.receive().await?, CoreFrame::ListCapabilities);
                assert_eq!(ctrl.sessions().await, (0, 1, 0));
                Some(conn)
            }
            Waiting::Dial | Waiting::Arrival => {
                ctrl.is_asked(1, 1).await;
                None
            }
        };
        drop(client);
        ctrl.is_left_alone().await;
        assert_eq!(ctrl.sessions().await, (0, 0, 0), "{waits:?}");
        if let Some(conn) = reached {
            let closed = tokio::time::timeout(LAB_LIMIT, conn.closed()).await;
            assert!(closed.is_ok(), "{waits:?}: the Node still has a connection");
        }
        ctrl.stop().await;
        close_endpoint(&endpoint).await;
    }
    Ok(())
}

/// The operator repeats a command that hangs. Once the Node is there, the last one is answered
/// and does not wait for those that were given up.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn repeated_commands_do_not_queue_up_behind_a_node_that_is_gone() -> Result<()> {
    const GIVEN_UP: usize = 5;
    let lab = Lab::new()?;
    let ctrl = lab.controller().await?;
    let (endpoint, addrs) = lab.node_endpoint().await?;
    let options = RemoteCoreOptions {
        direct_addrs: addrs,
        ..RemoteCoreOptions::default()
    };
    let request = remote(&lab.binding, CoreFrame::Park, options.clone());
    let mut clients = Vec::new();
    for at in 1..=GIVEN_UP {
        clients.push(ctrl.client(&request).await);
        ctrl.is_asked(at, 1).await;
    }
    let first = endpoint.accept().await.unwrap().await.unwrap();
    // Those in the queue leave first. The one before them keeps its turn.
    let holder = clients.remove(0);
    drop(clients);
    ctrl.is_asked(1, 1).await;
    assert!(first.close_reason().is_none());

    let last = ctrl.ask(None, &lab.binding, CoreFrame::Park, options);
    let node = async {
        ctrl.is_asked(2, 1).await;
        drop(holder);
        let (conn, mut control) = lab.scripted_node(&endpoint).await?;
        assert_eq!(control.receive().await?, CoreFrame::Park);
        control.send(&CoreFrame::Parked).await?;
        Ok::<_, Error>(conn)
    };
    let both = async { tokio::join!(last, node) };
    let (answer, answered) = tokio::time::timeout(LAB_LIMIT, both).await.unwrap();
    let _conn = answered?;
    assert_eq!(answer.unwrap().frame, CoreFrame::Parked);
    ctrl.stop().await;
    close_endpoint(&endpoint).await;
    Ok(())
}

fn frames_that_change_a_node() -> Vec<CoreFrame> {
    let nodes = || CapabilityName::new("nodes").unwrap();
    let instance = || "default".to_owned();
    vec![
        CoreFrame::EnableCapability {
            capability: nodes(),
            instance: instance(),
        },
        CoreFrame::DisableCapability {
            capability: nodes(),
            instance: instance(),
        },
        // Nobody but the capability knows what this one does.
        CoreFrame::CapabilityControl {
            capability: nodes(),
            instance: instance(),
            payload_b64: STANDARD.encode(b"opaque"),
        },
    ]
}

/// The session is parked in the end, which happens only after an answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn change_of_a_node_goes_on_without_its_client_once_it_was_sent() -> Result<()> {
    for frame in frames_that_change_a_node() {
        let lab = Lab::new()?;
        let ctrl = lab.controller().await?;
        let (endpoint, addrs) = lab.node_endpoint().await?;
        let options = RemoteCoreOptions {
            direct_addrs: addrs,
            ..RemoteCoreOptions::default()
        };
        let request = remote(&lab.binding, frame.clone(), options);

        // Before that it ends like any other request.
        let client = ctrl.client(&request).await;
        let unasked = endpoint.accept().await.unwrap().await.unwrap();
        drop(client);
        ctrl.is_left_alone().await;
        let closed = tokio::time::timeout(LAB_LIMIT, unasked.closed()).await;
        assert!(closed.is_ok());

        let client = ctrl.client(&request).await;
        let (conn, mut control) = lab.scripted_node(&endpoint).await?;
        assert_eq!(control.receive().await?, frame);
        drop(client);
        tokio::time::sleep(NOTICED).await;
        assert!(conn.close_reason().is_none(), "{frame:?}");
        ctrl.is_asked(1, 0).await;
        control.send(&CoreFrame::Ok).await?;
        ctrl.is_left_alone().await;
        assert_eq!(ctrl.sessions().await, (0, 1, 1), "{frame:?}");
        ctrl.stop().await;
        close_endpoint(&endpoint).await;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn push_goes_on_without_its_client_once_it_has_begun() -> Result<()> {
    // More than a receiver buffers, so that the body is still on its way when the client leaves.
    const BODY_BYTES: u64 = 80 * 1024 * 1024;
    let lab = Lab::new()?;
    let ctrl = lab.controller().await?;
    let (endpoint, addrs) = lab.node_endpoint().await?;
    let path = lab.tmp.path().join("large");
    std::fs::File::create(&path)?.set_len(BODY_BYTES)?;
    let frame = CoreFrame::InstallCore {
        size: BODY_BYTES,
        blake3: Blake3Digest::from_bytes(&[1; 32]),
        revision: "rev-new".into(),
    };
    let options = RemoteCoreOptions {
        direct_addrs: addrs,
        ..pushing(&path)
    };
    let client = ctrl.client(&remote(&lab.binding, frame, options)).await;
    let (conn, mut control) = lab.scripted_node(&endpoint).await?;
    assert!(control.receive().await?.carries_binary());
    let mut body = conn.accept_uni().await.unwrap();
    body.read_exact(&mut [0u8; 1024]).await.unwrap();
    drop(client);
    tokio::time::sleep(NOTICED).await;
    let mut left = tokio::io::sink();
    let received = tokio::io::copy(&mut body, &mut left).await?;
    assert_eq!(received, BODY_BYTES - 1024);
    assert!(conn.close_reason().is_none());
    control.send(&CoreFrame::Ok).await?;
    ctrl.is_left_alone().await;
    let closed = tokio::time::timeout(LAB_LIMIT, conn.closed()).await;
    assert!(closed.is_ok(), "a session that carried a push ends");
    ctrl.stop().await;
    close_endpoint(&endpoint).await;
    Ok(())
}

/// The notice waits behind another request when its client leaves, and is sent all the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn revocation_and_its_notice_go_on_without_their_clients() -> Result<()> {
    let lab = Lab::new()?;
    let ctrl = lab.controller().await?;
    let silent = SilentNode::beside(&lab, "box-silent").await?;
    let revoke = BusRequest::RevokeHost {
        binding: Box::new(lab.binding.clone()),
    };
    // Sent behind a request that ends with the client.
    let mut client = ctrl
        .client(&remote(&silent.lab.binding, CoreFrame::Park, silent.at()))
        .await;
    client.send(&revoke).await?;
    let _reached = silent.endpoint.accept().await.unwrap().await.unwrap();
    assert_eq!(ctrl.stored(&lab.binding)?, None);
    drop(client);
    let stored = || ctrl.stored(&lab.binding).unwrap();
    let state = || stored().map(|binding| binding.state);
    eventually("the Node is not revoked", || {
        state() == Some(HostBindingState::Revoked)
    })
    .await;

    let (endpoint, addrs) = lab.node_endpoint().await?;
    let options = RemoteCoreOptions {
        direct_addrs: addrs,
        ..RemoteCoreOptions::default()
    };
    let notice = remote(&stored().unwrap(), CoreFrame::Revoke, options);
    let client = ctrl.client(&notice).await;
    ctrl.is_asked(1, 1).await;
    drop(client);
    tokio::time::sleep(NOTICED).await;
    let (conn, mut control) = lab.scripted_node(&endpoint).await?;
    assert_eq!(control.receive().await?, CoreFrame::Revoke);
    control.send(&CoreFrame::Ok).await?;
    eventually("the answer is not stored", || {
        stored().is_some_and(|binding| binding.revoke_acknowledged)
    })
    .await;
    ctrl.is_left_alone().await;
    drop(conn);
    ctrl.stop().await;
    close_endpoint(&endpoint).await;
    Ok(())
}

/// The client leaves between the moment when this host stores the pairing and that when the Node
/// does. Without the Node's answer, only one of them would know that they are paired.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn enrollment_is_completed_on_both_sides_or_not_begun() -> Result<()> {
    let lab = Lab::new()?;
    let ctrl = lab.controller().await?;
    let (endpoint, addrs) = lab.node_endpoint().await?;
    let pending = lab.pending("fresh")?;
    let options = RemoteCoreOptions {
        target_endpoint: Some(lab.node_id.endpoint_id()),
        direct_addrs: addrs,
        ..lab.by_fingerprint()
    };
    let client = ctrl
        .client(&remote(&pending, CoreFrame::Park, options))
        .await;

    let records = Arc::new(TrustRecords::default());
    let (ready, is_ready) = tokio::sync::oneshot::channel();
    let (go, may_go) = tokio::sync::oneshot::channel();
    let node = {
        let (records, id) = (Arc::clone(&records), Arc::clone(&lab.node_id));
        let (path, mut binding) = (lab.node_binding_path(), pending.clone());
        let incoming = endpoint.accept().await.unwrap();
        let runtime = tokio::runtime::Handle::current();
        // It waits for a lock below. On a worker, that could stop the timers of all others.
        let work = async move {
            let conn = incoming.await.unwrap();
            let record = records.at(&path);
            ready.send(()).unwrap();
            may_go.await.unwrap();
            let done = node_handshake(&conn, &id, &mut binding, record, "b", "rev-new", None);
            done.await.map(|_control| (conn, binding.state))
        };
        tokio::task::spawn_blocking(move || runtime.block_on(work))
    };
    is_ready.await.unwrap();
    {
        // The Node cannot store the pairing while this is held, so it is held before it begins.
        let _held = records.lock();
        go.send(()).unwrap();
        eventually("this host has not stored the pairing", || {
            let stored = ctrl.stored(&pending).unwrap();
            stored.is_some_and(|binding| binding.state == HostBindingState::Paired)
        })
        .await;
        drop(client);
        tokio::time::sleep(NOTICED).await;
        assert_eq!(ctrl.handler.request_count(), 1);
    }
    let (conn, state) = node.await.unwrap()?;
    assert_eq!(state, HostBindingState::Paired);
    // What the client wanted to ask after that is not asked any more, or its answer not awaited.
    ctrl.is_left_alone().await;
    assert_eq!(ctrl.sessions().await, (0, 0, 0));
    let closed = tokio::time::timeout(LAB_LIMIT, conn.closed()).await;
    assert!(closed.is_ok());
    ctrl.stop().await;
    close_endpoint(&endpoint).await;
    Ok(())
}

/// A client that has closed only its writing half, and one that sends more than its request.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn client_that_can_still_hear_the_answer_gets_it() -> Result<()> {
    for closes in [true, false] {
        let lab = Lab::new()?;
        let ctrl = lab.controller().await?;
        let (endpoint, addrs) = lab.node_endpoint().await?;
        let options = RemoteCoreOptions {
            direct_addrs: addrs,
            ..RemoteCoreOptions::default()
        };
        let request = remote(&lab.binding, CoreFrame::Park, options);
        let (mut reader, mut writer) = ctrl.client(&request).await.into_split();
        if closes {
            writer.shutdown().await?;
        } else {
            kleya_ipc::write_frame(&mut writer, &BusRequest::ListCapabilities).await?;
            writer.write_all(b"no frame").await?;
        }
        tokio::time::sleep(NOTICED).await;
        let (_conn, mut control) = lab.scripted_node(&endpoint).await?;
        assert_eq!(control.receive().await?, CoreFrame::Park);
        tokio::time::sleep(NOTICED).await;
        control.send(&CoreFrame::Parked).await?;
        let first: BusResponse = kleya_ipc::read_frame(&mut reader).await?;
        let BusResponse::RemoteCoreReply { frame, .. } = first else {
            unreachable!("no reply of the Node: {first:?}");
        };
        assert_eq!(frame, CoreFrame::Parked);
        if !closes {
            let second: BusResponse = kleya_ipc::read_frame(&mut reader).await?;
            let capabilities = vec![];
            assert_eq!(second, BusResponse::Capabilities { capabilities });
        }
        assert!(kleya_ipc::read_frame::<_, BusResponse>(&mut reader)
            .await
            .is_err());
        drop(writer);
        ctrl.is_left_alone().await;
        assert_eq!(ctrl.sessions().await, (0, 1, 1));
        ctrl.stop().await;
        close_endpoint(&endpoint).await;
    }
    Ok(())
}
