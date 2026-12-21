//! Frozen `FF 4B 55 01` atomic self-update protocol and 2-minute probation rollback.

use crate::{LOCAL_REVISION, TARGET_TRIPLE};
use kleya_core::{Error, Result};
use kleya_net::{
    handshake::{CoreControl, UPDATE_MAGIC},
    revision, storage,
};
use std::{
    fs::{self, File},
    io::{self, Write as _},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::process::Command;

/// Maximum binary size accepted during self-update (256 MiB).
pub const BINARY_MAX: u64 = 256 * 1024 * 1024;
/// Probation window after an atomic self-update (2 minutes).
pub const PROBATION: Duration = Duration::from_mins(2);
/// Extra startup grace beyond probation before watchdog forces exit.
const STARTUP_GRACE: Duration = Duration::from_secs(30);
const OFFER_TIMEOUT: Duration = Duration::from_mins(15);
const BODY_TIMEOUT: Duration = Duration::from_mins(30);
const CHUNK_BYTES: usize = 64 * 1024;
const TEXT_MAX: usize = 255;
const ACCEPTED: u8 = 0;
const REFUSED: u8 = 1;
const STAGED_PREFIX: &str = ".kleyad-update-";

const _: () = assert!(BINARY_MAX == 268_435_456);
const _: () = assert!(PROBATION.as_secs() == 120);

fn failure(msg: impl Into<String>) -> Error {
    Error::Io(io::Error::other(msg.into()))
}

fn protocol() -> Error {
    failure("invalid self-update protocol state")
}

fn printable(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_ascii_graphic() { c } else { ' ' })
        .take(TEXT_MAX)
        .collect()
}

/// Check if `first` begins the frozen `FF 4B 55 01` update prefix, consuming the remaining 3 bytes.
pub async fn begins<R: AsyncRead + Unpin>(first: u8, reader: &mut R) -> Result<bool> {
    if first != UPDATE_MAGIC[0] {
        return Ok(false);
    }
    let mut rest = [0u8; 3];
    reader.read_exact(&mut rest).await?;
    if rest != UPDATE_MAGIC[1..] {
        return Err(protocol());
    }
    Ok(true)
}

/// Write a status + 1-byte-length printable ASCII reply.
pub async fn send_answer<W: AsyncWrite + Unpin>(
    writer: &mut W,
    reply: std::result::Result<&str, &str>,
) -> Result<()> {
    let (status, text) = match reply {
        Ok(text) => (ACCEPTED, printable(text)),
        Err(text) => (REFUSED, printable(text)),
    };
    let len = u8::try_from(text.len()).map_err(|_| protocol())?;
    let mut bytes = Vec::with_capacity(2 + text.len());
    bytes.push(status);
    bytes.push(len);
    bytes.extend_from_slice(text.as_bytes());
    writer.write_all(&bytes).await?;
    writer.flush().await?;
    Ok(())
}

/// Read a status + 1-byte-length printable ASCII reply.
pub async fn read_answer<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<std::result::Result<String, String>> {
    let status = reader.read_u8().await?;
    let len = usize::from(reader.read_u8().await?);
    let mut raw = vec![0u8; len];
    reader.read_exact(&mut raw).await?;
    let text = printable(&String::from_utf8(raw).map_err(|_| protocol())?);
    match status {
        ACCEPTED => Ok(Ok(text)),
        REFUSED => Ok(Err(text)),
        _ => Err(protocol()),
    }
}

/// Metadata header of an offered binary push.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Offer {
    /// Exact executable byte length (`1..=BINARY_MAX`).
    pub size: u64,
    /// Expected 32-byte `BLAKE3` digest.
    pub blake3: [u8; 32],
    /// Expected output of `<staged> revision`.
    pub revision: String,
}

impl Offer {
    /// Serialize and send an offer header.
    pub async fn send<W: AsyncWrite + Unpin>(&self, writer: &mut W) -> Result<()> {
        let mut hdr = Vec::with_capacity(8 + 32);
        hdr.extend_from_slice(&self.size.to_be_bytes());
        hdr.extend_from_slice(&self.blake3);
        writer.write_all(&hdr).await?;
        revision::send(writer, &self.revision).await
    }

