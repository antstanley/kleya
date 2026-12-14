//! Both ends use real iroh connections and Unix sockets. The single service
//! dial must last through enrollment, repeated CLI clients and revocation.
use super::*;
use crate::remote::{
    controller::{self, Action},
    digest, pairing,
    storage::{JobInput, MachineStore},
    wire::Request,
};
use iroh::{endpoint::presets, EndpointAddr};
use kleya_core::remote::Enrollment;

async fn command(root: &Path, a: &mut Admission<'_>, action: Action) -> Result<i32> {
    controller::local(
        root,
        a,
        vec![action],
        Instant::now() + HELLO,
        &CancellationToken::new(),
    )
    .await
}

async fn binary(root: &Path, a: &mut Admission<'_>) -> Result<()> {
    let mut ch = acquire(root, a).await?;
    for op in [STATUS, STOP] {
        let mut other = connect(root).await?.ok_or_else(protocol)?;
        request(&mut other, op).await?;
        assert_eq!(other.read_u8().await?, u8::MAX);
    }
    ch.send(&Frame::Check).await?;
    assert!(matches!(ch.receive().await?, Frame::Ready(true)));
    ch.send(&Frame::Start {
        id: hex::encode(trust::random()?),
        request: Request::Run {
            argv: vec![
                "/bin/sh".into(),
                "-c".into(),
                "head -c 524288 /dev/zero >&2 & cat; wait; exit 37".into(),
            ],
            pty: None,
            term: None,
        },
    })
    .await?;
    let mut input = stream(root, wire::INPUT).await?;
    let mut output = stream(root, wire::OUTPUT).await?;
    let mut error = stream(root, wire::STDERR).await?;
    let bytes = [0xff, 0, 42, 10].repeat(262_144);
    let send = async {
        input.write_all(&bytes).await?;
        input.shutdown().await
    };
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    tokio::try_join!(
        send,
        output.read_to_end(&mut stdout),
        error.read_to_end(&mut stderr)
    )?;
    assert_eq!(stdout.len(), bytes.len());
    assert!(stdout == bytes && stderr == vec![0; 524_288]);
    assert!(matches!(ch.receive().await?, Frame::Finished(37)));
    ch.send(&Frame::Close).await?;
    assert!(matches!(ch.receive().await?, Frame::Closed));
    Ok(())
}

fn binding(controller: EndpointId) -> Binding {
    Binding {
        controller,
        provider: "aws".into(),
        account: "012345678901".into(),
        region: "eu-west-1".into(),
        instance: "i-12345678".into(),
        nonce: "a".repeat(64),
        state: State::Pending,
        enrollment: Enrollment::Fingerprint,
        service: None,
        delivery_key: None,
    }
}

async fn endpoints() -> Result<(Endpoint, Endpoint, EndpointAddr)> {
    let listener = Endpoint::builder(presets::Minimal)
        .alpns(vec![wire::ALPN.to_vec()])
        .bind()
        .await
        .map_err(channel_error)?;
    let service = Endpoint::bind(presets::Minimal)
        .await
        .map_err(channel_error)?;
    let mut address = EndpointAddr::new(listener.id());
    for addr in listener.bound_sockets() {
        if addr.is_ipv4() {
            address = address.with_ip_addr(([127, 0, 0, 1], addr.port()).into());
        }
    }
    Ok((listener, service, address))
}

