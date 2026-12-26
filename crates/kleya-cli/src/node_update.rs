//! `kleya node update`: bring `kleyad`, then `kleya-noded`, on a paired Node to the revision of
//! this `kleya`, through the local `kleyad`.

use crate::{
    bindings::BindingStore,
    bus::{
        resolve_bin_dir, resolve_runtime_paths, BusFailure, KleyadBus, RemoteAnswer, LOCAL_REVISION,
    },
    cap::{binary_matches_node_kind, map_core_error},
    output,
    update::plan::present,
};
use kleya_core::{
    limits::{CORE_UPDATE_CONFIRM_SECONDS_MAX, CORE_UPDATE_POLL_SECONDS},
    Blake3Digest, CapabilityName, Error, ParsedConfig, Result,
};
use kleya_ipc::{
    protocol::CAPABILITY_BINARY_BYTES_MAX, verify_trusted_executable, BusErrorCode, CoreFrame,
    HostBinding, HostBindingState, NodeKind, RemoteCoreOptions, RestartMode,
};
use std::{
    fs::File,
    io::{self, Read as _, Seek as _},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio_util::sync::CancellationToken;

const CONFIRM_LIMIT: Duration = Duration::from_secs(CORE_UPDATE_CONFIRM_SECONDS_MAX);
const POLL_PAUSE: Duration = Duration::from_secs(CORE_UPDATE_POLL_SECONDS);
/// Leading bytes that identify an executable format.
const MAGIC_BYTES: u64 = 4;

/// Files named on the command line, in place of those in `bin_dir`.
#[derive(Debug, Clone, Copy, Default)]
pub struct UpdateFiles<'a> {
    /// `--core-binary`
    pub kleyad: Option<&'a Path>,
    /// `--binary`
    pub noded: Option<&'a Path>,
}

/// Run `kleya node update` for the Node of `binding`.
pub async fn run(
    cfg: &ParsedConfig,
    binding: &HostBinding,
    files: UpdateFiles<'_>,
    cancel: &CancellationToken,
) -> Result<i32> {
    let reason = match binding.state {
        HostBindingState::Paired => None,
        HostBindingState::Pending => Some("is not paired yet"),
        HostBindingState::Revoked => Some("has been revoked"),
    };
    if let Some(reason) = reason {
        return Err(Error::ConfigInvalid {
            reason: format!("node '{}' {reason}", binding.host_id),
        });
    }
    let bin_dir = resolve_bin_dir(cfg)?;
    let work = async {
        let bus = KleyadBus::connect_or_start(cfg, &resolve_runtime_paths()?).await?;
        run_on(bus, binding, files, &bin_dir).await
    };
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(Error::UserAborted),
        done = work => done.map(|()| 0),
    }
}

/// Update the Node of the paired `binding` over `bus`, with files from `bin_dir` unless named.
pub async fn run_on(
    bus: KleyadBus,
    binding: &HostBinding,
    files: UpdateFiles<'_>,
    bin_dir: &Path,
) -> Result<()> {
    assert_eq!(binding.state, HostBindingState::Paired);
    let mut update = NodeUpdate {
        bus,
        binding: binding.clone(),
    };
    update.run(files, bin_dir).await
}

fn failed(reason: impl Into<String>) -> Error {
    Error::Io(io::Error::other(reason.into()))
}

/// A checked file that is ready to be pushed to a Node.
#[derive(Debug)]
pub(crate) struct Payload {
    pub(crate) path: PathBuf,
    pub(crate) size: u64,
    pub(crate) blake3: Blake3Digest,
}

impl Payload {
    /// Check the file a flag names, or the trusted `bin_dir/<name>` without the flag.
    fn check(
        named: Option<&Path>,
        bin_dir: &Path,
        (name, flag): (&str, &str),
        kind: NodeKind,
    ) -> Result<Self> {
        let checked = match named {
            Some(path) => Self::read(path, kind),
            None => Self::installed(bin_dir, name, kind),
        };
        checked.map_err(|reason| {
            let path = named.map_or_else(|| bin_dir.join(name), Path::to_path_buf);
            Error::ConfigInvalid {
                reason: format!(
                    "cannot push '{}' as {name}: {reason}; \
                     pass a {name} for the Node with {flag} FILE",
                    path.display()
                ),
            }
        })
    }

