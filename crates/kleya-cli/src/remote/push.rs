//! The controller's side of [`super::update`]: push the service of this
//! revision to a paired box and wait to see the box come back running it.
//!
//! The command connects with an endpoint of its own. The local daemon is of
//! no use here: it hands out sessions, and this is not one.
use super::{
    pairing::Admission,
    revision,
    trust::Binding,
    update::{self, Offer, BINARY_MAX},
    wire::{channel_error, protocol, Control, Frame},
};
use crate::update::{
    archive,
    release::{self, failed, Source},
};
use iroh::{endpoint::Connection, Endpoint};
use kleya_core::{remote::FRAME_MAX, Error, Result};
use std::{
    io::Read as _,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    time::{timeout, timeout_at, Instant},
};

const HELLO: Duration = Duration::from_secs(10);
/// How long the box may take to say whether it took the executable. Writing
/// the executable to the stream returns once the transport holds it, which
/// for one that fits the send window is at once, long before a slow link
/// has carried it. So this wait is the transfer as well: as long as the box
/// itself allows the executable to arrive, and then its check, which runs
/// the executable once. A box that is gone is found out sooner than this,
/// by the transport.
const VERDICT: Duration = update::BODY.saturating_add(Duration::from_mins(2));
/// A service that does not start is restored after its probation and one
/// restart. A box that has not come back by then is reported as it is.
pub const RETURN: Duration = Duration::from_mins(4);

/// Where the executable for the box comes from.
pub enum Origin {
    /// A file the operator built for the box.
    File(PathBuf),
    /// The release of this version, for whatever target the box names.
    Release(Source),
}

/// An executable ready to be pushed.
pub struct Staged {
    pub path: PathBuf,
    pub offer: Offer,
    /// Holds a downloaded executable until it has been sent.
    _work: Option<tempfile::TempDir>,
}

fn measure(path: &Path) -> Result<(u64, [u8; 32])> {
    let mut file = std::fs::File::open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > BINARY_MAX {
        return Err(Error::ConfigInvalid {
            reason: format!(
                "{} is not an executable file of at most {BINARY_MAX} bytes",
                path.display()
            ),
        });
    }
    let mut hash = blake3::Hasher::new();
    let mut chunk = vec![0; 256 * 1024];
    let mut size = 0u64;
    loop {
        let n = file.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        hash.update(&chunk[..n]);
        size += n as u64;
    }
    Ok((size, *hash.finalize().as_bytes()))
}

async fn staged(path: PathBuf, work: Option<tempfile::TempDir>) -> Result<Staged> {
    let file = path.clone();
    let (size, blake3) = tokio::task::spawn_blocking(move || measure(&file))
        .await
        .map_err(channel_error)??;
    Ok(Staged {
        path,
        offer: Offer {
            size,
            blake3,
            revision: revision::LOCAL.to_owned(),
        },
        _work: work,
    })
}

/// The tag this version is released under.
fn tag() -> String {
    format!("v{}", env!("CARGO_PKG_VERSION"))
}

/// Whether a build of revision `local` is the release built from `commit`.
/// A build made outside a checkout names its version and no commit, and is
/// taken at its word: the box still checks the revision of what it is sent.
fn released(local: &str, tag: &str, commit: &str) -> bool {
    local == tag || (local.len() >= 12 && commit.starts_with(local))
}

fn unreleased(local: &str, why: &str) -> Error {
    failed(format!(
        "this kleya is built from revision {local}, {why}, so no release holds the service \
         for the box. Build the Linux executable of this revision for the box's architecture \
         and push it with --binary FILE"
    ))
}

impl Origin {
    /// Find out before connecting whether there is anything to push.
    pub async fn check(&self) -> Result<()> {
        self.check_as(revision::LOCAL).await
    }

    async fn check_as(&self, local: &str) -> Result<()> {
        match self {
            Self::File(path) => {
                let path = path.clone();
                tokio::task::spawn_blocking(move || measure(&path).map(|_| ()))
                    .await
                    .map_err(channel_error)?
            }
            Self::Release(source) => {
                let tag = tag();
                if local == tag {
                    return Ok(());
                }
                let Ok(commit) = source.commit(&tag).await else {
                    let why = format!("and release {tag} could not be found");
                    return Err(unreleased(local, &why));
                };
                if released(local, &tag, &commit) {
                    return Ok(());
                }
                let short = commit.get(..12).unwrap_or(&commit);
                let why = format!("which is not release {tag} (built from {short})");
                Err(unreleased(local, &why))
            }
        }
    }

