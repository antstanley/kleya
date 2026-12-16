//! Replacing the service on a box with one its controller pushes.
//!
//! A box installs its service once, at launch, and a controller refuses a
//! service of another revision. This exchange is what moves a box to the
//! controller's revision, so it is the one thing that works across that
//! difference. It shares nothing with the frames, which the two ends may
//! read differently. THIS ENCODING IS FROZEN, like the announcement before
//! it: an end of any later revision must be able to speak it to an end of
//! any earlier one. The test `the_exchange_keeps_its_encoding` pins it.
//!
//! After both announcements, where a controller would send its first frame:
//!
//! ```text
//! controller  FF 4B 55 01                      the request
//! service     status, length, text             00 and its target, or 01 and why not
//! controller  size (8 bytes), BLAKE3 (32 bytes), revision as announced,
//!             then that many bytes of the executable
//! service     status, length, text             00 and a word, or 01 and why not
//! ```
//!
//! Numbers are big-endian. A text is one byte of length and that many bytes
//! of printable ASCII or spaces. A frame begins with the high byte of a length below
//! 64 KiB, which is zero, so the request cannot be taken for one.
//!
//! This is no way around the revision check. The transport has already
//! authenticated each end as the one the other is paired with, the request
//! is taken only by a paired service, and it can do one thing: put in place
//! an executable that has the digest the controller named and that, run on
//! the box, names the revision the controller named. A controller that may
//! ask this may already run any program on the box.
//!
//! The service keeps the executable it replaces. The new one is on
//! probation until a controller completes a handshake with it. If it exits
//! before that, or never gets there, the unit's `ExecStartPre` step puts the
//! previous executable back, see `install_service.sh`.
use super::{
    failure, revision, storage,
    wire::{protocol, Control},
};
use crate::update::{archive, install};
use kleya_core::Result;
use std::{
    fs,
    io::Write as _,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Opens the exchange. Its first byte is never the first byte of a frame.
pub const MAGIC: [u8; 4] = [0xFF, b'K', b'U', 1];
/// A larger executable is refused before any of it is read.
pub const BINARY_MAX: u64 = 256 * 1024 * 1024;
const TEXT_MAX: usize = 255;
const ACCEPTED: u8 = 0;
const REFUSED: u8 = 1;
/// How long a service waits for the controller to fetch what it will push.
const OFFER: Duration = Duration::from_mins(15);
/// How long the executable may take to arrive. The controller waits at
/// least this long for the verdict, see `push::VERDICT`.
pub(super) const BODY: Duration = Duration::from_mins(30);
/// How long a pushed service has to be seen working by a controller.
pub const PROBATION: Duration = Duration::from_mins(2);
/// What a service on probation is allowed beyond it before it is stopped
/// from outside its serving loop.
const STARTUP: Duration = Duration::from_secs(30);
const CHUNK: usize = 64 * 1024;

/// Whether the byte that follows the controller's announcement opens an
/// update. If so the rest of the request is read, and must be whole.
pub async fn begins(first: u8, reader: &mut (impl AsyncRead + Unpin)) -> Result<bool> {
    if first != MAGIC[0] {
        return Ok(false);
    }
    let mut rest = [0; MAGIC.len() - 1];
    reader.read_exact(&mut rest).await?;
    if rest != MAGIC[1..] {
        return Err(protocol());
    }
    Ok(true)
}

fn printable(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_ascii_graphic() { c } else { ' ' })
        .take(TEXT_MAX)
        .collect()
}

/// Answer the controller: `Ok` with a word for it, or `Err` with the reason.
pub async fn answer(
    writer: &mut (impl AsyncWrite + Unpin),
    reply: std::result::Result<&str, &str>,
) -> Result<()> {
    let (status, text) = match reply {
        Ok(text) => (ACCEPTED, printable(text)),
        Err(text) => (REFUSED, printable(text)),
    };
    let mut bytes = vec![status, u8::try_from(text.len()).map_err(|_| protocol())?];
    bytes.extend_from_slice(text.as_bytes());
    writer.write_all(&bytes).await?;
    Ok(())
}

/// The service's answer. The outer error is a lost or misbehaving peer.
pub async fn answered(
    reader: &mut (impl AsyncRead + Unpin),
) -> Result<std::result::Result<String, String>> {
    let status = reader.read_u8().await?;
    let mut text = vec![0; usize::from(reader.read_u8().await?)];
    reader.read_exact(&mut text).await?;
    let text = printable(&String::from_utf8(text).map_err(|_| protocol())?);
    match status {
        ACCEPTED => Ok(Ok(text)),
        REFUSED => Ok(Err(text)),
        _ => Err(protocol()),
    }
}

/// What the controller is about to send.
#[derive(Debug, PartialEq, Eq)]
pub struct Offer {
    pub size: u64,
    pub blake3: [u8; 32],
    /// The revision the executable names when it is run.
    pub revision: String,
}