    /// Check `bin_dir/<name>`, which must be a trusted executable, or say what is wrong with it.
    pub(crate) fn installed(
        bin_dir: &Path,
        name: &str,
        kind: NodeKind,
    ) -> std::result::Result<Self, String> {
        if !present(&bin_dir.join(name)).map_err(|e| e.to_string())? {
            return Err("it does not exist".into());
        }
        let path = verify_trusted_executable(bin_dir, name).map_err(|e| e.to_string())?;
        Self::read(&path, kind)
    }

    /// Check the size of a file and its format against the Node's operating system.
    fn read(path: &Path, kind: NodeKind) -> std::result::Result<Self, String> {
        let text = |e: io::Error| e.to_string();
        // The local kleyad opens the file itself and may have another working directory.
        let path = path.canonicalize().map_err(text)?;
        if !path.metadata().map_err(text)?.is_file() {
            return Err("it is not a regular file".into());
        }
        let mut file = File::open(&path).map_err(text)?;
        let mut magic = Vec::new();
        file.by_ref()
            .take(MAGIC_BYTES)
            .read_to_end(&mut magic)
            .map_err(text)?;
        file.rewind().map_err(text)?;
        let size = file.metadata().map_err(text)?.len();
        if size == 0 || size > CAPABILITY_BINARY_BYTES_MAX {
            return Err(format!(
                "it has {size} bytes, but 1 to {CAPABILITY_BINARY_BYTES_MAX} are allowed"
            ));
        }
        if !binary_matches_node_kind(&magic, kind) {
            return Err("it is not an executable for the Node's operating system".into());
        }
        let mut hasher = blake3::Hasher::new();
        hasher
            .update_reader(file.take(CAPABILITY_BINARY_BYTES_MAX + 1))
            .map_err(text)?;
        if hasher.count() != size {
            return Err("it changed while it was read".into());
        }
        Ok(Self {
            path,
            size,
            blake3: Blake3Digest::from_bytes(hasher.finalize().as_bytes()),
        })
    }
}

/// How a push ended that did not fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pushed {
    Accepted,
    /// The Node had the whole binary, but its answer was lost.
    Unanswered,
}

struct NodeUpdate {
    bus: KleyadBus,
    binding: HostBinding,
}

impl NodeUpdate {
    async fn run(&mut self, files: UpdateFiles<'_>, bin_dir: &Path) -> Result<()> {
        let local = self.bus.host_info().await?.revision;
        if local != LOCAL_REVISION {
            return Err(failed(format!(
                "the local kleyad runs revision {local}, but this kleya is {LOCAL_REVISION}; \
                 run: kleya daemon stop"
            )));
        }
        let kind = self.binding.node_kind;
        let before = self.announced_revision().await?;
        let kleyad = if before == LOCAL_REVISION {
            None
        } else {
            let names = ("kleyad", "--core-binary");
            Some(Payload::check(files.kleyad, bin_dir, names, kind)?)
        };
        let names = ("kleya-noded", "--binary");
        let noded = Payload::check(files.noded, bin_dir, names, kind)?;

        let host_id = self.binding.host_id.clone();
        // Both are updated, whether or not anybody reads this.
        let shown = if let Some(kleyad) = kleyad {
            self.update_kleyad(&kleyad).await?;
            output::line(format_args!(
                "updated kleyad on {host_id} from {before} to {LOCAL_REVISION}"
            ))
        } else {
            output::line(format_args!(
                "kleyad on {host_id} already runs {LOCAL_REVISION}"
            ))
        };
        self.update_noded(&noded).await?;
        shown?;
        output::line(format_args!("updated kleya-noded on {host_id}"))?;
        Ok(())
    }

    /// Ask the local `kleyad` for one exchange with the Node, and keep an updated binding.
    async fn ask(
        &mut self,
        frame: CoreFrame,
        options: RemoteCoreOptions,
    ) -> Result<std::result::Result<RemoteAnswer, BusFailure>> {
        let asked = self
            .bus
            .try_remote_core(self.binding.clone(), frame, options)
            .await?;
        if let Ok(RemoteAnswer {
            binding: Some(updated),
            ..
        }) = &asked
        {
            if *updated != self.binding {
                BindingStore::open_default()?.save(updated, None)?;
                self.binding = updated.clone();
            }
        }
        Ok(asked)
    }

