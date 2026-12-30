//! Revocation of a Node by the `kleyad` that controls it.

use super::*;
use kleya_net::router::RevokedHost;

/// Longer than a local step may take, shorter than any wait for a Node.
const LOCAL_LIMIT: Duration = Duration::from_secs(5);

pub(super) type Refusal = (BusErrorCode, String);

impl Daemon {
    pub(super) async fn revoke_host(
        &self,
        binding: &HostBinding,
    ) -> std::result::Result<RevokedHost, Refusal> {
        let request = BusRequest::RevokeHost {
            binding: Box::new(binding.clone()),
        };
        match self.request(&request).await {
            BusResponse::HostRevoked {
                binding,
                closed_sessions,
            } => Ok(RevokedHost {
                binding: *binding,
                closed_sessions,
            }),
            BusResponse::Error { code, reason } => Err((code, reason)),
            other => unreachable!("unexpected answer {other:?}"),
        }
    }

    /// Send one local request, which must not wait for any other host.
    async fn request(&self, request: &BusRequest) -> BusResponse {
        let hello = BusHello {
            ipc_version: IpcVersion::V1,
            client_kind: BusClientKind::Cli,
            revision: LOCAL_REVISION.to_owned(),
        };
        let mut client = BusClient::connect(&self.socket, &hello).await.unwrap();
        let answer = tokio::time::timeout(LOCAL_LIMIT, client.request(request)).await;
        assert!(answer.is_ok(), "kleyad waited for something");
        answer.unwrap().unwrap()
    }

    /// Open capability sessions, `kleya/core/1` sessions, and parked sessions.
    pub(super) async fn sessions(&self) -> (usize, usize, usize) {
        let parked = self.handler.parked_session_count().await;
        let router = &self.router;
        (
            router.active_session_count(),
            router.core_session_count(),
            parked,
        )
    }

    pub(super) async fn park(
        &self,
        node: &Daemon,
        binding: &HostBinding,
    ) -> std::result::Result<(), Refusal> {
        let options = RemoteCoreOptions::default();
        let answer = self
            .ask(Some(node), binding, CoreFrame::Park, options)
            .await?;
        assert_eq!(answer.frame, CoreFrame::Parked);
        Ok(())
    }

    pub(super) fn stored(&self, binding: &HostBinding) -> Result<Option<HostBinding>> {
        load_host_binding(&self.handler.binding_path(binding))
    }

    pub(super) fn write_record(&self, binding: &HostBinding) -> Result<PathBuf> {
        let path = self.handler.binding_path(binding);
        kleya_net::storage::private_dir(path.parent().unwrap())?;
        save_host_binding(binding, &path)?;
        Ok(path)
    }
}

impl Lab {
    /// A further Node of the same controller, with its own handle.
    pub(super) fn beside(&self, host_id: &str) -> Result<Lab> {
        let mut other = Lab::new()?;
        other.ctrl_id = Arc::clone(&self.ctrl_id);
        other.binding.controller = self.ctrl_id.endpoint_id();
        other.binding.host_id = host_id.into();
        save_host_binding(&other.binding, &other.node_binding_path())?;
        Ok(other)
    }

    fn revoked(&self) -> HostBinding {
        let mut binding = self.binding.clone();
        binding.state = HostBindingState::Revoked;
        binding
    }
}