    /// The executable for a box of this target.
    async fn stage(&self, target: &str) -> Result<Staged> {
        match self {
            Self::File(path) => staged(path.clone(), None).await,
            Self::Release(source) => {
                release::supported(target)?;
                let version = release::version(env!("CARGO_PKG_VERSION"))?;
                let found = source.tagged(&version).await?;
                let work = tempfile::tempdir()?;
                let packed = source.download(&found, target, work.path()).await?;
                let path = archive::extract(&packed, target, work.path()).await?;
                staged(path, Some(work)).await
            }
        }
    }
}

fn instance(b: &Binding) -> &str {
    &b.instance
}

/// The next dial from the paired service, with the announcements exchanged.
/// A dial from anyone else is passed over.
async fn dialed(endpoint: &Endpoint, b: &Binding) -> Result<(Connection, Control, Option<String>)> {
    loop {
        let incoming = endpoint.accept().await.ok_or_else(protocol)?;
        let Ok(Ok(conn)) = timeout(HELLO, incoming).await else {
            continue;
        };
        if b.service != Some(conn.remote_id()) {
            conn.close(0u32.into(), b"not selected");
            continue;
        }
        let hello = async {
            let mut ch = Control::accept(&conn).await?;
            let theirs = revision::receive(&mut ch.rx).await?;
            revision::send(&mut ch.tx, revision::LOCAL).await?;
            Ok::<_, Error>((ch, theirs))
        };
        if let Ok(Ok((ch, theirs))) = timeout(HELLO, hello).await {
            return Ok((conn, ch, theirs));
        }
        conn.close(0u32.into(), b"not selected");
    }
}

/// Pass over the greeting frame a service sends with its announcement. It
/// is not read: a service of another revision may have written it otherwise.
async fn skip_greeting(reader: &mut (impl tokio::io::AsyncRead + Unpin)) -> Result<()> {
    let size = reader.read_u32().await? as usize;
    if size == 0 || size > FRAME_MAX {
        return Err(protocol());
    }
    let mut greeting = vec![0; size];
    reader.read_exact(&mut greeting).await?;
    Ok(())
}

fn too_old(b: &Binding, theirs: &str) -> Error {
    failed(format!(
        "the service on {} (revision {theirs}) did not answer the request to update. A service \
         built before updates could be pushed closes the connection instead: launch a new box, \
         or replace the executable on this one by hand",
        instance(b)
    ))
}

fn refused(b: &Binding, reason: &str) -> Error {
    failed(format!(
        "the box {} refused the update and still runs its service: {reason}",
        instance(b)
    ))
}

/// Send the executable on the control stream and read the box's verdict.
async fn send(ch: &mut Control, b: &Binding, staged: &Staged) -> Result<()> {
    staged.offer.send(&mut ch.tx).await?;
    let mut file = tokio::fs::File::open(&staged.path).await?;
    let sent = tokio::io::copy(&mut file, &mut ch.tx).await?;
    if sent != staged.offer.size {
        return Err(failed("the executable changed while it was being sent"));
    }
    ch.tx.flush().await?;
    let verdict = timeout(VERDICT, update::answered(&mut ch.rx))
        .await
        .map_err(|_| failed("the box did not say whether it took the update"))??;
    verdict.map(|_| ()).map_err(|reason| refused(b, &reason))
}

/// What the box runs before the push.
pub struct Found {
    pub revision: String,
    pub target: String,
}

/// What became of a request to update.
pub enum Pushed {
    /// The box already runs this revision and nothing was sent. Its dial is
    /// handed back, greeted and no further: the service may be one that an
    /// earlier push put in place and that no controller has confirmed yet,
    /// so the caller completes the handshake with it, see [`seen`].
    Current(Connection, Control),
    /// The box took the executable and is restarting.
    Sent(Found),
}

impl Pushed {
    /// What the box ran before, if anything was pushed.
    #[must_use]
    pub fn sent(self) -> Option<Found> {
        match self {
            Self::Current(conn, _) => {
                conn.close(0u32.into(), b"finished");
                None
            }
            Self::Sent(found) => Some(found),
        }
    }
}

/// Ask the paired service to take an update and push it.
pub async fn push(
    endpoint: &Endpoint,
    b: &Binding,
    origin: &Origin,
    until: Instant,
) -> Result<Pushed> {
    push_as(endpoint, b, origin, until, revision::LOCAL).await
}

