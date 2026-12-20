//! A loopback service and controller copy real files over a direct connection.
use super::*;
use crate::remote::{
    controller, daemon,
    pairing::{self, Admission},
    storage::{self, MachineStore},
    trust::{Binding, State},
};
use iroh::{endpoint::presets, Endpoint, EndpointAddr};
use kleya_core::remote::Enrollment;
use std::time::Duration;
use tokio::time::{timeout, Instant};
use tokio_util::sync::CancellationToken;

/// Bytes with no period shorter than the queue of chunks.
fn noise(len: usize) -> Vec<u8> {
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state.to_le_bytes()[0]
        })
        .collect()
}

const NONE: [&str; 0] = [];

static FULL: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

/// Make every file staged in `dir` refuse writes, as a full disk would.
pub(in crate::remote) fn refuse_writes(dir: &Path) {
    FULL.lock().unwrap().push(dir.to_owned());
}

/// Called where a destination is staged. Only a reader is handed on for a
/// directory that refuses writes.
pub(super) fn staged(file: File, stage: &Path) -> io::Result<File> {
    let full = FULL.lock().unwrap();
    if full.iter().any(|dir| stage.parent() == Some(dir)) {
        return File::open(stage);
    }
    Ok(file)
}

fn b3(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

#[test]
fn sums_are_blake3_of_the_bytes() {
    // Known answers from the BLAKE3 test vectors, not from this crate.
    let empty = "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262";
    let abc = "6437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85";
    assert_eq!(sum(0, &Hasher::new()).blake3, empty);
    let mut hash = Hasher::new();
    // Hashed in pieces, as a resumed copy continues from a prefix.
    hash.update(b"a");
    let prefix = hash.clone();
    hash.update(b"bc");
    assert_eq!(sum(3, &hash).blake3, abc);
    assert_ne!(sum(1, &prefix).blake3, abc);
}

/// Whether the controller asked for its file as one zstd frame.
fn zstd(request: &Request) -> bool {
    matches!(
        request,
        Request::Fetch { zstd: true, .. } | Request::Store { zstd: true, .. }
    )
}

/// Send `bytes` as the whole stream of a download, as the box would.
pub(in crate::remote) async fn deliver(
    c: &Connection,
    request: &Request,
    bytes: &[u8],
) -> Result<()> {
    let mut stream = packed(wire::writer(c, wire::FETCH).await?, zstd(request));
    stream.write_all(bytes).await.map_err(channel_error)?;
    stream.shutdown().await.map_err(channel_error)
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().mode() & 0o777
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

fn message(result: Result<i32>) -> String {
    result.unwrap_err().to_string()
}

struct Rig {
    dir: tempfile::TempDir,
    controller: Endpoint,
    service: Endpoint,
    binding: Binding,
    record: PathBuf,
    home: PathBuf,
    local: PathBuf,
}

impl Rig {
    async fn new() -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let controller = Endpoint::builder(presets::Minimal)
            .alpns(vec![wire::ALPN.to_vec()])
            .bind()
            .await
            .map_err(channel_error)?;
        let service = Endpoint::bind(presets::Minimal)
            .await
            .map_err(channel_error)?;
        let pqc = crate::remote::trust::pqc_identity(dir.path(), true)?;
        let pqc_hash = crate::remote::trust::pqc_digest(
            aws_lc_rs::signature::KeyPair::public_key(&pqc).as_ref(),
        );
        let binding = Binding {
            provider: "test".into(),
            account: "owner".into(),
            region: "local".into(),
            instance: "i-01234567".into(),
            nonce: "c".repeat(64),
            controller: controller.id(),
            service: Some(service.id()),
            service_pqc: Some(pqc_hash),
            pairing_key: Some("11".repeat(32)),
            enrollment: Enrollment::Fingerprint,
            state: State::Paired,
            delivery_key: None,
        };
        let record = dir.path().join("controller");
        binding.save(&record)?;
        let (home, local) = (dir.path().join("home"), dir.path().join("local"));
        for path in [&home, &local, &dir.path().join("state")] {
            storage::private_dir(path)?;
        }
        Ok(Self {
            dir,
            controller,
            service,
            binding,
            record,
            home,
            local,
        })
    }

    async fn dial(&self) -> Result<(Connection, Control)> {
        let mut address = EndpointAddr::new(self.controller.id());
        for addr in self.controller.bound_sockets() {
            if addr.is_ipv4() {
                address = address.with_ip_addr(([127, 0, 0, 1], addr.port()).into());
            }
        }
        let c = self
            .service
            .connect(address, wire::ALPN)
            .await
            .map_err(channel_error)?;
        let path = self.dir.path().join("service");
        let mut record = self.binding.clone();
        let ch = pairing::service(&c, self.service.id(), &mut record, &path, None).await?;
        Ok((c, ch))
    }

    /// The service's own session loop, for one dial.
    async fn serve(&self) -> Result<()> {
        let (c, mut ch) = self.dial().await?;
        let state = self.dir.path().join("state");
        let store = MachineStore {
            home: &self.home,
            state: &state,
        };
        let path = self.dir.path().join("service");
        let mut record = self.binding.clone();
        tokio::select! {
            result = daemon::session(&c, &mut ch, &mut record, &path, &store, async || true) => result,
            result = wire::heartbeat(&c, false) => result,
        }
    }

    /// A stand-in service that answers readiness and hands over the request.
    async fn asked(&self) -> Result<(Connection, Control, Request)> {
        let (c, mut ch) = self.dial().await?;
        assert!(matches!(ch.receive().await?, Frame::Check));
        ch.send(&Frame::Ready(true)).await?;
        let Frame::Start { request, .. } = ch.receive().await? else {
            return Err(protocol());
        };
        Ok((c, ch, request))
    }

    /// A stand-in controller that sends one request to the real service loop.
    async fn ask(&self, request: Request) -> Result<(Connection, Control)> {
        // The service remembers what it began for as long as it runs, which
        // here is the whole test binary.
        let id = hex::encode(crate::remote::trust::random()?);
        self.ask_as(request, &id).await
    }

    /// The same, under an operation ID the caller chose.
    async fn ask_as(&self, request: Request, id: &str) -> Result<(Connection, Control)> {
        let mut record = self.binding.clone();
        let mut admission = Admission {
            record: &mut record,
            path: &self.record,
            fingerprint: None,
            provider: None,
        };
        let incoming = self.controller.accept().await.ok_or_else(protocol)?;
        let c = incoming.await.map_err(channel_error)?;
        let mut ch = admission.accept(&c).await?.ok_or_else(protocol)?;
        ch.send(&Frame::Check).await?;
        assert!(matches!(ch.receive().await?, Frame::Ready(true)));
        let id = id.to_owned();
        ch.send(&Frame::Start { id, request }).await?;
        Ok((c, ch))
    }

    async fn run(&self, actions: Vec<Action>) -> Result<i32> {
        self.run_until(actions, &CancellationToken::new()).await
    }

    async fn run_until(&self, actions: Vec<Action>, cancel: &CancellationToken) -> Result<i32> {
        let mut record = self.binding.clone();
        let mut admission = Admission {
            record: &mut record,
            path: &self.record,
            fingerprint: None,
            provider: None,
        };
        let until = Instant::now() + Duration::from_secs(20);
        controller::run(&self.controller, &mut admission, actions, until, cancel).await
    }

    /// One invocation against the real service loop.
    async fn invoke(&self, actions: Vec<Action>) -> Result<i32> {
        let work = async {
            let (run, serve) = (self.run(actions), self.serve());
            tokio::pin!(run, serve);
            let mut served = None;
            let status = tokio::select! {
                status = &mut run => status,
                result = &mut serve => {
                    served = Some(result);
                    run.await
                }
            };
            // The service session ends with the invocation, cleanly or not.
            if status.is_ok() && served.is_none() {
                let _ = serve.await;
            }
            status
        };
        timeout(Duration::from_secs(60), work)
            .await
            .map_err(channel_error)?
    }

    async fn copy(&self, source: &str, dest: &str, force: bool, resume: bool) -> Result<i32> {
        self.invoke(vec![plan(source, dest, force, resume)?]).await
    }

    fn local(&self, name: &str) -> String {
        self.local.join(name).to_str().unwrap().to_owned()
    }
}

#[tokio::test]
async fn streams_carry_exact_bytes_and_their_sum() -> Result<()> {
    let dir = tempfile::tempdir()?;
    for len in [0, 1, CHUNK - 1, CHUNK, CHUNK * (QUEUE + 3) + 17] {
        let data = noise(len);
        let (source, dest) = (dir.path().join("source"), dir.path().join("dest"));
        fs::write(&source, &data)?;
        // A pipe far smaller than a chunk forces many partial reads and writes.
        let (mut tx, mut rx) = tokio::io::duplex(1500);
        let hash = fresh;
        let out = async {
            let sent = send(File::open(&source)?, hash(), 0, &mut tx).await?;
            tx.shutdown().await?;
            Ok::<_, Error>(sent)
        };
        let (sent, (_, got)) =
            tokio::try_join!(out, receive(&mut rx, File::create(&dest)?, hash(), 0))?;
        assert_eq!(sent, got);
        assert_eq!(sent.size, len as u64);
        assert_eq!(sent.blake3, b3(&data));
        assert_eq!(fs::read(&dest)?, data);
    }
    Ok(())
}

#[tokio::test]
async fn a_failed_write_is_reported_without_reading_on() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("dest");
    fs::write(&path, b"")?;
    let (mut tx, mut rx) = tokio::io::duplex(1500);
    let feed = async {
        // The receiver stops reading, so this never completes.
        let _ = tx.write_all(&noise(CHUNK * (QUEUE + 4))).await;
        std::future::pending::<()>().await;
    };
    // Opened for reading only, so the first write fails.
    let sink = receive(&mut rx, File::open(&path)?, fresh(), 0);
    let result = tokio::select! {
        result = sink => result,
        () = feed => unreachable!(),
    };
    assert!(matches!(result, Err(Error::Io(_))));
    Ok(())
}

