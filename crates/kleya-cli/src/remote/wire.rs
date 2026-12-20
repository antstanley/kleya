//! Framed control messages and bounded, role-tagged QUIC payload streams.
use super::{digest, failure};
use iroh::{
    endpoint::{presets, Connection, QuicTransportConfig, RecvStream, SendStream, VarInt},
    Endpoint, EndpointAddr, SecretKey,
};
use kleya_core::{
    remote::{Enrollment, FILE_MAX, FRAME_MAX},
    Error, Result,
};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// The one protocol both ends speak. Nothing is negotiated: an end built
/// from a revision with another name fails the handshake, so a change that
/// an earlier end could misread takes a new name here.
///
/// A new name also cuts a box off from [`super::update`], the one exchange
/// that works across revisions and the way a box is moved to a new one.
/// Since both ends announce their revision and refuse a different one, a
/// change to the frames needs no new name. Take one only if the opening of
/// the control stream itself changes: the announcement or the update magic.
pub const ALPN: &[u8] = b"kleya/remote/2";

/// What a listening end accepts.
#[must_use]
pub fn accepted() -> Vec<Vec<u8>> {
    vec![ALPN.to_vec()]
}
pub const INPUT: u8 = 1;
pub const OUTPUT: u8 = 2;
pub const STDERR: u8 = 3;
pub const MACHINE: u8 = 4;
pub const JOB: u8 = 5;
pub const SCRIPT: u8 = 6;
/// File contents from the box to the controller.
pub const FETCH: u8 = 7;
/// File contents from the controller to the box.
pub const STORE: u8 = 8;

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
/// How long closing an endpoint may wait for its peers to hear of it.
const CLOSE: Duration = Duration::from_secs(3);

/// The transport's own limit on unread bytes is per stream, and a peer may
/// open 200 streams. The limit for a whole connection is a program's two
/// output streams, with room left for control frames and the heartbeat so
/// that two stalled readers cannot silence them.
fn transport(stream: u32) -> QuicTransportConfig {
    let connection = stream.saturating_mul(2).saturating_add(stream / 8);
    QuicTransportConfig::builder()
        .stream_receive_window(VarInt::from_u32(stream))
        .receive_window(VarInt::from_u32(connection))
        .send_window(SEND_WINDOW)
        .build()
}

pub async fn endpoint(key: SecretKey, listen: bool) -> Result<Endpoint> {
    // N0's publisher filters discovery records to relays only.
    let mut builder = Endpoint::builder(presets::N0).secret_key(key);
    builder = builder.transport_config(transport(STREAM_WINDOW));
    if listen {
        builder = builder.alpns(accepted());
    }
    builder.bind().await.map_err(channel_error)
}

pub async fn dial(endpoint: &Endpoint, peer: impl Into<EndpointAddr>) -> Result<Connection> {
    endpoint.connect(peer, ALPN).await.map_err(channel_error)
}

