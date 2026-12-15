//! Both ends use real iroh connections and Unix sockets. The single service
//! dial must last through enrollment, repeated CLI clients and revocation.
use super::{
    dials::{GRACE, GREETING},
    *,
};
use crate::remote::{
    controller::{self, Action},
    daemon, digest, pairing,
    storage::{JobInput, MachineStore},
    wire::Request,
};
use iroh::{endpoint::presets, EndpointAddr};
use kleya_core::remote::Enrollment;
use std::{future::Future, net::Ipv4Addr};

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
    let mut ch = acquire(root, a, false).await?.ch;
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
            zstd: false,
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
        .alpns(vec![wire::ALPN.to_vec(), wire::ALPN_V1.to_vec()])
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
        assert!(acquire(&root, &mut a, false).await.is_err());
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

/// Greet as a current service on its named run and pair by hand.
async fn paired(c: &Connection, record: &Binding, boot: &str) -> Result<Control> {
    let mut ch = Control::open(c).await?;
    ch.send(&Frame::Hello {
        instance: record.instance.clone(),
        nonce: record.nonce.clone(),
        boot: Some(boot.repeat(64)),
    })
    .await?;
    assert!(matches!(ch.receive().await?, Frame::Commit(_)));
    ch.send(&Frame::Paired).await?;
    Ok(ch)
}

/// A parked service stops answering while a command's probe, check and
/// start are already on their way to it. The service returns on a new
/// connection, as the same run or after a restart.
async fn parked_session_goes_silent(restarted: bool) -> Result<()> {
    let home = tempfile::tempdir_in("/tmp")?;
    let root = home.path().join("local");
    storage::private_dir(&root)?;
    let (listener, service, address) = endpoints().await?;
    let mut record = binding(listener.id());
    let greeting = record.clone();
    let dir = root.join("aws/012345678901/eu-west-1");
    storage::private_dir(&dir)?;
    let path = dir.join("i-12345678.json");
    record.save(&path)?;
    let machine = br#"{"version":1}"#;
    let peer = async {
        let first = wire::dial(&service, address.clone()).await?;
        let mut ch = paired(&first, &greeting, "1").await?;
        // The enrolling invocation ends and leaves the session parked.
        assert!(matches!(ch.receive().await?, Frame::Park));
        ch.send(&Frame::Parked).await?;
        // The next one's frames all arrive, and none is answered.
        assert!(matches!(ch.receive().await?, Frame::Park));
        assert!(matches!(ch.receive().await?, Frame::Check));
        let Frame::Start { id, .. } = ch.receive().await? else {
            return Err(protocol());
        };
        first.closed().await;
        let second = wire::dial(&service, address.clone()).await?;
        let mut ch = paired(&second, &greeting, if restarted { "2" } else { "1" }).await?;
        if restarted {
            // Nothing can say whether the first start ran. It is not repeated.
            assert!(ch.receive().await.is_err());
            return Ok(());
        }
        assert!(matches!(ch.receive().await?, Frame::Check));
        ch.send(&Frame::Ready(true)).await?;
        let Frame::Start {
            id: again,
            request: Request::Configure(payload),
        } = ch.receive().await?
        else {
            return Err(protocol());
        };
        // The same operation, which a real service refuses had it run before.
        assert_eq!(again, id);
        assert_eq!(payload.receive(&second, wire::MACHINE).await?, machine);
        ch.send(&Frame::Finished(0)).await?;
        assert!(matches!(ch.receive().await?, Frame::Park));
        ch.send(&Frame::Parked).await?;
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
        command(&root, &mut a, Action::Enroll).await?;
        a.fingerprint = None;
        let result = command(&root, &mut a, Action::Configure(machine.to_vec())).await;
        if restarted {
            assert!(
                matches!(result, Err(kleya_core::Error::Io(e)) if e.to_string().contains("restarted"))
            );
        } else {
            assert_eq!(result?, 0);
        }
        Ok::<_, kleya_core::Error>(())
    };
    timeout(Duration::from_secs(30), async {
        tokio::select! {
            result=serve(&root,&listener)=>result,
            result=async{tokio::try_join!(peer,local)}=>result.map(|_|()),
        }
    })
    .await
    .map_err(channel_error)?
}

#[tokio::test]
async fn a_silent_parked_session_gives_way_to_the_next_dial() -> Result<()> {
    Box::pin(parked_session_goes_silent(false)).await
}

