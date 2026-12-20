//! A loopback peer drives the same controller as a returning CLI.
use iroh::{
    endpoint::{presets, Connection},
    Endpoint, EndpointAddr,
};
use kleya_cli::remote::{
    controller::{self, Action},
    pairing::{self, Admission},
    revision,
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
        let pqc = kleya_cli::remote::trust::pqc_identity(dir.path(), true)?;
        let pqc_hash = kleya_cli::remote::trust::pqc_digest(
            aws_lc_rs::signature::KeyPair::public_key(&pqc).as_ref(),
        );
        let binding = Binding {
            provider: "test".into(),
            account: "owner".into(),
            region: "local".into(),
            instance: "i-01234567".into(),
            nonce: "b".repeat(64),
            controller: controller.id(),
            service: Some(service.id()),
            service_pqc: Some(pqc_hash),
            pairing_key: Some("33".repeat(32)),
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

    async fn connect(&self) -> Result<Connection> {
        let mut address = EndpointAddr::new(self.controller.id());
        for addr in self.controller.bound_sockets() {
            if addr.is_ipv4() {
                address = address.with_ip_addr(([127, 0, 0, 1], addr.port()).into());
            }
        }
        wire::dial(&self.service, address).await
    }

    async fn dial(&self) -> Result<(Connection, Control)> {
        let conn = self.connect().await?;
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

/// The first start leaves with the readiness check. A ready box then starts
/// work one round trip after the session is in hand.
#[tokio::test]
async fn the_first_start_travels_ahead_of_the_readiness_reply() -> Result<()> {
    for ready in [true, false] {
        let f = Fixture::new().await?;
        let machine = br#"{"version":1}"#;
        let cancel = CancellationToken::new();
        let client = f.run(
            vec![Action::Configure(machine.to_vec())],
            deadline(),
            &cancel,
        );
        let peer = async {
            let (c, mut ch) = f.dial().await?;
            assert!(matches!(ch.receive().await?, Frame::Check));
            // The check is still unanswered, and the start is already here.
            let Frame::Start {
                request: Request::Configure(payload),
                ..
            } = ch.receive().await?
            else {
                return Err(protocol());
            };
            ch.send(&Frame::Ready(ready)).await?;
            if !ready {
                // Told the box is not ready, the controller sends no payload.
                assert!(c.accept_uni().await.is_err());
                return Ok(());
            }
            assert_eq!(payload.receive(&c, wire::MACHINE).await?, machine);
            ch.send(&Frame::Finished(0)).await?;
            assert!(matches!(ch.receive().await?, Frame::Close));
            ch.send(&Frame::Closed).await?;
            Ok::<_, Error>(())
        };
        let (result, peer) = timeout(Duration::from_secs(12), async {
            tokio::join!(client, peer)
        })
        .await
        .map_err(channel_error)?;
        peer?;
        if ready {
            assert_eq!(result?, 0);
        } else {
            assert!(matches!(result, Err(Error::CloudInitFailed { .. })));
        }
    }
    Ok(())
}

/// A program run through pipes is asked to compress its streams.
#[tokio::test]
async fn a_piped_program_is_asked_to_compress_its_streams() -> Result<()> {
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
        ch.send(&Frame::Ready(true)).await?;
        let Frame::Start {
            request: Request::Run {
                zstd, pty: None, ..
            },
            ..
        } = ch.receive().await?
        else {
            return Err(protocol());
        };
        assert!(zstd);
        c.close(1u32.into(), b"seen enough");
        Ok::<_, Error>(())
    };
    let (result, peer) = timeout(Duration::from_secs(12), async {
        tokio::join!(client, peer)
    })
    .await
    .map_err(channel_error)?;
    peer?;
    assert!(matches!(result, Err(Error::Io(_))));
    Ok(())
}

/// A build that is not this one.
const OTHER: &str = "0123456789ab-dirty";

async fn dial_from(from: &Endpoint, f: &Fixture) -> Result<Connection> {
    let mut address = EndpointAddr::new(f.controller.id());
    for addr in f.controller.bound_sockets() {
        if addr.is_ipv4() {
            address = address.with_ip_addr(([127, 0, 0, 1], addr.port()).into());
        }
    }
    wire::dial(from, address).await
}

/// The paired service dials built from another revision, with a greeting
/// frame this build cannot read. The command ends at once, long before its
/// readiness deadline, and names both builds. The service is told too.
#[tokio::test]
async fn a_service_of_another_revision_ends_the_command_and_names_both() -> Result<()> {
    let f = Fixture::new().await?;
    let cancel = CancellationToken::new();
    let far = Instant::now() + Duration::from_mins(15);
    let began = Instant::now();
    let client = f.run(vec![Action::Exec(vec!["true".into()], false)], far, &cancel);
    let peer = async {
        let c = f.connect().await?;
        let mut ch = Control::open(&c).await?;
        revision::send(&mut ch.tx, OTHER).await?;
        // A frame of a later frame set, which this build cannot read.
        let later = b"\0\0\0\x10{\"Greeting\":{}}}";
        tokio::io::AsyncWriteExt::write_all(&mut ch.tx, later).await?;
        let reason = c.closed().await;
        Ok::<_, Error>(reason)
    };
    let (result, reason) = timeout(Duration::from_secs(12), async {
        tokio::join!(client, peer)
    })
    .await
    .map_err(channel_error)?;
    assert!(began.elapsed() < Duration::from_secs(5));
    let Err(Error::Io(e)) = result else {
        return Err(protocol());
    };
    let text = e.to_string();
    for part in [OTHER, revision::LOCAL, "i-01234567", "update the service"] {
        assert!(text.contains(part), "{text}");
    }
    let iroh::endpoint::ConnectionError::ApplicationClosed(close) = reason? else {
        return Err(protocol());
    };
    assert_eq!(close.error_code, revision::REFUSED.into());
    assert_eq!(&close.reason[..], revision::LOCAL.as_bytes());
    Ok(())
}

/// Anyone can dial and announce anything. A dialer that is not the paired
/// service does not end the command, even with that service's greeting, and
/// the service that then dials is served as before.
#[tokio::test]
async fn another_dialer_of_another_revision_does_not_end_the_command() -> Result<()> {
    let f = Fixture::new().await?;
    let cancel = CancellationToken::new();
    let client = f.run(Vec::new(), deadline(), &cancel);
    let other = Endpoint::bind(presets::Minimal)
        .await
        .map_err(channel_error)?;
    let peer = async {
        let c = dial_from(&other, &f).await?;
        let mut ch = Control::open(&c).await?;
        pairing::greet(&mut ch, &f.binding, &"3".repeat(64), OTHER).await?;
        // Passed over: nothing is answered on it, least of all a refusal.
        let early = timeout(Duration::from_millis(500), revision::receive(&mut ch.rx)).await;
        assert!(!matches!(early, Ok(Ok(Some(_)))));
        let (_c, mut ch) = f.dial().await?;
        assert!(matches!(ch.receive().await?, Frame::Check));
        ch.send(&Frame::Ready(true)).await?;
        assert!(matches!(ch.receive().await?, Frame::Close));
        ch.send(&Frame::Closed).await?;
        Ok::<_, Error>(())
    };
    let (result, peer) = timeout(Duration::from_secs(12), async {
        tokio::join!(client, peer)
    })
    .await
    .map_err(channel_error)?;
    peer?;
    assert_eq!(result?, 0);
    Ok(())
}

/// A record that is not paired yet knows its service only by the instance
/// and launch nonce in the greeting. A dial without them is passed over
/// whatever it announces. One with them ends the enrollment by name, as a
/// wrong fingerprint from such a dial already does.
#[tokio::test]
async fn an_unpaired_record_goes_by_the_greeting() -> Result<()> {
    for matched in [false, true] {
        let f = Fixture::new().await?;
        let mut pending = f.binding.clone();
        pending.state = State::Pending;
        pending.service = None;
        let mut admission = Admission {
            record: &mut pending,
            path: &f.path,
            fingerprint: None,
            provider: None,
        };
        let (peer, server) = tokio::try_join!(f.connect(), async {
            f.controller
                .accept()
                .await
                .ok_or_else(protocol)?
                .await
                .map_err(channel_error)
        })?;
        let mut greeting = f.binding.clone();
        if !matched {
            greeting.nonce = "c".repeat(64);
        }
        let mut ch = Control::open(&peer).await?;
        pairing::greet(&mut ch, &greeting, &"0".repeat(64), OTHER).await?;
        let admitted = timeout(Duration::from_secs(12), admission.accept(&server))
            .await
            .map_err(channel_error)?;
        if matched {
            assert!(matches!(admitted, Err(Error::Io(e)) if e.to_string().contains(OTHER)));
        } else {
            assert!(matches!(admitted, Ok(None)));
        }
    }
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

/// Release check with real clocks and a real QUIC peer. Never send a proof.
#[tokio::test]
#[ignore = "holds an enrollment connection for one real minute"]
async fn silent_peer_expires_one_minute_after_issuance() -> Result<()> {
    use kleya_core::remote::{Delivery, EnrollmentProvider};
    struct Opaque;
    #[async_trait::async_trait]
    impl EnrollmentProvider for Opaque {
        async fn seal(&self, _: &Delivery<'_>, _: &[u8; 32]) -> Result<Vec<u8>> {
            Ok(vec![42])
        }
        async fn open(&self, _: &Delivery<'_>, _: &[u8]) -> Result<zeroize::Zeroizing<[u8; 32]>> {
            Err(protocol())
        }
    }

    let f = Fixture::new().await?;
    let mut pending = f.binding.clone();
    pending.state = State::Pending;
    pending.enrollment = Enrollment::Secret;
    pending.service = None;
    pending.service_pqc = None;
    pending.pairing_key = None;
    pending.save(&f.path)?;
    let mut admission = Admission {
        record: &mut pending,
        path: &f.path,
        fingerprint: None,
        provider: Some(&Opaque),
    };
    let (peer, server) = tokio::try_join!(f.connect(), async {
        f.controller
            .accept()
            .await
            .ok_or_else(protocol)?
            .await
            .map_err(channel_error)
    })?;
    let mut ch = Control::open(&peer).await?;
    pairing::greet(&mut ch, &f.binding, &"0".repeat(64), revision::LOCAL).await?;
    let started = Instant::now();
    let (admitted, challenge) = timeout(Duration::from_secs(70), async {
        tokio::join!(admission.accept(&server), async {
            revision::receive(&mut ch.rx).await?;
            ch.receive().await
        })
    })
    .await
    .map_err(channel_error)?;
    assert!(matches!(challenge?, Frame::Challenge { .. }));
    assert!(matches!(admitted, Err(Error::Io(e)) if e.to_string().contains("proof expired")));
    assert!(started.elapsed() >= Duration::from_secs(60));
    assert_eq!(
        Binding::load(&f.path)?.ok_or_else(protocol)?.state,
        State::Pending
    );
    Ok(())
}

#[tokio::test]
async fn paired_reconnect_rejects_same_ed25519_with_wrong_pairing_key_or_pqc_key() -> Result<()> {
    let f = Fixture::new().await?;
    let cancel = CancellationToken::new();

    // Case 1: Matching Ed25519 endpoint and ML-DSA-65 key, but mismatched pairing_key.
    let mut wrong_pk = f.binding.clone();
    wrong_pk.pairing_key = Some("44".repeat(32));
    let (client_res, peer_res) = timeout(Duration::from_secs(10), async {
        tokio::join!(f.run(vec![], deadline(), &cancel), async {
            let conn = f.connect().await?;
            pairing::service(
                &conn,
                f.service.id(),
                &mut wrong_pk,
                &f.dir.path().join("service"),
                None,
            )
            .await
        })
    })
    .await
    .map_err(channel_error)?;
    assert!(client_res.is_err());
    assert!(peer_res.is_err());

    // Case 2: Matching Ed25519 endpoint and pairing_key, but different ML-DSA-65 key.
    let other_dir = tempfile::tempdir()?;
    let other_pqc = kleya_cli::remote::trust::pqc_identity(other_dir.path(), true)?;
    let mut wrong_pqc = f.binding.clone();
    wrong_pqc.service_pqc = Some(kleya_cli::remote::trust::pqc_digest(
        aws_lc_rs::signature::KeyPair::public_key(&other_pqc).as_ref(),
    ));
    let (client_res, peer_res) = timeout(Duration::from_secs(10), async {
        tokio::join!(f.run(vec![], deadline(), &cancel), async {
            let conn = f.connect().await?;
            pairing::service(
                &conn,
                f.service.id(),
                &mut wrong_pqc,
                &other_dir.path().join("service"),
                None,
            )
            .await
        })
    })
    .await
    .map_err(channel_error)?;
    assert!(client_res.is_err());
    assert!(peer_res.is_err());
    Ok(())
}

#[tokio::test]
async fn legacy_paired_binding_upgrades_to_pqc_once_and_refuses_downgrade() -> Result<()> {
    let f = Fixture::new().await?;
    let mut legacy = f.binding.clone();
    legacy.service_pqc = None;
    legacy.pairing_key = None;
    legacy.save(&f.path)?;
    let mut box_record = legacy.clone();
    let box_path = f.dir.path().join("box_binding");
    box_record.save(&box_path)?;

    let mut admission = Admission {
        record: &mut legacy,
        path: &f.path,
        fingerprint: None,
        provider: None,
    };
    let (peer, server) = tokio::try_join!(f.connect(), async {
        f.controller
            .accept()
            .await
            .ok_or_else(protocol)?
            .await
            .map_err(channel_error)
    })?;
    let (_box_ch, local_ch) = tokio::try_join!(
        pairing::service(&peer, f.service.id(), &mut box_record, &box_path, None),
        admission.accept(&server)
    )?;
    assert!(local_ch.is_some());
    assert!(admission.record.service_pqc.is_some() && admission.record.pairing_key.is_some());
    assert_eq!(admission.record.service_pqc, box_record.service_pqc);
    assert_eq!(admission.record.pairing_key, box_record.pairing_key);

    // Once upgraded, a peer claiming Upgrade without pairing_key is rejected.
    let mut downgrade = box_record.clone();
    downgrade.service_pqc = None;
    downgrade.pairing_key = None;
    let (peer2, server2) = tokio::try_join!(f.connect(), async {
        f.controller
            .accept()
            .await
            .ok_or_else(protocol)?
            .await
            .map_err(channel_error)
    })?;
    let (box_res, ctrl_res) = tokio::join!(
        pairing::service(&peer2, f.service.id(), &mut downgrade, &box_path, None),
        admission.accept(&server2)
    );
    assert!(ctrl_res.is_err());
    assert!(box_res.is_err());
    Ok(())
}

#[tokio::test]
async fn malformed_proof_key_and_ciphertext_lengths_reject_without_panic() -> Result<()> {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    let f = Fixture::new().await?;
    for (kem_ct, pqc_pub, pqc_sig) in [
        // Short ML-DSA-65 public key alongside valid-length ML-KEM-768 ciphertext
        (
            STANDARD.encode([0u8; 1088]),
            STANDARD.encode([0u8; 32]),
            STANDARD.encode([0u8; 3309]),
        ),
        // Short ML-DSA-65 signature alongside valid-length ML-DSA-65 public key
        (
            STANDARD.encode([0u8; 1088]),
            STANDARD.encode([0u8; 1952]),
            STANDARD.encode([0u8; 64]),
        ),
        // Short ML-KEM-768 ciphertext
        (
            STANDARD.encode([0u8; 32]),
            STANDARD.encode([0u8; 1952]),
            STANDARD.encode([0u8; 3309]),
        ),
    ] {
        let mut record = f.binding.clone();
        let mut admission = Admission {
            record: &mut record,
            path: &f.path,
            fingerprint: None,
            provider: None,
        };
        let (peer, server) = tokio::try_join!(f.connect(), async {
            f.controller
                .accept()
                .await
                .ok_or_else(protocol)?
                .await
                .map_err(channel_error)
        })?;
        let rogue = async {
            let mut ch = Control::open(&peer).await?;
            pairing::greet(&mut ch, &f.binding, &"0".repeat(64), revision::LOCAL).await?;
            let _ = revision::receive(&mut ch.rx).await?;
            let Frame::Challenge { .. } = ch.receive().await? else {
                return Err(protocol());
            };
            ch.send(&Frame::Proof {
                kem_ct,
                pqc_pub,
                pqc_sig,
                mode: kleya_cli::remote::wire::ProofMode::Paired,
                tag: [0u8; 32],
            })
            .await
        };
        let (ctrl_res, _) = timeout(Duration::from_secs(10), async {
            tokio::join!(admission.accept(&server), rogue)
        })
        .await
        .map_err(channel_error)?;
        assert!(ctrl_res.is_err());
    }
    Ok(())
}
