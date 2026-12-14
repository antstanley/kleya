//! Measures dials that arrive while no invocation wants them. Services run the
//! production dial loop. `idle_dials_backlog` leaves them in an endpoint nobody
//! polls and then drains it with counters, which is what the daemon avoids by
//! holding recent dials itself. `idle_dials_lease` times leases from the real
//! daemon loop. One extra service prints how long each of its dials took.
//!
//! ```text
//! KLEYA_IDLE_BOXES=20 KLEYA_IDLE_SECS=600 \
//!   cargo nextest run -p kleya-cli --run-ignored only --no-capture idle_dials
//! ```
//!
//! `KLEYA_IDLE_ROLE` selects `loopback` (default, both ends in this process),
//! or `operator` and `boxes` on separate hosts using discovery and relays.
//! The split roles derive every key from a shared `KLEYA_IDLE_SEED`. Start the
//! boxes first and give both roles the same box count and duration.
use super::*;
use crate::remote::{daemon, digest, storage::MachineStore};
use iroh::{address_lookup::MemoryLookup, endpoint::presets, EndpointAddr, SecretKey};
use kleya_core::remote::Enrollment;
use std::collections::BTreeMap;
use tokio::task::LocalSet;

/// No queued entry takes this long to appear, so a gap ends the backlog.
const QUIET: Duration = Duration::from_millis(200);
/// Shorter than the daemon's idle exit.
const KEEP: Duration = Duration::from_mins(10);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    Loopback,
    Operator,
    Boxes,
}

struct Plan {
    role: Role,
    boxes: usize,
    idle: Duration,
    seed: String,
}

fn setting(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

fn number(name: &str, default: u64) -> Result<u64> {
    setting(name).map_or(Ok(default), |value| {
        value
            .parse()
            .map_err(|_| failure("invalid measurement setting"))
    })
}

fn resident() -> Option<u64> {
    let status = fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|line| line.starts_with("VmRSS:"))?;
    line.split_whitespace().nth(1)?.parse().ok()
}

impl Plan {
    fn read() -> Result<Self> {
        let role = match setting("KLEYA_IDLE_ROLE").as_deref() {
            None | Some("loopback") => Role::Loopback,
            Some("operator") => Role::Operator,
            Some("boxes") => Role::Boxes,
            Some(_) => return Err(failure("unknown KLEYA_IDLE_ROLE")),
        };
        let seed = match (role, setting("KLEYA_IDLE_SEED")) {
            (_, Some(seed)) => seed,
            (Role::Loopback, None) => hex::encode(trust::random()?),
            _ => return Err(failure("both roles need the same KLEYA_IDLE_SEED")),
        };
        Ok(Self {
            role,
            boxes: usize::try_from(number("KLEYA_IDLE_BOXES", 5)?).map_err(channel_error)?,
            idle: Duration::from_secs(number("KLEYA_IDLE_SECS", 60)?),
            seed,
        })
    }

    /// Index zero is the operator. Services count from one.
    fn key(&self, index: usize) -> Result<SecretKey> {
        let bytes: [u8; 32] = hex::decode(digest(format!("{}/{index}", self.seed).as_bytes()))
            .map_err(channel_error)?
            .try_into()
            .map_err(channel_error)?;
        Ok(SecretKey::from_bytes(&bytes))
    }

    fn id(&self, index: usize) -> Result<EndpointId> {
        Ok(self.key(index)?.public())
    }

    fn record(&self, index: usize) -> Result<Binding> {
        Ok(Binding {
            controller: self.id(0)?,
            provider: "aws".into(),
            account: "012345678901".into(),
            region: "eu-west-1".into(),
            instance: format!("i-{index:08x}"),
            nonce: "a".repeat(64),
            state: State::Pending,
            enrollment: Enrollment::Fingerprint,
            service: None,
            delivery_key: None,
        })
    }

    async fn listener(&self) -> Result<Endpoint> {
        let key = self.key(0)?;
        if self.role != Role::Loopback {
            let endpoint = wire::endpoint(key, true).await?;
            timeout(Duration::from_secs(30), endpoint.online())
                .await
                .map_err(channel_error)?;
            return Ok(endpoint);
        }
        Endpoint::builder(presets::Minimal)
            .secret_key(key)
            .alpns(vec![wire::ALPN.to_vec()])
            .bind()
            .await
            .map_err(channel_error)
    }