/// Close an endpoint without waiting on a slow path. The transport holds a
/// closed connection for three probe timeouts, which after a transfer over
/// a throttled relay is minutes, and a process that is exiting holds its
/// state lock for as long. The peers are told at once either way.
pub async fn close(endpoint: &Endpoint) {
    let _ = tokio::time::timeout(CLOSE, endpoint.close()).await;
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Payload {
    size: usize,
    blake3: String,
}
impl Payload {
    #[must_use]
    pub fn new(data: &[u8]) -> Self {
        Self {
            size: data.len(),
            blake3: digest(data),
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
        if data.len() != self.size || digest(&data) != self.blake3 {
            return Err(failure("invalid payload digest or length"));
        }
        Ok(data)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProofMode {
    Pending,
    Upgrade,
    Paired,
}

/// Length and BLAKE3 digest of a run of file bytes, counted from the first byte.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sum {
    pub size: u64,
    pub blake3: String,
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
        /// Each of the program's three streams is one zstd frame.
        zstd: bool,
    },
    Shell {
        size: Size,
        term: Option<String>,
    },
    Terminal(Vec<String>),
    Revoke,
    /// Send one regular file. `resume` describes bytes the controller holds.
    Fetch {
        path: String,
        resume: Option<Sum>,
        /// The file's stream is one zstd frame.
        zstd: bool,
    },
    /// Receive one regular file. `name` is used when `path` is a directory.
    Store {
        path: String,
        name: String,
        mode: u32,
        force: bool,
        /// The file's stream is one zstd frame.
        zstd: bool,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Frame {
    Hello {
        instance: String,
        nonce: String,
        /// Names this run of the service.
        boot: String,
    },
    Challenge {
        kem_pub: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        envelope: Option<String>,
        challenge: [u8; 32],
    },
    Proof {
        kem_ct: String,
        pqc_pub: String,
        pqc_sig: String,
        mode: ProofMode,
        tag: [u8; 32],
    },
    Commit {
        method: Enrollment,
        tag: [u8; 32],
    },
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
    /// A file transfer may begin. Its stream starts at `offset`.
    File {
        size: u64,
        mode: u32,
        offset: u64,
    },
    /// Every byte of a file transfer has been written to its stream.
    Sent(Sum),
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
    let first = reader.read_u8().await?;
    receive_after(first, reader).await
}

/// Read a frame whose first byte, the high byte of its length, was already
/// taken. No frame is long enough for that byte to be anything but zero,
/// which is how an end tells a frame from the start of an update, see
/// [`super::update::MAGIC`].
pub async fn receive_after(
    first: u8,
    reader: &mut (impl tokio::io::AsyncRead + Unpin),
) -> Result<Frame> {
    let mut rest = [0; 3];
    reader.read_exact(&mut rest).await?;
    let size = u32::from_be_bytes([first, rest[0], rest[1], rest[2]]) as usize;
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
        pair_with(None).await
    }

    /// With `window` both ends use the production transport settings scaled
    /// to that stream window.
    async fn pair_with(
        window: Option<u32>,
    ) -> Result<(Endpoint, Endpoint, Connection, Connection)> {
        let builder = || {
            let builder = Endpoint::builder(presets::Minimal);
            match window {
                Some(stream) => builder.transport_config(transport(stream)),
                None => builder,
            }
        };
        let a = builder()
            .alpns(accepted())
            .bind()
            .await
            .map_err(channel_error)?;
        let b = builder().bind().await.map_err(channel_error)?;
        let mut address = iroh::EndpointAddr::new(a.id());
        for addr in a.bound_sockets() {
            if addr.is_ipv4() {
                address = address.with_ip_addr(([127, 0, 0, 1], addr.port()).into());
            }
        }
        let (client, server) = tokio::try_join!(dial(&b, address), async {
            a.accept()
                .await
                .ok_or_else(protocol)?
                .await
                .map_err(channel_error)
        })?;
        assert_eq!(server.remote_id(), b.id());
        Ok((a, b, client, server))
    }

    /// A peer may open many streams. What it can leave unread at this end
    /// is bounded for the connection, with room left beyond two full streams.
    #[tokio::test]
    async fn unread_bytes_are_bounded_for_a_connection_and_not_only_a_stream() -> Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering};
        const STREAM: usize = 1024 * 1024;
        let window = u32::try_from(STREAM).map_err(channel_error)?;
        let (_a, _b, client, server) = pair_with(Some(window)).await?;
        let sent = AtomicUsize::new(0);
        // Each stream stays within its own window, and nothing reads them.
        let part = vec![7; STREAM * 3 / 4];
        let fill = async || {
            let mut stream = client.open_uni().await.map_err(channel_error)?;
            let mut left = &part[..];
            while !left.is_empty() {
                let n = stream.write(left).await.map_err(channel_error)?;
                sent.fetch_add(n, Ordering::Relaxed);
                left = &left[n..];
            }
            // Held open so that the bytes stay unread, not discarded.
            std::future::pending::<Result<()>>().await
        };
        let all = async { tokio::try_join!(fill(), fill(), fill(), fill()).map(|_| ()) };
        let settled = async {
            let mut last = usize::MAX;
            loop {
                tokio::time::sleep(Duration::from_millis(500)).await;
                let now = sent.load(Ordering::Relaxed);
                if now == last {
                    return Ok(now);
                }
                last = now;
            }
        };
        let total =
            tokio::select! { result = all => result.map(|()| 0), total = settled => total }?;
        assert!(total >= 2 * STREAM, "{total}");
        assert!(total <= 2 * STREAM + STREAM / 8, "{total}");
        assert!(server.close_reason().is_none());
        Ok(())
    }

    /// Nothing is negotiated. An end that speaks a protocol by another name
    /// is refused during the handshake, at once, and no stream is opened.
    #[tokio::test]
    async fn an_end_of_another_revision_is_refused_in_the_handshake() -> Result<()> {
        let (a, _b, _client, _server) = pair().await?;
        let other = Endpoint::builder(presets::Minimal)
            .bind()
            .await
            .map_err(channel_error)?;
        let mut address = iroh::EndpointAddr::new(a.id());
        for addr in a.bound_sockets() {
            if addr.is_ipv4() {
                address = address.with_ip_addr(([127, 0, 0, 1], addr.port()).into());
            }
        }
        let began = std::time::Instant::now();
        let dial = async { other.connect(address, b"kleya/remote/1").await.is_err() };
        // The handshake runs once the accepting end takes the dial.
        let accept = async {
            let incoming = a.accept().await.ok_or_else(protocol)?;
            Ok::<_, Error>(incoming.await.is_err())
        };
        let both = async { tokio::join!(dial, accept) };
        let (dialer, accepter) = tokio::time::timeout(Duration::from_secs(10), both)
            .await
            .map_err(channel_error)?;
        assert!(dialer && accepter?);
        assert!(began.elapsed() < Duration::from_secs(5));
        Ok(())
    }

    /// The fields are always present, so an end that leaves one out, as a
    /// revision without it would, is refused and not read as a default.
    #[test]
    fn a_frame_without_a_field_or_with_an_unknown_one_is_refused() {
        let hello = r#"{"Hello":{"instance":"i","nonce":"n","boot":"b"}}"#;
        let start = r#"{"Start":{"id":"1","request":{"Run":{"argv":["x"],"pty":null,"term":null,"zstd":true}}}}"#;
        for (whole, field) in [(hello, r#","boot":"b""#), (start, r#","zstd":true"#)] {
            assert!(serde_json::from_str::<Frame>(whole).is_ok());
            assert!(serde_json::from_str::<Frame>(&whole.replace(field, "")).is_err());
            let unknown = whole.replace(field, &format!(r#"{field},"later":1"#));
            assert!(serde_json::from_str::<Frame>(&unknown).is_err());
        }
    }

    /// A paired record of the service on the dialing end of [`pair`].
    fn bound(controller: iroh::EndpointId) -> crate::remote::trust::Binding {
        use crate::remote::trust::{Binding, State};
        Binding {
            provider: "test".into(),
            account: "test".into(),
            region: "test".into(),
            nonce: "1".repeat(64),
            instance: "i-12345678".into(),
            controller,
            service: None,
            service_pqc: None,
            pairing_key: None,
            enrollment: Enrollment::Fingerprint,
            state: State::Paired,
            delivery_key: None,
        }
    }

    #[tokio::test]
    async fn the_service_names_its_run_in_its_greeting() -> Result<()> {
        let (a, b, client, server) = pair().await?;
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("binding");
        let mut binding = bound(a.id());
        let greeting = async {
            let mut ch = Control::accept(&server).await?;
            // Its build comes first, in a form that is not a frame.
            let announced = crate::remote::revision::receive(&mut ch.rx).await?;
            assert_eq!(announced.as_deref(), Some(crate::remote::revision::LOCAL));
            ch.receive().await
        };
        let service = crate::remote::pairing::service(&client, b.id(), &mut binding, &path, None);
        let frame = tokio::select! {
            frame = greeting => frame?,
            _ = service => return Err(protocol()),
        };
        let Frame::Hello { boot, .. } = frame else {
            return Err(protocol());
        };
        assert_eq!(boot, crate::remote::daemon::boot()?);
        Ok(())
    }

    /// What this thread logs while it is the default subscriber.
    #[derive(Clone, Default)]
    struct Logged(std::sync::Arc<std::sync::Mutex<Vec<String>>>);
    impl Logged {
        /// The lines logged since the last call.
        fn taken(&self) -> Vec<String> {
            let mut lines = self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut *lines)
        }
    }
    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Logged {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _: tracing_subscriber::layer::Context<'_, S>,
        ) {
            struct Message(String);
            impl tracing::field::Visit for Message {
                fn record_debug(
                    &mut self,
                    field: &tracing::field::Field,
                    value: &dyn std::fmt::Debug,
                ) {
                    if field.name() == "message" {
                        self.0 = format!("{value:?}");
                    }
                }
            }
            let mut message = Message(String::new());
            event.record(&mut message);
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(message.0);
        }
    }

    /// A service cannot make a controller of another revision work, but it
    /// learns that revision from the controller's announcement or from the
    /// reason the controller closed with, and logs it once either way.
    #[tokio::test]
    async fn a_refused_service_learns_the_revision_of_its_controller() -> Result<()> {
        use crate::remote::{pairing, revision};
        use tracing_subscriber::layer::SubscriberExt;
        const OTHER: &str = "0123456789ab";
        let logged = Logged::default();
        let subscriber = tracing_subscriber::registry().with(logged.clone());
        let _guard = tracing::subscriber::set_default(subscriber);
        for announces in [true, false] {
            let (a, b, client, server) = pair().await?;
            let tmp = tempfile::tempdir()?;
            let path = tmp.path().join("binding");
            let mut binding = bound(a.id());
            let controller = async {
                let mut ch = Control::accept(&server).await?;
                let theirs = revision::receive(&mut ch.rx).await?;
                assert_eq!(theirs.as_deref(), Some(revision::LOCAL));
                if announces {
                    revision::send(&mut ch.tx, OTHER).await?;
                    // Long enough for the announcement to leave first.
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                server.close(revision::REFUSED.into(), OTHER.as_bytes());
                Ok::<_, Error>(())
            };
            let service = pairing::service(&client, b.id(), &mut binding, &path, None);
            let (ended, controller) = tokio::time::timeout(Duration::from_secs(10), async {
                tokio::join!(service, controller)
            })
            .await
            .map_err(channel_error)?;
            controller?;
            assert!(ended.is_err());
            assert_eq!(pairing::refused(&client).as_deref(), Some(OTHER));
            let lines = logged.taken();
            let told: Vec<_> = lines
                .iter()
                .filter(|line| line.contains("the controller is built from revision"))
                .collect();
            assert_eq!(told.len(), 1, "{lines:?}");
            assert!(told.iter().all(|line| line.contains(OTHER)), "{lines:?}");
            assert!(
                told.iter().all(|line| line.contains(revision::LOCAL)),
                "{lines:?}"
            );
        }
        // A connection closed for another reason names no revision.
        let (_a, _b, client, server) = pair().await?;
        server.close(0u32.into(), b"finished");
        client.closed().await;
        assert_eq!(pairing::refused(&client), None);
        Ok(())
    }

    /// A program's line reaches the other end while the program runs on,
    /// through the gathering buffer and through a compressor.
    #[tokio::test]
    async fn a_line_of_output_is_sent_before_the_program_writes_more() -> Result<()> {
        use crate::remote::{codec, process};
        let (_a, _b, client, server) = pair().await?;
        for zstd in [false, true] {
            let (mut program, stdout) = tokio::io::duplex(4096);
            let stream = writer(&client, OUTPUT).await?;
            let service = process::output(stdout, stream, zstd);
            let controller = async {
                let mut rx = codec::reader(reader(&server, OUTPUT).await?, zstd);
                program.write_all(b"first\n").await?;
                let mut line = [0; 6];
                rx.read_exact(&mut line).await?;
                assert_eq!(&line, b"first\n");
                // The program ends, and with it the stream, whole.
                program.write_all(b"last").await?;
                drop(program);
                let mut rest = Vec::new();
                rx.read_to_end(&mut rest).await?;
                assert_eq!(rest, b"last");
                Ok::<_, Error>(())
            };
            let both = async { tokio::try_join!(service, controller) };
            tokio::time::timeout(Duration::from_secs(10), both)
                .await
                .map_err(channel_error)??;
        }
        Ok(())
    }

    /// Local input is sent a line at a time and ends its stream whole, as
    /// the command feeds its standard input to a remote program.
    #[tokio::test]
    async fn a_line_of_input_is_sent_before_more_is_typed() -> Result<()> {
        use crate::remote::{codec, process};
        use std::io::Write as _;
        for zstd in [false, true] {
            let (stdin, mut typed) = std::io::pipe()?;
            let (near, far) = tokio::io::duplex(4096);
            let gathered = tokio::io::BufWriter::with_capacity(process::GATHER, near);
            let feed = process::source(stdin, codec::writer(gathered, zstd));
            let remote = async {
                let mut rx = codec::reader(far, zstd);
                typed.write_all(b"first\n")?;
                let mut line = [0; 6];
                rx.read_exact(&mut line).await?;
                assert_eq!(&line, b"first\n");
                typed.write_all(b"last")?;
                drop(typed);
                let mut rest = Vec::new();
                rx.read_to_end(&mut rest).await?;
                assert_eq!(rest, b"last");
                Ok::<_, Error>(())
            };
            let both = async { tokio::try_join!(feed, remote) };
            tokio::time::timeout(Duration::from_secs(10), both)
                .await
                .map_err(channel_error)??;
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_service_that_is_not_ready_ends_the_session_and_runs_nothing() -> Result<()> {
        use crate::remote::{daemon, storage::MachineStore, trust};
        let (a, _b, client, server) = pair().await?;
        let tmp = tempfile::tempdir()?;
        let store = MachineStore {
            home: tmp.path(),
            state: tmp.path(),
        };
        let path = tmp.path().join("binding");
        let mut binding = bound(a.id());
        let marker = tmp.path().join("ran");
        let service = async {
            let mut ch = Control::open(&client).await?;
            ch.send(&Frame::Paired).await?;
            let check = async || false;
            let ended = daemon::session(&client, &mut ch, &mut binding, &path, &store, check);
            Ok::<_, Error>(ended.await)
        };
        let controller = async {
            let mut ch = Control::accept(&server).await?;
            assert!(matches!(ch.receive().await?, Frame::Paired));
            // The start is already behind the check when the answer is no.
            ch.send(&Frame::Check).await?;
            let touch = marker.to_str().ok_or_else(protocol)?;
            ch.send(&Frame::Start {
                id: hex::encode(trust::random()?),
                request: Request::Run {
                    argv: vec!["/usr/bin/touch".into(), touch.into()],
                    pty: None,
                    term: None,
                    zstd: false,
                },
            })
            .await?;
            assert!(matches!(ch.receive().await?, Frame::Ready(false)));
            // No result follows. The session is over.
            assert!(ch.receive().await.is_err());
            Ok::<_, Error>(())
        };
        let (ended, ()) = tokio::time::timeout(Duration::from_secs(15), async {
            tokio::try_join!(service, controller)
        })
        .await
        .map_err(channel_error)??;
        assert!(ended.is_err());
        assert!(!marker.exists());
        Ok(())
    }

    /// A start whose controller gave the session up before sending a stream
    /// has begun nothing. It is accepted on a later connection, and once.
    #[tokio::test]
    async fn a_start_begins_only_when_its_controller_sends_a_stream() -> Result<()> {
        use crate::remote::{daemon, storage::MachineStore, trust};
        let tmp = tempfile::tempdir()?;
        let store = MachineStore {
            home: tmp.path(),
            state: tmp.path(),
        };
        let path = tmp.path().join("binding");
        let machine = br#"{"version":1}"#;
        let id = hex::encode(trust::random()?);
        // The controller reads the readiness reply and leaves, then offers
        // the same operation on a new connection and stays, then a third time.
        for (stays, accepted) in [(false, true), (true, true), (true, false)] {
            let (a, _b, client, server) = pair().await?;
            let mut binding = bound(a.id());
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
                    request: Request::Configure(Payload::new(machine)),
                })
                .await?;
                assert!(matches!(ch.receive().await?, Frame::Ready(true)));
                if !stays {
                    server.close(0u32.into(), b"gave up");
                    return Ok(());
                }
                upload(&server, MACHINE, machine).await?;
                let reply = ch.receive().await;
                if accepted {
                    assert!(matches!(reply?, Frame::Finished(0)));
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
            assert_eq!(ended.is_ok(), stays && accepted);
        }
        Ok(())
    }

    /// Neither a piped program nor a terminal's starts before the controller
    /// has sent the input stream, which it sends once it knows the service
    /// is ready.
    #[tokio::test]
    async fn a_program_starts_only_after_its_input_stream_arrives() -> Result<()> {
        use crate::remote::process;
        for pty in [false, true] {
            let (_a, _b, client, server) = pair().await?;
            let tmp = tempfile::tempdir()?;
            let marker = tmp.path().join("ran");
            let settings = process::Settings {
                cwd: tmp.path().to_owned(),
                env: std::collections::BTreeMap::from([("PATH".into(), "/bin:/usr/bin".into())]),
            };
            let called = std::cell::Cell::new(false);
            let begin = || {
                called.set(true);
                Ok(())
            };
            let argv: Vec<String> = vec!["/bin/sh".into(), "-c".into(), "touch ran".into()];
            let remote = async {
                let mut ch = Control::open(&client).await?;
                ch.send(&Frame::Ready(true)).await?;
                if pty {
                    let size = Size { rows: 25, cols: 80 };
                    process::pty(&client, &mut ch, settings, argv, size, begin).await
                } else {
                    process::pipes(&client, &mut ch, &settings, &argv, true, false, begin).await
                }
            };
            let local = async {
                let mut ch = Control::accept(&server).await?;
                assert!(matches!(ch.receive().await?, Frame::Ready(true)));
                let mut out = reader(&server, OUTPUT).await?;
                // The output stream is open, and nothing has been run.
                tokio::time::sleep(Duration::from_millis(500)).await;
                assert!(!called.get() && !marker.exists());
                let input = writer(&server, INPUT).await?;
                out.read_to_end(4096).await.map_err(channel_error)?;
                Ok::<_, Error>((ch, input))
            };
            let (code, _open) = tokio::time::timeout(Duration::from_secs(15), async {
                tokio::try_join!(remote, local)
            })
            .await
            .map_err(channel_error)??;
            assert_eq!(code, 0);
            assert!(called.get() && marker.exists());
        }
        Ok(())
    }

    /// A program that cannot be started is reported as that, also through
    /// compressed streams, which must end whole to be read without error.
    #[tokio::test]
    async fn a_program_that_cannot_start_ends_its_streams_whole() -> Result<()> {
        use crate::remote::{codec, process};
        for zstd in [false, true] {
            let (_a, _b, client, server) = pair().await?;
            let tmp = tempfile::tempdir()?;
            let settings = process::Settings {
                cwd: tmp.path().to_owned(),
                env: std::collections::BTreeMap::new(),
            };
            let argv = vec!["/nonexistent/program".to_owned()];
            let remote = async {
                let mut ch = Control::open(&client).await?;
                ch.send(&Frame::Ready(true)).await?;
                let run = process::pipes(&client, &mut ch, &settings, &argv, true, zstd, || Ok(()));
                Ok::<_, Error>(run.await)
            };
            let local = async {
                let mut ch = Control::accept(&server).await?;
                assert!(matches!(ch.receive().await?, Frame::Ready(true)));
                let mut out = codec::reader(reader(&server, OUTPUT).await?, zstd);
                let mut err = codec::reader(reader(&server, STDERR).await?, zstd);
                let input = writer(&server, INPUT).await?;
                let mut seen = Vec::new();
                out.read_to_end(&mut seen).await?;
                err.read_to_end(&mut seen).await?;
                assert_eq!(seen, b"");
                Ok::<_, Error>((ch, input))
            };
            let (run, _open) = tokio::time::timeout(Duration::from_secs(15), async {
                tokio::try_join!(remote, local)
            })
            .await
            .map_err(channel_error)??;
            assert!(matches!(run, Err(Error::Io(e)) if e.to_string().contains("not found")));
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_start_already_seen_is_refused_on_a_later_session() -> Result<()> {
        use crate::remote::{daemon, storage::MachineStore, trust};
        let (a, _b, client, server) = pair().await?;
        let tmp = tempfile::tempdir()?;
        let store = MachineStore {
            home: tmp.path(),
            state: tmp.path(),
        };
        let path = tmp.path().join("binding");
        let mut binding = bound(a.id());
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
                || Ok(()),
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
                || Ok(()),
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
            service_pqc: None,
            pairing_key: None,
            enrollment: Enrollment::Fingerprint,
            state: State::Pending,
            delivery_key: None,
        };
        let mut copy = record.clone();
        let pqc = crate::remote::trust::pqc_identity(tmp.path(), true)?;
        let fp = crate::remote::trust::service_fingerprint(
            b.id(),
            aws_lc_rs::signature::KeyPair::public_key(&pqc).as_ref(),
        );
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
        let child = process::pipes(&client, &mut ch, &settings, &argv, true, zstd, || Ok(()));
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
            service_pqc: None,
            pairing_key: None,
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
