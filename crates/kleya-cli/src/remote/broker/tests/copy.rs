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
    let size = 1 << 30;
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
        let fp = digest(endpoint.id().as_bytes());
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