#[tokio::test]
async fn a_dropped_copy_has_let_go_of_its_file() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let dest = dir.path().join("file");
    let data = noise(CHUNK * (QUEUE + 2));
    for _ in 0..20 {
        let (landing, file) = Landing::open(&dest, "file", false, true)?;
        let (mut tx, mut rx) = tokio::io::duplex(CHUNK);
        // Cancelled with chunks still queued for the writer.
        tokio::select! {
            biased;
            _ = receive(&mut rx, file, fresh(), 0) => unreachable!(),
            result = tx.write_all(&data) => result?,
        }
        drop(landing);
        // The next attempt finds the partial download unlocked and at rest.
        let (_landing, again) = Landing::open(&dest, "file", false, true)?;
        let size = again.metadata()?.len();
        std::thread::sleep(Duration::from_millis(5));
        assert_eq!(again.metadata()?.len(), size);
    }
    Ok(())
}

#[test]
fn box_paths_follow_the_command_directory_and_home() -> Result<()> {
    let (home, cwd) = (Path::new("/home/dev"), Path::new("/home/dev/work"));
    for (given, expected) in [
        ("out.bin", "/home/dev/work/out.bin"),
        ("./a/../out.bin", "/home/dev/work/./a/../out.bin"),
        ("/var/log/x", "/var/log/x"),
        ("~", "/home/dev"),
        ("~/x", "/home/dev/x"),
        ("~other/x", "/home/dev/work/~other/x"),
    ] {
        assert_eq!(resolve(home, cwd, given)?, Path::new(expected));
    }
    for bad in ["", "a\0b", &"x".repeat(PATH_MAX + 1)] {
        assert!(matches!(
            resolve(home, cwd, bad),
            Err(Error::ConfigInvalid { .. })
        ));
    }
    Ok(())
}

#[test]
fn a_copy_names_exactly_one_path_on_the_box() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let local = dir.path().join("file");
    fs::write(&local, b"x")?;
    let local = local.to_str().unwrap();
    let other = dir.path().join("other");
    let other = other.to_str().unwrap();
    for (source, dest, resume) in [
        (local, other, false),
        (":a", ":b", false),
        (":", other, false),
        (":dir/..", other, false),
        (local, ":x", true),
    ] {
        assert!(matches!(
            plan(source, dest, false, resume),
            Err(Error::ConfigInvalid { .. })
        ));
    }
    assert!(matches!(plan(local, ":", false, false)?, Action::Upload(_)));
    assert!(matches!(
        plan(":a", other, false, false)?,
        Action::Download(_)
    ));
    // Planning a download stages nothing that outlives it.
    assert_eq!(names(dir.path()), ["file"]);
    Ok(())
}

