//! File copy through the local daemon. Successful copies leave the session
//! parked for the next invocation, in either direction.
use super::*;
use crate::remote::copy::{plan, CHUNK};
use std::cell::Cell;

fn noise(len: usize) -> Vec<u8> {
    let mut state = 0x2545_f491_4f6c_dd1d_u64;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state.to_le_bytes()[0]
        })
        .collect()
}

/// The service's session loop, dialing again whenever a session ends.
async fn service(
    endpoint: &Endpoint,
    address: &EndpointAddr,
    record: &mut Binding,
    state: &Path,
    store: &MachineStore<'_>,
    dials: &Cell<u32>,
) -> Result<()> {
    loop {
        let dial = endpoint.connect(address.clone(), wire::ALPN).await;
        let Ok(c) = dial else {
            tokio::time::sleep(Duration::from_millis(50)).await;
            continue;
        };
        let Ok(mut ch) = pairing::service(&c, endpoint.id(), record, state, None).await else {
            continue;
        };
        dials.set(dials.get() + 1);
        tokio::select! {
            _ = daemon::session(&c, &mut ch, record, state, store, async || true) => (),
            _ = wire::heartbeat(&c, false) => (),
        }
        c.close(0u32.into(), b"finished");
    }
}

async fn copy(root: &Path, a: &mut Admission<'_>, source: &str, dest: &str) -> Result<i32> {
    command(
        root,
        a,
        plan(source, dest, false, dest.ends_with("resumed"))?,
    )
    .await
}

/// An upload the box cannot write is stopped through the relay, reports the
/// box's reason and leaves nothing behind. Its session is not kept.
async fn stopped_upload(
    root: &Path,
    a: &mut Admission<'_>,
    work: &Path,
    files: &Path,
) -> Result<()> {
    let full = work.join("full");
    fs::create_dir(&full)?;
    crate::remote::copy::tests::refuse_writes(&full);
    let size = 1 << 33;
    let big = files.join("big");
    fs::File::create(&big)?.set_len(size)?;
    let action = plan(
        big.to_str().ok_or_else(protocol)?,
        ":full/big",
        false,
        false,
    )?;
    let Action::Upload(upload) = &action else {
        return Err(protocol());
    };
    let mut probe = upload.probe()?;
    let status = command(root, a, action).await;
    assert!(status.is_err_and(|e| e.to_string().contains("remote copy failed")));
    assert!(std::io::Seek::stream_position(&mut probe)? < size / 4);
    assert_eq!(fs::read_dir(&full)?.count(), 0);
    fs::remove_file(&big)?;
    // A file sent whole before the box refuses it still ends with the reason.
    let small = files.join("small");
    fs::write(&small, b"does not fit")?;
    let action = plan(
        small.to_str().ok_or_else(protocol)?,
        ":full/small",
        false,
        false,
    )?;
    let status = command(root, a, action).await;
    assert!(status.is_err_and(|e| e.to_string().contains("remote copy failed")));
    assert_eq!(fs::read_dir(&full)?.count(), 0);
    fs::remove_file(&small)?;
    Ok(())
}

