//! Remote systemd entry point and the authenticated operation loop.
use super::{
    copy, failure, invalid,
    pairing::{self, Greeted},
    process::{self, Settings},
    storage::{self, JobInput, MachineStore},
    terminal,
    trust::{self, Binding, State},
    update::{self, Seat},
    wire::{self, channel_error, protocol, Control, Frame, Request},
};
use iroh::{endpoint::Connection, Endpoint};
use kleya_aws::enrollment::WorkloadIdentity;
use kleya_core::{
    bootstrap::service::ServiceConfig,
    remote::{validate_argv, Enrollment, EnrollmentProvider, FRAME_MAX},
    Error, Result,
};
use std::{
    collections::{HashSet, VecDeque},
    io::Write,
    path::Path,
    process::Stdio,
    sync::{Mutex, OnceLock, PoisonError},
    time::Duration,
};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

const STATE: &str = "/var/lib/kleya";
const HOME: &str = "/home/ec2-user";
pub(super) const DIAL: Duration = Duration::from_secs(6);
/// Operations remembered across connections. One invocation starts at most
/// three, and a repeated start follows the first within seconds.
const REMEMBERED: usize = 4096;

/// How long a service that gives way to a pushed executable waits for the
/// programs of earlier commands to be gone. They are killed after five
/// seconds if they ignore the signal to end.
const SETTLE: Duration = Duration::from_secs(8);

/// Names this run of the service. A controller that must send a start again
/// uses it to tell whether the service that may hold the first still runs.
pub(super) fn boot() -> Result<&'static str> {
    static BOOT: OnceLock<String> = OnceLock::new();
    if let Some(boot) = BOOT.get() {
        return Ok(boot);
    }
    let fresh = hex::encode(trust::random()?);
    Ok(BOOT.get_or_init(|| fresh))
}

/// The operations this run has begun, oldest first, on any connection. An
/// operation begins when the service takes its first step that has an
/// effect. For every request that carries a stream from the controller that
/// is after the stream arrives, which the controller sends only once it has
/// read that this service is ready. A start that arrived on a connection the
/// controller then gave up, before sending that stream, has therefore begun
/// nothing and is accepted again on the next connection. One that did begin
/// is refused there.
#[derive(Default)]
struct Started {
    known: HashSet<String>,
    order: VecDeque<String>,
}
impl Started {
    fn insert(&mut self, id: &str, limit: usize) -> bool {
        if !self.known.insert(id.to_owned()) {
            return false;
        }
        self.order.push_back(id.to_owned());
        if self.order.len() > limit {
            if let Some(oldest) = self.order.pop_front() {
                self.known.remove(&oldest);
            }
        }
        true
    }
}

fn started() -> std::sync::MutexGuard<'static, Started> {
    static STARTED: OnceLock<Mutex<Started>> = OnceLock::new();
    STARTED
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// Whether this run has begun the operation on any connection.
fn begun(id: &str) -> bool {
    started().known.contains(id)
}

/// Note that the operation begins now. Refused if it already has.
fn begin(id: &str) -> Result<()> {
    if started().insert(id, REMEMBERED) {
        Ok(())
    } else {
        Err(protocol())
    }
}