#[tokio::test]
async fn downloads_binary_empty_and_large_files() -> Result<()> {
    let rig = Rig::new().await?;
    for (name, len, bits) in [
        ("empty", 0, 0o644),
        ("small.bin", 5, 0o600),
        ("large.bin", CHUNK * (QUEUE + 6) + 4321, 0o750),
    ] {
        let data = noise(len);
        let source = rig.home.join(name);
        fs::write(&source, &data)?;
        fs::set_permissions(&source, Permissions::from_mode(bits))?;
        let dest = rig.local(name);
        assert_eq!(rig.copy(&format!(":{name}"), &dest, false, false).await?, 0);
        assert_eq!(fs::read(&dest)?, data);
        assert_eq!(mode(Path::new(&dest)), bits);
    }
    assert_eq!(names(&rig.local), ["empty", "large.bin", "small.bin"]);
    // Absolute and home paths, a directory destination and a symlinked source.
    fs::create_dir(rig.home.join("sub"))?;
    fs::write(rig.home.join("sub/inner"), b"\x00\xffinner")?;
    std::os::unix::fs::symlink("sub/inner", rig.home.join("link"))?;
    let absolute = format!(":{}", rig.home.join("sub/inner").display());
    for (source, name) in [(absolute.as_str(), "inner"), (":~/link", "link")] {
        assert_eq!(rig.copy(source, &rig.local(""), false, false).await?, 0);
        assert_eq!(fs::read(rig.local.join(name))?, b"\x00\xffinner");
    }
    Ok(())
}

#[tokio::test]
async fn an_existing_destination_is_kept_unless_forced() -> Result<()> {
    let rig = Rig::new().await?;
    fs::write(rig.home.join("file"), b"new contents")?;
    let dest = rig.local("file");
    fs::write(&dest, b"old")?;
    assert!(matches!(
        rig.copy(":file", &dest, false, false).await,
        Err(Error::ConfigInvalid { .. })
    ));
    assert_eq!(fs::read(&dest)?, b"old");
    assert_eq!(rig.copy(":file", &dest, true, false).await?, 0);
    assert_eq!(fs::read(&dest)?, b"new contents");
    // A file that appears during the copy is not replaced either.
    let late = rig.local("late");
    let action = plan(":file", &late, false, false)?;
    fs::write(&late, b"raced")?;
    let status = rig.invoke(vec![action]).await;
    assert!(matches!(status, Err(Error::ConfigInvalid { .. })));
    assert_eq!(fs::read(&late)?, b"raced");
    assert_eq!(names(&rig.local), ["file", "late"]);
    Ok(())
}

#[tokio::test]
async fn uploads_verify_and_never_replace_unasked() -> Result<()> {
    let rig = Rig::new().await?;
    let data = noise(CHUNK * (QUEUE + 2) + 99);
    let source = rig.local("up.bin");
    fs::write(&source, &data)?;
    fs::set_permissions(&source, Permissions::from_mode(0o640))?;
    fs::create_dir(rig.home.join("into"))?;
    // The command directory, a directory and an explicit name.
    for (dest, landed) in [
        (":", "up.bin"),
        (":into", "into/up.bin"),
        (":~/named", "named"),
    ] {
        assert_eq!(rig.copy(&source, dest, false, false).await?, 0);
        assert_eq!(fs::read(rig.home.join(landed))?, data);
        assert_eq!(mode(&rig.home.join(landed)), 0o640);
    }
    fs::write(&source, b"second")?;
    let refused = rig.copy(&source, ":named", false, false).await;
    assert!(matches!(refused, Err(Error::ConfigInvalid { .. })));
    assert_eq!(fs::read(rig.home.join("named"))?, data);
    assert_eq!(rig.copy(&source, ":named", true, false).await?, 0);
    assert_eq!(fs::read(rig.home.join("named"))?, b"second");
    assert!(
        message(rig.copy(&source, ":missing/dir/", false, false).await)
            .contains("destination directory not found")
    );
    assert_eq!(names(&rig.home), ["into", "named", "up.bin"]);
    Ok(())
}

#[tokio::test]
async fn unusable_sources_and_destinations_are_named() -> Result<()> {
    let rig = Rig::new().await?;
    let dest = rig.local("out");
    fs::create_dir(rig.home.join("dir"))?;
    nix::unistd::mkfifo(&rig.home.join("pipe"), nix::sys::stat::Mode::S_IRWXU)
        .map_err(io::Error::from)?;
    fs::write(rig.home.join("secret"), b"x")?;
    fs::set_permissions(rig.home.join("secret"), Permissions::from_mode(0o000))?;
    let root = rustix::process::geteuid().is_root();
    for (source, reason) in [
        (":missing", "remote copy failed: source file not found"),
        (":dir", "remote copy failed: source is not a regular file"),
        (":pipe", "remote copy failed: source is not a regular file"),
        (":secret", "permission denied reading the source file"),
    ] {
        if root && source == ":secret" {
            continue;
        }
        let result = rig.copy(source, &dest, false, false).await;
        assert!(matches!(result, Err(Error::Io(_))));
        assert!(message(result).contains(reason));
    }
    assert_eq!(names(&rig.local), NONE);
    let source = rig.home.join("dir").to_str().unwrap().to_owned();
    assert!(message(rig.copy(&source, ":x", false, false).await).contains("not a regular file"));
    let missing = rig.local("no/such/out");
    assert!(message(rig.copy(":dir", &missing, false, false).await)
        .contains("destination directory not found"));
    let closed = rig.local.join("closed");
    fs::create_dir(&closed)?;
    fs::set_permissions(&closed, Permissions::from_mode(0o555))?;
    if !root {
        let inside = closed.join("out");
        assert!(message(
            rig.copy(":dir", inside.to_str().unwrap(), false, false)
                .await
        )
        .contains("destination directory is not writable"));
    }
    Ok(())
}

/// Deliver the first `cut` bytes of `data`, then lose the connection.
async fn interrupted(rig: &Rig, dest: &str, resume: bool, data: &[u8], cut: usize) -> Result<()> {
    let action = plan(":file", dest, false, resume)?;
    let peer = async {
        let (c, mut ch, request) = rig.asked().await?;
        assert!(matches!(request, Request::Fetch { resume: None, .. }));
        // A file's stream is compressed unless the operator opted out.
        let opted_out = std::env::var_os("KLEYA_NO_COMPRESSION").is_some_and(|v| v == "1");
        assert_eq!(zstd(&request), !opted_out);
        ch.send(&Frame::File {
            size: data.len() as u64,
            mode: 0o644,
            offset: 0,
        })
        .await?;
        let mut stream = packed(wire::writer(&c, wire::FETCH).await?, zstd(&request));
        stream
            .write_all(&data[..cut])
            .await
            .map_err(channel_error)?;
        stream.flush().await.map_err(channel_error)?;
        // Let the bytes arrive before the connection goes.
        tokio::time::sleep(Duration::from_millis(300)).await;
        c.close(1u32.into(), b"lost");
        Ok::<_, Error>(())
    };
    let (status, peer) = timeout(Duration::from_secs(30), async {
        tokio::join!(rig.run(vec![action]), peer)
    })
    .await
    .map_err(channel_error)?;
    peer?;
    assert!(matches!(status, Err(Error::Io(_))));
    Ok(())
}