    /// Complete a handshake with the Node, whatever its revision, and return that revision.
    async fn park(&mut self) -> Result<std::result::Result<String, BusFailure>> {
        let options = RemoteCoreOptions {
            allow_revision_mismatch: true,
            ..RemoteCoreOptions::default()
        };
        match self.ask(CoreFrame::Park, options).await? {
            Ok(answer) => match answer.frame {
                CoreFrame::Parked => Ok(Ok(answer.node_revision)),
                CoreFrame::Error { code, reason } => Err(map_core_error(code, &reason)),
                _ => Err(failed("unexpected reply to Park")),
            },
            Err(failure) => Ok(Err(failure)),
        }
    }

    async fn announced_revision(&mut self) -> Result<String> {
        Ok(self.park().await??)
    }

    async fn update_kleyad(&mut self, kleyad: &Payload) -> Result<()> {
        let frame = CoreFrame::InstallCore {
            size: kleyad.size,
            blake3: kleyad.blake3.clone(),
            revision: LOCAL_REVISION.to_owned(),
        };
        self.push("kleyad", frame, kleyad).await?;
        output::hint(format_args!(
            "pushed kleyad, waiting for the Node, at most {CORE_UPDATE_CONFIRM_SECONDS_MAX} s"
        ));
        self.bus.announces_waits = false;
        let returned = await_revision(LOCAL_REVISION, async || match self.park().await? {
            Ok(revision) => Ok(Some(revision)),
            Err(failure) if is_passing(failure.code) => {
                tracing::debug!(reason = failure.reason, "the Node is not back yet");
                Ok(None)
            }
            Err(failure) => Err(failure.into()),
        })
        .await;
        self.bus.announces_waits = true;
        returned
    }

    async fn update_noded(&mut self, noded: &Payload) -> Result<()> {
        let frame = CoreFrame::InstallCapability {
            capability: CapabilityName::new("nodes")?,
            size: noded.size,
            blake3: noded.blake3.clone(),
            revision: LOCAL_REVISION.to_owned(),
            restart_mode: RestartMode::RestartUnit,
        };
        match self.push("kleya-noded", frame, noded).await? {
            Pushed::Accepted => Ok(()),
            Pushed::Unanswered => Err(failed(
                "the Node did not confirm the pushed kleya-noded; run the command again",
            )),
        }
    }

    async fn push(&mut self, name: &str, frame: CoreFrame, payload: &Payload) -> Result<Pushed> {
        assert!(frame.carries_binary());
        let options = RemoteCoreOptions {
            install_binary_path: Some(payload.path.display().to_string()),
            allow_revision_mismatch: frame.admits_revision_mismatch(),
            ..RemoteCoreOptions::default()
        };
        match self.ask(frame, options).await? {
            Ok(answer) => match answer.frame {
                CoreFrame::Ok => Ok(Pushed::Accepted),
                CoreFrame::Error { reason, .. } => Err(failed(format!(
                    "the Node refused the pushed {name}: {reason}"
                ))),
                _ => Err(failed(format!("unexpected reply to the pushed {name}"))),
            },
            Err(failure) if failure.code == BusErrorCode::Stale => Ok(Pushed::Unanswered),
            Err(failure) => Err(failure.into()),
        }
    }
}

/// Whether a Node that restarts can be the cause of a failure.
fn is_passing(code: BusErrorCode) -> bool {
    use BusErrorCode::{Io, NoAnswer, Stale};
    matches!(code, Io | NoAnswer | Stale)
}