impl Offer {
    pub async fn send(&self, writer: &mut (impl AsyncWrite + Unpin)) -> Result<()> {
        let mut bytes = self.size.to_be_bytes().to_vec();
        bytes.extend_from_slice(&self.blake3);
        writer.write_all(&bytes).await?;
        revision::send(writer, &self.revision).await
    }

    pub async fn receive(reader: &mut (impl AsyncRead + Unpin)) -> Result<Self> {
        let size = reader.read_u64().await?;
        let mut blake3 = [0; 32];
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

/// Where the service runs from, and what it keeps beside its executable.
pub struct Seat {
    pub exe: PathBuf,
    /// How long an executable just put in place has to be seen working.
    pub probation: Duration,
    /// Set once a controller has confirmed the executable this process
    /// runs. The mark beside it then no longer speaks of this process: if
    /// it appears again it belongs to the next executable pushed.
    confirmed: Arc<AtomicBool>,
}

impl Seat {
    /// The executable of this process, behind any symbolic link.
    pub fn current() -> Result<Self> {
        Ok(Self::at(
            std::env::current_exe()?.canonicalize()?,
            PROBATION,
        ))
    }

    #[must_use]
    pub fn at(exe: PathBuf, probation: Duration) -> Self {
        Self {
            exe,
            probation,
            confirmed: Arc::default(),
        }
    }

    /// Remove what a service that was killed while it took a push left
    /// beside the executable: up to [`BINARY_MAX`] bytes each time, which
    /// nothing else would ever remove. Call under the service's state lock,
    /// so that no running service is still writing one of them.
    pub fn sweep(&self) {
        let Some(dir) = self.exe.parent() else { return };
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let stale = entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with(install::STAGED));
            if stale && entry.file_type().is_ok_and(|kind| kind.is_file()) {
                let _ = fs::remove_file(entry.path());
            }
        }
    }

    /// The executable that was replaced, kept until the next update.
    #[must_use]
    pub fn previous(&self) -> PathBuf {
        beside(&self.exe, ".previous")
    }

    /// Present while the executable in place has yet to be seen working.
    /// The unit's `ExecStartPre` step reads these same two names.
    #[must_use]
    pub fn pending(&self) -> PathBuf {
        beside(&self.exe, ".pending")
    }

    #[must_use]
    pub fn on_probation(&self) -> bool {
        self.pending().try_exists().unwrap_or(false)
    }

    /// Make sure an executable on probation does not outstay it by hanging
    /// somewhere the serving loop's own check is never reached, such as
    /// while it starts. The process exits and the unit restores the last.
    pub fn watch(&self) {
        if !self.on_probation() {
            return;
        }
        let overdue = self.overdue();
        let limit = self.probation + STARTUP;
        let watch = move || {
            std::thread::sleep(limit);
            if overdue() {
                eprintln!("this pushed service was not confirmed in time, exiting");
                std::process::exit(1);
            }
        };
        if std::thread::Builder::new().spawn(watch).is_err() {
            tracing::warn!("could not watch this pushed service's probation");
        }
    }

    /// Whether, asked when its probation has passed, the executable this
    /// process runs is still unconfirmed. A mark that is there after this
    /// process was confirmed is that of a later push, which this process is
    /// taking or has just taken: exiting on it would undo that push.
    fn overdue(&self) -> impl Fn() -> bool + Send + 'static {
        let pending = self.pending();
        let confirmed = self.confirmed.clone();
        move || !confirmed.load(Ordering::SeqCst) && pending.try_exists().unwrap_or(false)
    }

    /// A controller has completed a handshake with this executable.
    pub fn confirm(&self) -> Result<()> {
        if !self.on_probation() {
            return Ok(());
        }
        fs::remove_file(self.pending())?;
        self.confirmed.store(true, Ordering::SeqCst);
        tracing::info!(
            "the pushed service of revision {} is confirmed",
            revision::LOCAL
        );
        Ok(())
    }

    /// Put the previous executable back, as the unit does for one that exits
    /// on probation. Call only for an executable that is on probation.
    /// Without a previous one the executable in place stays.
    pub fn restore(&self) -> Result<()> {
        let previous = self.previous();
        if previous.try_exists()? {
            fs::rename(&previous, &self.exe)?;
        }
        match fs::remove_file(self.pending()) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }

    /// Keep the running executable as the previous one, mark the new one as
    /// on probation and rename it into place. The path names a whole
    /// executable throughout. A failure leaves the running one in place.
    fn swap(&self, staged: tempfile::TempPath, revision: &str) -> Result<()> {
        let previous = self.previous();
        // An executable still on probation is not one to fall back on. The
        // one kept from before it stays the previous one.
        let kept = self.on_probation() && previous.try_exists()?;
        if !kept {
            match fs::remove_file(&previous) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                _ => (),
            }
            fs::hard_link(&self.exe, &previous)?;
        }
        let placed = storage::atomic(&self.pending(), revision.as_bytes())
            .and_then(|()| install::promote(staged, &self.exe));
        if placed.is_err() && !kept {
            let _ = fs::remove_file(self.pending());
            let _ = fs::remove_file(&previous);
        }
        placed
    }

    /// Become the executable now in place. Returns only if that failed.
    #[must_use]
    pub fn restart(&self) -> kleya_core::Error {
        use std::os::unix::process::CommandExt as _;
        std::process::Command::new(&self.exe)
            .arg("service")
            .exec()
            .into()
    }
}