pub async fn run(fingerprint: bool, cancel: CancellationToken) -> Result<()> {
    let state = Path::new(STATE);
    if fingerprint {
        let key = trust::identity(state, false)?;
        let pqc = trust::pqc_identity(state, false)?;
        println!(
            "{}",
            trust::service_fingerprint(
                key.public(),
                aws_lc_rs::signature::KeyPair::public_key(&pqc).as_ref()
            )
        );
        return Ok(());
    }
    let seat = Seat::current()?;
    seat.watch();
    let lock = trust::lock(state)?;
    seat.sweep();
    let config: ServiceConfig = serde_json::from_slice(&storage::read(
        Path::new("/etc/kleya-service.json"),
        FRAME_MAX,
    )?)
    .map_err(|_| invalid("invalid service configuration"))?;
    let path = state.join("binding.json");
    let existing = Binding::load(&path)?;
    let create_pqc = existing
        .as_ref()
        .is_none_or(|b| b.state == State::Paired && b.service_pqc.is_none());
    let key = trust::identity(state, existing.is_none())?;
    let pqc = trust::pqc_identity(state, create_pqc)?;
    let identity = WorkloadIdentity::load().await?;
    let mut binding = bind_service(&path, existing, &config, &identity, key.public(), &pqc)?;
    if binding.state == State::Revoked {
        return Ok(());
    }
    let endpoint = wire::endpoint(key, false).await?;
    let machine = MachineStore {
        state,
        home: Path::new(HOME),
    };
    let result = tokio::select! {
    ()=cancel.cancelled()=>Ok(Ended::Stopped),
    result=serve_from(&endpoint,&mut binding,&path,&machine,Some(&seat))=>result,
    };
    wire::close(&endpoint).await;
    if result? == Ended::Replaced {
        // A program of an earlier command that ignored the signal to end is
        // killed by a thread, which would not survive what follows.
        if !process::settle(SETTLE) {
            tracing::warn!("programs of an earlier command may still be running");
        }
        // The new executable takes the state lock itself.
        drop(lock);
        let e = seat.restart();
        tracing::error!("could not start the pushed service, restoring the previous one: {e}");
        seat.restore()?;
        return Err(e);
    }
    Ok(())
}

fn bind_service(
    path: &Path,
    existing: Option<Binding>,
    config: &ServiceConfig,
    identity: &WorkloadIdentity,
    local: iroh::EndpointId,
    pqc: &aws_lc_rs::signature::PqdsaKeyPair,
) -> Result<Binding> {
    let controller = config
        .controller
        .parse()
        .map_err(|_| invalid("invalid controller identity"))?;
    let local_pqc = trust::pqc_digest(aws_lc_rs::signature::KeyPair::public_key(pqc).as_ref());
    if let Some(b) = existing {
        if b.provider != "aws"
            || b.instance != identity.instance
            || b.region != identity.region
            || b.account != identity.account
            || b.controller != controller
            || b.nonce != config.nonce
            || b.service.is_some_and(|id| id != local)
            || b.service_pqc
                .as_deref()
                .is_some_and(|pinned| pinned != local_pqc)
            || (b.enrollment == Enrollment::Secret
                && (config.enrollment != Enrollment::Secret
                    || (b.state == State::Pending && b.delivery_key != config.delivery_key)))
        {
            return Err(failure("service launch identity changed"));
        }
        return Ok(b);
    }
    let binding = Binding {
        provider: "aws".into(),
        region: identity.region.clone(),
        account: identity.account.clone(),
        instance: identity.instance.clone(),
        nonce: config.nonce.clone(),
        controller,
        service: None,
        service_pqc: None,
        pairing_key: None,
        enrollment: config.enrollment,
        state: State::Pending,
        delivery_key: config.delivery_key.clone(),
    };
    binding.save(path)?;
    Ok(binding)
}

// Leave room for jitter even at the ceiling so idle boxes stay staggered.
const MAX_RETRY: Duration = Duration::from_secs(5);
const JITTER: Duration = Duration::from_secs(1);

fn retry_delay(base: &mut Duration, random: u8) -> Duration {
    let wait = *base + JITTER * u32::from(random) / u32::from(u8::MAX);
    *base = (*base * 2).min(MAX_RETRY.saturating_sub(JITTER));
    wait
}

/// How a service stops serving.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Ended {
    /// Revoked, or told to stop.
    Stopped,
    /// A pushed executable is in place and this process gives way to it.
    Replaced,
}

/// The loop of a service that cannot be replaced, as the tests run it.
#[cfg(test)]
pub(super) async fn serve(
    endpoint: &Endpoint,
    b: &mut Binding,
    path: &Path,
    machine: &MachineStore<'_>,
) -> Result<()> {
    serve_from(endpoint, b, path, machine, None)
        .await
        .map(|_| ())
}

