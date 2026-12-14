//! A loopback peer drives the same controller as a returning CLI.
use iroh::{
    endpoint::{presets, Connection},
    Endpoint, EndpointAddr,
};
use kleya_cli::remote::{
    controller::{self, Action},
    pairing::{self, Admission},
    storage::JobInput,
    trust::{Binding, State},
    wire::{self, channel_error, protocol, Control, Frame, Request},
};
use kleya_core::{remote::Enrollment, Error, Result};
use std::{path::PathBuf, time::Duration};
use tokio::time::{timeout, Instant};
use tokio_util::sync::CancellationToken;

struct Fixture {
    dir: tempfile::TempDir,
    controller: Endpoint,
    service: Endpoint,
    binding: Binding,
    path: PathBuf,
}

impl Fixture {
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
        let binding = Binding {
            provider: "test".into(),
            account: "owner".into(),
            region: "local".into(),
            instance: "i-01234567".into(),
            nonce: "b".repeat(64),
            controller: controller.id(),
            service: Some(service.id()),
            enrollment: Enrollment::Fingerprint,
            state: State::Paired,
            delivery_key: None,
        };
        let path = dir.path().join("controller");
        binding.save(&path)?;
        Ok(Self {
            dir,
            controller,
            service,
            binding,
            path,
        })
    }

    async fn dial(&self) -> Result<(Connection, Control)> {
        let mut address = EndpointAddr::new(self.controller.id());
        for addr in self.controller.bound_sockets() {
            if addr.is_ipv4() {
                address = address.with_ip_addr(([127, 0, 0, 1], addr.port()).into());
            }
        }
        let conn = self
            .service
            .connect(address, wire::ALPN)
            .await
            .map_err(channel_error)?;
        let ch = pairing::service(
            &conn,
            self.service.id(),
            &mut self.binding.clone(),
            &self.dir.path().join("service"),
            None,
        )
        .await?;
        Ok((conn, ch))
    }

    async fn run(
        &self,
        actions: Vec<Action>,
        deadline: Instant,
        cancel: &CancellationToken,
    ) -> Result<i32> {
        let mut record = self.binding.clone();
        let mut admission = Admission {
            record: &mut record,
            path: &self.path,
            fingerprint: None,
            provider: None,
        };
        controller::run(&self.controller, &mut admission, actions, deadline, cancel).await
    }
}

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(10)
}

#[tokio::test]
async fn sends_machine_before_snapshot_and_waits_for_drain() -> Result<()> {
    let f = Fixture::new().await?;
    let machine = br#"{"version":1}"#;
    let job = br#"{"version":1,"script":"local.sh"}"#;
    let script = b"exit 0";
    let cancel = CancellationToken::new();
    let client = f.run(
        vec![
            Action::Configure(machine.to_vec()),
            Action::Apply(JobInput {
                document: job.to_vec(),
                script: Some(script.to_vec()),
            }),
        ],
        deadline(),
        &cancel,
    );
    let peer = async {
        let (c, mut ch) = f.dial().await?;
        assert!(matches!(ch.receive().await?, Frame::Check));
        ch.send(&Frame::Ready(true)).await?;
        let Frame::Start {
            id: first,
            request: Request::Configure(payload),
        } = ch.receive().await?
        else {
            return Err(protocol());
        };
        assert_eq!(payload.receive(&c, wire::MACHINE).await?, machine);
        ch.send(&Frame::Finished(0)).await?;
        let Frame::Start {
            id,
            request:
                Request::Apply {
                    document,
                    script: Some(payload),
                },
        } = ch.receive().await?
        else {
            return Err(protocol());
        };
        assert_ne!(id, first);
        assert_eq!(document.receive(&c, wire::JOB).await?, job);
        assert_eq!(payload.receive(&c, wire::SCRIPT).await?, script);
        ch.send(&Frame::Step(1)).await?;
        wire::upload(&c, wire::OUTPUT, b"").await?;
        wire::upload(&c, wire::STDERR, b"").await?;
        ch.send(&Frame::StepDone).await?;
        assert!(matches!(ch.receive().await?, Frame::Drained));
        ch.send(&Frame::Finished(0)).await?;
        assert!(matches!(ch.receive().await?, Frame::Close));
        ch.send(&Frame::Closed).await?;
        Ok((c, ch))
    };
    let (status, _peer) = timeout(Duration::from_secs(15), async {
        tokio::try_join!(client, peer)
    })
    .await
    .map_err(channel_error)??;
    assert_eq!(status, 0);
    Ok(())
}

#[tokio::test]
async fn boot_failure_stops_before_work_and_disconnect_never_replays() -> Result<()> {
    for ready in [false, true] {
        let f = Fixture::new().await?;
        let cancel = CancellationToken::new();
        let client = f.run(
            vec![Action::Exec(vec!["true".into()], false)],
            deadline(),
            &cancel,
        );
        let peer = async {
            let (c, mut ch) = f.dial().await?;
            assert!(matches!(ch.receive().await?, Frame::Check));
            ch.send(&Frame::Ready(ready)).await?;
            if ready {
                assert!(matches!(
                    ch.receive().await?,
                    Frame::Start {
                        request: Request::Run { .. },
                        ..
                    }
                ));
                c.close(1u32.into(), b"lost acknowledgement");
            }
            Ok::<_, Error>((c, ch))
        };
        let (result, peer) = timeout(Duration::from_secs(12), async {
            tokio::join!(client, peer)
        })
        .await
        .map_err(channel_error)?;
        let _peer = peer?;
        if ready {
            assert!(matches!(result, Err(Error::Io(_))));
        } else {
            assert!(matches!(result, Err(Error::CloudInitFailed { .. })));
        }
    }
    Ok(())
}

#[tokio::test]
async fn readiness_and_trust_timeouts_differ_from_cancellation() -> Result<()> {
    let f = Fixture::new().await?;
    let cancel = CancellationToken::new();
    assert!(matches!(
        f.run(vec![], Instant::now(), &cancel).await,
        Err(Error::CloudInitFailed { .. })
    ));
    assert!(matches!(
        f.run(vec![Action::Revoke], Instant::now(), &cancel).await,
        Err(Error::Io(_))
    ));
    cancel.cancel();
    assert!(matches!(
        f.run(vec![], deadline(), &cancel).await,
        Err(Error::Cancelled { .. })
    ));
    Ok(())
}