#[tokio::test]
async fn an_interrupted_download_leaves_nothing_under_the_final_name() -> Result<()> {
    let rig = Rig::new().await?;
    let data = noise(CHUNK * 6 + 5);
    let dest = rig.local("file");
    interrupted(&rig, &dest, false, &data, CHUNK * 3).await?;
    assert_eq!(names(&rig.local), NONE);
    Ok(())
}

#[tokio::test]
async fn a_resumed_download_continues_or_starts_over() -> Result<()> {
    let rig = Rig::new().await?;
    let data = noise(CHUNK * 6 + 5);
    fs::write(rig.home.join("file"), &data)?;
    let dest = rig.local("file");
    let part = rig.local.join("file.kleya-part");
    interrupted(&rig, &dest, true, &data, CHUNK * 3).await?;
    assert_eq!(names(&rig.local), ["file.kleya-part"]);
    let kept = fs::read(&part)?;
    assert!(!kept.is_empty() && data.starts_with(&kept));
    // The service skips what is held only because it still matches.
    let mut action = plan(":file", &dest, false, true)?;
    let Action::Download(download) = &mut action else {
        return Err(protocol());
    };
    download.prepare().await?;
    let Request::Fetch {
        resume: Some(held), ..
    } = download.request(true)
    else {
        return Err(protocol());
    };
    assert_eq!(held.size, kept.len() as u64);
    assert_eq!(held.blake3, b3(&kept));
    assert_eq!(rig.invoke(vec![action]).await?, 0);
    assert_eq!(fs::read(&dest)?, data);
    assert_eq!(names(&rig.local), ["file"]);
    // A partial file from other contents is replaced from the first byte.
    fs::remove_file(&dest)?;
    fs::write(
        &part,
        noise(CHUNK + 1).iter().map(|b| !b).collect::<Vec<_>>(),
    )?;
    assert_eq!(rig.copy(":file", &dest, false, true).await?, 0);
    assert_eq!(fs::read(&dest)?, data);
    assert_eq!(names(&rig.local), ["file"]);
    Ok(())
}

#[tokio::test]
async fn a_wrong_sum_never_reaches_the_destination() -> Result<()> {
    let rig = Rig::new().await?;
    for resume in [false, true] {
        let dest = rig.local("file");
        let action = plan(":file", &dest, false, resume)?;
        let peer = async {
            let (c, mut ch, request) = rig.asked().await?;
            ch.send(&Frame::File {
                size: 4,
                mode: 0o644,
                offset: 0,
            })
            .await?;
            deliver(&c, &request, b"data").await?;
            ch.send(&Frame::Sent(Sum {
                size: 4,
                blake3: b3(b"date"),
            }))
            .await?;
            c.closed().await;
            Ok::<_, Error>(())
        };
        let status = timeout(Duration::from_secs(30), async {
            tokio::select! {
                status = rig.run(vec![action]) => status,
                result = peer => result.map(|()| 0),
            }
        })
        .await
        .map_err(channel_error)?;
        assert!(message(status).contains("failed verification"));
        assert_eq!(names(&rig.local), NONE);
    }
    Ok(())
}

#[tokio::test]
async fn a_session_that_ends_on_the_request_is_reported_not_awaited() -> Result<()> {
    let rig = Rig::new().await?;
    let action = plan(":file", &rig.local("file"), false, false)?;
    let peer = async {
        // A service that cannot read the request ends its session. A dropped
        // connection looks the same, so the message must not claim either.
        let (c, mut ch, _) = rig.asked().await?;
        // The readiness answer is left to arrive. Closing the connection
        // could discard it, and the command would then report only that.
        ch.tx.finish().map_err(channel_error)?;
        let _ = timeout(Duration::from_secs(10), c.closed()).await;
        Ok::<_, Error>(())
    };
    let (status, peer) = timeout(Duration::from_secs(30), async {
        tokio::join!(rig.run(vec![action]), peer)
    })
    .await
    .map_err(channel_error)?;
    peer?;
    assert!(matches!(status, Err(Error::Io(_))));
    let text = message(status);
    assert!(text.contains("the session ended before the box accepted the copy"));
    assert!(text.contains("If the box or the local daemon predates file copy"));
    assert!(!text.contains("needs this Kleya revision"));
    assert_eq!(names(&rig.local), NONE);
    Ok(())
}

#[tokio::test]
async fn an_unreadable_first_reply_is_not_called_an_ended_session() -> Result<()> {
    let rig = Rig::new().await?;
    let action = plan(":file", &rig.local("file"), false, false)?;
    let peer = async {
        let (c, mut ch, _) = rig.asked().await?;
        // A frame of no length is never valid. The session is still up.
        ch.tx.write_u32(0).await?;
        c.closed().await;
        Ok::<_, Error>(())
    };
    let (status, peer) = timeout(Duration::from_secs(30), async {
        tokio::join!(rig.run(vec![action]), peer)
    })
    .await
    .map_err(channel_error)?;
    peer?;
    let text = message(status);
    assert!(text.contains("invalid remote protocol state"));
    assert!(!text.contains("the session ended"));
    assert_eq!(names(&rig.local), NONE);
    Ok(())
}

#[tokio::test]
async fn one_session_copies_both_ways_around_a_command() -> Result<()> {
    let rig = Rig::new().await?;
    let data = noise(CHUNK * 2 + 1);
    fs::write(rig.home.join("down"), &data)?;
    fs::write(rig.local.join("up"), b"up")?;
    let actions = vec![
        plan(":down", &rig.local("down"), false, false)?,
        Action::Exec(
            vec!["/bin/sh".into(), "-c".into(), "test -f down".into()],
            false,
        ),
        plan(&rig.local("up"), ":", false, false)?,
    ];
    assert_eq!(rig.invoke(actions).await?, 0);
    assert_eq!(fs::read(rig.local.join("down"))?, data);
    assert_eq!(fs::read(rig.home.join("up"))?, b"up");
    Ok(())
}