/// Read the executable into `file`, which must end up with the offered
/// length and digest.
async fn body(
    reader: &mut (impl AsyncRead + Unpin),
    file: &mut fs::File,
    offer: &Offer,
) -> Result<std::result::Result<(), String>> {
    let mut hash = blake3::Hasher::new();
    let mut chunk = vec![0; CHUNK];
    let mut left = offer.size;
    while left > 0 {
        let want = usize::try_from(left).map_or(CHUNK, |left| left.min(CHUNK));
        let n = reader.read(&mut chunk[..want]).await?;
        if n == 0 {
            return Err(protocol());
        }
        hash.update(&chunk[..n]);
        file.write_all(&chunk[..n])?;
        left -= n as u64;
    }
    file.sync_all()?;
    let actual = hash.finalize();
    if actual.as_bytes() != &offer.blake3 {
        return Ok(Err(format!(
            "the executable arrived with BLAKE3 {} where {} was announced",
            actual.to_hex(),
            hex::encode(offer.blake3)
        )));
    }
    Ok(Ok(()))
}

/// Whether the staged executable runs on this box and is of the revision
/// the controller named.
async fn proven(
    staged: &Path,
    exe: &Path,
    offer: &Offer,
) -> Result<std::result::Result<(), String>> {
    install::runnable(staged, exe)?;
    let Ok(said) = archive::says(staged, &["service", "revision"]).await else {
        return Ok(Err(format!(
            "the executable does not run as kleya on this box, which needs one for {}",
            crate::update::TARGET
        )));
    };
    if said != offer.revision {
        return Ok(Err(format!(
            "the executable is built from revision {said} and not from {}",
            offer.revision
        )));
    }
    Ok(Ok(()))
}

/// Receive, check and place the offered executable. The inner error is the
/// reason given to the controller. Nothing is changed unless this is `Ok`.
async fn take<W: AsyncWrite + Unpin, R: AsyncRead + Unpin>(
    ch: &mut Control<W, R>,
    seat: &Seat,
    mut staged: tempfile::NamedTempFile,
) -> Result<std::result::Result<(), String>> {
    let offer = tokio::time::timeout(OFFER, Offer::receive(&mut ch.rx))
        .await
        .map_err(|_| failure("the controller offered nothing"))??;
    if offer.size == 0 || offer.size > BINARY_MAX {
        return Ok(Err(format!(
            "an executable of {} bytes is refused",
            offer.size
        )));
    }
    let arrived = tokio::time::timeout(BODY, body(&mut ch.rx, staged.as_file_mut(), &offer))
        .await
        .map_err(|_| failure("the executable did not arrive in time"))??;
    if let Err(reason) = arrived {
        return Ok(Err(reason));
    }
    // Closed before it is run: an executable open for writing cannot be.
    let staged = staged.into_temp_path();
    if let Err(reason) = proven(&staged, &seat.exe, &offer).await? {
        return Ok(Err(reason));
    }
    if let Err(e) = seat.swap(staged, &offer.revision) {
        tracing::warn!("could not put the pushed executable in place: {e}");
        return Ok(Err("the box could not put the executable in place".into()));
    }
    tracing::info!(
        "revision {} replaces this service of revision {}",
        offer.revision,
        revision::LOCAL
    );
    Ok(Ok(()))
}

/// The service's side of the exchange, after the request. `paired` is that
/// this service is paired with the controller the transport authenticated.
/// Returns whether a new executable is in place and this process must give
/// way to it. On any other outcome nothing has changed.
pub async fn accept<W: AsyncWrite + Unpin, R: AsyncRead + Unpin>(
    ch: &mut Control<W, R>,
    seat: &Seat,
    paired: bool,
) -> Result<bool> {
    if !paired {
        answer(&mut ch.tx, Err("only a paired box takes an update")).await?;
        return Ok(false);
    }
    let Ok(staged) = install::stage(&seat.exe) else {
        let reason = "the service cannot write beside its executable, as on a box launched \
                      before updates could be pushed: launch a new box";
        answer(&mut ch.tx, Err(reason)).await?;
        return Ok(false);
    };
    answer(&mut ch.tx, Ok(crate::update::TARGET)).await?;
    match take(ch, seat, staged).await? {
        Ok(()) => {
            answer(&mut ch.tx, Ok("restarting")).await?;
            Ok(true)
        }
        Err(reason) => {
            tracing::warn!("refused a pushed service: {reason}");
            answer(&mut ch.tx, Err(&reason)).await?;
            Ok(false)
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;