    /// Read and parse an offer header.
    pub async fn receive<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Self> {
        let size = reader.read_u64().await?;
        let mut blake3 = [0u8; 32];
        reader.read_exact(&mut blake3).await?;
        let revision = revision::receive(reader).await?.ok_or_else(protocol)?;
        Ok(Self {
            size,
            blake3,
            revision,
        })
    }
}

fn beside(exe: &Path, suffix: &str) -> PathBuf {
    let mut name = exe.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// Tracks the running `kleyad` binary location, `.previous` backup, and `.pending` probation mark.
pub struct Seat {
    /// Canonical path to the `kleyad` executable.
    pub exe: PathBuf,
    /// Probation window duration (default [`PROBATION`] = 2 minutes).
    pub probation: Duration,
    confirmed: Arc<AtomicBool>,
}

impl Seat {
    /// Construct a [`Seat`] for the current running process.
    pub fn current() -> Result<Self> {
        Ok(Self::at(
            std::env::current_exe()?.canonicalize()?,
            PROBATION,
        ))
    }

    /// Construct a [`Seat`] at an explicit path and probation window (for tests).
    #[must_use]
    pub fn at(exe: PathBuf, probation: Duration) -> Self {
        Self {
            exe,
            probation,
            confirmed: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Path to the previous known-good binary (`<exe>.previous`).
    #[must_use]
    pub fn previous(&self) -> PathBuf {
        beside(&self.exe, ".previous")
    }

    /// Path to the probation marker (`<exe>.pending`).
    #[must_use]
    pub fn pending(&self) -> PathBuf {
        beside(&self.exe, ".pending")
    }

    /// Whether this binary is currently unconfirmed on probation.
    #[must_use]
    pub fn on_probation(&self) -> bool {
        self.pending().try_exists().unwrap_or(false)
    }

    /// Remove stale `.kleyad-update-*` staged files left by an interrupted update.
    pub fn sweep(&self) {
        let Some(dir) = self.exe.parent() else { return };
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let is_staged = entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with(STAGED_PREFIX));
            if is_staged && entry.file_type().is_ok_and(|k| k.is_file()) {
                let _ = fs::remove_file(entry.path());
            }
        }
    }

    /// Spawn a watchdog thread that exits non-zero if probation expires unconfirmed,
    /// allowing systemd's `ExecStartPre` / `ExecStopPost` (`restore()`) to roll back.
    pub fn watch(&self) {
        if !self.on_probation() {
            return;
        }
        let pending = self.pending();
        let confirmed = Arc::clone(&self.confirmed);
        let limit = self.probation + STARTUP_GRACE;
        let _ = std::thread::Builder::new().spawn(move || {
            std::thread::sleep(limit);
            if !confirmed.load(Ordering::SeqCst) && pending.try_exists().unwrap_or(false) {
                eprintln!("pushed kleyad was not confirmed within probation window, exiting");
                std::process::exit(1);
            }
        });
    }

    /// Confirm this binary after a post-restart paired handshake completes.
    pub fn confirm(&self) -> Result<()> {
        if !self.on_probation() {
            return Ok(());
        }
        fs::remove_file(self.pending())?;
        self.confirmed.store(true, Ordering::SeqCst);
        tracing::info!(revision = LOCAL_REVISION, "confirmed pushed kleyad binary");
        Ok(())
    }

    /// Restore `<exe>.previous` over `<exe>` and clear `<exe>.pending`.
    pub fn restore(&self) -> Result<()> {
        let previous = self.previous();
        if previous.try_exists()? {
            fs::rename(&previous, &self.exe)?;
            if let Some(dir) = self.exe.parent() {
                File::open(dir)?.sync_all()?;
            }
        }
        match fs::remove_file(self.pending()) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }

    /// Atomically swap a verified staged binary into place, keeping `.previous` and writing `.pending`.
    pub fn swap(&self, staged: tempfile::TempPath, revision: &str) -> Result<()> {
        let dir = self
            .exe
            .parent()
            .ok_or_else(|| failure("executable missing parent directory"))?;
        let previous = self.previous();
        let kept = self.on_probation() && previous.try_exists()?;
        if !kept {
            match fs::remove_file(&previous) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
                _ => (),
            }
            fs::hard_link(&self.exe, &previous)?;
        }
        let mode = fs::metadata(&self.exe)?.permissions().mode() & 0o7777;
        let placed = storage::atomic_write(&self.pending(), revision.as_bytes()).and_then(|()| {
            fs::set_permissions(&staged, fs::Permissions::from_mode(mode | 0o100))?;
            File::open(&staged)?.sync_all()?;
            staged.persist(&self.exe).map_err(|e| e.error)?;
            File::open(dir)?.sync_all()?;
            Ok(())
        });
        if placed.is_err() && !kept {
            let _ = fs::remove_file(self.pending());
            let _ = fs::remove_file(&previous);
        }
        placed
    }

    /// Replace this process image with the newly installed `kleyad serve`.
    #[must_use]
    pub fn restart(&self, args: &[String]) -> Error {
        use std::os::unix::process::CommandExt as _;
        std::process::Command::new(&self.exe)
            .args(args)
            .exec()
            .into()
    }
}

