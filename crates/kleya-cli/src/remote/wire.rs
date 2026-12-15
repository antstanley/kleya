//! Framed control messages and bounded, role-tagged QUIC payload streams.
use super::{digest, failure};
use iroh::{
    endpoint::{
        presets, ConnectOptions, Connection, QuicTransportConfig, RecvStream, SendStream, VarInt,
    },
    Endpoint, EndpointAddr, SecretKey,
};
use kleya_core::{
    remote::{Enrollment, FILE_MAX, FRAME_MAX},
    Error, Result,
};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// The current protocol. Its additions are stream compression, a service
/// that names its run and remembers started operations across connections,
/// and with them a first operation sent ahead of the replies before it.
pub const ALPN: &[u8] = b"kleya/remote/2";
/// The protocol of earlier releases. Either end still accepts it from a
/// peer that offers nothing newer, and then uses none of the additions.
pub const ALPN_V1: &[u8] = b"kleya/remote/1";
pub const INPUT: u8 = 1;
pub const OUTPUT: u8 = 2;
pub const STDERR: u8 = 3;
pub const MACHINE: u8 = 4;
pub const JOB: u8 = 5;
pub const SCRIPT: u8 = 6;

#[must_use]
pub fn channel_error<T>(_: T) -> Error {
    std::io::Error::new(
        std::io::ErrorKind::ConnectionAborted,
        "remote channel interrupted",
    )
    .into()
}
#[must_use]
pub fn protocol() -> Error {
    failure("invalid remote protocol state")
}

/// Bytes one stream may have in flight before its reader takes them. The
/// transport's default of 1.25 MB allows about 16 MiB/s across an ocean.
const STREAM_WINDOW: u32 = 64 * 1024 * 1024;
/// Bytes a sender may hold unacknowledged across all streams of a connection.
const SEND_WINDOW: u64 = 128 * 1024 * 1024;

pub async fn endpoint(key: SecretKey, listen: bool) -> Result<Endpoint> {
    // N0's publisher filters discovery records to relays only.
    let mut builder = Endpoint::builder(presets::N0).secret_key(key);
    let transport = QuicTransportConfig::builder()
        .stream_receive_window(VarInt::from_u32(STREAM_WINDOW))
        .send_window(SEND_WINDOW)
        .build();
    builder = builder.transport_config(transport);
    if listen {
        // The accepting end chooses, so the current protocol comes first.
        builder = builder.alpns(vec![ALPN.to_vec(), ALPN_V1.to_vec()]);
    }
    builder.bind().await.map_err(channel_error)
}

/// Dial offering both protocols. The accepting end picks the newest it has.
pub async fn dial(endpoint: &Endpoint, peer: impl Into<EndpointAddr>) -> Result<Connection> {
    let options = ConnectOptions::new().with_additional_alpns(vec![ALPN_V1.to_vec()]);
    endpoint
        .connect_with_opts(peer, ALPN, options)
        .await
        .map_err(channel_error)?
        .await
        .map_err(channel_error)
}