#[tokio::test]
async fn one_dial_many_invocations() -> Result<()> {
    let home = tempfile::tempdir_in("/tmp")?;
    let root = home.path().join("local");
    storage::private_dir(&root)?;
    let remote = home.path().join("remote");
    storage::private_dir(&remote)?;
    let store = MachineStore {
        home: home.path(),
        state: &remote,
    };
    let (listener, service, address) = endpoints().await?;
    let mut record = binding(listener.id());
    let dir = root.join("aws/012345678901/eu-west-1");
    storage::private_dir(&dir)?;
    let path = dir.join("i-12345678.json");
    record.save(&path)?;
    let mut copy = record.clone();
    let peer = async {
        let c = service
            .connect(address, wire::ALPN)
            .await
            .map_err(channel_error)?;
        let state = remote.join("binding.json");
        let mut ch = pairing::service(&c, service.id(), &mut copy, &state, None).await?;
        tokio::select! {
            result=daemon::session(&c,&mut ch,&mut copy,&state,&store,async ||true)=>result,
            // Once revoked the broker can close before the final QUIC ACK.
            result=wire::heartbeat(&c,false)=>match copy.state {
                State::Revoked => Ok(()),
                _ => result,
            },
        }
    };
    let local = async {
        while !root.join(SOCKET).exists() {
            tokio::task::yield_now().await;
        }
        let fp = digest(service.id().as_bytes());
        let mut a = Admission {
            record: &mut record,
            path: &path,
            fingerprint: Some(&fp),
            provider: None,
        };
        command(&root, &mut a, Action::Enroll).await?;
        assert_eq!(a.record.state, State::Paired);
        a.fingerprint = None;
        // A stale caller cannot select the parked peer with another nonce.
        a.record.nonce = "b".repeat(64);
        assert!(acquire(&root, &mut a).await.is_err());
        a.record.nonce = "a".repeat(64);
        let machine = br#"{"version":1,"env":{"PERSIST":"yes"}}"#;
        command(&root, &mut a, Action::Configure(machine.to_vec())).await?;
        let job = JobInput {
            document: br#"{"version":1,"script":"x.sh","commands":[["test","-f","marker"]]}"#
                .to_vec(),
            script: Some(b"test \"$PERSIST\" = yes && touch marker".to_vec()),
        };
        command(&root, &mut a, Action::Apply(job)).await?;
        for _ in 0..5 {
            assert_eq!(
                command(
                    &root,
                    &mut a,
                    Action::Exec(vec!["/bin/sh".into(), "-c".into(), "exit 0".into()], false)
                )
                .await?,
                0
            );
        }
        binary(&root, &mut a).await?;
        let mut status = connect(&root).await?.ok_or_else(protocol)?;
        request(&mut status, STATUS).await?;
        assert_eq!(status.read_u8().await?, 1);
        command(&root, &mut a, Action::Revoke).await?;
        assert_eq!(a.record.state, State::Revoked);
        let mut stop = connect(&root).await?.ok_or_else(protocol)?;
        request(&mut stop, STOP).await?;
        assert_eq!(stop.read_u8().await?, 0);
        Ok::<_, kleya_core::Error>(())
    };
    timeout(Duration::from_secs(30), async {
        tokio::try_join!(serve(&root, &listener), peer, local)
    })
    .await
    .map_err(channel_error)??;
    assert_eq!(copy.state, State::Revoked);
    assert!(!root.join(SOCKET).exists());
    Ok(())
}