fn unconfirmed() -> Error {
    failure(
        "no controller completed a handshake with this pushed service in time: exiting so that \
         the previous service is restored",
    )
}

/// With a `seat` the service can be replaced by its controller, and one
/// that was just put in place must be seen working by a controller within
/// [`Seat::probation`] or it exits, for the unit to restore the last.
pub(super) async fn serve_from(
    endpoint: &Endpoint,
    b: &mut Binding,
    path: &Path,
    machine: &MachineStore<'_>,
    seat: Option<&Seat>,
) -> Result<Ended> {
    let pqc = trust::pqc_identity(machine.state, b.service_pqc.is_none())?;
    let mut delay = Duration::from_secs(1);
    let mut probation = seat
        .filter(|seat| seat.on_probation())
        .map(|seat| tokio::time::Instant::now() + seat.probation);
    while b.state != State::Revoked {
        if probation.is_some_and(|until| tokio::time::Instant::now() >= until) {
            return Err(unconfirmed());
        }
        // A dial that began while the controller was offline keeps trying stale
        // paths until the transport gives up. Bound it so a returning
        // controller is found by a fresh attempt.
        let dial = tokio::time::timeout(DIAL, wire::dial(endpoint, b.controller)).await;
        if let Ok(Ok(c)) = dial {
            let paired = tokio::time::timeout(
                Duration::from_secs(90),
                authenticate(endpoint, &pqc, &c, b, path),
            )
            .await;
            let mut replaced = false;
            match paired {
                Ok(Ok(Greeted::Session(mut channel))) => {
                    delay = Duration::from_secs(1);
                    if let Some(seat) = seat {
                        seat.confirm()?;
                        probation = None;
                    }
                    tokio::select! {
                    _=wire::heartbeat(&c,false)=>(),
                    _=session(&c,&mut channel,b,path,machine,cloud_ready)=>(),
                    }
                }
                Ok(Ok(Greeted::Update(mut channel))) => {
                    delay = Duration::from_secs(1);
                    replaced = replace(&mut channel, b, seat).await;
                    // The controller closes once it has read the answer,
                    // which closing first could take from it.
                    let _ = tokio::time::timeout(Duration::from_secs(5), c.closed()).await;
                }
                _ => (),
            }
            if replaced {
                return Ok(Ended::Replaced);
            }
            c.close(0u32.into(), b"finished");
        }
        if b.state == State::Revoked {
            break;
        }
        tokio::time::sleep(retry_delay(&mut delay, trust::random()?[0])).await;
    }
    Ok(Ended::Stopped)
}

/// Take a pushed executable. Whatever goes wrong, the service that runs
/// goes on running, so a failure here is logged and is not one of serving.
async fn replace(channel: &mut Control, b: &Binding, seat: Option<&Seat>) -> bool {
    let Some(seat) = seat else { return false };
    let paired = b.state == State::Paired;
    match update::accept(channel, seat, paired).await {
        Ok(replaced) => {
            let _ = channel.tx.finish();
            replaced
        }
        Err(e) => {
            tracing::warn!("a pushed service was not taken: {e}");
            false
        }
    }
}

async fn authenticate(
    endpoint: &Endpoint,
    pqc: &aws_lc_rs::signature::PqdsaKeyPair,
    c: &Connection,
    b: &mut Binding,
    path: &Path,
) -> Result<Greeted> {
    let key = b.delivery_key.clone();
    let adapter = key.as_deref().map(kleya_aws::enrollment::WorkloadDelivery);
    pairing::greeted(
        c,
        endpoint.id(),
        pqc,
        b,
        path,
        adapter.as_ref().map(|p| p as &dyn EnrollmentProvider),
    )
    .await
}

async fn cloud_ready() -> bool {
    Command::new("cloud-init")
        .arg("status")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .status()
        .await
        .is_ok_and(|status| status.success())
}