#[test]
fn one_copy_at_a_time_holds_a_partial_download() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let dest = dir.path().join("file");
    let dest = dest.to_str().unwrap();
    let first = plan(":file", dest, false, true)?;
    // A second copy would append to the same bytes and verify only its own.
    let second = plan(":file", dest, false, true).map(|_| 0);
    assert!(matches!(second, Err(Error::Io(_))));
    assert!(message(second).contains("another copy holds this partial download"));
    // Being refused removes nothing the first copy relies on.
    assert_eq!(names(dir.path()), ["file.kleya-part"]);
    drop(first);
    assert_eq!(names(dir.path()), NONE);
    assert!(plan(":file", dest, false, true).is_ok());
    Ok(())
}

fn store() -> Request {
    store_at("file")
}

fn store_at(path: &str) -> Request {
    Request::Store {
        path: path.into(),
        name: "file".into(),
        mode: 0o6755,
        force: false,
        zstd: false,
    }
}

/// Send `bytes` to the real service as a file and report `claim` for them.
async fn stored(rig: &Rig, bytes: &[u8], claim: Sum) -> Result<Frame> {
    let controller = async {
        let (c, mut ch) = rig.ask(store()).await?;
        assert!(matches!(ch.receive().await?, Frame::File { offset: 0, .. }));
        wire::upload(&c, wire::STORE, bytes).await?;
        ch.send(&Frame::Sent(claim)).await?;
        let reply = ch.receive().await?;
        c.close(0u32.into(), b"finished");
        Ok::<_, Error>(reply)
    };
    let (reply, _) = timeout(Duration::from_secs(30), async {
        tokio::join!(controller, rig.serve())
    })
    .await
    .map_err(channel_error)?;
    reply
}

#[tokio::test]
async fn the_box_places_only_bytes_that_match_their_sum() -> Result<()> {
    let rig = Rig::new().await?;
    let data = noise(CHUNK + 9);
    let whole = Sum {
        size: data.len() as u64,
        blake3: b3(&data),
    };
    let other = Sum {
        size: whole.size,
        blake3: b3(b"other"),
    };
    // Bytes that differ from the reported ones, then a stream that ended early.
    for (bytes, claim) in [(&data[..], other), (&data[..CHUNK], whole.clone())] {
        let reply = stored(&rig, bytes, claim).await?;
        assert!(matches!(reply, Frame::Failed(reason) if reason.contains("failed verification")));
        assert_eq!(names(&rig.home), NONE);
    }
    // Of the requested mode only the permission bits are applied.
    let reply = stored(&rig, &data, whole).await?;
    assert!(matches!(reply, Frame::Finished(0)));
    assert_eq!(fs::read(rig.home.join("file"))?, data);
    assert_eq!(fs::metadata(rig.home.join("file"))?.mode() & 0o7777, 0o755);
    assert_eq!(names(&rig.home), ["file"]);
    Ok(())
}

#[tokio::test]
async fn an_interrupted_upload_leaves_nothing_on_the_box() -> Result<()> {
    let rig = Rig::new().await?;
    let controller = async {
        let (c, mut ch) = rig.ask(store()).await?;
        assert!(matches!(ch.receive().await?, Frame::File { offset: 0, .. }));
        let mut stream = wire::writer(&c, wire::STORE).await?;
        stream
            .write_all(&noise(CHUNK * 3))
            .await
            .map_err(channel_error)?;
        // Let the bytes arrive before the connection goes.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let staged = names(&rig.home);
        c.close(1u32.into(), b"lost");
        Ok::<_, Error>(staged)
    };
    let (staged, _) = timeout(Duration::from_secs(30), async {
        tokio::join!(controller, rig.serve())
    })
    .await
    .map_err(channel_error)?;
    let staged = staged?;
    assert!(staged.len() == 1 && staged[0].starts_with(".kleya-"));
    assert_eq!(names(&rig.home), NONE);
    Ok(())
}

#[tokio::test]
async fn a_download_takes_only_permission_bits_from_the_box() -> Result<()> {
    let rig = Rig::new().await?;
    let dest = rig.local("file");
    let action = plan(":file", &dest, false, false)?;
    let peer = async {
        let (c, mut ch, request) = rig.asked().await?;
        ch.send(&Frame::File {
            size: 4,
            mode: 0o6755,
            offset: 0,
        })
        .await?;
        deliver(&c, &request, b"data").await?;
        ch.send(&Frame::Sent(Sum {
            size: 4,
            blake3: b3(b"data"),
        }))
        .await?;
        ch.send(&Frame::Finished(0)).await?;
        assert!(matches!(ch.receive().await?, Frame::Close));
        ch.send(&Frame::Closed).await?;
        c.closed().await;
        Ok::<_, Error>(())
    };
    let (status, peer) = timeout(Duration::from_secs(30), async {
        tokio::join!(rig.run(vec![action]), peer)
    })
    .await
    .map_err(channel_error)?;
    peer?;
    assert_eq!(status?, 0);
    assert_eq!(fs::read(&dest)?, b"data");
    assert_eq!(fs::metadata(&dest)?.mode() & 0o7777, 0o755);
    Ok(())
}

/// A stand-in service that answers the readiness check and then only waits.
async fn idle(rig: &Rig, ready: bool) -> Result<()> {
    let (c, mut ch) = rig.dial().await?;
    assert!(matches!(ch.receive().await?, Frame::Check));
    ch.send(&Frame::Ready(ready)).await?;
    c.closed().await;
    Ok(())
}

#[tokio::test]
async fn a_partial_download_is_not_read_before_the_session_is_ready() -> Result<()> {
    let rig = Rig::new().await?;
    let dest = rig.local("file");
    fs::write(rig.local.join("file.kleya-part"), noise(CHUNK))?;
    let action = plan(":file", &dest, false, true)?;
    let Action::Download(download) = &action else {
        return Err(protocol());
    };
    // A second handle shares the position that any read would have moved.
    let mut probe = download.file.as_ref().ok_or_else(protocol)?.try_clone()?;
    assert_eq!(probe.stream_position()?, 0);
    // A box that is not ready ends the invocation before any request.
    let (status, peer) = timeout(Duration::from_secs(30), async {
        tokio::join!(rig.run(vec![action]), idle(&rig, false))
    })
    .await
    .map_err(channel_error)?;
    peer?;
    assert!(matches!(status, Err(Error::CloudInitFailed { .. })));
    assert_eq!(probe.stream_position()?, 0);
    assert_eq!(names(&rig.local), ["file.kleya-part"]);
    Ok(())
}