/// What the Node does while its controller revokes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Behaviour {
    Closed,
    Errors,
    Silent,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn revocation_is_complete_here_whatever_the_node_does() -> Result<()> {
    for behaviour in [Behaviour::Closed, Behaviour::Errors, Behaviour::Silent] {
        let lab = Lab::new()?;
        let ctrl = lab.controller().await?;
        let beside = lab.beside("box-2")?;
        let other = beside.node("rev-new").await?;
        ctrl.park(&other, &beside.binding).await.unwrap();

        let (endpoint, addrs) = lab.node_endpoint().await?;
        let options = RemoteCoreOptions {
            direct_addrs: addrs,
            ..RemoteCoreOptions::default()
        };
        let ask = |frame| ctrl.ask(None, &lab.binding, frame, options.clone());
        let node = async {
            let (conn, mut control) = lab.scripted_node(&endpoint).await?;
            assert_eq!(control.receive().await?, CoreFrame::ListCapabilities);
            Ok::<_, Error>((conn, control))
        };
        // The Node has the request and does not answer it.
        let mut pending = Box::pin(ask(CoreFrame::ListCapabilities));
        let (conn, mut control) = tokio::select! {
            asked = node => asked?,
            answer = &mut pending => unreachable!("answered {answer:?}"),
        };
        match behaviour {
            Behaviour::Closed => conn.close(0u32.into(), b"gone"),
            Behaviour::Errors => {
                let reason = "no".into();
                let code = CoreErrorCode::Io;
                control.send(&CoreFrame::Error { code, reason }).await?;
            }
            Behaviour::Silent => assert_eq!(ctrl.sessions().await, (0, 2, 1)),
        }
        if behaviour != Behaviour::Silent {
            let _ = tokio::time::timeout(LAB_LIMIT, &mut pending).await.unwrap();
        }

        let revoked = ctrl.revoke_host(&lab.binding).await.unwrap();
        assert_eq!(revoked.binding, lab.revoked(), "{behaviour:?}");
        assert_eq!(ctrl.stored(&lab.binding)?, Some(lab.revoked()));
        let open = u64::from(behaviour != Behaviour::Closed);
        assert_eq!(revoked.closed_sessions, open, "{behaviour:?}");
        if behaviour == Behaviour::Silent {
            let failed = tokio::time::timeout(LOCAL_LIMIT, &mut pending)
                .await
                .unwrap();
            assert_eq!(failed.unwrap_err().0, BusErrorCode::Stale);
        }
        drop(pending);
        // Only the session with the other Node is left, and it still works.
        assert_eq!(ctrl.sessions().await, (0, 1, 1), "{behaviour:?}");
        ctrl.park(&other, &beside.binding).await.unwrap();
        let refused = tokio::time::timeout(LOCAL_LIMIT, ask(CoreFrame::Park)).await;
        assert_eq!(refused.unwrap().unwrap_err().0, BusErrorCode::Unauthorized);
        let again = ctrl.revoke_host(&lab.binding).await.unwrap();
        assert_eq!(again.closed_sessions, 0);

        other.stop().await;
        ctrl.stop().await;
        close_endpoint(&endpoint).await;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refused_notice_changes_no_record_and_gives_no_role() -> Result<()> {
    let lab = Lab::new()?;
    let ctrl = lab.controller().await?;
    let (endpoint, addrs) = lab.node_endpoint().await?;
    let revoked = ctrl.revoke_host(&lab.binding).await.unwrap().binding;
    let options = RemoteCoreOptions {
        direct_addrs: addrs,
        ..RemoteCoreOptions::default()
    };
    let node = async {
        let (conn, mut control) = lab.scripted_node(&endpoint).await?;
        assert_eq!(control.receive().await?, CoreFrame::Revoke);
        assert_eq!(ctrl.sessions().await, (0, 0, 0));
        let reason = "disk full".into();
        let code = CoreErrorCode::Io;
        control.send(&CoreFrame::Error { code, reason }).await?;
        conn.closed().await;
        Ok::<_, Error>(())
    };
    let ask = ctrl.ask(None, &revoked, CoreFrame::Revoke, options);
    let (answer, scripted) = tokio::join!(ask, node);
    scripted?;
    assert_refusal(&answer.unwrap().frame, "disk full");
    assert_eq!(ctrl.stored(&lab.binding)?, Some(lab.revoked()));
    assert_eq!(ctrl.sessions().await, (0, 0, 0));
    ctrl.stop().await;
    close_endpoint(&endpoint).await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn revocation_ends_a_transfer_in_the_middle_of_its_body() -> Result<()> {
    // More than the 64 MiB a receiver buffers, so that the whole body cannot be sent unread.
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
    let push = ctrl.ask(None, &lab.binding, frame, options);
    let node = async {
        let (conn, mut control) = lab.scripted_node(&endpoint).await?;
        assert!(control.receive().await?.carries_binary());
        let mut body = conn.accept_uni().await.unwrap();
        body.read_exact(&mut [0u8; 1024]).await.unwrap();
        let revoked = ctrl.revoke_host(&lab.binding).await.unwrap();
        assert_eq!(revoked.closed_sessions, 1);
        Ok::<_, Error>(())
    };
    let both = async { tokio::join!(push, node) };
    let (pushed, scripted) = tokio::time::timeout(LAB_LIMIT, both).await.unwrap();
    scripted?;
    assert_eq!(pushed.unwrap_err().0, BusErrorCode::Io);
    assert_eq!(ctrl.sessions().await, (0, 0, 0));
    ctrl.stop().await;
    close_endpoint(&endpoint).await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn notice_reaches_a_node_of_another_revision_once() -> Result<()> {
    let lab = Lab::new()?;
    let ctrl = lab.controller().await?;
    let node = lab.node("rev-old").await?;
    let options = RemoteCoreOptions::default;
    let notice = |binding| {
        let binding: HostBinding = binding;
        let (ctrl, node) = (&ctrl, &node);
        async move {
            ctrl.ask(Some(node), &binding, CoreFrame::Revoke, options())
                .await
        }
    };

    // The frame alone never revokes, whatever state the request claims.
    ctrl.write_record(&lab.binding)?;
    for claimed in [lab.binding.clone(), lab.revoked()] {
        let refused = notice(claimed).await;
        assert_eq!(refused.unwrap_err().0, BusErrorCode::Invalid);
    }
    let node_record = load_host_binding(&lab.node_binding_path())?.unwrap();
    assert_eq!(node_record.state, HostBindingState::Paired);

    let revoked = ctrl.revoke_host(&lab.binding).await.unwrap().binding;
    let told = notice(revoked.clone()).await.unwrap();
    assert_eq!(told.frame, CoreFrame::Ok);
    assert_eq!(told.node_revision, "rev-old");
    let mut acknowledged = lab.revoked();
    acknowledged.revoke_acknowledged = true;
    assert_eq!(told.binding, acknowledged);
    assert_eq!(ctrl.stored(&lab.binding)?, Some(acknowledged.clone()));
    assert_eq!(ctrl.sessions().await, (0, 0, 0));
    let node_record = load_host_binding(&lab.node_binding_path())?.unwrap();
    assert_eq!(node_record.state, HostBindingState::Revoked);
    assert!(!node_record.revoke_acknowledged);

    // Once acknowledged, nobody is contacted, and a repeated revocation keeps the answer.
    node.stop().await;
    let again = ctrl.revoke_host(&lab.binding).await.unwrap();
    assert_eq!(again.binding, acknowledged);
    let ask = ctrl.ask(None, &revoked, CoreFrame::Revoke, options());
    let repeated = tokio::time::timeout(LOCAL_LIMIT, ask).await.unwrap();
    assert_eq!(repeated.unwrap().binding, acknowledged);
    ctrl.stop().await;
    Ok(())
}

/// Two operators revoke the same Node. The one whose notice waits must not report silence only
/// because the other notice has already made the Node stop answering.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_revocations_at_once_are_both_acknowledged() -> Result<()> {
    let lab = Lab::new()?;
    let ctrl = lab.controller().await?;
    let node = lab.node("rev-new").await?;
    ctrl.park(&node, &lab.binding).await.unwrap();
    let revoke = async || {
        let revoked = ctrl.revoke_host(&lab.binding).await.unwrap();
        let options = RemoteCoreOptions::default();
        let told = ctrl.ask(Some(&node), &revoked.binding, CoreFrame::Revoke, options);
        (revoked.closed_sessions, told.await.unwrap())
    };
    let both = async { tokio::join!(revoke(), revoke()) };
    let (one, two) = tokio::time::timeout(LAB_LIMIT, both).await.unwrap();
    assert_eq!(one.0 + two.0, 1);
    for (_, told) in [one, two] {
        assert_eq!(told.frame, CoreFrame::Ok);
        assert!(told.binding.revoke_acknowledged);
    }
    assert_eq!(ctrl.sessions().await, (0, 0, 0));
    node.stop().await;
    ctrl.stop().await;
    Ok(())
}

/// The test plays the controller, because `kleyad` never keeps two sessions with one Node.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn node_closes_its_other_sessions_and_its_answer_arrives() -> Result<()> {
    let lab = Lab::new()?;
    let node = lab.node("rev-new").await?;
    let alpns = vec![AlpnName::core_v1().as_bytes().to_vec()];
    let endpoint = bind_endpoint(lab.ctrl_id.transport.clone(), alpns, true).await?;
    let ctrl_addrs = loopback_addrs(&endpoint.bound_sockets());
    let state = lab.node_binding_path();
    let served = node.dial_controller(lab.ctrl_id.iroh_id(), &ctrl_addrs, &state);
    let exchange = async {
        let first = endpoint.accept().await.unwrap().await.unwrap();
        let _first_control = lab.greet(&first).await?;
        let addr = build_endpoint_addr(&lab.node_id.endpoint_id(), None, &node.addrs)?;
        let second = dial_alpn(&endpoint, addr, &AlpnName::core_v1()).await?;
        let mut control = lab.greet(&second).await?;
        // The Node has admitted a session once it answers on it.
        control.send(&CoreFrame::Park).await?;
        assert_eq!(control.receive().await?, CoreFrame::Parked);
        assert_eq!(node.router.core_session_count(), 2);

        control.send(&CoreFrame::Revoke).await?;
        let closed = tokio::time::timeout(LOCAL_LIMIT, first.closed()).await;
        assert!(closed.is_ok());
        // The answer waits for a controller that is slow to read it.
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(control.receive().await?, CoreFrame::Ok);
        assert!(second.close_reason().is_none());
        assert_eq!(node.router.core_session_count(), 0);
        assert!(!node.router.is_controller(&lab.ctrl_id.iroh_id()));
        let limit = CLOSE_DRAIN_TIMEOUT + Duration::from_secs(2);
        let closed = tokio::time::timeout(limit, second.closed()).await;
        assert!(closed.is_ok(), "the Node must not wait for ever");
        Ok::<_, Error>(())
    };
    let (_, exchanged) = tokio::join!(served, exchange);
    exchanged?;
    node.stop().await;
    close_endpoint(&endpoint).await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn answer_to_a_notice_is_never_lost() -> Result<()> {
    const RUNS: usize = 20;
    for _ in 0..RUNS {
        let lab = Lab::new()?;
        let ctrl = lab.controller().await?;
        let node = lab.node("rev-new").await?;
        let revoked = ctrl.revoke_host(&lab.binding).await.unwrap().binding;
        let options = RemoteCoreOptions::default();
        let answer = ctrl
            .ask(Some(&node), &revoked, CoreFrame::Revoke, options)
            .await
            .unwrap();
        assert_eq!(answer.frame, CoreFrame::Ok);
        assert!(answer.binding.revoke_acknowledged);
        let kept = load_host_binding(&lab.node_binding_path())?.unwrap();
        assert_eq!(kept.state, HostBindingState::Revoked);
        node.stop().await;
        ctrl.stop().await;
    }
    Ok(())
}

/// The new `kleya-noded` never registers, so it must be rolled back although nobody controls the
/// Node any more.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn installation_that_a_revocation_overtakes_ends_with_its_rollback() -> Result<()> {
    const NEW_NODED: &[u8] = b"new-noded";
    let lab = Lab::new()?;
    let noded = lab.bin().join("kleya-noded");
    std::fs::write(&noded, b"old-noded")?;
    let before = lab.bin_listing()?;
    let pushed_file = lab.tmp.path().join("pushed-noded");
    std::fs::write(&pushed_file, NEW_NODED)?;
    let units = Arc::new(HeldUnits::default());
    let supervisor = CapabilitySupervisor::new(lab.bin(), units.clone())
        .with_probation(Duration::from_millis(100));
    let node = lab.node_with("rev-new", supervisor).await?;
    let ctrl = lab.controller().await?;
    let restarts = || units.restarts.load(Ordering::SeqCst);

    let options = RemoteCoreOptions {
        allow_revision_mismatch: false,
        ..pushing(&pushed_file)
    };
    let push = ctrl.ask(Some(&node), &lab.binding, install_noded(NEW_NODED), options);
    let revoke = async {
        eventually("the unit was not restarted", || restarts() == 1).await;
        let revoked = ctrl.revoke_host(&lab.binding).await.unwrap();
        assert_eq!(revoked.closed_sessions, 1);
        // The Node acknowledges while the installation is still running.
        let options = RemoteCoreOptions::default();
        let told = ctrl.ask(Some(&node), &revoked.binding, CoreFrame::Revoke, options);
        told.await.unwrap()
    };
    let both = async { tokio::join!(push, revoke) };
    let (pushed, told) = tokio::time::timeout(LAB_LIMIT, both).await.unwrap();
    // The controller had sent the whole binary, so it cannot know the outcome.
    assert_eq!(pushed.unwrap_err().0, BusErrorCode::Stale);
    assert!(told.binding.revoke_acknowledged);
    assert_eq!(ctrl.sessions().await, (0, 0, 0));
    assert!(!node.router.is_controller(&lab.ctrl_id.iroh_id()));
    assert_eq!(std::fs::read(&noded)?, NEW_NODED);

    units.release.notify_one();
    eventually("the binary was not rolled back", || restarts() == 2).await;
    assert_eq!(lab.bin_listing()?, before);
    node.stop().await;
    ctrl.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_record_of_the_machine_is_revoked_and_a_new_pairing_is_accepted() -> Result<()> {
    let lab = Lab::new()?;
    let ctrl = lab.controller().await?;
    let node = lab.node("rev-new").await?;
    let mut alias = lab.binding.clone();
    alias.host_id = "box-1-again".into();
    alias.nonce = Blake3Digest::from_bytes(&[8; 32]);
    ctrl.write_record(&alias)?;

    // Pending means never paired, unless kleyad knows better.
    let pending = |nonce: &Blake3Digest| HostBinding {
        nonce: nonce.clone(),
        node_endpoint: None,
        node_pqc: None,
        pairing_key: None,
        state: HostBindingState::Pending,
        ..lab.binding.clone()
    };
    let refused = ctrl.revoke_host(&pending(&lab.binding.nonce)).await;
    assert_eq!(refused.unwrap_err().0, BusErrorCode::Invalid);
    assert!(!ctrl.router.is_revoked_node(&lab.node_id.iroh_id()));
    ctrl.write_record(&lab.binding)?;
    let revoked = ctrl.revoke_host(&pending(&lab.binding.nonce)).await;
    assert_eq!(revoked.unwrap().binding, lab.revoked());
    let other = ctrl.stored(&alias)?.unwrap();
    assert_eq!(other.state, HostBindingState::Revoked);
    let refused = ctrl.park(&node, &alias).await;
    assert_eq!(refused.unwrap_err().0, BusErrorCode::Unauthorized);

    // The Node gets a binding with a new nonce, as an operator would give it.
    let anew = pending(&Blake3Digest::from_bytes(&[9; 32]));
    save_host_binding(&anew, &lab.node_binding_path())?;
    let options = RemoteCoreOptions {
        fingerprint: Some(lab.node_id.fingerprint()),
        target_endpoint: Some(lab.node_id.endpoint_id()),
        ..RemoteCoreOptions::default()
    };
    let enrolled = ctrl.ask(Some(&node), &anew, CoreFrame::Park, options).await;
    let binding = enrolled.unwrap().binding;
    assert_eq!(binding.state, HostBindingState::Paired);
    assert!(!ctrl.router.is_revoked_node(&lab.node_id.iroh_id()));
    ctrl.park(&node, &binding).await.unwrap();
    // The old nonce stays revoked.
    let refused = ctrl.park(&node, &lab.binding).await;
    assert_eq!(refused.unwrap_err().0, BusErrorCode::Unauthorized);
    node.stop().await;
    ctrl.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sessions_end_even_if_the_record_cannot_be_written() -> Result<()> {
    let lab = Lab::new()?;
    let ctrl = lab.controller().await?;
    let node = lab.node("rev-new").await?;
    ctrl.park(&node, &lab.binding).await.unwrap();
    let path = ctrl.handler.binding_path(&lab.binding);
    std::fs::create_dir_all(&path)?;
    let (code, reason) = ctrl.revoke_host(&lab.binding).await.unwrap_err();
    assert_eq!(code, BusErrorCode::Io, "{reason}");
    assert_eq!(ctrl.sessions().await, (0, 0, 0));

    // The refusal does not depend on the record.
    std::fs::remove_dir(&path)?;
    let refused = ctrl.park(&node, &lab.binding).await;
    assert_eq!(refused.unwrap_err().0, BusErrorCode::Unauthorized);
    let repeated = ctrl.revoke_host(&lab.binding).await.unwrap();
    assert_eq!(repeated.binding, lab.revoked());
    assert_eq!(ctrl.stored(&lab.binding)?, Some(lab.revoked()));

    // The record of another machine under this handle stays, and the revocation is kept beside it.
    let mut replaced = lab.binding.clone();
    replaced.nonce = Blake3Digest::from_bytes(&[8; 32]);
    replaced.node_endpoint = Some(HostIdentity::generate_ephemeral()?.endpoint_id());
    ctrl.write_record(&replaced)?;
    let repeated = ctrl.revoke_host(&lab.binding).await.unwrap();
    assert_eq!(repeated.binding, lab.revoked());
    assert_eq!(ctrl.stored(&lab.binding)?, Some(replaced));
    let refused_again = kleya_net::records::revoked_nodes(&ctrl.handler.state_dir)?;
    assert!(refused_again.contains(&lab.node_id.iroh_id()));
    node.stop().await;
    ctrl.stop().await;
    Ok(())
}

fn serve_options(state: &Path, run: &Path) -> ServeOptions {
    ServeOptions {
        state_dir: Some(state.to_path_buf()),
        run_dir: Some(run.to_path_buf()),
        loopback_only: true,
        ..ServeOptions::default()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn revoked_node_is_refused_after_a_restart() -> Result<()> {
    let lab = Lab::new()?;
    let ctrl = lab.controller().await?;
    let revoked = ctrl.revoke_host(&lab.binding).await.unwrap().binding;
    let path = ctrl.handler.binding_path(&revoked);
    ctrl.stop().await;
    std::fs::write(path.with_file_name(".tmpAbCdEf"), b"{")?;

    let (state, run) = (lab.tmp.path().join("ctrl"), lab.tmp.path().join("again"));
    let cancel = CancellationToken::new();
    let serving = tokio::spawn(run_daemon(serve_options(&state, &run), cancel.clone()));
    let hello = BusHello {
        ipc_version: IpcVersion::V1,
        client_kind: BusClientKind::Capability,
        revision: LOCAL_REVISION.to_owned(),
    };
    let socket = run.join(KLEYAD_SOCKET_NAME);
    let connected = tokio::time::timeout(LAB_LIMIT, async {
        loop {
            if let Ok(client) = BusClient::connect(&socket, &hello).await {
                return client;
            }
            assert!(!serving.is_finished(), "kleyad did not start");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    });
    let mut client = connected.await.unwrap();
    let dial = BusRequest::DialPeer {
        peer: lab.node_id.endpoint_id(),
        alpn: AlpnName::space_v1(),
        route_key: None,
        relay_url: None,
        direct_addrs: vec![],
    };
    let refused = client.request(&dial).await?;
    assert!(
        matches!(&refused, BusResponse::Error { code, .. } if *code == BusErrorCode::Unauthorized),
        "{refused:?}"
    );
    cancel.cancel();
    serving.await.unwrap()?;
    Ok(())
}

#[test]
fn kleyad_does_not_start_with_an_unreadable_record() -> Result<()> {
    let tmp = tempfile::tempdir_in("/tmp")?;
    let state = tmp.path().join("state");
    let records = state.join("bindings/manual");
    for dir in [&state, &state.join("bindings"), &records] {
        kleya_net::storage::private_dir(dir)?;
    }
    let broken = records.join(format!("{}.json", "a".repeat(64)));
    std::fs::write(&broken, b"{")?;
    let served = std::process::Command::new(env!("CARGO_BIN_EXE_kleyad"))
        .arg("serve")
        .arg("--state-dir")
        .arg(&state)
        .arg("--run-dir")
        .arg(tmp.path().join("run"))
        .arg("--bin-dir")
        .arg(tmp.path().join("bin"))
        .stdin(std::process::Stdio::null())
        .output()?;
    assert!(!served.status.success());
    let told = String::from_utf8_lossy(&served.stderr);
    assert!(told.contains(broken.to_str().unwrap()), "{told}");
    assert!(!tmp.path().join("run").join(KLEYAD_SOCKET_NAME).exists());
    Ok(())
}

/// A capability that is registered with the `kleyad` of a Node.
struct Capability(BusClient);

impl Capability {
    async fn register(node: &Daemon, name: &str, policy: CapabilityAuthPolicy) -> Result<Self> {
        let hello = BusHello {
            ipc_version: IpcVersion::V1,
            client_kind: BusClientKind::Capability,
            revision: LOCAL_REVISION.to_owned(),
        };
        let of_node = policy == CapabilityAuthPolicy::PairedControllerOnly;
        let descriptor = CapabilityDescriptor {
            capability: CapabilityName::new(name)?,
            instance: if of_node { "default" } else { "work" }.into(),
            alpn: if of_node {
                AlpnName::node_v1()
            } else {
                AlpnName::new("kleya/space/1")?
            },
            route_key: (!of_node).then(|| Blake3Digest::from_bytes(&[7; 32])),
            auth_policy: policy,
            control_socket: "/tmp/unused.sock".into(),
            revision: LOCAL_REVISION.to_owned(),
            ipc_version: IpcVersion::V1,
        };
        let mut client = BusClient::connect(&node.socket, &hello).await?;
        let request = BusRequest::RegisterCapability { descriptor };
        assert_eq!(client.request(&request).await?, BusResponse::Ok);
        Ok(Self(client))
    }

    /// The next notice, or none if there is none for a while.
    async fn notice(&mut self) -> Option<BusResponse> {
        let limit = Duration::from_millis(500);
        let notice = tokio::time::timeout(limit, self.0.recv()).await;
        notice.ok().map(|notice| notice.unwrap())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_revoked_node_tells_the_capability_of_its_controller_and_no_other() -> Result<()> {
    const NODES: CapabilityAuthPolicy = CapabilityAuthPolicy::PairedControllerOnly;
    const SPACES: CapabilityAuthPolicy = CapabilityAuthPolicy::CapabilityE2e;
    let lab = Lab::new()?;
    let ctrl = lab.controller().await?;
    let node = lab.node("rev-new").await?;
    let mut nodes = Capability::register(&node, "nodes", NODES).await?;
    let mut spaces = Capability::register(&node, "spaces", SPACES).await?;
    assert_eq!(nodes.notice().await, None);

    let revoked = ctrl.revoke_host(&lab.binding).await.unwrap().binding;
    let options = RemoteCoreOptions::default();
    let told = ctrl.ask(Some(&node), &revoked, CoreFrame::Revoke, options);
    assert_eq!(told.await.unwrap().frame, CoreFrame::Ok);
    assert_eq!(nodes.notice().await, Some(BusResponse::ControllerRevoked));
    assert_eq!((nodes.notice().await, spaces.notice().await), (None, None));

    // One that was stopped at the time learns it when it comes back.
    drop((nodes, spaces));
    let gone = async {
        while !node.router.list_capabilities().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(LOCAL_LIMIT, gone).await.unwrap();
    let mut nodes = Capability::register(&node, "nodes", NODES).await?;
    let mut spaces = Capability::register(&node, "spaces", SPACES).await?;
    assert_eq!(nodes.notice().await, Some(BusResponse::ControllerRevoked));
    assert_eq!((nodes.notice().await, spaces.notice().await), (None, None));
    // Until the Node has a controller again.
    save_host_binding(&lab.binding, &lab.node_binding_path())?;
    drop(nodes);
    let gone = async {
        while node.router.list_capabilities().len() > 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(LOCAL_LIMIT, gone).await.unwrap();
    let mut nodes = Capability::register(&node, "nodes", NODES).await?;
    assert_eq!(nodes.notice().await, None);
    node.stop().await;
    ctrl.stop().await;
    Ok(())
}