pub(super) async fn session(
    c: &Connection,
    ch: &mut Control,
    b: &mut Binding,
    path: &Path,
    store: &MachineStore<'_>,
    check: impl AsyncFn() -> bool,
) -> Result<()> {
    let mut ready = false;
    let mut seen = HashSet::new();
    let mut starts = 0;
    // Set after an upload the box refused. Its controller may have sent the
    // last byte and the sum before it heard, and must still get the reason.
    let mut refused = false;
    loop {
        let frame = ch.receive().await?;
        let late = std::mem::take(&mut refused);
        match frame {
            Frame::Sent(_) if late => (),
            Frame::Check if !ready => {
                ready = check().await;
                ch.send(&Frame::Ready(ready)).await?;
            }
            Frame::Park if seen.len() < 4096 => {
                // Begin the next invocation with a fresh readiness check.
                ready = false;
                starts = 0;
                ch.send(&Frame::Parked).await?;
            }
            Frame::Close => {
                ch.send(&Frame::Closed).await?;
                ch.tx.finish().map_err(channel_error)?;
                let _ = tokio::time::timeout(Duration::from_secs(5), ch.tx.stopped()).await;
                return Ok(());
            }
            Frame::Start { id, request } => {
                trust::nonce_bytes(&id)?;
                starts += 1;
                if starts > 3 || !seen.insert(id.clone()) || begun(&id) {
                    return Err(protocol());
                }
                if matches!(request, Request::Revoke) {
                    b.revoke(path)?;
                    ch.send(&Frame::Finished(0)).await?;
                    ch.tx.finish().map_err(channel_error)?;
                    let _ = tokio::time::timeout(Duration::from_secs(5), ch.tx.stopped()).await;
                    return Ok(());
                }
                if !ready {
                    return Err(protocol());
                }
                let upload = matches!(request, Request::Store { .. });
                let response = match execute(c, ch, store, request, &id).await {
                    Ok(frame) => frame,
                    Err(e @ Error::ConfigInvalid { .. }) => Frame::Invalid(reason(&e)),
                    Err(e) => Frame::Failed(reason(&e)),
                };
                let failed = !matches!(response, Frame::Finished(0) | Frame::Created(_));
                ch.send(&response).await?;
                if failed {
                    ready = false;
                    refused = upload;
                }
            }
            _ => return Err(protocol()),
        }
    }
}

/// Describe a failure to the controller without argv, environment, file
/// contents or paths. Operating system errors are reduced to their category.
fn reason(error: &Error) -> String {
    let text = match error {
        Error::ConfigInvalid { reason } => reason.clone(),
        Error::Io(e) if e.kind() == std::io::ErrorKind::Other => e.to_string(),
        Error::Io(e) => e.kind().to_string(),
        _ => "internal error".into(),
    };
    text.chars().filter(|c| !c.is_control()).take(200).collect()
}

async fn blocking<T: Send + 'static>(
    store: &MachineStore<'_>,
    f: impl FnOnce(&MachineStore<'_>) -> Result<T> + Send + 'static,
) -> Result<T> {
    let (home, state) = (store.home.to_owned(), store.state.to_owned());
    tokio::task::spawn_blocking(move || {
        // A cancelled session drops its JoinHandle, but an in-flight filesystem
        // transaction still runs to completion. Serialize recovery with that writer.
        let gate = std::fs::File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .open(state.join("machine.lock"))?;
        gate.lock()?;
        f(&MachineStore {
            home: &home,
            state: &state,
        })
    })
    .await
    .map_err(channel_error)?
}