#[tokio::test]
async fn cancelling_while_a_partial_download_is_hashed_ends_at_once() -> Result<()> {
    let rig = Rig::new().await?;
    let dest = rig.local("file");
    let part = rig.local.join("file.kleya-part");
    // Far more than can be hashed in the time allowed below. It holds no blocks.
    let size = 1 << 38;
    File::create(&part)?.set_len(size)?;
    let action = plan(":file", &dest, false, true)?;
    let cancel = CancellationToken::new();
    let interrupt = async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        cancel.cancel();
    };
    let began = std::time::Instant::now();
    let (status, peer, ()) = timeout(Duration::from_secs(30), async {
        tokio::join!(
            rig.run_until(vec![action], &cancel),
            idle(&rig, true),
            interrupt
        )
    })
    .await
    .map_err(channel_error)?;
    peer?;
    assert!(matches!(status, Err(Error::Cancelled { .. })));
    assert!(began.elapsed() < Duration::from_secs(10));
    // The bytes are intact and the next attempt may take them.
    assert_eq!(fs::metadata(&part)?.len(), size);
    assert!(plan(":file", &dest, false, true).is_ok());
    Ok(())
}

#[tokio::test]
async fn an_upload_the_box_cannot_store_stops_early() -> Result<()> {
    let rig = Rig::new().await?;
    let full = rig.home.join("full");
    fs::create_dir(&full)?;
    refuse_writes(&full);
    // Eight gigabytes that hold no blocks. They compress to almost nothing,
    // so the bound is on what is read, and reading all of it takes seconds.
    let size = 1 << 33;
    File::create(rig.local.join("big"))?.set_len(size)?;
    let action = plan(&rig.local("big"), ":full/big", false, false)?;
    let Action::Upload(upload) = &action else {
        return Err(protocol());
    };
    let mut probe = upload.probe()?;
    let status = rig.invoke(vec![action]).await;
    assert!(matches!(status, Err(Error::Io(_))));
    assert!(message(status).contains("remote copy failed"));
    // What was sent is at most what was read from the source.
    assert!(probe.stream_position()? < size / 4);
    assert_eq!(names(&full), NONE);
    // The next command has a session of its own and works.
    fs::write(rig.local.join("small"), b"fits")?;
    assert_eq!(rig.copy(&rig.local("small"), ":", false, false).await?, 0);
    assert_eq!(fs::read(rig.home.join("small"))?, b"fits");
    Ok(())
}

#[tokio::test]
async fn a_small_upload_the_box_cannot_store_reports_the_reason() -> Result<()> {
    let rig = Rig::new().await?;
    let full = rig.home.join("full");
    fs::create_dir(&full)?;
    refuse_writes(&full);
    // Small enough to be sent, ended and summed before the box refuses it.
    fs::write(rig.local.join("small"), noise(1000))?;
    for _ in 0..5 {
        let status = rig
            .copy(&rig.local("small"), ":full/small", false, false)
            .await;
        assert!(matches!(status, Err(Error::Io(_))));
        assert!(message(status).contains("remote copy failed"));
        assert_eq!(names(&full), NONE);
    }
    Ok(())
}

#[tokio::test]
async fn the_box_gives_its_reason_to_a_sum_that_was_already_sent() -> Result<()> {
    let rig = Rig::new().await?;
    refuse_writes(&rig.home);
    let data = noise(1000);
    let claim = Sum {
        size: data.len() as u64,
        blake3: b3(&data),
    };
    let controller = async {
        let (c, mut ch) = rig.ask(store()).await?;
        assert!(matches!(ch.receive().await?, Frame::File { offset: 0, .. }));
        // The sum is on the control stream before the box has failed to
        // write a byte, as it is for any file that fits the stream's window.
        ch.send(&Frame::Sent(claim)).await?;
        wire::upload(&c, wire::STORE, &data).await?;
        let reply = ch.receive().await;
        c.close(0u32.into(), b"finished");
        reply
    };
    let (reply, _) = timeout(Duration::from_secs(30), async {
        tokio::join!(controller, rig.serve())
    })
    .await
    .map_err(channel_error)?;
    // The session did not end on the stray sum, which would lose the reason.
    assert!(matches!(reply?, Frame::Failed(_)));
    assert_eq!(names(&rig.home), NONE);
    Ok(())
}

#[tokio::test]
async fn only_the_frame_after_a_refused_upload_may_be_a_late_sum() -> Result<()> {
    let rig = Rig::new().await?;
    refuse_writes(&rig.home);
    let data = noise(1000);
    let claim = Sum {
        size: data.len() as u64,
        blake3: b3(&data),
    };
    let controller = async {
        let (c, mut ch) = rig.ask(store()).await?;
        assert!(matches!(ch.receive().await?, Frame::File { offset: 0, .. }));
        wire::upload(&c, wire::STORE, &data).await?;
        assert!(matches!(ch.receive().await?, Frame::Failed(_)));
        // The next frame is acted on, not taken for the late sum.
        ch.send(&Frame::Park).await?;
        assert!(matches!(ch.receive().await?, Frame::Parked));
        // A sum any later is the protocol error it always was.
        ch.send(&Frame::Sent(claim)).await?;
        Ok::<_, Error>(ch.receive().await.is_err())
    };
    let (ended, served) = timeout(Duration::from_secs(30), async {
        tokio::join!(controller, rig.serve())
    })
    .await
    .map_err(channel_error)?;
    assert!(ended?);
    assert!(served.is_err());
    Ok(())
}

#[tokio::test]
async fn a_sum_after_any_other_failed_request_ends_the_session() -> Result<()> {
    let rig = Rig::new().await?;
    let controller = async {
        let request = Request::Fetch {
            path: "missing".into(),
            resume: None,
            zstd: false,
        };
        let (_c, mut ch) = rig.ask(request).await?;
        assert!(matches!(ch.receive().await?, Frame::Failed(_)));
        // Only a refused upload can have a sum on its way.
        let stray = Sum {
            size: 0,
            blake3: b3(b""),
        };
        ch.send(&Frame::Sent(stray)).await?;
        Ok::<_, Error>(ch.receive().await.is_err())
    };
    let (ended, served) = timeout(Duration::from_secs(30), async {
        tokio::join!(controller, rig.serve())
    })
    .await
    .map_err(channel_error)?;
    assert!(ended?);
    assert!(served.is_err());
    Ok(())
}