    async fn dialer(&self, key: SecretKey, listener: Option<&Endpoint>) -> Result<Endpoint> {
        let Some(listener) = listener else {
            return wire::endpoint(key, false).await;
        };
        let mut address = EndpointAddr::new(listener.id());
        for addr in listener.bound_sockets() {
            if addr.is_ipv4() {
                address = address.with_ip_addr(([127, 0, 0, 1], addr.port()).into());
            }
        }
        Endpoint::builder(presets::Minimal)
            .secret_key(key)
            .address_lookup(MemoryLookup::from_endpoint_info([address]))
            .bind()
            .await
            .map_err(channel_error)
    }

    /// Every service runs the production loop until the test ends.
    async fn dial(&self, listener: Option<&Endpoint>) -> Result<()> {
        for index in 1..=self.boxes {
            let endpoint = self.dialer(self.key(index)?, listener).await?;
            let mut record = self.record(index)?;
            let dir = tempfile::tempdir_in("/tmp")?;
            tokio::task::spawn_local(async move {
                let store = MachineStore {
                    home: dir.path(),
                    state: dir.path(),
                };
                let path = dir.path().join("binding.json");
                let _ = daemon::serve(&endpoint, &mut record, &path, &store).await;
            });
        }
        Ok(())
    }

    /// One more service whose dials are timed as the production loop bounds them.
    async fn probe(&self, listener: Option<&Endpoint>) -> Result<()> {
        let endpoint = self.dialer(SecretKey::generate(), listener).await?;
        let controller = self.id(0)?;
        let began = Instant::now();
        tokio::task::spawn_local(async move {
            loop {
                let start = began.elapsed();
                let dial = endpoint.connect(controller, wire::ALPN);
                let outcome = match timeout(Duration::from_secs(6), dial).await {
                    Ok(Ok(conn)) => format!("connected, then {}", conn.closed().await),
                    Ok(Err(e)) => format!("failed: {e}"),
                    Err(_) => "abandoned".to_owned(),
                };
                println!("dial at {start:?} {outcome} at {:?}", began.elapsed());
                tokio::time::sleep(Duration::from_millis(4500)).await;
            }
        });
        Ok(())
    }

    async fn remote(&self) -> Result<()> {
        self.dial(None).await?;
        self.probe(None).await?;
        tokio::time::sleep(self.idle + Duration::from_mins(5)).await;
        Ok(())
    }
}

#[derive(Default)]
struct Drained {
    entries: usize,
    live: usize,
    stalled: usize,
    failures: BTreeMap<String, usize>,
    slowest: Duration,
    backlog: Duration,
    target: Option<Duration>,
}

/// Works through the queue one entry at a time in arrival order, the cost of
/// greeting dials serially, without stopping at the first usable session.
async fn drain(listener: &Endpoint, target: EndpointId) -> Result<Drained> {
    let mut seen = Drained::default();
    let began = Instant::now();
    let mut backlog = true;
    while backlog || seen.target.is_none() {
        let wait = if backlog {
            QUIET
        } else {
            Duration::from_secs(20)
        };
        let Ok(next) = timeout(wait, listener.accept()).await else {
            if !backlog {
                return Err(failure("the selected service never dialed"));
            }
            backlog = false;
            continue;
        };
        let incoming = next.ok_or_else(protocol)?;
        let entry = Instant::now();
        let outcome = timeout(HELLO, incoming).await;
        if !backlog {
            if let Ok(Ok(conn)) = outcome {
                if conn.remote_id() == target {
                    seen.target = Some(began.elapsed());
                }
                conn.close(0u32.into(), b"measured");
            }
            continue;
        }
        seen.entries += 1;
        seen.slowest = seen.slowest.max(entry.elapsed());
        if entry.elapsed() > Duration::from_millis(20) || matches!(outcome, Ok(Ok(_))) {
            let kind = match &outcome {
                Ok(Ok(_)) => "live",
                Ok(Err(_)) => "failed",
                Err(_) => "stalled",
            };
            println!(
                "entry {} {kind} after {:?}, {:?} into the drain",
                seen.entries,
                entry.elapsed(),
                began.elapsed()
            );
        }
        seen.backlog = began.elapsed();
        match outcome {
            Ok(Ok(conn)) => {
                seen.live += 1;
                if conn.remote_id() == target && seen.target.is_none() {
                    seen.target = Some(began.elapsed());
                }
                conn.close(0u32.into(), b"measured");
            }
            Ok(Err(e)) => {
                let reason: String = e.to_string().chars().take(60).collect();
                *seen.failures.entry(reason).or_default() += 1;
            }
            Err(_) => seen.stalled += 1,
        }
    }
    Ok(seen)
}