/// Each request begins, in the sense of [`Started`], only after the first
/// stream its controller sends for it. A terminal request carries none and
/// begins at once.
async fn execute(
    c: &Connection,
    ch: &mut Control,
    store: &MachineStore<'_>,
    req: Request,
    id: &str,
) -> Result<Frame> {
    match req {
        Request::Configure(payload) => {
            let bytes = payload.receive(c, wire::MACHINE).await?;
            begin(id)?;
            blocking(store, move |s| s.apply(&bytes)).await?;
            Ok(Frame::Finished(0))
        }
        Request::Apply { document, script } => {
            let document = document.receive(c, wire::JOB).await?;
            begin(id)?;
            let script = if let Some(p) = script {
                Some(p.receive(c, wire::SCRIPT).await?)
            } else {
                None
            };
            apply(c, ch, store, JobInput { document, script }).await
        }
        Request::Run {
            argv,
            pty,
            term,
            zstd,
        } => {
            let program = Program {
                argv,
                pty,
                term,
                zstd,
            };
            run_child(c, ch, store, program, id).await
        }
        Request::Shell { size, term } => {
            let program = Program {
                argv: vec!["/bin/zsh".into(), "-l".into()],
                pty: Some(size),
                term,
                zstd: false,
            };
            run_child(c, ch, store, program, id).await
        }
        Request::Terminal(argv) => {
            validate_argv(&argv)?;
            begin(id)?;
            let (adapter, settings) = blocking(store, |s| {
                let machine = s.recover()?;
                let settings = Settings::resolve(s.home, &machine, None)?;
                Ok((
                    machine
                        .terminal
                        .ok_or_else(|| invalid("no remote terminal configured"))?,
                    settings,
                ))
            })
            .await?;
            let mut cmd = terminal::command(&adapter)?;
            settings.configure(&mut cmd);
            cmd.args(argv);
            Ok(Frame::Created(terminal::launch(cmd, adapter.result).await?))
        }
        Request::Revoke => Err(protocol()),
        // Reading a file changes nothing, and its controller sends no
        // stream. It never begins in the sense of [`Started`], so a start
        // offered again after a session went silent is served again.
        Request::Fetch { path, resume, zstd } => {
            let path = locate(store, &path).await?;
            copy::fetch(c, ch, path, resume, zstd).await
        }
        Request::Store {
            path,
            name,
            mode,
            force,
            zstd,
        } => {
            let path = locate(store, &path).await?;
            let upload = copy::Incoming {
                path,
                name,
                mode,
                force,
                zstd,
            };
            copy::store(c, ch, upload, || begin(id)).await
        }
    }
}

/// A copied file is found from the directory a remote command would start in.
async fn locate(store: &MachineStore<'_>, path: &str) -> Result<std::path::PathBuf> {
    let settings = blocking(store, |s| Settings::resolve(s.home, &s.recover()?, None)).await?;
    copy::resolve(store.home, &settings.cwd, path)
}

struct Program {
    argv: Vec<String>,
    pty: Option<wire::Size>,
    term: Option<String>,
    zstd: bool,
}

async fn run_child(
    c: &Connection,
    ch: &mut Control,
    store: &MachineStore<'_>,
    program: Program,
    id: &str,
) -> Result<Frame> {
    let Program {
        argv,
        pty,
        term,
        zstd,
    } = program;
    validate_argv(&argv)?;
    let mut settings = blocking(store, |s| Settings::resolve(s.home, &s.recover()?, None)).await?;
    let status = if let Some(size) = pty {
        if let Some(term) = term {
            settings.env.insert("TERM".into(), term);
        }
        process::pty(c, ch, settings, argv, size, || begin(id)).await?
    } else {
        process::pipes(c, ch, &settings, &argv, true, zstd, || begin(id)).await?
    };
    Ok(Frame::Finished(status))
}

fn stage(state: &Path, script: &[u8]) -> Result<tempfile::NamedTempFile> {
    let mut temp = tempfile::NamedTempFile::new_in(state)?;
    temp.write_all(script)?;
    Ok(temp)
}