#[tokio::test]
async fn a_stopped_upload_that_gets_no_reason_reports_the_lost_channel() -> Result<()> {
    let rig = Rig::new().await?;
    File::create(rig.local.join("big"))?.set_len(64 << 20)?;
    let action = plan(&rig.local("big"), ":big", false, false)?;
    let peer = async {
        let (c, mut ch, _) = rig.asked().await?;
        ch.send(&Frame::File {
            size: 0,
            mode: 0o644,
            offset: 0,
        })
        .await?;
        let mut stream = wire::reader(&c, wire::STORE).await?;
        stream.stop(0u32.into()).map_err(channel_error)?;
        tokio::time::sleep(Duration::from_millis(300)).await;
        c.close(1u32.into(), b"lost");
        Ok::<_, Error>(())
    };
    let (status, peer) = timeout(Duration::from_secs(30), async {
        tokio::join!(rig.run(vec![action]), peer)
    })
    .await
    .map_err(channel_error)?;
    peer?;
    assert!(matches!(status, Err(Error::Io(_))));
    assert!(message(status).contains("remote channel interrupted"));
    Ok(())
}

#[tokio::test]
async fn a_stopped_upload_reports_the_reason_that_follows() -> Result<()> {
    let rig = Rig::new().await?;
    File::create(rig.local.join("big"))?.set_len(64 << 20)?;
    let action = plan(&rig.local("big"), ":big", false, false)?;
    let peer = async {
        let (c, mut ch, _) = rig.asked().await?;
        ch.send(&Frame::File {
            size: 0,
            mode: 0o644,
            offset: 0,
        })
        .await?;
        let mut stream = wire::reader(&c, wire::STORE).await?;
        stream.stop(0u32.into()).map_err(channel_error)?;
        // The stream fails under the sender well before the reason is sent.
        tokio::time::sleep(Duration::from_millis(500)).await;
        ch.send(&Frame::Failed("no storage space".into())).await?;
        c.closed().await;
        Ok::<_, Error>(())
    };
    let (status, peer) = timeout(Duration::from_secs(30), async {
        tokio::join!(rig.run(vec![action]), peer)
    })
    .await
    .map_err(channel_error)?;
    peer?;
    assert!(matches!(status, Err(Error::Io(_))));
    assert!(message(status).contains("remote copy failed: no storage space"));
    Ok(())
}

#[tokio::test]
async fn a_refusal_ends_an_upload_that_is_still_sending() -> Result<()> {
    let rig = Rig::new().await?;
    File::create(rig.local.join("big"))?.set_len(64 << 20)?;
    let action = plan(&rig.local("big"), ":big", false, false)?;
    let peer = async {
        let (c, mut ch, _) = rig.asked().await?;
        ch.send(&Frame::File {
            size: 0,
            mode: 0o644,
            offset: 0,
        })
        .await?;
        // The stream is neither read nor stopped, so the sender is held by
        // flow control and learns of the refusal from the control stream alone.
        let _stream = wire::reader(&c, wire::STORE).await?;
        ch.send(&Frame::Invalid("destination is a directory".into()))
            .await?;
        c.closed().await;
        Ok::<_, Error>(())
    };
    let (status, peer) = timeout(Duration::from_secs(30), async {
        tokio::join!(rig.run(vec![action]), peer)
    })
    .await
    .map_err(channel_error)?;
    peer?;
    assert!(matches!(status, Err(Error::ConfigInvalid { .. })));
    assert!(message(status).contains("remote rejected the copy: destination is a directory"));
    Ok(())
}

#[tokio::test]
async fn the_relay_passes_a_stop_on_and_survives_it() -> Result<()> {
    let rig = Rig::new().await?;
    let mut address = EndpointAddr::new(rig.controller.id());
    for addr in rig.controller.bound_sockets() {
        if addr.is_ipv4() {
            address = address.with_ip_addr(([127, 0, 0, 1], addr.port()).into());
        }
    }
    let (far, near) = tokio::try_join!(
        async {
            let dial = rig.service.connect(address, wire::ALPN).await;
            dial.map_err(channel_error)
        },
        async {
            let incoming = rig.controller.accept().await.ok_or_else(protocol)?;
            incoming.await.map_err(channel_error)
        }
    )?;
    let tx = wire::writer(&near, wire::STORE).await?;
    let (mut command, daemon) = UnixStream::pair()?;
    let refuse = async {
        let mut stream = wire::reader(&far, wire::STORE).await?;
        stream.stop(0u32.into()).map_err(channel_error)
    };
    // The command writes for as long as its socket takes bytes.
    let writing = async {
        let piece = vec![0; CHUNK];
        let mut wrote = 0_u64;
        while wrote < 1 << 30 && command.write_all(&piece).await.is_ok() {
            wrote += CHUNK as u64;
        }
        wrote
    };
    let (relayed, refused, wrote) = timeout(Duration::from_secs(30), async {
        tokio::join!(relay_up(daemon, tx), refuse, writing)
    })
    .await
    .map_err(channel_error)?;
    refused?;
    // Ending in an error would end the session before the reason passed.
    assert!(relayed.is_ok());
    assert!(wrote < 1 << 28);
    // A command with nothing to write just then is let go of as well. The
    // relay does not wait for its next bytes to find the stream stopped.
    let tx = wire::writer(&near, wire::STORE).await?;
    let (mut idle, daemon) = UnixStream::pair()?;
    let refuse = async {
        let mut stream = wire::reader(&far, wire::STORE).await?;
        stream.stop(0u32.into()).map_err(channel_error)
    };
    let (relayed, refused) = timeout(Duration::from_secs(10), async {
        tokio::join!(relay_up(daemon, tx), refuse)
    })
    .await
    .map_err(channel_error)?;
    refused?;
    assert!(relayed.is_ok());
    assert_eq!(idle.read(&mut [0; 1]).await?, 0);
    Ok(())
}

/// One session of the real service against `controller`.
async fn session<T>(rig: &Rig, controller: impl Future<Output = Result<T>>) -> Result<T> {
    let (reply, _) = timeout(Duration::from_secs(30), async {
        tokio::join!(controller, rig.serve())
    })
    .await
    .map_err(channel_error)?;
    reply
}

/// A controller that gives up a session offers its first operation again
/// on the next one. A download begins nothing on the box, so the service
/// serves it every time it is asked.
#[tokio::test]
async fn a_download_offered_again_is_served_again() -> Result<()> {
    let rig = Rig::new().await?;
    fs::write(rig.home.join("file"), b"data")?;
    let id = hex::encode(crate::remote::trust::random()?);
    for _ in 0..2 {
        let controller = async {
            let request = Request::Fetch {
                path: "file".into(),
                resume: None,
                zstd: false,
            };
            let (c, mut ch) = rig.ask_as(request, &id).await?;
            assert!(matches!(ch.receive().await?, Frame::File { size: 4, .. }));
            let mut stream = wire::reader(&c, wire::FETCH).await?;
            let bytes = stream.read_to_end(64).await.map_err(channel_error)?;
            assert_eq!(bytes, b"data");
            assert!(matches!(ch.receive().await?, Frame::Sent(_)));
            assert!(matches!(ch.receive().await?, Frame::Finished(0)));
            c.close(0u32.into(), b"finished");
            Ok(())
        };
        session(&rig, controller).await?;
    }
    Ok(())
}