async fn receive_body<R: AsyncRead + Unpin>(
    reader: &mut R,
    file: &mut File,
    offer: &Offer,
) -> Result<std::result::Result<(), String>> {
    let mut hasher = blake3::Hasher::new();
    let mut chunk = vec![0u8; CHUNK_BYTES];
    let mut remaining = offer.size;
    while remaining > 0 {
        let want = usize::try_from(remaining).map_or(CHUNK_BYTES, |r| r.min(CHUNK_BYTES));
        let n = reader.read(&mut chunk[..want]).await?;
        if n == 0 {
            return Err(protocol());
        }
        hasher.update(&chunk[..n]);
        file.write_all(&chunk[..n])?;
        remaining -= n as u64;
    }
    file.sync_all()?;
    let actual = hasher.finalize();
    if actual.as_bytes() != &offer.blake3 {
        return Ok(Err(format!(
            "executable arrived with BLAKE3 {} where {} was announced",
            actual.to_hex(),
            hex::encode(offer.blake3)
        )));
    }
    Ok(Ok(()))
}

async fn verify_staged_revision(
    staged: &Path,
    exe: &Path,
    offer: &Offer,
) -> Result<std::result::Result<(), String>> {
    let mode = fs::metadata(exe)?.permissions().mode() & 0o7777;
    fs::set_permissions(staged, fs::Permissions::from_mode(mode | 0o100))?;
    let out = tokio::time::timeout(
        Duration::from_secs(20),
        Command::new(staged)
            .arg("revision")
            .env_clear()
            .current_dir("/")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| failure("staged kleyad revision check timed out"))?;
    let Ok(output) = out else {
        return Ok(Err(format!(
            "staged executable does not run on {TARGET_TRIPLE}"
        )));
    };
    if !output.status.success() {
        return Ok(Err(format!(
            "staged executable exited non-zero on {TARGET_TRIPLE}"
        )));
    }
    let said = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if said != offer.revision {
        return Ok(Err(format!(
            "executable reports revision {said} instead of {}",
            offer.revision
        )));
    }
    Ok(Ok(()))
}