async fn apply(
    c: &Connection,
    ch: &mut Control,
    store: &MachineStore<'_>,
    input: JobInput,
) -> Result<Frame> {
    let (settings, steps, _temp) = blocking(store, move |s| {
        let job = input.validate()?;
        let settings = Settings::resolve(s.home, &s.recover()?, Some(&job))?;
        let script = input
            .script
            .as_deref()
            .map(|data| stage(s.state, data))
            .transpose()?;
        let mut steps = Vec::new();
        if let Some(file) = &script {
            steps.push(vec![
                "/bin/bash".into(),
                "-e".into(),
                file.path().to_str().ok_or_else(protocol)?.to_owned(),
            ]);
        }
        steps.extend(job.commands.unwrap_or_default());
        Ok((settings, steps, script))
    })
    .await?;
    for (index, argv) in steps.into_iter().enumerate() {
        ch.send(&Frame::Step(
            u16::try_from(index + 1).map_err(channel_error)?,
        ))
        .await?;
        let code = process::pipes(c, ch, &settings, &argv, false, false, || Ok(())).await?;
        ch.send(&Frame::StepDone).await?;
        if !matches!(ch.receive().await?, Frame::Drained) {
            return Err(protocol());
        }
        if code != 0 {
            return Ok(Frame::Finished(code));
        }
    }
    Ok(Frame::Finished(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_retries_keep_jitter_and_never_exceed_five_seconds() {
        for random in 0..=u8::MAX {
            let mut base = Duration::from_secs(1);
            for seconds in [1, 2, 4, 4, 4] {
                let wait = retry_delay(&mut base, random);
                let lower = Duration::from_secs(seconds);
                assert!((lower..=lower + Duration::from_secs(1)).contains(&wait));
                if random == 0 {
                    assert_eq!(wait, lower);
                } else if random == u8::MAX {
                    assert_eq!(wait, lower + Duration::from_secs(1));
                }
            }
        }
    }

    #[test]
    fn a_started_operation_is_refused_again_until_it_is_forgotten() -> Result<()> {
        let mut started = Started::default();
        assert!(started.insert("a", 2));
        assert!(!started.insert("a", 2));
        assert!(started.insert("b", 2));
        assert!(!started.insert("a", 2));
        // The third pushes out the oldest, and only the oldest.
        assert!(started.insert("c", 2));
        assert!(!started.insert("b", 2));
        assert!(started.insert("a", 2));
        assert_eq!(started.known.len(), started.order.len());
        let id = hex::encode(trust::random()?);
        assert!(!begun(&id));
        assert!(begin(&id).is_ok());
        assert!(begun(&id));
        assert!(begin(&id).is_err());
        assert_eq!(boot()?, boot()?);
        assert!(trust::nonce_bytes(boot()?).is_ok());
        Ok(())
    }

    #[test]
    fn restart_checks_workload_and_local_pin() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("binding");
        let config = ServiceConfig {
            controller: iroh::SecretKey::generate().public().to_string(),
            nonce: "a".repeat(64),
            enrollment: Enrollment::Secret,
            delivery_key: Some("key".into()),
        };
        let mut identity = WorkloadIdentity {
            account: "012345678901".into(),
            region: "eu-west-1".into(),
            instance: "i-01234567".into(),
        };
        let key = iroh::SecretKey::generate().public();
        let pqc = trust::pqc_generate()?;
        let mut binding = bind_service(&path, None, &config, &identity, key, &pqc)?;
        binding.manual(&path)?;
        let pqc_hash = trust::pqc_digest(aws_lc_rs::signature::KeyPair::public_key(&pqc).as_ref());
        binding.commit_pqc(&path, key, &pqc_hash, &trust::random()?)?;
        let reload =
            |identity: &WorkloadIdentity, key, pqc: &aws_lc_rs::signature::PqdsaKeyPair| {
                bind_service(&path, Binding::load(&path)?, &config, identity, key, pqc)
            };
        assert_eq!(reload(&identity, key, &pqc)?.state, State::Paired);
        assert!(reload(&identity, iroh::SecretKey::generate().public(), &pqc).is_err());
        assert!(reload(&identity, key, &trust::pqc_generate()?).is_err());
        identity.instance = "i-76543210".into();
        assert!(reload(&identity, key, &pqc).is_err());
        Ok(())
    }
}
