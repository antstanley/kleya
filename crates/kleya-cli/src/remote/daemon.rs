//! Remote systemd entry point and the authenticated operation loop.
use super::{
    copy, failure, invalid, pairing,
    process::{self, Settings},
    storage::{self, JobInput, MachineStore},
    terminal,
    trust::{self, Binding, State},
    wire::{self, channel_error, protocol, Control, Frame, Request},
};
use iroh::{endpoint::Connection, Endpoint};
use kleya_aws::enrollment::WorkloadIdentity;
use kleya_core::{
    bootstrap::service::ServiceConfig,
    remote::{validate_argv, Enrollment, EnrollmentProvider, FRAME_MAX},
    Error, Result,
};
use std::{collections::HashSet, io::Write, path::Path, process::Stdio, time::Duration};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

const STATE: &str = "/var/lib/kleya";
const HOME: &str = "/home/ec2-user";
pub(super) const DIAL: Duration = Duration::from_secs(6);

pub async fn run(fingerprint: bool, cancel: CancellationToken) -> Result<()> {
    let state = Path::new(STATE);
    if fingerprint {
        let key = trust::identity(state, false)?;
        println!("{}", super::digest(key.public().as_bytes()));
        return Ok(());
    }
    let _lock = trust::lock(state)?;
    let config: ServiceConfig = serde_json::from_slice(&storage::read(
        Path::new("/etc/kleya-service.json"),
        FRAME_MAX,
    )?)
    .map_err(|_| invalid("invalid service configuration"))?;
    let path = state.join("binding.json");
    let existing = Binding::load(&path)?;
    let key = trust::identity(state, existing.is_none())?;
    let identity = WorkloadIdentity::load().await?;
    let mut binding = bind_service(&path, existing, &config, &identity, key.public())?;
    if binding.state == State::Revoked {
        return Ok(());
    }
    let endpoint = wire::endpoint(key, false).await?;
    let machine = MachineStore {
        state,
        home: Path::new(HOME),
    };
    let result = tokio::select! {
    ()=cancel.cancelled()=>Ok(()),
    result=serve(&endpoint,&mut binding,&path,&machine)=>result,
    };
    endpoint.close().await;
    result
}

fn bind_service(
    path: &Path,
    existing: Option<Binding>,
    config: &ServiceConfig,
    identity: &WorkloadIdentity,
    local: iroh::EndpointId,
) -> Result<Binding> {
    let controller = config
        .controller
        .parse()
        .map_err(|_| invalid("invalid controller identity"))?;
    if let Some(b) = existing {
        if b.provider != "aws"
            || b.instance != identity.instance
            || b.region != identity.region
            || b.account != identity.account
            || b.controller != controller
            || b.nonce != config.nonce
            || b.service.is_some_and(|id| id != local)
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

pub(super) async fn serve(
    endpoint: &Endpoint,
    b: &mut Binding,
    path: &Path,
    machine: &MachineStore<'_>,
) -> Result<()> {
    let mut delay = Duration::from_secs(1);
    while b.state != State::Revoked {
        // A dial that began while the controller was offline keeps trying stale
        // paths until the transport gives up. Bound it so a returning
        // controller is found by a fresh attempt.
        let dial = tokio::time::timeout(DIAL, endpoint.connect(b.controller, wire::ALPN)).await;
        if let Ok(Ok(c)) = dial {
            let paired =
                tokio::time::timeout(Duration::from_secs(90), authenticate(endpoint, &c, b, path))
                    .await;
            if let Ok(Ok(mut channel)) = paired {
                delay = Duration::from_secs(1);
                tokio::select! {
                _=wire::heartbeat(&c,false)=>(),
                _=session(&c,&mut channel,b,path,machine,cloud_ready)=>(),
                }
            }
            c.close(0u32.into(), b"finished");
        }
        if b.state == State::Revoked {
            break;
        }
        tokio::time::sleep(retry_delay(&mut delay, trust::random()?[0])).await;
    }
    Ok(())
}

async fn authenticate(
    endpoint: &Endpoint,
    c: &Connection,
    b: &mut Binding,
    path: &Path,
) -> Result<Control> {
    let key = b.delivery_key.clone();
    let adapter = key.as_deref().map(kleya_aws::enrollment::WorkloadDelivery);
    pairing::service(
        c,
        endpoint.id(),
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
                if starts > 3 || !seen.insert(id) {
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
                let response = match execute(c, ch, store, request).await {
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

async fn execute(
    c: &Connection,
    ch: &mut Control,
    store: &MachineStore<'_>,
    req: Request,
) -> Result<Frame> {
    match req {
        Request::Configure(payload) => {
            let bytes = payload.receive(c, wire::MACHINE).await?;
            blocking(store, move |s| s.apply(&bytes)).await?;
            Ok(Frame::Finished(0))
        }
        Request::Apply { document, script } => {
            let document = document.receive(c, wire::JOB).await?;
            let script = if let Some(p) = script {
                Some(p.receive(c, wire::SCRIPT).await?)
            } else {
                None
            };
            apply(c, ch, store, JobInput { document, script }).await
        }
        Request::Run { argv, pty, term } => run_child(c, ch, store, argv, pty, term).await,
        Request::Shell { size, term } => {
            run_child(
                c,
                ch,
                store,
                vec!["/bin/zsh".into(), "-l".into()],
                Some(size),
                term,
            )
            .await
        }
        Request::Terminal(argv) => {
            validate_argv(&argv)?;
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
        Request::Fetch { path, resume } => {
            let path = locate(store, &path).await?;
            copy::fetch(c, ch, path, resume).await
        }
        Request::Store {
            path,
            name,
            mode,
            force,
        } => {
            let path = locate(store, &path).await?;
            copy::store(c, ch, path, name, mode, force).await
        }
    }
}

/// A copied file is found from the directory a remote command would start in.
async fn locate(store: &MachineStore<'_>, path: &str) -> Result<std::path::PathBuf> {
    let settings = blocking(store, |s| Settings::resolve(s.home, &s.recover()?, None)).await?;
    copy::resolve(store.home, &settings.cwd, path)
}

async fn run_child(
    c: &Connection,
    ch: &mut Control,
    store: &MachineStore<'_>,
    argv: Vec<String>,
    pty: Option<wire::Size>,
    term: Option<String>,
) -> Result<Frame> {
    validate_argv(&argv)?;
    let mut settings = blocking(store, |s| Settings::resolve(s.home, &s.recover()?, None)).await?;
    let status = if let Some(size) = pty {
        if let Some(term) = term {
            settings.env.insert("TERM".into(), term);
        }
        process::pty(c, ch, settings, argv, size).await?
    } else {
        process::pipes(c, ch, &settings, &argv, true).await?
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
        let code = process::pipes(c, ch, &settings, &argv, false).await?;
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
        let mut binding = bind_service(&path, None, &config, &identity, key)?;
        binding.manual(&path)?;
        binding.commit(&path, key)?;
        let reload = |identity: &WorkloadIdentity, key| {
            bind_service(&path, Binding::load(&path)?, &config, identity, key)
        };
        assert_eq!(reload(&identity, key)?.state, State::Paired);
        assert!(reload(&identity, iroh::SecretKey::generate().public()).is_err());
        identity.instance = "i-76543210".into();
        assert!(reload(&identity, key).is_err());
        Ok(())
    }
}
