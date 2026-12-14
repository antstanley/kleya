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
use std::future::Future;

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
        result=greets(&service,address.clone(),&record,soon())=>result,
        result=park(&listener,&waiting)=>result,
    }
}

/// Dial once `after` completes, greet as the selected service and stay.
async fn greets(
    service: &Endpoint,
    address: EndpointAddr,
    record: &Binding,
    after: impl Future<Output = ()>,
) -> Result<()> {
    after.await;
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

async fn soon() {
    tokio::time::sleep(Duration::from_millis(200)).await;
}

/// Wait until at least this many dials are held unanswered.
async fn held(waiting: &Waiting, count: usize) -> Result<()> {
    let arrived = async {
        while waiting.held.lock().map_or(0, |held| held.dials.len()) < count {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    timeout(HELLO / 2, arrived).await.map_err(channel_error)
}

/// Dials from an endpoint that stops running once each has sent its first
/// flight, as a peer that stalls partway through the handshake. They last
/// until the returned handle is dropped.
fn stalled(address: EndpointAddr, count: usize) -> Stalled {
    let (hold, release) = std::sync::mpsc::channel::<()>();
    let (stopped, frozen) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return;
        };
        let dials = runtime.block_on(async {
            let endpoint = Endpoint::bind(presets::Minimal).await.ok()?;
            let mut dials = JoinSet::new();
            for _ in 0..count {
                let (endpoint, address) = (endpoint.clone(), address.clone());
                dials.spawn(async move {
                    if let Ok(c) = endpoint.connect(address, wire::ALPN).await {
                        c.closed().await;
                    }
                });
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
            Some((endpoint, dials))
        });
        // Nothing drives the endpoint from here on.
        let _ = stopped.send(());
        let _ = release.recv();
        let _running = runtime.enter();
        drop(dials);
    });
    Stalled {
        frozen,
        _hold: hold,
    }
}

struct Stalled {
    /// Resolves once the endpoint has stopped running.
    frozen: tokio::sync::oneshot::Receiver<()>,
    _hold: std::sync::mpsc::Sender<()>,
}

/// Every greeting is taken by a dial that never greets before the selected
/// service dials. `stall` leaves them partway through the handshake.
async fn crowded(stall: bool) -> Result<()> {
    let (listener, silent, address) = endpoints().await?;
    let service = Endpoint::bind(presets::Minimal)
        .await
        .map_err(channel_error)?;
    let record = binding(listener.id());
    let waiting = Waiting::default();
    let greeting = Notify::new();
    let mut quiet = JoinSet::new();
    let mut flood = stall.then(|| stalled(address.clone(), GREETING));
    let live = if stall { 0 } else { GREETING };
    for _ in 0..live {
        let (silent, address) = (silent.clone(), address.clone());
        quiet.spawn(async move {
            if let Ok(c) = silent.connect(address, wire::ALPN).await {
                c.closed().await;
            }
        });
    }
    let local = async {
        if let Some(flood) = &mut flood {
            (&mut flood.frozen).await.map_err(channel_error)?;
        }
        held(&waiting, GREETING).await?;
        greeting.notify_one();
        let began = Instant::now();
        let session = timeout(HELLO.saturating_sub(GRACE), incoming(&waiting, &record))
            .await
            .map_err(channel_error)?;
        assert!(session.conn.remote_id() == service.id());
        // No greeting gave way before it had its grace.
        assert!(began.elapsed() >= GRACE);
        Ok::<_, kleya_core::Error>(())
    };
    let after = async {
        greeting.notified().await;
        soon().await;
    };
    tokio::select! {
        biased;
        result=local=>result,
        result=greets(&service,address.clone(),&record,after)=>result,
        result=park(&listener,&waiting)=>result,
    }
}

#[tokio::test]
async fn silent_dials_give_way_to_a_waiting_dial() -> Result<()> {
    crowded(false).await
}

#[tokio::test]
async fn stalled_handshakes_give_way_to_a_waiting_dial() -> Result<()> {
    crowded(true).await
}

#[tokio::test]
async fn a_greeting_keeps_its_place_for_its_grace() -> Result<()> {
    let (listener, service, address) = endpoints().await?;
    let record = binding(listener.id());
    let waiting = Waiting::default();
    let extra = 8;
    let crowded = Notify::new();
    let crowd = async {
        // Passed over once the rest arrive, these wait for a greeting to end.
        let mut first = stalled(address.clone(), extra);
        (&mut first.frozen).await.map_err(channel_error)?;
        held(&waiting, extra).await?;
        Ok::<_, kleya_core::Error>(first)
    };
    let slow = async {
        let _first = crowd.await?;
        // The oldest greeting, so the first to go were grace not given, and
        // slowed by every other greeting starting alongside it.
        let dial = service.connect(address.clone(), wire::ALPN);
        let rest = async {
            held(&waiting, extra + 1).await?;
            let mut rest = stalled(address.clone(), GREETING - 1);
            (&mut rest.frozen).await.map_err(channel_error)?;
            held(&waiting, extra + GREETING).await?;
            crowded.notify_one();
            Ok::<_, kleya_core::Error>(rest)
        };
        let (c, _rest) = tokio::join!(dial, rest);
        let c = c.map_err(channel_error)?;
        let mut ch = Control::open(&c).await?;
        ch.send(&Frame::Hello {
            instance: record.instance.clone(),
            nonce: record.nonce.clone(),
        })
        .await?;
        std::future::pending::<Result<()>>().await
    };
    let local = async {
        crowded.notified().await;
        let session = timeout(HELLO / 2, incoming(&waiting, &record))
            .await
            .map_err(channel_error)?;
        assert!(session.conn.remote_id() == service.id());
        // Dials were waiting for a greeting the whole time it stayed silent.
        held(&waiting, extra).await
    };
    tokio::select! {
        biased;
        result=local=>result,
        result=slow=>result,
        result=park(&listener,&waiting)=>result,
    }
}

#[tokio::test]
async fn a_flood_does_not_push_out_a_fresh_dial() -> Result<()> {
    let (listener, service, address) = endpoints().await?;
    let record = binding(listener.id());
    let waiting = Waiting::default();
    let flooded = Notify::new();
    let mut flood = stalled(address.clone(), WAITING + GREETING);
    let after = async {
        // By now the flood has pushed out its own oldest dials.
        let _ = (&mut flood.frozen).await;
        flooded.notify_one();
    };
    let local = async {
        flooded.notified().await;
        soon().await;
        held(&waiting, WAITING).await?;
        let session = timeout(HELLO / 2, incoming(&waiting, &record))
            .await
            .map_err(channel_error)?;
        assert!(session.conn.remote_id() == service.id());
        Ok::<_, kleya_core::Error>(())
    };
    tokio::select! {
        biased;
        result=local=>result,
        result=greets(&service,address.clone(),&record,after)=>result,
        result=park(&listener,&waiting)=>result,
    }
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
        let mut waiting = waiting.held.lock().map_err(channel_error)?;
        waiting.dials.push_back((held, dial));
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
        result=greets(&service,address.clone(),&record,soon())=>result,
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

struct Bench {
    home: tempfile::TempDir,
    root: PathBuf,
    remote: PathBuf,
    path: PathBuf,
    record: Binding,
    listener: Endpoint,
    service: Endpoint,
    address: EndpointAddr,
}

async fn bench() -> Result<Bench> {
    let home = tempfile::tempdir_in("/tmp")?;
    let root = home.path().join("local");
    storage::private_dir(&root)?;
    let remote = home.path().join("remote");
    storage::private_dir(&remote)?;
    let (listener, service, address) = endpoints().await?;
    let record = binding(listener.id());
    let dir = root.join("aws/012345678901/eu-west-1");
    storage::private_dir(&dir)?;
    let path = dir.join("i-12345678.json");
    record.save(&path)?;
    Ok(Bench {
        home,
        root,
        remote,
        path,
        record,
        listener,
        service,
        address,
    })
}

async fn ask(root: &Path, op: u8) -> Result<u8> {
    let mut socket = connect(root).await?.ok_or_else(protocol)?;
    request(&mut socket, op).await?;
    Ok(socket.read_u8().await?)
}

fn exec(argv: &[&str]) -> Action {
    Action::Exec(argv.iter().map(|&arg| arg.to_owned()).collect(), false)
}

fn not_found(result: &Result<i32>) -> bool {
    matches!(result, Err(e) if e.to_string().contains("program not found"))
}

#[tokio::test]
async fn failed_start_parks_and_the_next_command_reuses_the_session() -> Result<()> {
    let Bench {
        home,
        root,
        remote,
        path,
        mut record,
        listener,
        service,
        address,
    } = bench().await?;
    let store = MachineStore {
        home: home.path(),
        state: &remote,
    };
    let mut copy = record.clone();
    let done = std::cell::Cell::new(false);
    // The service dials once. A dropped session would leave every later
    // command waiting for a dial that never comes.
    let peer = async {
        let c = service
            .connect(address, wire::ALPN)
            .await
            .map_err(channel_error)?;
        let state = remote.join("binding.json");
        let mut ch = pairing::service(&c, service.id(), &mut copy, &state, None).await?;
        let result = tokio::select! {
            result=daemon::session(&c,&mut ch,&mut copy,&state,&store,async ||true)=>result,
            result=wire::heartbeat(&c,false)=>result,
        };
        if done.get() {
            std::future::pending::<()>().await;
        }
        result.and_then(|()| Err(protocol()))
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
        a.fingerprint = None;
        command(
            &root,
            &mut a,
            Action::Configure(br#"{"version":1}"#.to_vec()),
        )
        .await?;
        for _ in 0..2 {
            let missing = command(&root, &mut a, exec(&["/nonexistent/kleya-test"])).await;
            assert!(not_found(&missing), "{missing:?}");
            assert_eq!(ask(&root, STATUS).await?, 1);
            assert_eq!(
                command(&root, &mut a, exec(&["/bin/sh", "-c", "exit 7"])).await?,
                7
            );
        }
        let missing = command(&root, &mut a, exec(&["/nonexistent/kleya-test"])).await;
        assert!(not_found(&missing), "{missing:?}");
        // A stream left over from the refused command would be taken for this
        // command's input and corrupt or truncate it.
        binary(&root, &mut a).await?;
        assert_eq!(ask(&root, STATUS).await?, 1);
        done.set(true);
        assert_eq!(ask(&root, STOP).await?, 0);
        Ok::<_, kleya_core::Error>(())
    };
    Box::pin(timeout(Duration::from_secs(30), async {
        tokio::select! {
            result=async{tokio::try_join!(serve(&root, &listener), local)}=>result.map(|_|()),
            result=peer=>result,
        }
    }))
    .await
    .map_err(channel_error)?
}

#[tokio::test]
async fn failed_start_against_a_service_without_park_falls_back_to_a_new_dial() -> Result<()> {
    let Bench {
        home: _home,
        root,
        remote,
        path,
        mut record,
        listener,
        service,
        address,
    } = bench().await?;
    let mut copy = record.clone();
    // An older service: no start acknowledgement beyond its output stream,
    // input accepted only after output opened, and Park ends the session.
    let peer = async {
        let state = remote.join("binding.json");
        for round in 0..2 {
            let c = service
                .connect(address.clone(), wire::ALPN)
                .await
                .map_err(channel_error)?;
            let mut ch = pairing::service(&c, service.id(), &mut copy, &state, None).await?;
            let script = async {
                assert!(matches!(ch.receive().await?, Frame::Check));
                ch.send(&Frame::Ready(true)).await?;
                assert!(matches!(ch.receive().await?, Frame::Start { .. }));
                if round == 0 {
                    ch.send(&Frame::Failed("program not found".into())).await?;
                } else {
                    let mut out = wire::writer(&c, wire::OUTPUT).await?;
                    let mut err = wire::writer(&c, wire::STDERR).await?;
                    let _input = wire::reader(&c, wire::INPUT).await?;
                    out.finish().map_err(channel_error)?;
                    err.finish().map_err(channel_error)?;
                    ch.send(&Frame::Finished(0)).await?;
                }
                assert!(matches!(ch.receive().await?, Frame::Park));
                Ok::<_, kleya_core::Error>(())
            };
            tokio::select! {
                result=script=>result?,
                _=wire::heartbeat(&c,false)=>return Err(protocol()),
            }
            c.close(0u32.into(), b"unknown frame");
        }
        Ok::<_, kleya_core::Error>(())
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
        // The refusal is still reported, promptly, and nothing is kept.
        let refused = command(&root, &mut a, exec(&["/bin/true"])).await;
        assert!(not_found(&refused), "{refused:?}");
        assert_eq!(ask(&root, STATUS).await?, 0);
        a.fingerprint = None;
        assert_eq!(command(&root, &mut a, exec(&["/bin/true"])).await?, 0);
        assert_eq!(ask(&root, STATUS).await?, 0);
        assert_eq!(ask(&root, STOP).await?, 0);
        Ok::<_, kleya_core::Error>(())
    };
    timeout(Duration::from_secs(30), async {
        tokio::try_join!(serve(&root, &listener), peer, local)
    })
    .await
    .map_err(channel_error)??;
    Ok(())
}

/// Run `body` through the daemon against the real service session. The
/// service dials once, so a session that should have been kept is missed.
async fn against_service(
    body: impl AsyncFnOnce(&Path, &mut Admission<'_>, &std::cell::Cell<bool>) -> Result<()>,
) -> Result<()> {
    let Bench {
        home,
        root,
        remote,
        path,
        mut record,
        listener,
        service,
        address,
    } = bench().await?;
    let store = MachineStore {
        home: home.path(),
        state: &remote,
    };
    let mut copy = record.clone();
    // Set once the service session is expected to end.
    let done = std::cell::Cell::new(false);
    let peer = async {
        let c = service
            .connect(address, wire::ALPN)
            .await
            .map_err(channel_error)?;
        let state = remote.join("binding.json");
        let mut ch = pairing::service(&c, service.id(), &mut copy, &state, None).await?;
        let result = tokio::select! {
            result=daemon::session(&c,&mut ch,&mut copy,&state,&store,async ||true)=>result,
            result=wire::heartbeat(&c,false)=>result,
        };
        if done.get() {
            std::future::pending::<()>().await;
        }
        result.and_then(|()| Err(protocol()))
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
        a.fingerprint = None;
        command(
            &root,
            &mut a,
            Action::Configure(br#"{"version":1}"#.to_vec()),
        )
        .await?;
        body(&root, &mut a, &done).await?;
        done.set(true);
        assert_eq!(ask(&root, STOP).await?, 0);
        Ok::<_, kleya_core::Error>(())
    };
    Box::pin(timeout(Duration::from_secs(30), async {
        tokio::select! {
            result=async{tokio::try_join!(serve(&root, &listener), local)}=>result.map(|_|()),
            result=peer=>result,
        }
    }))
    .await
    .map_err(channel_error)?
}

async fn start(ch: &mut ClientControl, script: &str, pty: Option<wire::Size>) -> Result<()> {
    ch.send(&Frame::Check).await?;
    assert!(matches!(ch.receive().await?, Frame::Ready(true)));
    ch.send(&Frame::Start {
        id: hex::encode(trust::random()?),
        request: Request::Run {
            argv: vec!["/bin/sh".into(), "-c".into(), script.into()],
            pty,
            term: None,
        },
    })
    .await
}

async fn silent(ch: &mut ClientControl) -> bool {
    timeout(Duration::from_millis(200), ch.receive())
        .await
        .is_err()
}

async fn settle(mut ch: ClientControl) -> Result<()> {
    ch.send(&Frame::Close).await?;
    assert!(matches!(ch.receive().await?, Frame::Closed));
    Ok(())
}

const PATIENCE: Duration = Duration::from_secs(5);

#[tokio::test]
async fn output_flows_before_input_opens_and_the_status_waits_for_it() -> Result<()> {
    against_service(
        async |root: &Path, a: &mut Admission<'_>, _: &std::cell::Cell<bool>| {
            // A program that reads its input late has already been heard from.
            let mut ch = acquire(root, a).await?;
            start(&mut ch, "echo early; cat", None).await?;
            let mut out = stream(root, wire::OUTPUT).await?;
            let mut first = [0; 6];
            timeout(PATIENCE, out.read_exact(&mut first))
                .await
                .map_err(channel_error)??;
            assert_eq!(&first, b"early\n");
            let mut err = stream(root, wire::STDERR).await?;
            let mut input = stream(root, wire::INPUT).await?;
            input.write_all(b"x").await?;
            input.shutdown().await?;
            let (mut rest, mut errors) = (Vec::new(), Vec::new());
            tokio::try_join!(out.read_to_end(&mut rest), err.read_to_end(&mut errors))?;
            assert_eq!((rest.as_slice(), errors.len()), (&b"x"[..], 0));
            assert!(matches!(ch.receive().await?, Frame::Finished(0)));
            settle(ch).await?;

            // A program that exits at once has delivered everything, but its
            // status is held back until its input stream has been taken.
            let mut ch = acquire(root, a).await?;
            start(&mut ch, "echo gone; exit 3", None).await?;
            let mut out = stream(root, wire::OUTPUT).await?;
            let mut err = stream(root, wire::STDERR).await?;
            let (mut all, mut errors) = (Vec::new(), Vec::new());
            timeout(PATIENCE, async {
                tokio::try_join!(out.read_to_end(&mut all), err.read_to_end(&mut errors))
            })
            .await
            .map_err(channel_error)??;
            assert_eq!((all.as_slice(), errors.len()), (&b"gone\n"[..], 0));
            assert!(silent(&mut ch).await);
            let _input = stream(root, wire::INPUT).await?;
            assert!(matches!(ch.receive().await?, Frame::Finished(3)));
            settle(ch).await?;

            // The same holds on a terminal.
            let mut ch = acquire(root, a).await?;
            let size = wire::Size { rows: 25, cols: 80 };
            start(&mut ch, "echo early; read -r line", Some(size)).await?;
            let mut out = stream(root, wire::OUTPUT).await?;
            let mut seen = Vec::new();
            timeout(PATIENCE, async {
                while !seen.windows(5).any(|w| w == b"early") {
                    let mut chunk = [0; 64];
                    let n = out.read(&mut chunk).await?;
                    assert_ne!(n, 0);
                    seen.extend_from_slice(&chunk[..n]);
                }
                Ok::<_, kleya_core::Error>(())
            })
            .await
            .map_err(channel_error)??;
            assert!(silent(&mut ch).await);
            let mut input = stream(root, wire::INPUT).await?;
            input.write_all(b"go\n").await?;
            assert!(matches!(ch.receive().await?, Frame::Finished(0)));
            settle(ch).await?;

            // The comparison switch restores the order that held output back.
            let gated = br#"{"version":1,"env":{"KLEYA_GATED_INPUT":"1"}}"#;
            command(root, a, Action::Configure(gated.to_vec())).await?;
            let mut ch = acquire(root, a).await?;
            start(&mut ch, "echo late", None).await?;
            let mut out = stream(root, wire::OUTPUT).await?;
            let mut err = stream(root, wire::STDERR).await?;
            let mut byte = [0; 1];
            assert!(
                timeout(Duration::from_millis(300), out.read_exact(&mut byte))
                    .await
                    .is_err()
            );
            let _input = stream(root, wire::INPUT).await?;
            let (mut all, mut errors) = (Vec::new(), Vec::new());
            tokio::try_join!(out.read_to_end(&mut all), err.read_to_end(&mut errors))?;
            assert_eq!(all, b"late\n");
            assert!(matches!(ch.receive().await?, Frame::Finished(0)));
            settle(ch).await?;
            assert_eq!(ask(root, STATUS).await?, 1);
            Ok(())
        },
    )
    .await
}

#[tokio::test]
async fn failure_after_output_opens_ends_the_session_instead_of_parking_it() -> Result<()> {
    against_service(
        async |root: &Path, a: &mut Admission<'_>, done: &std::cell::Cell<bool>| {
            let mut ch = acquire(root, a).await?;
            start(&mut ch, "echo up; cat", None).await?;
            let mut out = stream(root, wire::OUTPUT).await?;
            let mut first = [0; 3];
            timeout(PATIENCE, out.read_exact(&mut first))
                .await
                .map_err(channel_error)??;
            // Input is never opened. Any control frame cancels a running program,
            // and the refusal now arrives with streams the client may not hold.
            done.set(true);
            ch.send(&Frame::Check).await?;
            assert!(matches!(ch.receive().await?, Frame::Failed(_)));
            // The client believes the session is reusable. The service does not answer.
            let closing = async {
                ch.send(&Frame::Close).await?;
                ch.receive().await
            };
            assert!(closing.await.is_err());
            assert_eq!(ask(root, STATUS).await?, 0);
            Ok(())
        },
    )
    .await
}

/// Stands in for the CLI front end on a host without provider credentials,
/// so `scripts/measure-input-order.sh` can time a real daemon against a real
/// service. One process is one invocation. `KLEYA_WAN` selects `controller`
/// (create and print the controller identity), `enroll`, `configure` or `exec`.
#[tokio::test]
#[ignore = "needs a running daemon and a real service, see scripts/measure-input-order.sh"]
async fn wan() -> Result<()> {
    crate::remote::timing::start();
    let var = |name: &str| std::env::var(name).map_err(|_| protocol());
    let root = Registry::root()?;
    let role = var("KLEYA_WAN")?;
    if role == "controller" {
        storage::private_dir(&root)?;
        println!("{}", trust::identity(&root, true)?.public());
        return Ok(());
    }
    let registry = Registry::at(
        root.clone(),
        var("KLEYA_WAN_ACCOUNT")?,
        var("KLEYA_WAN_REGION")?,
    )?;
    let path = registry.path(&InstanceId::new(&var("KLEYA_WAN_INSTANCE")?)?);
    let mut record = if let Some(found) = Binding::load(&path)? {
        found
    } else {
        storage::private_dir(path.parent().ok_or_else(protocol)?)?;
        let new = Binding {
            controller: trust::identity(&root, false)?.public(),
            provider: "aws".into(),
            account: var("KLEYA_WAN_ACCOUNT")?,
            region: var("KLEYA_WAN_REGION")?,
            instance: var("KLEYA_WAN_INSTANCE")?,
            nonce: var("KLEYA_WAN_NONCE")?,
            state: State::Pending,
            enrollment: Enrollment::Fingerprint,
            service: None,
            delivery_key: None,
        };
        new.save(&path)?;
        new
    };
    let fingerprint = std::env::var("KLEYA_WAN_FINGERPRINT").ok();
    let mut a = Admission {
        record: &mut record,
        path: &path,
        fingerprint: fingerprint.as_deref(),
        provider: None,
    };
    let action = match role.as_str() {
        "enroll" => Action::Enroll,
        "configure" => Action::Configure(
            std::env::var("KLEYA_WAN_MACHINE")
                .unwrap_or_else(|_| r#"{"version":1}"#.into())
                .into_bytes(),
        ),
        _ => Action::Exec(
            serde_json::from_str(&var("KLEYA_WAN_ARGV")?).map_err(|_| protocol())?,
            false,
        ),
    };
    let deadline = Instant::now() + Duration::from_mins(1);
    let code = controller::local(
        &root,
        &mut a,
        vec![action],
        deadline,
        &CancellationToken::new(),
    )
    .await?;
    assert_eq!(code, 0);
    Ok(())
}