#[tokio::test]
async fn a_start_is_not_repeated_to_a_restarted_service() -> Result<()> {
    Box::pin(parked_session_goes_silent(true)).await
}

/// A state directory under `home` that holds one pending record.
fn recorded(home: &Path, listener: &Endpoint) -> Result<(PathBuf, Binding, PathBuf)> {
    let root = home.join("local");
    storage::private_dir(&root)?;
    let record = binding(listener.id());
    let dir = root.join("aws/012345678901/eu-west-1");
    storage::private_dir(&dir)?;
    let path = dir.join("i-12345678.json");
    record.save(&path)?;
    Ok((root, record, path))
}

/// Enroll through the daemon, then run `actions` as the next invocation.
async fn invocations(
    root: &Path,
    record: &mut Binding,
    path: &Path,
    service: EndpointId,
    actions: Vec<Action>,
) -> Result<i32> {
    while !root.join(SOCKET).exists() {
        tokio::task::yield_now().await;
    }
    let fp = digest(service.as_bytes());
    let mut a = Admission {
        record,
        path,
        fingerprint: Some(&fp),
        provider: None,
    };
    command(root, &mut a, Action::Enroll).await?;
    a.fingerprint = None;
    let until = Instant::now() + HELLO;
    controller::local(root, &mut a, actions, until, &CancellationToken::new()).await
}

/// Run the daemon for as long as `work` takes.
async fn beside_the_daemon(
    root: &Path,
    listener: &Endpoint,
    work: impl Future<Output = Result<()>>,
) -> Result<()> {
    timeout(Duration::from_secs(30), async {
        tokio::select! {
            result=serve(root,listener)=>result,
            result=work=>result,
        }
    })
    .await
    .map_err(channel_error)?
}

/// Whether the peer sends nothing more for a while.
async fn quiet(ch: &mut Control) -> bool {
    let more = timeout(Duration::from_millis(400), ch.rx.read_u8()).await;
    more.is_err()
}

/// A command with nothing to start, only a readiness check, has offered
/// nothing to a parked session that went silent. Its check is asked again
/// of whatever service dials next, a restarted one included.
#[tokio::test]
async fn a_check_alone_is_asked_again_of_a_restarted_service() -> Result<()> {
    let home = tempfile::tempdir_in("/tmp")?;
    let (listener, service, address) = endpoints().await?;
    let (root, mut record, path) = recorded(home.path(), &listener)?;
    let greeting = record.clone();
    let peer = async {
        let first = wire::dial(&service, address.clone()).await?;
        let mut ch = paired(&first, &greeting, "1").await?;
        assert!(matches!(ch.receive().await?, Frame::Park));
        ch.send(&Frame::Parked).await?;
        // The probe and the check arrive, and neither is answered.
        assert!(matches!(ch.receive().await?, Frame::Park));
        assert!(matches!(ch.receive().await?, Frame::Check));
        first.closed().await;
        let second = wire::dial(&service, address.clone()).await?;
        let mut ch = paired(&second, &greeting, "2").await?;
        assert!(matches!(ch.receive().await?, Frame::Check));
        ch.send(&Frame::Ready(true)).await?;
        assert!(matches!(ch.receive().await?, Frame::Park));
        ch.send(&Frame::Parked).await?;
        Ok::<_, kleya_core::Error>(())
    };
    let local = async {
        let code = invocations(&root, &mut record, &path, service.id(), Vec::new()).await?;
        assert_eq!(code, 0);
        Ok::<_, kleya_core::Error>(())
    };
    let work = async { tokio::try_join!(peer, local).map(|_| ()) };
    Box::pin(beside_the_daemon(&root, &listener, work)).await
}