#[tokio::test]
async fn bind_replaces_only_stale_sockets() -> Result<()> {
    let home = tempfile::tempdir_in("/tmp")?;
    let path = home.path().join(SOCKET);
    fs::write(&path, "keep")?;
    assert!(Socket::bind(path.clone()).is_err());
    assert_eq!(fs::read(&path)?, b"keep");
    fs::remove_file(&path)?;
    drop(UnixListener::bind(&path)?);
    let socket = Socket::bind(path.clone())?;
    assert_eq!(path.metadata()?.mode() & 0o777, 0o600);
    let _client = connect(home.path()).await?.ok_or_else(protocol)?;
    socket.accept().await?;
    drop(socket);
    assert!(!path.exists());
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn serve_waits_for_a_closing_daemon() -> Result<()> {
    let home = tempfile::tempdir()?;
    let dir = home.path().join("daemon");
    let held = trust::lock(&dir)?;
    // A daemon that stays up still refuses a duplicate.
    assert!(claim(&dir).await.is_err());
    let release = async move {
        tokio::time::sleep(Duration::from_secs(1)).await;
        drop(held);
    };
    let (claimed, ()) = tokio::join!(claim(&dir), release);
    claimed?;
    assert!(trust::lock(&dir).is_ok());
    Ok(())
}

#[tokio::test]
async fn a_silent_dial_does_not_delay_the_next() -> Result<()> {
    let (listener, silent, address) = endpoints().await?;
    let service = Endpoint::bind(presets::Minimal)
        .await
        .map_err(channel_error)?;
    let record = binding(listener.id());
    let waiting = Waiting::default();
    // Queued first, this one completes the handshake and never greets.
    let quiet = async {
        let c = silent
            .connect(address.clone(), wire::ALPN)
            .await
            .map_err(channel_error)?;
        c.closed().await;
        Ok::<_, kleya_core::Error>(())
    };
    let local = async {
        tokio::time::sleep(Duration::from_millis(400)).await;
        let session = timeout(HELLO / 2, incoming(&waiting, &record))
            .await
            .map_err(channel_error)?;
        assert!(session.conn.remote_id() == service.id());
        Ok::<_, kleya_core::Error>(())
    };
    tokio::select! {
        biased;
        result=local=>result,
        result=quiet=>result,
        result=greets(&service,address.clone(),&record)=>result,
        result=park(&listener,&waiting)=>result,
    }
}

/// Dial shortly after the test begins, greet as the selected service and stay.
async fn greets(service: &Endpoint, address: EndpointAddr, record: &Binding) -> Result<()> {
    tokio::time::sleep(Duration::from_millis(200)).await;
    let c = service
        .connect(address, wire::ALPN)
        .await
        .map_err(channel_error)?;
    let mut ch = Control::open(&c).await?;
    ch.send(&Frame::Hello {
        instance: record.instance.clone(),
        nonce: record.nonce.clone(),
    })
    .await?;
    c.closed().await;
    Ok(())
}

#[tokio::test]
async fn abandoned_dials_are_not_greeted() -> Result<()> {
    let (listener, silent, address) = endpoints().await?;
    let service = Endpoint::bind(presets::Minimal)
        .await
        .map_err(channel_error)?;
    let record = binding(listener.id());
    let waiting = Waiting::default();
    // Enough to occupy every greeting until the hello timeout, were they greeted.
    let mut quiet = JoinSet::new();
    for _ in 0..GREETING {
        let (silent, address) = (silent.clone(), address.clone());
        quiet.spawn(async move {
            if let Ok(c) = silent.connect(address, wire::ALPN).await {
                c.closed().await;
            }
        });
    }
    // Held for as long as a service keeps a dial open.
    let held = Instant::now()
        .checked_sub(daemon::DIAL)
        .ok_or_else(protocol)?;
    for _ in 0..GREETING {
        let dial = listener.accept().await.ok_or_else(protocol)?;
        let mut dials = waiting.dials.lock().map_err(channel_error)?;
        dials.push_back((held, dial));
    }
    let local = async {
        tokio::time::sleep(Duration::from_millis(400)).await;
        let session = timeout(HELLO / 2, incoming(&waiting, &record))
            .await
            .map_err(channel_error)?;
        assert!(session.conn.remote_id() == service.id());
        Ok::<_, kleya_core::Error>(())
    };
    tokio::select! {
        biased;
        result=local=>result,
        result=greets(&service,address.clone(),&record)=>result,
        result=park(&listener,&waiting)=>result,
    }
}

#[tokio::test]
async fn reuse_requires_a_responsive_peer() -> Result<()> {
    let (listener, service, address) = endpoints().await?;
    let peer = async {
        let c = service
            .connect(address, wire::ALPN)
            .await
            .map_err(channel_error)?;
        let mut ch = Control::open(&c).await?;
        ch.send(&Frame::Paired).await?;
        assert!(matches!(ch.receive().await?, Frame::Park));
        ch.send(&Frame::Parked).await?;
        assert!(matches!(ch.receive().await?, Frame::Park));
        // Any other outcome, including silence, must not be reused.
        c.close(0u32.into(), b"gone");
        Ok::<_, kleya_core::Error>(())
    };
    let local = async {
        let incoming = listener.accept().await.ok_or_else(protocol)?;
        let conn = incoming.await.map_err(channel_error)?;
        let mut control = Control::accept(&conn).await?;
        assert!(matches!(control.receive().await?, Frame::Paired));
        let mut session = Session {
            conn,
            control,
            heartbeat: None,
            target: binding(listener.id()),
        };
        assert!(session.responsive().await);
        assert!(!session.responsive().await);
        Ok::<_, kleya_core::Error>(())
    };
    timeout(Duration::from_secs(30), async {
        tokio::try_join!(peer, local)
    })
    .await
    .map_err(channel_error)??;
    Ok(())
}

#[test]
fn socket_paths_respect_the_platform_limit() {
    let root = |len: usize| PathBuf::from(format!("/{}", "a".repeat(len - 1)));
    // The longer socket name, its separator and the terminating NUL.
    let longest = SUN_PATH - SOCKET.len() - 2;
    assert!(reachable(&root(longest - 1)));
    assert!(reachable(&root(longest)));
    assert!(!reachable(&root(longest + 1)));
    assert!(reachable(Path::new("/home/user/.config/kleya/remote")));
}