/// An upload begins when its stream arrives. Before that a lost session
/// leaves nothing behind and the same start is accepted again. After it the
/// same start is refused, as a command that ran is.
#[tokio::test]
async fn an_upload_begins_with_its_stream_and_only_once() -> Result<()> {
    let rig = Rig::new().await?;
    let id = hex::encode(crate::remote::trust::random()?);
    let abandoned = async {
        let (c, mut ch) = rig.ask_as(store(), &id).await?;
        assert!(matches!(ch.receive().await?, Frame::File { offset: 0, .. }));
        c.close(1u32.into(), b"lost");
        Ok(())
    };
    session(&rig, abandoned).await?;
    assert_eq!(names(&rig.home), NONE);
    let whole = async {
        let (c, mut ch) = rig.ask_as(store(), &id).await?;
        assert!(matches!(ch.receive().await?, Frame::File { offset: 0, .. }));
        wire::upload(&c, wire::STORE, b"data").await?;
        let sent = Sum {
            size: 4,
            blake3: b3(b"data"),
        };
        ch.send(&Frame::Sent(sent)).await?;
        assert!(matches!(ch.receive().await?, Frame::Finished(0)));
        c.close(0u32.into(), b"finished");
        Ok(())
    };
    session(&rig, whole).await?;
    assert_eq!(fs::read(rig.home.join("file"))?, b"data");
    let repeated = async {
        let (_c, mut ch) = rig.ask_as(store_at("again"), &id).await?;
        // The session ends on the start. Nothing is staged for it.
        assert!(ch.receive().await.is_err());
        Ok(())
    };
    session(&rig, repeated).await?;
    assert_eq!(names(&rig.home), ["file"]);
    Ok(())
}

/// A box that cannot read its file on ends the stream short and gives its
/// reason. The reason is reported, also when the stream is compressed and
/// ends inside a frame.
#[tokio::test]
async fn a_download_cut_short_by_the_box_reports_its_reason() -> Result<()> {
    let rig = Rig::new().await?;
    let dest = rig.local("file");
    let action = plan(":file", &dest, false, false)?;
    let peer = async {
        let (c, mut ch, request) = rig.asked().await?;
        ch.send(&Frame::File {
            size: 1 << 20,
            mode: 0o644,
            offset: 0,
        })
        .await?;
        let mut raw = wire::writer(&c, wire::FETCH).await?;
        {
            let mut stream = packed(&mut raw, zstd(&request));
            stream.write_all(b"part").await.map_err(channel_error)?;
            stream.flush().await.map_err(channel_error)?;
        }
        raw.finish().map_err(channel_error)?;
        ch.send(&Frame::Failed("input/output error".into())).await?;
        c.closed().await;
        Ok::<_, Error>(())
    };
    let (status, peer) = timeout(Duration::from_secs(30), async {
        tokio::join!(rig.run(vec![action]), peer)
    })
    .await
    .map_err(channel_error)?;
    peer?;
    assert!(message(status).contains("remote copy failed: input/output error"));
    assert_eq!(names(&rig.local), NONE);
    Ok(())
}

/// Start `action`, let the box accept it and cancel the command there.
async fn cancelled_once_accepted(rig: &Rig, action: Action) -> Result<()> {
    let cancel = CancellationToken::new();
    let peer = async {
        let (c, mut ch, _) = rig.asked().await?;
        ch.send(&Frame::File {
            size: 4,
            mode: 0o644,
            offset: 0,
        })
        .await?;
        cancel.cancel();
        c.closed().await;
        Ok::<_, Error>(())
    };
    let (status, peer) = timeout(Duration::from_secs(30), async {
        tokio::join!(rig.run_until(vec![action], &cancel), peer)
    })
    .await
    .map_err(channel_error)?;
    peer?;
    assert!(matches!(status, Err(Error::Cancelled { .. })));
    Ok(())
}

/// A download changes nothing on the box. However it ends, the command does
/// not report its outcome as unknown, as it does for an upload it gave up.
#[tokio::test]
async fn a_download_that_is_lost_or_cancelled_leaves_no_doubt() -> Result<()> {
    use controller::tests::doubted;
    let rig = Rig::new().await?;
    let dest = rig.local("file");
    cancelled_once_accepted(&rig, plan(":file", &dest, false, false)?).await?;
    assert_eq!(doubted(), 0);
    // The session ends under a copy that has begun, with the connection
    // still up, so that the copy itself reports the loss.
    let peer = async {
        let (c, mut ch, request) = rig.asked().await?;
        ch.send(&Frame::File {
            size: 1 << 20,
            mode: 0o644,
            offset: 0,
        })
        .await?;
        let mut raw = wire::writer(&c, wire::FETCH).await?;
        {
            let mut stream = packed(&mut raw, zstd(&request));
            stream.write_all(b"part").await.map_err(channel_error)?;
            stream.flush().await.map_err(channel_error)?;
        }
        raw.finish().map_err(channel_error)?;
        ch.tx.finish().map_err(channel_error)?;
        c.closed().await;
        Ok::<_, Error>(())
    };
    let action = plan(":file", &dest, false, false)?;
    let (status, peer) = timeout(Duration::from_secs(30), async {
        tokio::join!(rig.run(vec![action]), peer)
    })
    .await
    .map_err(channel_error)?;
    peer?;
    assert!(message(status).contains("remote channel interrupted"));
    assert_eq!(doubted(), 0);
    assert_eq!(names(&rig.local), NONE);
    // The box may or may not hold an upload that ends the same way.
    fs::write(rig.local.join("up"), b"data")?;
    cancelled_once_accepted(&rig, plan(&rig.local("up"), ":up", false, false)?).await?;
    assert_eq!(doubted(), 1);
    Ok(())
}

/// A service removes what an interrupted push left beside its executable
/// when it starts. Nothing a copy stages there has such a name.
#[test]
fn staged_copies_are_not_taken_for_a_pushed_service() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let swept = crate::update::install::STAGED;
    for resume in [false, true] {
        let (_landing, _file) = Landing::open(dir.path(), "file", false, resume)?;
        let staged = names(dir.path());
        assert_eq!(staged.len(), 1);
        assert!(staged.iter().all(|name| !name.starts_with(swept)));
        assert!(!STAGE.starts_with(swept) && !swept.starts_with(STAGE));
    }
    Ok(())
}