/// A service of an earlier release does not remember the operations it has
/// started, so its parked session is sent nothing until it has answered the
/// probe, and its first start waits for its readiness reply.
#[tokio::test]
async fn an_earlier_service_answers_before_anything_more_is_sent() -> Result<()> {
    let home = tempfile::tempdir_in("/tmp")?;
    let (listener, service, address) = endpoints().await?;
    let (root, mut record, path) = recorded(home.path(), &listener)?;
    let greeting = record.clone();
    let machine = br#"{"version":1}"#;
    let peer = async {
        let dial = service.connect(address.clone(), wire::ALPN_V1);
        let c = dial.await.map_err(channel_error)?;
        let mut ch = Control::open(&c).await?;
        ch.send(&Frame::Hello {
            instance: greeting.instance.clone(),
            nonce: greeting.nonce.clone(),
            boot: None,
        })
        .await?;
        assert!(matches!(ch.receive().await?, Frame::Commit(_)));
        ch.send(&Frame::Paired).await?;
        assert!(matches!(ch.receive().await?, Frame::Park));
        ch.send(&Frame::Parked).await?;
        assert!(matches!(ch.receive().await?, Frame::Park));
        assert!(quiet(&mut ch).await);
        ch.send(&Frame::Parked).await?;
        assert!(matches!(ch.receive().await?, Frame::Check));
        assert!(quiet(&mut ch).await);
        ch.send(&Frame::Ready(true)).await?;
        let Frame::Start {
            request: Request::Configure(payload),
            ..
        } = ch.receive().await?
        else {
            return Err(protocol());
        };
        assert_eq!(payload.receive(&c, wire::MACHINE).await?, machine);
        ch.send(&Frame::Finished(0)).await?;
        assert!(matches!(ch.receive().await?, Frame::Park));
        ch.send(&Frame::Parked).await?;
        Ok::<_, kleya_core::Error>(())
    };
    let local = async {
        let actions = vec![Action::Configure(machine.to_vec())];
        let code = invocations(&root, &mut record, &path, service.id(), actions).await?;
        assert_eq!(code, 0);
        Ok::<_, kleya_core::Error>(())
    };
    let work = async { tokio::try_join!(peer, local).map(|_| ()) };
    Box::pin(beside_the_daemon(&root, &listener, work)).await
}

/// A current service names its run in its greeting and an earlier one
/// cannot. A greeting that does otherwise is refused.
#[tokio::test]
async fn a_greeting_names_a_run_on_the_current_protocol_and_only_there() -> Result<()> {
    let (listener, service, address) = endpoints().await?;
    let record = binding(listener.id());
    for (current, named) in [(true, true), (false, false), (true, false), (false, true)] {
        let peer = async {
            let c = if current {
                wire::dial(&service, address.clone()).await?
            } else {
                let dial = service.connect(address.clone(), wire::ALPN_V1);
                dial.await.map_err(channel_error)?
            };
            let mut ch = Control::open(&c).await?;
            ch.send(&Frame::Hello {
                instance: record.instance.clone(),
                nonce: record.nonce.clone(),
                boot: named.then(|| "1".repeat(64)),
            })
            .await?;
            c.closed().await;
            Ok::<_, kleya_core::Error>(())
        };
        let greeted = async {
            let incoming = listener.accept().await.ok_or_else(protocol)?;
            Ok::<_, kleya_core::Error>(hello(incoming, record.clone()).await)
        };
        let session = tokio::select! {
            result=peer=>{result?;return Err(protocol())}
            session=greeted=>session?,
        };
        assert_eq!(session.is_ok(), current == named);
        if let Ok(session) = session {
            assert_eq!(wire::current(&session.conn), current);
            assert_eq!(session.boot != [0; 32], named);
        }
    }
    Ok(())
}

#[tokio::test]
async fn an_earlier_release_may_ask_status_or_stop_but_not_lease() -> Result<()> {
    for (magic, op, known) in [
        (MAGIC, USE, true),
        (MAGIC_V1, STATUS, true),
        (MAGIC_V1, STOP, true),
        (MAGIC_V1, USE, false),
        (&b"kleya/local/0"[..], STATUS, false),
    ] {
        let (mut near, mut far) = UnixStream::pair()?;
        near.write_all(magic).await?;
        near.write_u8(op).await?;
        assert_eq!(header(&mut far).await.ok(), known.then_some(op));
    }
    // A daemon that hangs up on both greetings is reported, not waited for.
    let home = tempfile::tempdir_in("/tmp")?;
    let listener = UnixListener::bind(home.path().join(SOCKET))?;
    let hang_up = async {
        while let Ok(accepted) = listener.accept().await {
            drop(accepted);
        }
    };
    tokio::select! {
        ()=hang_up=>Err(protocol()),
        answer=ask(home.path(),STATUS)=>{assert!(answer.is_err());Ok(())}
    }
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
        boot: Some("0".repeat(64)),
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
    stalled_from(address, count, None)
}