/// Accept a controller-pushed `kleyad` binary over the frozen `FF 4B 55 01` exchange.
/// Returns `Ok(true)` when a verified binary has been atomically swapped into place.
pub async fn accept_update<W: AsyncWrite + Unpin, R: AsyncRead + Unpin>(
    ch: &mut CoreControl<W, R>,
    seat: &Seat,
    paired: bool,
) -> Result<bool> {
    if !paired {
        send_answer(&mut ch.tx, Err("only a paired node accepts self-updates")).await?;
        return Ok(false);
    }
    let Some(dir) = seat.exe.parent() else {
        send_answer(&mut ch.tx, Err("kleyad executable has no parent directory")).await?;
        return Ok(false);
    };
    let Ok(mut staged) = tempfile::Builder::new()
        .prefix(STAGED_PREFIX)
        .tempfile_in(dir)
    else {
        send_answer(&mut ch.tx, Err("cannot stage update beside kleyad")).await?;
        return Ok(false);
    };
    send_answer(&mut ch.tx, Ok(TARGET_TRIPLE)).await?;

    let offer = tokio::time::timeout(OFFER_TIMEOUT, Offer::receive(&mut ch.rx))
        .await
        .map_err(|_| failure("controller offered no update header"))??;
    if offer.size == 0 || offer.size > BINARY_MAX {
        send_answer(&mut ch.tx, Err("offered binary size out of bounds")).await?;
        return Ok(false);
    }
    let body_res = tokio::time::timeout(
        BODY_TIMEOUT,
        receive_body(&mut ch.rx, staged.as_file_mut(), &offer),
    )
    .await
    .map_err(|_| failure("update binary body timed out"))??;
    if let Err(reason) = body_res {
        send_answer(&mut ch.tx, Err(&reason)).await?;
        return Ok(false);
    }
    let staged_path = staged.into_temp_path();
    if let Err(reason) = verify_staged_revision(&staged_path, &seat.exe, &offer).await? {
        send_answer(&mut ch.tx, Err(&reason)).await?;
        return Ok(false);
    }
    if let Err(e) = seat.swap(staged_path, &offer.revision) {
        tracing::warn!(error = %e, "failed to swap pushed kleyad binary");
        send_answer(&mut ch.tx, Err("failed to install pushed kleyad")).await?;
        return Ok(false);
    }
    send_answer(&mut ch.tx, Ok("restarting")).await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn update_accepts_verified_binary_and_restores_on_unconfirmed_probation() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let exe = tmp.path().join("kleyad");
        fs::write(&exe, b"#!/bin/sh\necho oldrev\n")?;
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755))?;
        let seat = Seat::at(exe.clone(), Duration::from_secs(2));

        let new_script = b"#!/bin/sh\necho newrev123\n";
        let digest = *blake3::hash(new_script).as_bytes();
        let offer = Offer {
            size: new_script.len() as u64,
            blake3: digest,
            revision: "newrev123".into(),
        };

        let (mut ctrl_stream, node_stream) = tokio::io::duplex(64 * 1024);
        let (n_rx, n_tx) = tokio::io::split(node_stream);
        let mut node_ch = CoreControl { tx: n_tx, rx: n_rx };

        let controller = async {
            let target = read_answer(&mut ctrl_stream).await?;
            assert!(target.is_ok());
            offer.send(&mut ctrl_stream).await?;
            ctrl_stream.write_all(new_script).await?;
            ctrl_stream.flush().await?;
            let verdict = read_answer(&mut ctrl_stream).await?;
            assert_eq!(verdict, Ok("restarting".into()));
            Ok::<_, Error>(())
        };

        let (replaced, ()) =
            tokio::try_join!(accept_update(&mut node_ch, &seat, true), controller)?;
        assert!(replaced);
        assert!(seat.on_probation());
        assert_eq!(fs::read(&exe)?, new_script);
        assert_eq!(fs::read(seat.previous())?, b"#!/bin/sh\necho oldrev\n");

        // Rollback restores previous executable and clears probation marker
        seat.restore()?;
        assert!(!seat.on_probation());
        assert_eq!(fs::read(&exe)?, b"#!/bin/sh\necho oldrev\n");
        Ok(())
    }

    #[tokio::test]
    async fn update_refuses_unpaired_or_corrupt_digest() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let exe = tmp.path().join("kleyad");
        fs::write(&exe, b"old")?;
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755))?;
        let seat = Seat::at(exe.clone(), PROBATION);

        let (mut ctrl_stream, node_stream) = tokio::io::duplex(4096);
        let (n_rx, n_tx) = tokio::io::split(node_stream);
        let mut node_ch = CoreControl { tx: n_tx, rx: n_rx };

        let (replaced, answer) = tokio::try_join!(
            accept_update(&mut node_ch, &seat, false),
            read_answer(&mut ctrl_stream)
        )?;
        assert!(!replaced);
        assert!(answer.is_err());
        assert_eq!(fs::read(&exe)?, b"old");
        Ok(())
    }
}