#[tokio::test]
async fn copies_keep_the_parked_session() -> Result<()> {
    let home = tempfile::tempdir_in("/tmp")?;
    let at = |name: &str| home.path().join(name);
    let (root, remote, work, files) = (at("local"), at("remote"), at("work"), at("files"));
    for dir in [&root, &remote, &work, &files] {
        storage::private_dir(dir)?;
    }
    let remote_pqc = trust::pqc_identity(&remote, true)?;
    let store = MachineStore {
        home: &work,
        state: &remote,
    };
    let (listener, endpoint, address) = endpoints().await?;
    let mut record = binding(listener.id());
    let dir = root.join("aws/012345678901/eu-west-1");
    storage::private_dir(&dir)?;
    let path = dir.join("i-12345678.json");
    record.save(&path)?;
    let mut peer = record.clone();
    let dials = Cell::new(0);
    let state = remote.join("binding.json");
    let data = noise(CHUNK * 9 + 77);
    fs::write(work.join("down.bin"), &data)?;
    fs::write(files.join("up.bin"), &data[..CHUNK * 5 + 3])?;
    let local = |name: &str| files.join(name).to_str().map(str::to_owned);
    let invocations = async {
        while !root.join(SOCKET).exists() {
            tokio::task::yield_now().await;
        }
        let fp = trust::service_fingerprint(
            endpoint.id(),
            aws_lc_rs::signature::KeyPair::public_key(&remote_pqc).as_ref(),
        );
        let mut a = Admission {
            record: &mut record,
            path: &path,
            fingerprint: Some(&fp),
            provider: None,
        };
        command(&root, &mut a, Action::Enroll).await?;
        a.fingerprint = None;
        let (down, up) = (local("down.bin"), local("up.bin"));
        let (down, up) = (down.ok_or_else(protocol)?, up.ok_or_else(protocol)?);
        assert_eq!(copy(&root, &mut a, ":down.bin", &down).await?, 0);
        assert_eq!(fs::read(&down)?, data);
        let exec = Action::Exec(vec!["/bin/sh".into(), "-c".into(), "exit 0".into()], false);
        assert_eq!(command(&root, &mut a, exec).await?, 0);
        assert_eq!(copy(&root, &mut a, &up, ":~/sent.bin").await?, 0);
        assert_eq!(fs::read(work.join("sent.bin"))?, &data[..CHUNK * 5 + 3]);
        let resumed = local("resumed").ok_or_else(protocol)?;
        assert_eq!(copy(&root, &mut a, ":sent.bin", &resumed).await?, 0);
        assert_eq!(fs::read(&resumed)?, &data[..CHUNK * 5 + 3]);
        // Every invocation so far used the one dial.
        let mut status = connect(&root).await?.ok_or_else(protocol)?;
        request(&mut status, STATUS).await?;
        assert_eq!(status.read_u8().await?, 1);
        assert_eq!(dials.get(), 1);
        // A refused copy ends its session. The next one waits for a new dial.
        let missing = local("missing").ok_or_else(protocol)?;
        let refused = copy(&root, &mut a, ":missing", &missing).await;
        assert!(refused.is_err_and(|e| e.to_string().contains("source file not found")));
        fs::remove_file(&down)?;
        assert_eq!(copy(&root, &mut a, ":down.bin", &down).await?, 0);
        assert_eq!(fs::read(&down)?, data);
        assert_eq!(dials.get(), 2);
        stopped_upload(&root, &mut a, &work, &files).await?;
        assert_eq!(copy(&root, &mut a, ":sent.bin", &missing).await?, 0);
        // Each of the two refused uploads ended its session.
        assert_eq!(dials.get(), 4);
        fs::remove_file(&missing)?;
        let mut stop = connect(&root).await?.ok_or_else(protocol)?;
        request(&mut stop, STOP).await?;
        assert_eq!(stop.read_u8().await?, 0);
        Ok::<_, kleya_core::Error>(())
    };
    let served = async { tokio::try_join!(serve(&root, &listener), invocations) };
    let both = Box::pin(async {
        tokio::select! {
            result = served => result.map(|_| ()),
            result = service(&endpoint, &address, &mut peer, &state, &store, &dials) => result,
        }
    });
    timeout(Duration::from_secs(60), both)
        .await
        .map_err(channel_error)??;
    let mut left = fs::read_dir(&files)?
        .map(|entry| Ok(entry?.file_name()))
        .collect::<Result<Vec<_>>>()?;
    left.sort();
    assert_eq!(left, ["down.bin", "resumed", "up.bin"]);
    Ok(())
}

/// What the service on the next dial does with the copy offered again.
async fn second_session(c: &Connection, ch: &mut Control, first: Option<String>) -> Result<()> {
    // Only a copy that was not offered before has read its partial file.
    let resumed = first.is_none();
    assert!(matches!(ch.receive().await?, Frame::Check));
    ch.send(&Frame::Ready(true)).await?;
    let Frame::Start { id, request } = ch.receive().await? else {
        return Err(protocol());
    };
    let Request::Fetch { resume, .. } = &request else {
        return Err(protocol());
    };
    assert_eq!(resume.is_some(), resumed);
    // A copy that was offered to the silent session is the same operation.
    assert!(first.is_none_or(|first| first == id));
    let offset = resume.as_ref().map_or(0, |held| held.size);
    ch.send(&Frame::File {
        size: 4,
        mode: 0o644,
        offset,
    })
    .await?;
    let rest = usize::try_from(offset).map_err(channel_error)?;
    crate::remote::copy::tests::deliver(c, &request, &b"data"[rest..]).await?;
    let sent = wire::Sum {
        size: 4,
        blake3: blake3::hash(b"data").to_hex().to_string(),
    };
    ch.send(&Frame::Sent(sent)).await?;
    ch.send(&Frame::Finished(0)).await?;
    assert!(matches!(ch.receive().await?, Frame::Park));
    ch.send(&Frame::Parked).await
}

