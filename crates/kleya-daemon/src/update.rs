//! Replacement of the running `kleyad`: the check of a pushed binary, its swap with the running
//! one, the restart into it, and the probation that ends in a confirmation or a rollback.

use crate::{
    push::{self, failure, flush_renamed, receive_binary, within},
    LOCAL_REVISION, TARGET_TRIPLE,
};
use kleya_core::{
    limits::{
        CORE_UPDATE_PROBATION_SECONDS, CORE_UPDATE_REVISION_CHECK_SECONDS_MAX,
        CORE_UPDATE_STARTUP_GRACE_SECONDS,
    },
    Blake3Digest, Error, Result,
};
use kleya_ipc::protocol::REVISION_BYTES_MAX;
use kleya_net::{storage, transport::CLOSE_DRAIN_TIMEOUT};
use std::{
    fmt,
    fs::{self, File},
    future::Future,
    io,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, MutexGuard, PoisonError,
    },
    time::Duration,
};
use tempfile::TempPath;
use tokio::{
    io::{AsyncRead, AsyncReadExt as _},
    process::{Child, Command},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

/// Time from the start of a pushed `kleyad` until it is rolled back unless confirmed.
pub const CONFIRMATION_LIMIT: Duration =
    Duration::from_secs(CORE_UPDATE_PROBATION_SECONDS + CORE_UPDATE_STARTUP_GRACE_SECONDS);

const REVISION_CHECK_LIMIT: Duration = Duration::from_secs(CORE_UPDATE_REVISION_CHECK_SECONDS_MAX);
/// Pause before a staged binary is run again that another process still held open for writing.
const BUSY_RETRY_PAUSE: Duration = Duration::from_millis(20);
/// Permission bits a new executable may take over from the one it replaces.
const MODE_KEPT: u32 = 0o755;
const MODE_OWNER_EXEC: u32 = 0o700;

const _: () = assert!(CONFIRMATION_LIMIT.as_secs() == 150);

fn beside(exe: &Path, suffix: &str) -> PathBuf {
    let mut name = exe.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// What this process may still do with the probation mark and the executable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// The process started without the mark, or its controller has confirmed it.
    Settled,
    /// The process started with the mark and waits for its controller.
    Probation,
    /// The previous binary is back, and the process is about to end.
    RolledBack,
    /// The process has installed its successor. A mark on disk belongs to that one.
    Replaced,
}

/// The executable of the running `kleyad`, its `.previous` backup and its `.pending` mark.
pub struct Seat {
    exe: PathBuf,
    revision: String,
    deadline: Instant,
    phase: Mutex<Phase>,
}

impl Seat {
    /// Construct a [`Seat`] for the current running process.
    pub fn current() -> Result<Self> {
        let exe = std::env::current_exe()?.canonicalize()?;
        Ok(Self::at(exe, LOCAL_REVISION))
    }

    /// Construct a [`Seat`] for a `kleyad` of `revision` that starts now from `exe`. It is on
    /// probation if the mark exists at this moment. A mark that appears later is not its own.
    #[must_use]
    pub fn at(exe: PathBuf, revision: &str) -> Self {
        let marked = beside(&exe, ".pending").try_exists().unwrap_or(false);
        Self {
            exe,
            revision: revision.to_owned(),
            deadline: Instant::now() + CONFIRMATION_LIMIT,
            phase: Mutex::new(if marked {
                Phase::Probation
            } else {
                Phase::Settled
            }),
        }
    }

    /// Path to the `kleyad` executable.
    #[must_use]
    pub fn exe(&self) -> &Path {
        &self.exe
    }

    /// Path to the previous known-good binary (`<exe>.previous`).
    #[must_use]
    pub fn previous(&self) -> PathBuf {
        beside(&self.exe, ".previous")
    }

    /// Path to the probation mark (`<exe>.pending`).
    #[must_use]
    pub fn pending(&self) -> PathBuf {
        beside(&self.exe, ".pending")
    }

    /// Whether this process still waits for its controller to confirm it.
    #[must_use]
    pub fn on_probation(&self) -> bool {
        *self.phase() == Phase::Probation
    }

    fn phase(&self) -> MutexGuard<'_, Phase> {
        self.phase.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Remove staged files that an interrupted push left beside the executable.
    pub fn sweep(&self) {
        if let Some(dir) = self.exe.parent() {
            push::sweep(dir);
        }
    }

    /// If this process is on probation, start a thread that rolls back and exits with status 1
    /// when the time passes unconfirmed. It does not depend on the daemon's own runtime.
    pub fn watch(self: &Arc<Self>) -> Result<()> {
        if !self.on_probation() {
            return Ok(());
        }
        let clock = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()?;
        let seat = Arc::clone(self);
        std::thread::Builder::new()
            .name("kleyad-probation".into())
            .spawn(move || {
                if clock.block_on(seat.expire()) {
                    std::process::exit(1);
                }
            })?;
        Ok(())
    }

    /// Wait until the probation ends. Returns `true` if nobody confirmed this process, after
    /// the previous binary has been put back.
    pub async fn expire(&self) -> bool {
        tokio::time::sleep_until(self.deadline).await;
        let mut phase = self.phase();
        if *phase != Phase::Probation {
            return false;
        }
        *phase = Phase::RolledBack;
        tracing::error!(
            revision = self.revision,
            "no controller confirmed the pushed kleyad in time, restoring the previous one"
        );
        self.restore_or_log();
        true
    }

    /// Confirm this process after a paired handshake with its controller.
    pub fn confirm(&self) -> Result<()> {
        let mut phase = self.phase();
        match *phase {
            Phase::Settled | Phase::Replaced => return Ok(()),
            Phase::Probation if Instant::now() < self.deadline => {}
            Phase::Probation | Phase::RolledBack => {
                return Err(failure("this kleyad was not confirmed in time"));
            }
        }
        remove_if_present(&self.pending())?;
        *phase = Phase::Settled;
        // A mark that came back after a power loss would roll back a confirmed binary.
        if let Some(dir) = self.exe.parent() {
            flush_renamed(dir);
        }
        tracing::info!(revision = self.revision, "confirmed pushed kleyad binary");
        Ok(())
    }

    /// Move `<exe>.previous` back over `<exe>` and clear `<exe>.pending`.
    pub fn restore(&self) -> Result<()> {
        let previous = self.previous();
        if previous.try_exists()? {
            fs::rename(&previous, &self.exe)?;
            if let Some(dir) = self.exe.parent() {
                flush_renamed(dir);
            }
        }
        remove_if_present(&self.pending())?;
        Ok(())
    }

    fn restore_or_log(&self) {
        if let Err(error) = self.restore() {
            tracing::error!(%error, "cannot restore the previous kleyad");
        }
    }

    /// Put a checked binary in the place of the executable, keep the running one as
    /// `.previous` and mark the new one as unconfirmed. On failure the directory is as before.
    pub fn swap(&self, staged: TempPath, revision: &str) -> Result<()> {
        assert_ne!(revision, "");
        let mut phase = self.phase();
        if *phase != Phase::Settled {
            return Err(failure("this kleyad is already being replaced"));
        }
        let dir = self
            .exe
            .parent()
            .ok_or_else(|| failure("kleyad has no parent directory"))?;
        let mode = fs::metadata(&self.exe)?.permissions().mode() & MODE_KEPT;
        fs::set_permissions(&staged, fs::Permissions::from_mode(mode | MODE_OWNER_EXEC))?;
        File::open(&staged)?.sync_all()?;

        let older = self.set_previous_aside(dir)?;
        let placed = fs::hard_link(&self.exe, self.previous())
            .map_err(Error::from)
            .and_then(|()| storage::atomic_write(&self.pending(), revision.as_bytes()))
            .and_then(|()| staged.persist(&self.exe).map_err(|e| e.error.into()));
        if let Err(error) = placed {
            self.undo_swap(older);
            return Err(error);
        }
        *phase = Phase::Replaced;
        flush_renamed(dir);
        // No check that can fail follows: the restart must be committed from here on.
        Ok(())
    }

    /// Move an existing `.previous` to a staged name, from where [`Self::undo_swap`] returns it.
    fn set_previous_aside(&self, dir: &Path) -> Result<Option<TempPath>> {
        let previous = self.previous();
        if !previous.try_exists()? {
            return Ok(None);
        }
        let aside = push::stage_in(dir)?.into_temp_path();
        fs::rename(&previous, &aside)?;
        Ok(Some(aside))
    }

    /// Undo a swap that failed before the executable was replaced. While the mark cannot be
    /// removed, `.previous` stays the running binary, because a restart would restore it.
    fn undo_swap(&self, older: Option<TempPath>) {
        let undone = remove_if_present(&self.pending())
            .and_then(|()| remove_if_present(&self.previous()))
            .and_then(|()| {
                older.map_or(Ok(()), |path| {
                    path.persist(self.previous()).map_err(|e| e.error)
                })
            });
        if let Err(error) = undone {
            tracing::warn!(%error, "cannot tidy up after a refused kleyad update");
        }
    }

    /// Replace this process with the installed `kleyad`. Returns only if that fails, after the
    /// previous binary has been put back.
    #[must_use]
    pub fn restart(&self, args: &[String]) -> Error {
        use std::os::unix::process::CommandExt as _;
        let error = std::process::Command::new(&self.exe).args(args).exec();
        *self.phase() = Phase::RolledBack;
        self.restore_or_log();
        failure(format!("cannot start the pushed kleyad: {error}"))
    }
}

/// Run a staged binary with the single argument `revision` and require `expected` as output.
async fn check_revision(staged: &Path, expected: &str) -> Result<()> {
    fs::set_permissions(staged, fs::Permissions::from_mode(MODE_OWNER_EXEC))?;
    require_revision(reported_revision(staged), expected).await
}

async fn require_revision(
    report: impl Future<Output = Result<String>>,
    expected: &str,
) -> Result<()> {
    let said = within(REVISION_CHECK_LIMIT, report)
        .await
        .ok_or_else(|| failure("the pushed kleyad did not report its revision in time"))??;
    if said != expected {
        return Err(failure(format!(
            "the pushed kleyad reports revision {said} instead of {expected}"
        )));
    }
    Ok(())
}

async fn reported_revision(staged: &Path) -> Result<String> {
    let mut child = spawn_staged(staged).await?;
    let mut said = Vec::new();
    if let Some(out) = child.stdout.take() {
        // One byte more than a revision and its newline shows that the output is longer.
        let max = REVISION_BYTES_MAX as u64 + 2;
        out.take(max).read_to_end(&mut said).await?;
    }
    if !child.wait().await?.success() {
        return Err(failure(format!(
            "the pushed kleyad does not run on {TARGET_TRIPLE}"
        )));
    }
    Ok(String::from_utf8_lossy(&said).trim_end().to_owned())
}

async fn spawn_staged(staged: &Path) -> Result<Child> {
    loop {
        let spawned = Command::new(staged)
            .arg("revision")
            .env_clear()
            .current_dir("/")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn();
        match spawned {
            Ok(child) => return Ok(child),
            // A child that another task is just starting holds the descriptor until it execs.
            Err(e) if e.kind() == io::ErrorKind::ExecutableFileBusy => {
                tokio::time::sleep(BUSY_RETRY_PAUSE).await;
            }
            Err(_) => {
                return Err(failure(format!(
                    "the pushed kleyad does not run on {TARGET_TRIPLE}"
                )))
            }
        }
    }
}

/// Installs a pushed `kleyad` and stops the running one so that it starts the new one.
pub struct CoreUpdater {
    seat: Arc<Seat>,
    committed: AtomicBool,
    cancel: CancellationToken,
}

impl CoreUpdater {
    /// Construct an updater for `seat` that triggers `cancel` once an update is installed.
    #[must_use]
    pub fn new(seat: Arc<Seat>, cancel: CancellationToken) -> Self {
        Self {
            seat,
            committed: AtomicBool::new(false),
            cancel,
        }
    }

    /// The executable this updater replaces.
    #[must_use]
    pub fn seat(&self) -> &Arc<Seat> {
        &self.seat
    }

    /// Whether a new binary is in place. The restart into it follows whatever else happens, so
    /// `kleyad` starts no further core session.
    #[must_use]
    pub fn update_ready(&self) -> bool {
        self.committed.load(Ordering::SeqCst)
    }

    /// Wait until the running `kleyad` is told to stop.
    pub async fn restarting(&self) {
        self.cancel.cancelled().await;
    }

    /// Receive and check a new `kleyad` beside the running one, without changing that one.
    pub async fn receive<R, E>(
        &self,
        arrival: impl Future<Output = std::result::Result<R, E>>,
        size: u64,
        blake3: &Blake3Digest,
        revision: &str,
    ) -> Result<TempPath>
    where
        R: AsyncRead + Unpin,
        E: fmt::Display,
    {
        if self.update_ready() {
            return Err(failure("this kleyad is already being replaced"));
        }
        let dir = self
            .seat
            .exe
            .parent()
            .ok_or_else(|| failure("kleyad has no parent directory"))?;
        let staged = receive_binary(arrival, dir, size, blake3).await?;
        check_revision(&staged, revision).await?;
        Ok(staged)
    }

    /// Install the binary from [`Self::receive`] and commit the restart into it.
    ///
    /// `closed` completes when the controller has closed the connection. The restart waits for
    /// it, so that the reply is not lost, but for at most [`CLOSE_DRAIN_TIMEOUT`]. There is no
    /// await point here and the wait has its own task, so the end of the session that received
    /// the binary cannot lose the restart.
    pub fn commit(
        &self,
        staged: TempPath,
        revision: &str,
        closed: impl Future<Output = ()> + Send + 'static,
    ) -> Result<()> {
        self.seat.swap(staged, revision)?;
        self.committed.store(true, Ordering::SeqCst);
        tracing::info!(
            from = self.seat.revision,
            to = revision,
            "installed pushed kleyad, restarting"
        );
        let cancel = self.cancel.clone();
        tokio::spawn(async move {
            let _ = within(CLOSE_DRAIN_TIMEOUT, closed).await;
            cancel.cancel();
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    const OLD: &[u8] = b"#!/bin/sh\necho oldrev\n";
    const NEW: &[u8] = b"#!/bin/sh\necho newrev\n";

    struct Bench {
        dir: tempfile::TempDir,
        updater: CoreUpdater,
        cancel: CancellationToken,
    }

    impl Bench {
        fn new() -> Result<Self> {
            let dir = tempfile::tempdir()?;
            fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))?;
            let exe = dir.path().join("kleyad");
            fs::write(&exe, OLD)?;
            fs::set_permissions(&exe, fs::Permissions::from_mode(0o755))?;
            let cancel = CancellationToken::new();
            let seat = Arc::new(Seat::at(exe, "oldrev"));
            Ok(Self {
                dir,
                updater: CoreUpdater::new(seat, cancel.clone()),
                cancel,
            })
        }

        fn seat(&self) -> &Seat {
            self.updater.seat()
        }

        /// A `kleyad` that starts now from the same executable.
        fn restarted(&self) -> Seat {
            Seat::at(self.seat().exe().to_path_buf(), "newrev")
        }

        fn listing(&self) -> Result<BTreeMap<String, Vec<u8>>> {
            let mut files = BTreeMap::new();
            for entry in fs::read_dir(self.dir.path())? {
                let entry = entry?;
                let name = entry.file_name().to_string_lossy().into_owned();
                files.insert(name, fs::read(entry.path())?);
            }
            Ok(files)
        }

        async fn install(&self, body: &[u8]) -> Result<()> {
            let digest = Blake3Digest::from_bytes(blake3::hash(body).as_bytes());
            self.push(body, body.len() as u64, &digest, "newrev").await
        }

        async fn push(
            &self,
            body: &[u8],
            size: u64,
            blake3: &Blake3Digest,
            revision: &str,
        ) -> Result<()> {
            let arrival = async { io::Result::Ok(body) };
            let staged = self
                .updater
                .receive(arrival, size, blake3, revision)
                .await?;
            self.updater
                .commit(staged, revision, std::future::ready(()))
        }
    }

    #[tokio::test]
    async fn accepted_update_keeps_the_previous_binary_and_commits_the_restart() -> Result<()> {
        let bench = Bench::new()?;
        bench.install(NEW).await?;
        assert!(bench.updater.update_ready());
        within(CLOSE_DRAIN_TIMEOUT, bench.cancel.cancelled())
            .await
            .unwrap();

        let files = bench.listing()?;
        assert_eq!(files.len(), 3, "{:?}", files.keys());
        assert_eq!(files["kleyad"], NEW);
        assert_eq!(files["kleyad.previous"], OLD);
        assert_eq!(files["kleyad.pending"], b"newrev");
        let mode = fs::metadata(bench.seat().exe())?.permissions().mode();
        assert_eq!(mode & 0o777, 0o755);

        // One process installs one successor, and cannot confirm it.
        assert!(bench.install(NEW).await.is_err());
        bench.seat().confirm()?;
        assert_eq!(bench.listing()?, files);
        Ok(())
    }

    #[tokio::test]
    async fn refused_update_leaves_the_directory_as_it_was() -> Result<()> {
        let bench = Bench::new()?;
        fs::write(bench.seat().previous(), b"older")?;
        let before = bench.listing()?;
        let digest = |body: &[u8]| Blake3Digest::from_bytes(blake3::hash(body).as_bytes());
        let size = NEW.len() as u64;
        let longer = [NEW, b"\n"].concat();
        let failing: &[u8] = b"#!/bin/sh\necho newrev\nexit 3\n";
        let foreign: &[u8] = b"\x7fELF of another machine";
        let endless: &[u8] = b"#!/bin/sh\nwhile echo newrev; do :; done\n";
        for (body, size, blake3, revision, reason) in [
            (NEW, size, digest(OLD), "newrev", "BLAKE3"),
            (NEW, size, digest(NEW), "other", "newrev instead of other"),
            (&NEW[1..], size, digest(NEW), "newrev", "ended after"),
            (&longer, size, digest(NEW), "newrev", "longer than"),
            (NEW, 0, digest(NEW), "newrev", "out of bounds"),
            (
                failing,
                failing.len() as u64,
                digest(failing),
                "newrev",
                "does not run",
            ),
            (
                foreign,
                foreign.len() as u64,
                digest(foreign),
                "newrev",
                "does not run",
            ),
            (
                endless,
                endless.len() as u64,
                digest(endless),
                "newrev",
                "does not run",
            ),
        ] {
            let error = bench.push(body, size, &blake3, revision).await;
            let error = error.unwrap_err().to_string();
            assert!(error.contains(reason), "{error}");
            assert_eq!(bench.listing()?, before, "{reason}");
        }
        assert!(!bench.updater.update_ready());
        assert!(!bench.cancel.is_cancelled());

        fs::set_permissions(bench.dir.path(), fs::Permissions::from_mode(0o770))?;
        let error = bench.install(NEW).await.unwrap_err().to_string();
        assert!(error.contains("trusted bin_dir"), "{error}");
        assert_eq!(bench.listing()?, before);
        Ok(())
    }

    #[tokio::test]
    async fn failed_swap_is_undone() -> Result<()> {
        let bench = Bench::new()?;
        let seat = bench.seat();
        fs::write(seat.previous(), b"older")?;
        let before = bench.listing()?;
        let older = seat.set_previous_aside(bench.dir.path())?;
        fs::hard_link(seat.exe(), seat.previous())?;
        fs::write(seat.pending(), b"newrev")?;
        seat.undo_swap(older);
        assert_eq!(bench.listing()?, before);

        // A directory in the place of the mark can be neither replaced nor removed. A restart
        // would then restore `.previous`, so that must be the running binary.
        fs::create_dir(seat.pending())?;
        let staged = push::stage_in(bench.dir.path())?;
        fs::write(staged.path(), NEW)?;
        assert!(seat.swap(staged.into_temp_path(), "newrev").is_err());
        assert_eq!(fs::read(seat.exe())?, OLD);
        assert_eq!(fs::read(seat.previous())?, OLD);
        fs::remove_dir(seat.pending())?;
        assert_eq!(bench.listing()?.len(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn only_a_process_that_started_with_the_mark_removes_it() -> Result<()> {
        let bench = Bench::new()?;
        let unmarked = bench.restarted();
        fs::write(bench.seat().pending(), b"newrev")?;
        assert!(!unmarked.on_probation());
        unmarked.confirm()?;
        assert!(unmarked.pending().exists());

        let marked = bench.restarted();
        assert!(marked.on_probation());
        marked.confirm()?;
        assert!(!marked.on_probation() && !marked.pending().exists());
        fs::write(marked.pending(), b"later")?;
        marked.confirm()?;
        assert_eq!(fs::read(marked.pending())?, b"later");
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn probation_ends_at_its_limit() -> Result<()> {
        assert_eq!(CONFIRMATION_LIMIT.as_secs(), 150);
        for (seconds, confirmed) in [(149, true), (150, false), (151, false)] {
            let bench = Bench::new()?;
            fs::rename(bench.seat().exe(), bench.seat().previous())?;
            fs::write(bench.seat().exe(), NEW)?;
            fs::write(bench.seat().pending(), b"newrev")?;
            let seat = Arc::new(bench.restarted());
            let watchdog = tokio::spawn({
                let seat = Arc::clone(&seat);
                async move { seat.expire().await }
            });
            tokio::time::sleep(Duration::from_secs(seconds)).await;
            assert_eq!(seat.confirm().is_ok(), confirmed, "{seconds} s");
            let rolled_back = watchdog.await.unwrap();
            assert_eq!(rolled_back, !confirmed, "{seconds} s");
            let expected = if confirmed { NEW } else { OLD };
            assert_eq!(fs::read(seat.exe())?, expected);
            assert!(!seat.pending().exists());
            assert_eq!(seat.previous().exists(), confirmed);
        }
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn revision_check_limit_is_exclusive() {
        for (seconds, passes) in [(19, true), (20, false), (21, false)] {
            let report = async move {
                tokio::time::sleep(Duration::from_secs(seconds)).await;
                Ok("newrev".to_owned())
            };
            let checked = require_revision(report, "newrev").await;
            assert_eq!(checked.is_ok(), passes, "{seconds} s");
        }
        assert_eq!(REVISION_CHECK_LIMIT.as_secs(), 20);
    }

    #[tokio::test(start_paused = true)]
    async fn restart_waits_for_the_controller_only_until_the_drain_limit() -> Result<()> {
        let bench = Bench::new()?;
        let staged = push::stage_in(bench.dir.path())?;
        fs::write(staged.path(), NEW)?;
        let started = Instant::now();
        let never = std::future::pending();
        bench
            .updater
            .commit(staged.into_temp_path(), "newrev", never)?;
        assert!(!bench.cancel.is_cancelled());
        bench.cancel.cancelled().await;
        assert_eq!(started.elapsed(), CLOSE_DRAIN_TIMEOUT);
        Ok(())
    }

    #[test]
    fn failed_exec_restores_the_previous_binary() -> Result<()> {
        let bench = Bench::new()?;
        fs::rename(bench.seat().exe(), bench.seat().previous())?;
        fs::write(bench.seat().exe(), NEW)?;
        fs::set_permissions(bench.seat().exe(), fs::Permissions::from_mode(0o600))?;
        fs::write(bench.seat().pending(), b"newrev")?;
        let error = bench.seat().restart(&["serve".into()]);
        assert!(error.to_string().contains("cannot start the pushed kleyad"));
        assert_eq!(fs::read(bench.seat().exe())?, OLD);
        assert!(!bench.seat().pending().exists());
        assert!(!bench.seat().previous().exists());
        Ok(())
    }
}