/// Repeat `attempt` until it yields `wanted`, for less than [`CONFIRM_LIMIT`]. `Ok(None)` is an
/// attempt that did not reach the Node.
async fn await_revision(
    wanted: &str,
    mut attempt: impl AsyncFnMut() -> Result<Option<String>>,
) -> Result<()> {
    assert_ne!(wanted, "");
    let mut last: Option<String> = None;
    let returned = async {
        loop {
            match attempt().await? {
                Some(revision) if revision == wanted => return Ok(()),
                Some(revision) => last = Some(revision),
                None => {}
            }
            tokio::time::sleep(POLL_PAUSE).await;
        }
    };
    let returned = tokio::select! {
        biased;
        () = tokio::time::sleep(CONFIRM_LIMIT) => None,
        done = returned => Some(done),
    };
    returned.unwrap_or_else(|| {
        let seen = last.map_or_else(
            || "it did not return".to_owned(),
            |revision| format!("it last announced revision {revision}"),
        );
        Err(failed(format!(
            "the Node did not run the pushed kleyad {wanted} within \
             {CORE_UPDATE_CONFIRM_SECONDS_MAX} s: {seen}"
        )))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;
    use tokio::time::Instant;

    /// Attempts that yield `early` until `delay` has passed, and `new` from then on.
    async fn wait_for(delay: Duration, early: Option<&str>) -> Result<()> {
        let returns = Instant::now() + delay;
        await_revision("new", async || {
            let back = Instant::now() >= returns;
            let seen = if back { Some("new") } else { early };
            Ok(seen.map(str::to_owned))
        })
        .await
    }

    #[tokio::test(start_paused = true)]
    async fn wait_ends_at_its_limit_and_names_the_last_revision() {
        let seconds = Duration::from_secs;
        assert_eq!(CONFIRM_LIMIT, seconds(240));
        assert!(wait_for(seconds(238), None).await.is_ok());
        for delay in [240, 241] {
            let started = Instant::now();
            let error = wait_for(seconds(delay), None).await.unwrap_err();
            assert_eq!(started.elapsed(), CONFIRM_LIMIT);
            assert!(error.to_string().contains("did not return"), "{error}");
        }
        let error = wait_for(seconds(241), Some("old")).await.unwrap_err();
        let text = error.to_string();
        assert!(text.contains("last announced revision old"), "{text}");
    }

    #[tokio::test(start_paused = true)]
    async fn one_attempt_may_use_the_whole_wait_but_not_more() {
        for (delay, passes) in [(239, true), (240, false), (241, false)] {
            let returned = await_revision("new", async || {
                tokio::time::sleep(Duration::from_secs(delay)).await;
                Ok(Some("new".to_owned()))
            })
            .await;
            assert_eq!(returned.is_ok(), passes, "{delay} s");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn attempts_pause_between_failures_and_stop_at_a_final_error() {
        let started = Instant::now();
        let mut attempts = 0u32;
        let returned = await_revision("new", async || {
            attempts += 1;
            if attempts == 4 {
                return Err(Error::ConfigInvalid {
                    reason: "revoked".into(),
                });
            }
            Ok(None)
        })
        .await;
        assert!(matches!(returned, Err(Error::ConfigInvalid { .. })));
        assert_eq!(attempts, 4);
        assert_eq!(started.elapsed(), 3 * POLL_PAUSE);
    }

    #[test]
    fn payload_is_bounded_and_matches_the_node() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o700))?;
        let path = tmp.path().join("kleyad");
        let check = |named: Option<&Path>, kind| {
            Payload::check(named, tmp.path(), ("kleyad", "--core-binary"), kind)
        };
        let missing = check(None, NodeKind::AwsEc2).unwrap_err();
        assert!(matches!(missing, Error::ConfigInvalid { .. }));
        assert!(missing.to_string().contains("--core-binary FILE"));

        std::fs::write(&path, b"\x7fELF linux")?;
        let mode = |mode| std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode));
        // The file in bin_dir must be trusted. One that the operator names need not be.
        for untrusted in [0o644, 0o775, 0o757] {
            mode(untrusted)?;
            let error = check(None, NodeKind::AwsEc2).unwrap_err();
            assert!(matches!(error, Error::ConfigInvalid { .. }));
            assert!(error.to_string().contains("trusted executable"), "{error}");
            assert!(check(Some(&path), NodeKind::AwsEc2).is_ok());
        }
        mode(0o755)?;
        let payload = check(None, NodeKind::AwsEc2)?;
        assert_eq!(payload.size, 10);
        let digest = Blake3Digest::from_bytes(blake3::hash(b"\x7fELF linux").as_bytes());
        assert_eq!(payload.blake3, digest);
        assert!(payload.path.is_absolute());
        assert!(check(Some(&path), NodeKind::Macos).is_err());
        assert!(check(Some(tmp.path()), NodeKind::AwsEc2).is_err());

        for (size, accepted) in [
            (0, false),
            (CAPABILITY_BINARY_BYTES_MAX, true),
            (CAPABILITY_BINARY_BYTES_MAX + 1, false),
        ] {
            let file = File::options().write(true).open(&path)?;
            file.set_len(size)?;
            if size > 0 {
                std::os::unix::fs::FileExt::write_all_at(&file, b"\x7fELF", 0)?;
            }
            assert_eq!(check(None, NodeKind::AwsEc2).is_ok(), accepted, "{size}");
        }
        Ok(())
    }
}