/// A parked service stops answering while a download's frames are on their
/// way to it. The download is served by the session the service dials next,
/// once. A resumed one has not been requested yet, since its partial file is
/// read only for a session that answered. Neither is in doubt when the next
/// dial is from a service that has `restarted`: a download changed nothing on
/// the box, whichever run of the service was offered it.
async fn download_meets_a_silent_session(resumed: bool, restarted: bool) -> Result<()> {
    let home = tempfile::tempdir_in("/tmp")?;
    let root = home.path().join("local");
    storage::private_dir(&root)?;
    let (listener, service, address) = endpoints().await?;
    let mut record = binding(listener.id());
    let mut greeting = record.clone();
    let dir = root.join("aws/012345678901/eu-west-1");
    storage::private_dir(&dir)?;
    let path = dir.join("i-12345678.json");
    record.save(&path)?;
    let dest = home.path().join("file");
    if resumed {
        fs::write(home.path().join("file.kleya-part"), b"da")?;
    }
    let peer = async {
        let first = wire::dial(&service, address.clone()).await?;
        let mut ch = paired(&first, service.id(), &mut greeting, "1").await?;
        assert!(matches!(ch.receive().await?, Frame::Park));
        ch.send(&Frame::Parked).await?;
        // The next invocation's frames all arrive, and none is answered.
        assert!(matches!(ch.receive().await?, Frame::Park));
        assert!(matches!(ch.receive().await?, Frame::Check));
        let mut offered = None;
        if !resumed {
            let Frame::Start { id, .. } = ch.receive().await? else {
                return Err(protocol());
            };
            offered = Some(id);
        }
        first.closed().await;
        let second = wire::dial(&service, address.clone()).await?;
        let boot = if restarted { "2" } else { "1" };
        let mut ch = paired(&second, service.id(), &mut greeting, boot).await?;
        second_session(&second, &mut ch, offered).await
    };
    let local = async {
        while !root.join(SOCKET).exists() {
            tokio::task::yield_now().await;
        }
        let fp = test_fp(service.id())?;
        let mut a = Admission {
            record: &mut record,
            path: &path,
            fingerprint: Some(&fp),
            provider: None,
        };
        command(&root, &mut a, Action::Enroll).await?;
        a.fingerprint = None;
        let dest = dest.to_str().ok_or_else(protocol)?;
        let action = plan(":file", dest, false, resumed)?;
        assert_eq!(command(&root, &mut a, action).await?, 0);
        Ok::<_, kleya_core::Error>(())
    };
    timeout(Duration::from_secs(30), async {
        tokio::select! {
            result=serve(&root,&listener)=>result,
            result=async{tokio::try_join!(peer,local)}=>result.map(|_|()),
        }
    })
    .await
    .map_err(channel_error)??;
    assert_eq!(fs::read(&dest)?, b"data");
    assert_eq!(fs::read_dir(home.path())?.count(), 2);
    Ok(())
}

#[tokio::test]
async fn a_download_offered_to_a_silent_session_is_served_by_the_next() -> Result<()> {
    Box::pin(download_meets_a_silent_session(false, false)).await
}

#[tokio::test]
async fn a_resumed_download_waits_for_a_session_that_answers() -> Result<()> {
    Box::pin(download_meets_a_silent_session(true, false)).await
}

#[tokio::test]
async fn a_download_offered_to_a_silent_session_is_served_after_a_restart() -> Result<()> {
    Box::pin(download_meets_a_silent_session(false, true)).await
}

#[tokio::test]
async fn a_resumed_download_never_offered_is_served_after_a_restart() -> Result<()> {
    Box::pin(download_meets_a_silent_session(true, true)).await
}

/// An upload is a start like any other. One offered to a session that went
/// silent is not repeated to a service that has restarted since.
#[tokio::test]
async fn an_upload_offered_to_a_silent_session_is_not_repeated_after_a_restart() -> Result<()> {
    let home = tempfile::tempdir_in("/tmp")?;
    let (listener, service, address) = endpoints().await?;
    let (root, mut record, path) = recorded(home.path(), &listener)?;
    let mut greeting = record.clone();
    let source = home.path().join("file");
    fs::write(&source, b"data")?;
    let peer = async {
        let first = wire::dial(&service, address.clone()).await?;
        let mut ch = paired(&first, service.id(), &mut greeting, "1").await?;
        assert!(matches!(ch.receive().await?, Frame::Park));
        ch.send(&Frame::Parked).await?;
        assert!(matches!(ch.receive().await?, Frame::Park));
        assert!(matches!(ch.receive().await?, Frame::Check));
        let offered = ch.receive().await?;
        assert!(matches!(
            offered,
            Frame::Start {
                request: Request::Store { .. },
                ..
            }
        ));
        first.closed().await;
        let second = wire::dial(&service, address.clone()).await?;
        let mut ch = paired(&second, service.id(), &mut greeting, "2").await?;
        assert!(ch.receive().await.is_err());
        Ok::<_, kleya_core::Error>(())
    };
    let local = async {
        let action = plan(source.to_str().ok_or_else(protocol)?, ":file", false, false)?;
        let result = invocations(&root, &mut record, &path, service.id(), vec![action]).await;
        assert!(
            matches!(result, Err(kleya_core::Error::Io(e)) if e.to_string().contains("restarted"))
        );
        Ok::<_, kleya_core::Error>(())
    };
    let work = async { tokio::try_join!(peer, local).map(|_| ()) };
    Box::pin(beside_the_daemon(&root, &listener, work)).await
}