/// `local` is the revision the box is moved to: this build's, except in
/// tests, where one build has to stand for two revisions.
async fn push_as(
    endpoint: &Endpoint,
    b: &Binding,
    origin: &Origin,
    until: Instant,
    local: &str,
) -> Result<Pushed> {
    let (conn, mut ch, theirs) = timeout_at(until, dialed(endpoint, b))
        .await
        .map_err(|_| failed("the box did not connect in time"))??;
    let revision = theirs.unwrap_or_else(|| revision::UNKNOWN.to_owned());
    if revision == local {
        return Ok(Pushed::Current(conn, ch));
    }
    let asked = async {
        ch.tx
            .write_all(&update::MAGIC)
            .await
            .map_err(channel_error)?;
        skip_greeting(&mut ch.rx).await?;
        update::answered(&mut ch.rx).await
    };
    let target = match timeout(HELLO, asked).await {
        Ok(Ok(Ok(target))) => target,
        Ok(Ok(Err(reason))) => return Err(refused(b, &reason)),
        _ => return Err(too_old(b, &revision)),
    };
    eprintln!(
        "{} runs the service of revision {revision} for {target}",
        instance(b)
    );
    let mut staged = origin.stage(&target).await?;
    local.clone_into(&mut staged.offer.revision);
    eprintln!(
        "pushing revision {} ({} bytes, BLAKE3 {})",
        staged.offer.revision,
        staged.offer.size,
        hex::encode(staged.offer.blake3)
    );
    let sent = send(&mut ch, b, &staged).await;
    conn.close(0u32.into(), b"finished");
    sent?;
    Ok(Pushed::Sent(Found { revision, target }))
}

fn restored(b: &Binding, theirs: &str) -> Error {
    failed(format!(
        "the box {} came back running the service of revision {theirs}, not {}: the pushed \
         service did not start or was not confirmed, and the box restored the one before it. \
         See journalctl -u kleya on the box",
        instance(b),
        revision::LOCAL
    ))
}

/// Wait for the box to come back and complete a handshake with it, which is
/// what ends the new service's probation. A service that comes back of any
/// other revision is the previous one, restored.
pub async fn returned(endpoint: &Endpoint, a: &mut Admission<'_>, until: Instant) -> Result<()> {
    loop {
        let dial = timeout_at(until, dialed(endpoint, a.record)).await;
        let Ok(dial) = dial else {
            return Err(failed(format!(
                "the box {} took the update but has not come back. It may still be \
                 restarting, or restoring its previous service: try a command in a few minutes",
                instance(a.record)
            )));
        };
        let (conn, mut ch, theirs) = dial?;
        if theirs.as_deref() != Some(revision::LOCAL) {
            conn.close(revision::REFUSED.into(), revision::LOCAL.as_bytes());
            let theirs = theirs.unwrap_or_else(|| revision::UNKNOWN.to_owned());
            return Err(restored(a.record, &theirs));
        }
        if seen(&conn, &mut ch, a).await? {
            return Ok(());
        }
    }
}

/// Complete the pairing handshake with a service of this revision that has
/// announced itself on `ch`, which is what ends the probation of one that
/// was pushed. Returns `false` for a dial whose greeting is not that of the
/// box this record names. The connection is closed either way.
async fn seen(conn: &Connection, ch: &mut Control, a: &mut Admission<'_>) -> Result<bool> {
    let greeting = timeout(HELLO, ch.receive()).await;
    let matched = matches!(&greeting, Ok(Ok(Frame::Hello { instance, nonce, .. }))
        if *instance == a.record.instance && *nonce == a.record.nonce);
    if !matched {
        conn.close(0u32.into(), b"not selected");
        return Ok(false);
    }
    let peer = conn.remote_id();
    timeout(HELLO, a.verify(peer, ch))
        .await
        .map_err(|_| failed("the service of this revision stopped answering"))??;
    // The handshake is what the box waited for. Closing is a courtesy.
    let close = async {
        ch.send(&Frame::Close).await?;
        ch.receive().await
    };
    let _ = timeout(Duration::from_secs(5), close).await;
    conn.close(0u32.into(), b"finished");
    Ok(true)
}

/// Push, then wait for the box to come back. Returns the process status.
pub async fn run(
    endpoint: &Endpoint,
    a: &mut Admission<'_>,
    origin: &Origin,
    until: Instant,
) -> Result<i32> {
    let name = a.record.instance.clone();
    let found = match push(endpoint, a.record, origin, until).await? {
        Pushed::Sent(found) => found,
        Pushed::Current(conn, mut ch) => {
            // A service an interrupted push left on probation is confirmed
            // by this handshake. Reporting it as running without one would
            // let the box put its previous service back two minutes later.
            if !seen(&conn, &mut ch, a).await? {
                return Err(failed(format!(
                    "{name} announced revision {} but did not greet as that box",
                    revision::LOCAL
                )));
            }
            println!(
                "{name} already runs the service of revision {}",
                revision::LOCAL
            );
            return Ok(0);
        }
    };
    eprintln!("the box took the update, waiting for its service to restart");
    returned(endpoint, a, Instant::now() + RETURN).await?;
    println!(
        "updated {name} from revision {} to {} ({})",
        found.revision,
        revision::LOCAL,
        found.target
    );
    Ok(0)
}

#[cfg(test)]
mod tests;