/// A second loopback address, so that dials from it are another source.
#[cfg(target_os = "linux")]
const ELSEWHERE: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 2);

/// `from` is the only address the stalling endpoint sends from.
fn stalled_from(address: EndpointAddr, count: usize, from: Option<Ipv4Addr>) -> Stalled {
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
            let mut builder = Endpoint::builder(presets::Minimal);
            if let Some(from) = from {
                builder = builder.clear_ip_transports().bind_addr((from, 0)).ok()?;
            }
            let endpoint = builder.bind().await.ok()?;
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
/// service dials. `stall` leaves them partway through the handshake, from
/// another address if `from` is given.
async fn crowded(stall: bool, from: Option<Ipv4Addr>) -> Result<()> {
    let (listener, silent, address) = endpoints().await?;
    let service = Endpoint::bind(presets::Minimal)
        .await
        .map_err(channel_error)?;
    let record = binding(listener.id());
    let waiting = Waiting::default();
    let greeting = Notify::new();
    let mut quiet = JoinSet::new();
    let mut flood = stall.then(|| stalled_from(address.clone(), GREETING, from));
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
        if from.is_some() {
            // A source beyond its share gives way at once to another.
            assert!(began.elapsed() < GRACE);
        } else {
            // From one source, no greeting gave way before it had its grace.
            assert!(began.elapsed() >= GRACE);
        }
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
    crowded(false, None).await
}

#[tokio::test]
async fn stalled_handshakes_give_way_to_a_waiting_dial() -> Result<()> {
    crowded(true, None).await
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn another_address_holding_every_greeting_delays_no_one() -> Result<()> {
    // The record is pending, so this is also a box enrolling through a flood.
    crowded(true, Some(ELSEWHERE)).await
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn boxes_sharing_an_address_are_greeted_through_a_flood() -> Result<()> {
    let (listener, service, address) = endpoints().await?;
    let record = binding(listener.id());
    let mut neighbor = record.clone();
    neighbor.instance = "i-87654321".into();
    let waiting = Waiting::default();
    let greeting = Notify::new();
    let mut flood = stalled_from(address.clone(), GREETING, Some(ELSEWHERE));
    // Other boxes behind the same address dial first and are turned away.
    let fleet = async {
        greeting.notified().await;
        let mut boxes = JoinSet::new();
        for _ in 0..dials::SHARE / 2 {
            let (service, address, neighbor) = (service.clone(), address.clone(), neighbor.clone());
            boxes.spawn(async move { greets(&service, address, &neighbor, async {}).await });
        }
        while boxes.join_next().await.is_some() {}
        std::future::pending::<Result<()>>().await
    };
    let local = async {
        (&mut flood.frozen).await.map_err(channel_error)?;
        held(&waiting, GREETING).await?;
        greeting.notify_waiters();
        let session = timeout(HELLO / 2, incoming(&waiting, &record))
            .await
            .map_err(channel_error)?;
        // How soon is for the test before this one and the plan's own
        // tests. Greeting this many at once is slow on a busy machine.
        assert!(session.conn.remote_id() == service.id());
        Ok::<_, kleya_core::Error>(())
    };
    let after = async {
        greeting.notified().await;
        soon().await;
    };
    tokio::select! {
        biased;
        result=local=>result,
        result=fleet=>result,
        result=greets(&service,address.clone(),&record,after)=>result,
        result=park(&listener,&waiting)=>result,
    }
}

#[tokio::test]
async fn a_direct_dial_must_show_it_receives_at_its_address() -> Result<()> {
    let (listener, service, address) = endpoints().await?;
    let waiting = Waiting::default();
    let dial = service.connect(address, wire::ALPN);
    let local = async {
        held(&waiting, 1).await?;
        let held = waiting.held.lock().map_err(channel_error)?;
        let first = held.dials.front().ok_or_else(protocol)?;
        assert!(first.dial.remote_addr_validated());
        assert!(matches!(first.source, Source::Net(ip) if ip.is_loopback()));
        Ok::<_, kleya_core::Error>(())
    };
    tokio::select! {
        biased;
        result=local=>result,
        _=dial=>Err(protocol()),
        result=park(&listener,&waiting)=>result,
    }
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
            boot: Some("0".repeat(64)),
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
        waiting.hold(held, Source::Other, dial);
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
            boot: [0; 32],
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