/// Whether both ends of this connection speak the current protocol.
#[must_use]
pub fn current(conn: &Connection) -> bool {
    conn.alpn() == ALPN
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Payload {
    size: usize,
    sha256: String,
}
impl Payload {
    #[must_use]
    pub fn new(data: &[u8]) -> Self {
        Self {
            size: data.len(),
            sha256: digest(data),
        }
    }
    pub async fn receive(&self, c: &Connection, role: u8) -> Result<Vec<u8>> {
        let max = if role == JOB { FRAME_MAX } else { FILE_MAX };
        if self.size > max {
            return Err(protocol());
        }
        let data = reader(c, role)
            .await?
            .read_to_end(self.size)
            .await
            .map_err(channel_error)?;
        if data.len() != self.size || digest(&data) != self.sha256 {
            return Err(failure("invalid payload digest or length"));
        }
        Ok(data)
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Size {
    pub rows: u16,
    pub cols: u16,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Request {
    Configure(Payload),
    Apply {
        document: Payload,
        script: Option<Payload>,
    },
    Run {
        argv: Vec<String>,
        pty: Option<Size>,
        term: Option<String>,
        /// Each of the program's three streams is one zstd frame. Only sent
        /// as true, and only on the current protocol.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        zstd: bool,
    },
    Shell {
        size: Size,
        term: Option<String>,
    },
    Terminal(Vec<String>),
    Revoke,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Frame {
    Hello {
        instance: String,
        nonce: String,
        /// Names this run of the service. Only sent on the current protocol.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        boot: Option<String>,
    },
    Challenge {
        envelope: String,
        challenge: [u8; 32],
    },
    Proof(Vec<u8>),
    Commit(Enrollment),
    Paired,
    Check,
    Ready(bool),
    Start {
        id: String,
        request: Request,
    },
    Step(u16),
    StepDone,
    Finished(i32),
    Created(String),
    /// Rejected input, with a reason free of payload contents.
    Invalid(String),
    /// Failed execution, with a reason free of payload contents.
    Failed(String),
    Resize(Size),
    Cancel,
    Drained,
    /// Finish a CLI invocation but retain the authenticated transport.
    Park,
    Parked,
    Close,
    Closed,
    /// From the local daemon only: the parked session did not answer, and
    /// nothing sent on it since the lease began will be answered.
    Stale,
}

pub struct Control<W = SendStream, R = RecvStream> {
    pub tx: W,
    pub rx: R,
}

impl Control {
    pub async fn open(conn: &Connection) -> Result<Self> {
        let (tx, rx) = conn.open_bi().await.map_err(channel_error)?;
        Ok(Self { tx, rx })
    }
    pub async fn accept(conn: &Connection) -> Result<Self> {
        let (tx, rx) = conn.accept_bi().await.map_err(channel_error)?;
        Ok(Self { tx, rx })
    }
    pub(super) fn boxed(self) -> ClientControl {
        Control {
            tx: Box::new(self.tx),
            rx: Box::new(self.rx),
        }
    }
}

pub(super) type ClientControl =
    Control<Box<dyn tokio::io::AsyncWrite + Unpin>, Box<dyn tokio::io::AsyncRead + Unpin>>;

impl<W: tokio::io::AsyncWrite + Unpin, R: tokio::io::AsyncRead + Unpin> Control<W, R> {
    pub async fn send(&mut self, frame: &Frame) -> Result<()> {
        send(&mut self.tx, frame).await
    }
    pub async fn receive(&mut self) -> Result<Frame> {
        receive(&mut self.rx).await
    }
}

pub async fn send(writer: &mut (impl tokio::io::AsyncWrite + Unpin), frame: &Frame) -> Result<()> {
    let data = serde_json::to_vec(frame).map_err(|_| protocol())?;
    if data.len() > FRAME_MAX {
        return Err(protocol());
    }
    writer
        .write_u32(u32::try_from(data.len()).map_err(channel_error)?)
        .await?;
    writer.write_all(&data).await?;
    Ok(())
}

pub async fn receive(reader: &mut (impl tokio::io::AsyncRead + Unpin)) -> Result<Frame> {
    let size = reader.read_u32().await? as usize;
    if size == 0 || size > FRAME_MAX {
        return Err(protocol());
    }
    let mut buf = vec![0; size];
    reader.read_exact(&mut buf).await?;
    serde_json::from_slice(&buf).map_err(|_| protocol())
}

pub async fn writer(conn: &Connection, role: u8) -> Result<SendStream> {
    let mut stream = conn.open_uni().await.map_err(channel_error)?;
    stream.write_u8(role).await?;
    Ok(stream)
}

pub async fn reader(conn: &Connection, role: u8) -> Result<RecvStream> {
    let mut stream = conn.accept_uni().await.map_err(channel_error)?;
    if stream.read_u8().await? != role {
        return Err(protocol());
    }
    Ok(stream)
}
pub async fn upload(conn: &Connection, role: u8, bytes: &[u8]) -> Result<()> {
    let mut stream = writer(conn, role).await?;
    stream.write_all(bytes).await.map_err(channel_error)?;
    stream.finish().map_err(channel_error)
}

/// A dedicated duplex stream avoids heartbeat starvation behind process output.
pub async fn heartbeat(conn: &Connection, controller: bool) -> Result<()> {
    let expired = || failure("remote heartbeat expired");
    let silence = Duration::from_secs(30);
    let (mut tx, mut rx) = tokio::time::timeout(silence, async {
        if controller {
            conn.open_bi().await
        } else {
            conn.accept_bi().await
        }
    })
    .await
    .map_err(|_| expired())?
    .map_err(channel_error)?;
    let send = async {
        loop {
            tx.write_u8(1).await?;
            tokio::time::sleep(Duration::from_secs(10)).await;
        }
    };
    let receive = async {
        loop {
            if tokio::time::timeout(silence, rx.read_u8())
                .await
                .map_err(|_| expired())??
                != 1
            {
                return Err(protocol());
            }
        }
    };
    tokio::select! { result = send => result, result = receive => result }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn frame_bounds() -> Result<()> {
        let mut bytes = Vec::new();
        send(&mut bytes, &Frame::Ready(true)).await?;
        assert!(matches!(
            receive(&mut &bytes[..]).await?,
            Frame::Ready(true)
        ));
        assert!(receive(&mut &bytes[..4]).await.is_err());
        assert!(receive(&mut &u32::MAX.to_be_bytes()[..]).await.is_err());
        assert!(
            send(&mut Vec::new(), &Frame::Created("x".repeat(FRAME_MAX)))
                .await
                .is_err()
        );
        Ok(())
    }
    pub(super) async fn pair() -> Result<(Endpoint, Endpoint, Connection, Connection)> {
        pair_as(&[ALPN, ALPN_V1], true).await
    }

    /// `accepts` is what the controller's end speaks. The service's end
    /// offers both protocols, or as an earlier release only the first.
    async fn pair_as(
        accepts: &[&[u8]],
        both: bool,
    ) -> Result<(Endpoint, Endpoint, Connection, Connection)> {
        let a = Endpoint::builder(presets::Minimal)
            .alpns(accepts.iter().map(|alpn| alpn.to_vec()).collect())
            .bind()
            .await
            .map_err(channel_error)?;
        let b = Endpoint::bind(presets::Minimal)
            .await
            .map_err(channel_error)?;
        let mut address = iroh::EndpointAddr::new(a.id());
        for addr in a.bound_sockets() {
            if addr.is_ipv4() {
                address = address.with_ip_addr(([127, 0, 0, 1], addr.port()).into());
            }
        }
        let (client, server) = tokio::try_join!(
            async {
                if both {
                    dial(&b, address).await
                } else {
                    b.connect(address, ALPN_V1).await.map_err(channel_error)
                }
            },
            async {
                a.accept()
                    .await
                    .ok_or_else(protocol)?
                    .await
                    .map_err(channel_error)
            }
        )?;
        assert_eq!(server.remote_id(), b.id());
        Ok((a, b, client, server))
    }

    #[tokio::test]
    async fn either_end_falls_back_to_the_earlier_protocol() -> Result<()> {
        let both: &[&[u8]] = &[ALPN, ALPN_V1];
        // What the controller accepts, what the service offers, the outcome.
        for (accepts, offers, now) in [
            (both, true, true),
            (both, false, false),
            (&[ALPN_V1][..], true, false),
        ] {
            let (_a, _b, client, server) = pair_as(accepts, offers).await?;
            assert_eq!(current(&client), now);
            assert_eq!(current(&server), now);
            // Whichever was chosen, a payload stream arrives whole.
            upload(&client, JOB, b"abc\x00\xff").await?;
            let seen = Payload::new(b"abc\x00\xff").receive(&server, JOB).await?;
            assert_eq!(seen, b"abc\x00\xff");
        }
        Ok(())
    }

    #[test]
    fn frames_without_the_additions_keep_their_earlier_encoding() -> Result<()> {
        let text = |frame: &Frame| serde_json::to_string(frame).map_err(|_| protocol());
        let run = |zstd| Frame::Start {
            id: "1".into(),
            request: Request::Run {
                argv: vec!["x".into()],
                pty: None,
                term: None,
                zstd,
            },
        };
        let earlier =
            r#"{"Start":{"id":"1","request":{"Run":{"argv":["x"],"pty":null,"term":null}}}}"#;
        assert_eq!(text(&run(false))?, earlier);
        assert!(text(&run(true))?.contains(r#""zstd":true"#));
        let hello = |boot| Frame::Hello {
            instance: "i".into(),
            nonce: "n".into(),
            boot,
        };
        assert_eq!(
            text(&hello(None))?,
            r#"{"Hello":{"instance":"i","nonce":"n"}}"#
        );
        assert!(text(&hello(Some("b".into())))?.contains(r#""boot":"b""#));
        // What an earlier peer sends still parses, and asks for no compression.
        let parsed: Frame = serde_json::from_str(earlier).map_err(|_| protocol())?;
        assert!(matches!(
            parsed,
            Frame::Start {
                request: Request::Run { zstd: false, .. },
                ..
            }
        ));
        Ok(())
    }

    #[tokio::test]
    async fn a_start_already_seen_is_refused_on_a_later_session() -> Result<()> {
        use crate::remote::{
            daemon,
            storage::MachineStore,
            trust::{self, Binding, State},
        };
        let (a, _b, client, server) = pair().await?;
        let tmp = tempfile::tempdir()?;
        let store = MachineStore {
            home: tmp.path(),
            state: tmp.path(),
        };
        let path = tmp.path().join("binding");
        let mut binding = Binding {
            provider: "test".into(),
            account: "test".into(),
            region: "test".into(),
            nonce: "1".repeat(64),
            instance: "i-12345678".into(),
            controller: a.id(),
            service: None,
            enrollment: Enrollment::Fingerprint,
            state: State::Paired,
            delivery_key: None,
        };
        let id = hex::encode(trust::random()?);
        let other = hex::encode(trust::random()?);
        // Each round is a new session of the same service run.
        for (id, runs) in [(&id, true), (&id, false), (&other, true)] {
            let service = async {
                let mut ch = Control::open(&client).await?;
                ch.send(&Frame::Paired).await?;
                let check = async || true;
                let ended = daemon::session(&client, &mut ch, &mut binding, &path, &store, check);
                Ok::<_, Error>(ended.await)
            };
            let controller = async {
                let mut ch = Control::accept(&server).await?;
                assert!(matches!(ch.receive().await?, Frame::Paired));
                ch.send(&Frame::Check).await?;
                ch.send(&Frame::Start {
                    id: id.clone(),
                    request: Request::Terminal(vec!["x".into()]),
                })
                .await?;
                assert!(matches!(ch.receive().await?, Frame::Ready(true)));
                let reply = ch.receive().await;
                if runs {
                    // No terminal is configured, so the request itself fails.
                    assert!(matches!(reply?, Frame::Invalid(_) | Frame::Failed(_)));
                    ch.send(&Frame::Close).await?;
                    assert!(matches!(ch.receive().await?, Frame::Closed));
                } else {
                    assert!(reply.is_err());
                }
                Ok::<_, Error>(())
            };
            let (ended, ()) = tokio::time::timeout(Duration::from_secs(15), async {
                tokio::try_join!(service, controller)
            })
            .await
            .map_err(channel_error)??;
            assert_eq!(ended.is_ok(), runs);
        }
        Ok(())
    }

    #[tokio::test]
    async fn local_iroh() -> Result<()> {
        let (_a, _b, client, server) = pair().await?;
        let data = b"abc\x00\xff";
        upload(&client, JOB, data).await?;
        assert_eq!(Payload::new(data).receive(&server, JOB).await?, data);
        upload(&client, JOB, b"alter").await?;
        assert!(Payload::new(data).receive(&server, JOB).await.is_err());
        upload(&client, JOB, data).await?;
        assert!(reader(&server, SCRIPT).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn pty_resizes_and_preserves_signal_status() -> Result<()> {
        use crate::remote::process;
        let (_a, _b, client, server) = pair().await?;
        let tmp = tempfile::tempdir()?;
        let settings = process::Settings {
            cwd: tmp.path().to_owned(),
            env: std::collections::BTreeMap::from([("PATH".into(), "/bin:/usr/bin".into())]),
        };
        let remote = async {
            let mut ch = Control::open(&client).await?;
            ch.send(&Frame::Ready(true)).await?;
            process::pty(
                &client,
                &mut ch,
                settings,
                vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    "stty size; read -r line; stty size; kill -TERM $$".into(),
                ],
                Size { rows: 25, cols: 80 },
            )
            .await
        };
        let local = async {
            let mut ch = Control::accept(&server).await?;
            assert!(matches!(ch.receive().await?, Frame::Ready(true)));
            let mut input = writer(&server, INPUT).await?;
            let mut out = reader(&server, OUTPUT).await?;
            let mut first = [0; 5];
            out.read_exact(&mut first).await.map_err(channel_error)?;
            assert_eq!(&first, b"25 80");
            ch.send(&Frame::Resize(Size {
                rows: 35,
                cols: 100,
            }))
            .await?;
            tokio::time::sleep(Duration::from_millis(100)).await;
            input.write_all(b"go\n").await.map_err(channel_error)?;
            let rest = out.read_to_end(128).await.map_err(channel_error)?;
            assert!(rest.windows(6).any(|w| w == b"35 100"));
            Ok(())
        };
        let (code, ()) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::try_join!(remote, local)
        })
        .await
        .map_err(channel_error)??;
        assert_eq!(code, 143);
        Ok(())
    }

    #[tokio::test]
    async fn pty_session_ends_with_its_foreground_program() -> Result<()> {
        use crate::remote::process;
        let (_a, _b, client, server) = pair().await?;
        let tmp = tempfile::tempdir()?;
        let settings = process::Settings {
            cwd: tmp.path().to_owned(),
            env: std::collections::BTreeMap::from([("PATH".into(), "/bin:/usr/bin".into())]),
        };
        let remote = async {
            let mut ch = Control::open(&client).await?;
            ch.send(&Frame::Ready(true)).await?;
            // The background job keeps the terminal open long after the exit.
            let argv = ["/bin/sh", "-c", "echo before; sleep 30 & exit 6"];
            process::pty(
                &client,
                &mut ch,
                settings,
                argv.map(String::from).to_vec(),
                Size { rows: 25, cols: 80 },
            )
            .await
        };
        let local = async {
            let mut ch = Control::accept(&server).await?;
            assert!(matches!(ch.receive().await?, Frame::Ready(true)));
            let _input = writer(&server, INPUT).await?;
            let mut out = reader(&server, OUTPUT).await?;
            let seen = out.read_to_end(128).await.map_err(channel_error)?;
            assert!(seen.windows(6).any(|w| w == b"before"));
            Ok(())
        };
        let (code, ()) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::try_join!(remote, local)
        })
        .await
        .map_err(channel_error)??;
        assert_eq!(code, 6);
        Ok(())
    }

    #[tokio::test]
    async fn manual_and_binary_pipes() -> Result<()> {
        binary_pipes(false).await
    }

    #[tokio::test]
    async fn compressed_binary_pipes() -> Result<()> {
        binary_pipes(true).await
    }

    async fn binary_pipes(zstd: bool) -> Result<()> {
        use crate::remote::{
            codec, pairing, process,
            trust::{Binding, State},
        };
        let (a, b, client, server) = pair().await?;
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("controller");
        let remote = tmp.path().join("service");
        let mut record = Binding {
            provider: "test".into(),
            account: "test".into(),
            region: "test".into(),
            nonce: "1".repeat(64),
            instance: "i-12345678".into(),
            controller: a.id(),
            service: None,
            enrollment: Enrollment::Fingerprint,
            state: State::Pending,
            delivery_key: None,
        };
        let mut copy = record.clone();
        let fp = digest(b.id().as_bytes());
        let mut admission = pairing::Admission {
            record: &mut record,
            path: &path,
            fingerprint: Some(&fp),
            provider: None,
        };
        let (mut ch, local) = tokio::try_join!(
            pairing::service(&client, b.id(), &mut copy, &remote, None),
            admission.accept(&server)
        )?;
        let _local = local.ok_or_else(protocol)?;
        assert_eq!(record.state, State::Paired);
        assert_eq!(copy.state, State::Paired);
        let settings = process::Settings {
            cwd: tmp.path().to_owned(),
            env: std::collections::BTreeMap::from([("PATH".into(), "/bin:/usr/bin".into())]),
        };
        let argv = vec![
            "/bin/sh".into(),
            "-c".into(),
            "cat; head -c 524288 /dev/zero >&2; printf end; exit 37".into(),
        ];
        let child = process::pipes(&client, &mut ch, &settings, &argv, true, zstd);
        let local = async {
            let mut input = codec::writer(writer(&server, INPUT).await?, zstd);
            input.write_all(b"hi\x00\xff").await?;
            input.shutdown().await?;
            let mut out = codec::reader(reader(&server, OUTPUT).await?, zstd);
            let mut err = codec::reader(reader(&server, STDERR).await?, zstd);
            let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
            tokio::try_join!(out.read_to_end(&mut stdout), err.read_to_end(&mut stderr))?;
            assert_eq!(stdout, b"hi\x00\xffend");
            assert_eq!(stderr, vec![0; 524_288]);
            Ok(())
        };
        let (status, ()) = tokio::time::timeout(Duration::from_secs(15), async {
            tokio::try_join!(child, local)
        })
        .await
        .map_err(channel_error)??;
        assert_eq!(status, 37);
        Ok(())
    }
}

#[cfg(test)]
mod enrollment_tests {
    use super::*;
    use crate::remote::{
        pairing,
        trust::{Binding, State},
    };
    use kleya_core::remote::{Delivery, EnrollmentProvider};
    use zeroize::Zeroizing;

    #[derive(Default)]
    struct FakeDelivery(std::sync::Mutex<Option<(String, Zeroizing<[u8; 32]>)>>);

    fn context(d: &Delivery<'_>) -> String {
        format!("{}/{}/{}/{}", d.instance, d.nonce, d.controller, d.service)
    }
    #[async_trait::async_trait]
    impl EnrollmentProvider for FakeDelivery {
        async fn seal(&self, d: &Delivery<'_>, secret: &[u8; 32]) -> Result<Vec<u8>> {
            *self.0.lock().map_err(channel_error)? = Some((context(d), Zeroizing::new(*secret)));
            Ok(vec![42])
        }
        async fn open(&self, d: &Delivery<'_>, envelope: &[u8]) -> Result<Zeroizing<[u8; 32]>> {
            let (expected, secret) = self
                .0
                .lock()
                .map_err(channel_error)?
                .take()
                .ok_or_else(protocol)?;
            if context(d) != expected || envelope != [42] {
                return Err(protocol());
            }
            Ok(secret)
        }
    }

    #[tokio::test]
    async fn opaque_resource_automatic_pairing_and_recommit_without_delivery() -> Result<()> {
        let (a, b, client, server) = super::tests::pair().await?;
        let dir = tempfile::tempdir()?;
        let local = dir.path().join("controller");
        let remote = dir.path().join("box");
        let mut record = Binding {
            provider: "fixture".into(),
            region: "lab".into(),
            account: "owner".into(),
            instance: "opaque-resource".into(),
            nonce: "3".repeat(64),
            controller: a.id(),
            service: None,
            enrollment: Enrollment::Secret,
            state: State::Pending,
            delivery_key: None,
        };
        let pending = record.clone();
        let mut peer = pending.clone();
        let fake = FakeDelivery::default();
        for attempt in 0..3 {
            if attempt == 1 {
                // Controller persisted commit, but service never received it.
                peer = pending.clone();
            }
            let provider = (attempt == 0).then_some(&fake as &dyn EnrollmentProvider);
            let mut admission = pairing::Admission {
                record: &mut record,
                path: &local,
                fingerprint: None,
                provider,
            };
            let (_box, controller) = tokio::try_join!(
                pairing::service(&client, b.id(), &mut peer, &remote, provider),
                admission.accept(&server)
            )?;
            assert!(controller.is_some());
            assert_eq!(record.service, Some(b.id()));
            assert_eq!(peer.state, State::Paired);
            record = Binding::load(&local)?.ok_or_else(protocol)?;
            peer = Binding::load(&remote)?.ok_or_else(protocol)?;
        }
        assert!(record.manual(&local).is_err());
        peer.revoke(&remote)?;
        assert!(pairing::service(&client, b.id(), &mut peer, &remote, None)
            .await
            .is_err());
        assert_eq!(
            Binding::load(&remote)?.ok_or_else(protocol)?.state,
            State::Revoked
        );
        Ok(())
    }
}