/// One invocation: wait for a usable session, then park it.
async fn lease(root: &Path, a: &mut Admission<'_>) -> Result<Duration> {
    let began = Instant::now();
    let mut ch = timeout(Duration::from_mins(2), acquire(root, a))
        .await
        .map_err(channel_error)??;
    let took = began.elapsed();
    ch.send(&Frame::Close).await?;
    if !matches!(ch.receive().await?, Frame::Closed) {
        return Err(protocol());
    }
    Ok(took)
}

fn enrolled(root: &Path, plan: &Plan, index: usize) -> Result<(Binding, PathBuf, String)> {
    let record = plan.record(index)?;
    let dir = root.join("aws").join(&record.account).join(&record.region);
    storage::private_dir(&dir)?;
    let path = dir.join(format!("{}.json", record.instance));
    record.save(&path)?;
    Ok((record, path, digest(plan.id(index)?.as_bytes())))
}

async fn cold(root: &Path, plan: &Plan, index: usize) -> Result<Duration> {
    let (mut record, path, fingerprint) = enrolled(root, plan, index)?;
    let mut a = Admission {
        record: &mut record,
        path: &path,
        fingerprint: Some(&fingerprint),
        provider: None,
    };
    lease(root, &mut a).await
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "measurement, configured by KLEYA_IDLE variables"]
async fn idle_dials_backlog() -> Result<()> {
    let plan = Plan::read()?;
    let run = async {
        if plan.role == Role::Boxes {
            return plan.remote().await;
        }
        let listener = plan.listener().await?;
        let empty = resident();
        if plan.role == Role::Loopback {
            plan.dial(Some(&listener)).await?;
        }
        if plan.role == Role::Loopback {
            plan.probe(Some(&listener)).await?;
        }
        tokio::time::sleep(plan.idle).await;
        let queued = resident();
        let seen = drain(&listener, plan.id(plan.boxes)?).await?;
        println!(
            "boxes {} idle {:?} queued {} live {} stalled {} failures {:?}",
            plan.boxes, plan.idle, seen.entries, seen.live, seen.stalled, seen.failures
        );
        println!(
            "backlog drained in {:?}, slowest entry {:?}, selected service after {:?}",
            seen.backlog, seen.slowest, seen.target
        );
        println!(
            "resident KiB: empty {empty:?}, queued {queued:?}, drained {:?}",
            resident()
        );
        listener.close().await;
        Ok(())
    };
    LocalSet::new().run_until(Box::pin(run)).await
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "measurement, configured by KLEYA_IDLE variables"]
async fn idle_dials_lease() -> Result<()> {
    let plan = Plan::read()?;
    let run = async {
        if plan.role == Role::Boxes {
            return plan.remote().await;
        }
        let home = tempfile::tempdir_in("/tmp")?;
        let root = home.path().join("local");
        storage::private_dir(&root)?;
        let listener = plan.listener().await?;
        let (state, endpoint) = (root.clone(), listener.clone());
        tokio::task::spawn_local(async move {
            let _ = serve(&state, &endpoint).await;
        });
        while !root.join(SOCKET).exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        if plan.role == Role::Loopback {
            plan.dial(Some(&listener)).await?;
        }
        // The first service stays parked and keeps the daemon alive, as an
        // operator working on one box would. The others keep dialing.
        let (mut record, path, fingerprint) = enrolled(&root, &plan, 1)?;
        let mut a = Admission {
            record: &mut record,
            path: &path,
            fingerprint: Some(&fingerprint),
            provider: None,
        };
        println!("cold, fresh daemon: {:?}", lease(&root, &mut a).await?);
        a.fingerprint = None;
        let empty = resident();
        let mut left = plan.idle;
        while !left.is_zero() {
            let step = left.min(KEEP);
            tokio::time::sleep(step).await;
            left -= step;
            println!("parked: {:?}", lease(&root, &mut a).await?);
        }
        let queued = resident();
        if plan.boxes > 1 {
            let deep = cold(&root, &plan, plan.boxes).await?;
            println!("cold, after {:?} of unanswered dials: {deep:?}", plan.idle);
        }
        if plan.boxes > 2 {
            println!("cold, right after: {:?}", cold(&root, &plan, 2).await?);
        }
        println!(
            "resident KiB: before {empty:?}, queued {queued:?}, after {:?}",
            resident()
        );
        Ok(())
    };
    LocalSet::new().run_until(Box::pin(run)).await
}
