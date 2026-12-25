//! `kleyad.sock` capability-bus helpers: host identity lookup, capability descriptor,
//! outbound `DialPeer` sessions, and stream claiming on `kleyad-streams.sock`.
//!
//! Design note: the registration connection only ever carries notifications after its
//! `RegisterCapability` reply (inbound `SessionOpened` / `StreamReady`), and each outbound
//! dial uses its own bus connection on which the remote listener never opens streams back.
//! This keeps request replies and asynchronous notifications unambiguous on every socket.

use crate::limits::{
    DAEMON_REVISION, KLEYAD_FAREWELL_TIMEOUT, STREAM_OPEN_TIMEOUT, UNSOLICITED_BUS_FRAMES_MAX,
};
use kleya_core::{AlpnName, CapabilityName, IpcVersion};
use kleya_ipc::{
    claim_stream, BusClient, BusClientKind, BusHello, BusRequest, BusResponse,
    CapabilityAuthPolicy, CapabilityDescriptor, StreamDirection, KLEYAD_SOCKET_NAME,
    KLEYAD_STREAMS_SOCKET_NAME,
};
use space_core::{
    model::{Blake3Digest, IrohEndpointId, SpaceName},
    Result, SpaceError,
};
use std::{
    future::Future,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::{
    net::UnixStream,
    sync::{watch, Mutex},
};

/// Paths to the local `kleyad` control and stream-bridge sockets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KleyadSockets {
    /// `kleyad.sock` (`0600`).
    pub control: PathBuf,
    /// `kleyad-streams.sock` (`0600`).
    pub streams: PathBuf,
}

impl KleyadSockets {
    /// Default socket paths inside a `kleyad` runtime directory.
    #[must_use]
    pub fn in_run_dir(run_dir: &Path) -> Self {
        Self {
            control: run_dir.join(KLEYAD_SOCKET_NAME),
            streams: run_dir.join(KLEYAD_STREAMS_SOCKET_NAME),
        }
    }
}

/// Map a `kleya-core` error from the bus client into a [`SpaceError`].
#[must_use]
pub fn bus_err(err: &kleya_core::Error) -> SpaceError {
    SpaceError::Io(std::io::Error::other(format!("kleyad bus: {err}")))
}

fn unexpected(resp: &BusResponse) -> SpaceError {
    match resp {
        BusResponse::Error { code, reason } => SpaceError::Io(std::io::Error::other(format!(
            "kleyad bus error {code:?}: {reason}"
        ))),
        other => SpaceError::Io(std::io::Error::other(format!(
            "unexpected kleyad bus response: {other:?}"
        ))),
    }
}

/// `BusHello` sent by `kleya-spaced` on every `kleyad.sock` connection.
#[must_use]
pub fn capability_hello() -> BusHello {
    BusHello {
        ipc_version: IpcVersion::V1,
        client_kind: BusClientKind::Capability,
        revision: DAEMON_REVISION.to_owned(),
    }
}

/// Convert a `space-core` endpoint identifier into its `kleya-core` bus form.
#[must_use]
pub fn to_bus_endpoint(id: &IrohEndpointId) -> kleya_core::IrohEndpointId {
    kleya_core::IrohEndpointId::from_bytes(id.as_bytes())
}

/// Convert a `kleya-core` bus endpoint identifier into its `space-core` form.
pub fn from_bus_endpoint(id: &kleya_core::IrohEndpointId) -> Result<IrohEndpointId> {
    let raw = id.to_bytes().map_err(|e| bus_err(&e))?;
    Ok(IrohEndpointId::from_bytes(raw))
}

/// Convert a `kleya-core` bus digest into raw bytes.
pub fn from_bus_digest(d: &kleya_core::Blake3Digest) -> Result<[u8; 32]> {
    d.to_bytes().map_err(|e| bus_err(&e))
}

/// Build the `spaces` capability descriptor registered with `kleyad`.
pub fn space_descriptor(
    space: &SpaceName,
    route_key: &[u8; 32],
    control_socket: &Path,
) -> Result<CapabilityDescriptor> {
    let capability = CapabilityName::new("spaces").map_err(|e| bus_err(&e))?;
    let descriptor = CapabilityDescriptor {
        capability,
        instance: space.as_str().to_owned(),
        alpn: AlpnName::space_v1(),
        route_key: Some(kleya_core::Blake3Digest::from_bytes(route_key)),
        auth_policy: CapabilityAuthPolicy::CapabilityE2e,
        control_socket: control_socket.display().to_string(),
        revision: DAEMON_REVISION.to_owned(),
        ipc_version: IpcVersion::V1,
    };
    descriptor.validate().map_err(|e| bus_err(&e))?;
    Ok(descriptor)
}

/// Query local `kleyad` for this host's `iroh` endpoint identifier (`BusRequest::HostInfo`).
pub async fn query_host_endpoint(sockets: &KleyadSockets) -> Result<IrohEndpointId> {
    query_host(sockets).await.map(|host| host.endpoint_id)
}

/// What the local `kleyad` says about this host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostAddress {
    /// Its transport endpoint.
    pub endpoint_id: IrohEndpointId,
    /// Relay that it can be reached through now.
    pub relay_url: Option<String>,
    /// Socket addresses that it may be reached at.
    pub direct_addrs: Vec<String>,
}

/// Ask `kleyad` for this host's endpoint and its current addresses.
pub async fn query_host(sockets: &KleyadSockets) -> Result<HostAddress> {
    let mut client = BusClient::connect(&sockets.control, &capability_hello())
        .await
        .map_err(|e| bus_err(&e))?;
    match client
        .request(&BusRequest::HostInfo)
        .await
        .map_err(|e| bus_err(&e))?
    {
        BusResponse::HostInfo {
            endpoint_id,
            relay_url,
            direct_addrs,
            ..
        } => Ok(HostAddress {
            endpoint_id: from_bus_endpoint(&endpoint_id)?,
            relay_url,
            direct_addrs,
        }),
        other => Err(unexpected(&other)),
    }
}

/// Connect and register the `spaces` capability, returning the live registration client.
pub async fn register(
    sockets: &KleyadSockets,
    descriptor: CapabilityDescriptor,
) -> Result<BusClient> {
    let mut client = BusClient::connect(&sockets.control, &capability_hello())
        .await
        .map_err(|e| bus_err(&e))?;
    match client
        .request(&BusRequest::RegisterCapability { descriptor })
        .await
        .map_err(|e| bus_err(&e))?
    {
        BusResponse::Ok => Ok(client),
        other => Err(unexpected(&other)),
    }
}

/// Explicitly unregister the `spaces` capability instance on `kleyad.sock` (best effort).
pub async fn unregister(sockets: &KleyadSockets, space: &SpaceName) -> Result<()> {
    let capability = CapabilityName::new("spaces").map_err(|e| bus_err(&e))?;
    let mut client = BusClient::connect(&sockets.control, &capability_hello())
        .await
        .map_err(|e| bus_err(&e))?;
    match client
        .request(&BusRequest::UnregisterCapability {
            capability,
            instance: space.as_str().to_owned(),
        })
        .await
        .map_err(|e| bus_err(&e))?
    {
        BusResponse::Ok | BusResponse::Error { .. } => Ok(()),
        other => Err(unexpected(&other)),
    }
}

/// Tell `kleyad` that the peer of an inbound session is authenticated, so that it raises the
/// receive limits of the connection. Fails if `kleyad` has closed the session meanwhile.
pub async fn report_authenticated(sockets: &KleyadSockets, session_id: &str) -> Result<()> {
    let mut client = BusClient::connect(&sockets.control, &capability_hello())
        .await
        .map_err(|e| bus_err(&e))?;
    let request = BusRequest::SessionAuthenticated {
        session_id: session_id.to_owned(),
    };
    match client.request(&request).await.map_err(|e| bus_err(&e))? {
        BusResponse::Ok => Ok(()),
        other => Err(unexpected(&other)),
    }
}

/// Close sessions on `kleyad`. Those that it has closed already are skipped.
pub async fn close_sessions(sockets: &KleyadSockets, session_ids: Vec<String>) -> Result<()> {
    if session_ids.is_empty() {
        return Ok(());
    }
    let mut client = BusClient::connect(&sockets.control, &capability_hello())
        .await
        .map_err(|e| bus_err(&e))?;
    for session_id in session_ids {
        let request = BusRequest::CloseSession { session_id };
        client.request(&request).await.map_err(|e| bus_err(&e))?;
    }
    Ok(())
}

/// Outbound `kleya/space/1` QUIC session owned by a dedicated bus connection.
pub struct DialedSession {
    client: BusClient,
    sockets: KleyadSockets,
    /// Whether an answer to an earlier request may still arrive on `client`, where the next
    /// request would take it for its own. Such a session opens no more streams.
    out_of_step: bool,
    /// `kleyad` session handle.
    pub session_id: String,
    /// Authenticated remote transport endpoint (untrusted until the inner handshake).
    pub peer: IrohEndpointId,
    /// 32-byte TLS 1.3 exporter value (`EXPORTER-kleya-cap-v1`).
    pub channel_binding: [u8; 32],
}

impl DialedSession {
    /// Dial `peer` on `kleya/space/1` with the Space's opaque `route_key`.
    pub async fn dial(
        sockets: &KleyadSockets,
        peer: &IrohEndpointId,
        route_key: &[u8; 32],
        relay_url: Option<String>,
        direct_addrs: Vec<String>,
    ) -> Result<Self> {
        let mut client = BusClient::connect(&sockets.control, &capability_hello())
            .await
            .map_err(|e| bus_err(&e))?;
        let resp = client
            .request(&BusRequest::DialPeer {
                peer: to_bus_endpoint(peer),
                alpn: AlpnName::space_v1(),
                route_key: Some(kleya_core::Blake3Digest::from_bytes(route_key)),
                relay_url,
                direct_addrs,
            })
            .await
            .map_err(|e| bus_err(&e))?;
        let BusResponse::SessionOpened {
            session_id,
            peer: opened_peer,
            channel_binding,
            ..
        } = resp
        else {
            return Err(unexpected(&resp));
        };
        let opened = from_bus_endpoint(&opened_peer)?;
        if opened != *peer {
            return Err(SpaceError::Unauthorized {
                reason: "kleyad opened a session to an unexpected endpoint".into(),
            });
        }
        Ok(Self {
            client,
            sockets: sockets.clone(),
            out_of_step: false,
            session_id,
            peer: opened,
            channel_binding: from_bus_digest(&channel_binding)?,
        })
    }

    /// Open a new role-tagged bidirectional stream and claim it on `kleyad-streams.sock`,
    /// ignoring any unsolicited inbound stream notifications sent by a misbehaving peer.
    ///
    /// A peer that lets this host open no more streams holds up the answer of `kleyad`. After
    /// `STREAM_OPEN_TIMEOUT` the session is closed, because the answer could still come.
    pub async fn open_bi(&mut self, role: u8) -> Result<UnixStream> {
        if self.out_of_step {
            return Err(SpaceError::Io(std::io::Error::other(
                "the peer session was given up, because a stream did not open",
            )));
        }
        let opening = tokio::time::timeout(STREAM_OPEN_TIMEOUT, self.exchange_and_claim(role));
        let opened = opening.await.unwrap_or_else(|_| {
            let late = "a stream to the peer did not open in time";
            let late = std::io::Error::new(std::io::ErrorKind::TimedOut, late);
            Err(SpaceError::Io(late))
        });
        if self.out_of_step {
            self.close().await;
        }
        opened
    }

    /// Ask for a stream and claim it. Dropped or failed before the answer, this leaves the
    /// session out of step.
    async fn exchange_and_claim(&mut self, role: u8) -> Result<UnixStream> {
        assert!(!self.out_of_step);
        self.out_of_step = true;
        let request = BusRequest::OpenStream {
            session_id: self.session_id.clone(),
            direction: StreamDirection::Bi,
            role: Some(role),
        };
        self.client.send(&request).await.map_err(|e| bus_err(&e))?;
        for _ in 0..UNSOLICITED_BUS_FRAMES_MAX {
            let resp = self.client.recv().await.map_err(|e| bus_err(&e))?;
            match resp {
                BusResponse::StreamReady {
                    session_id,
                    direction: StreamDirection::Bi,
                    role: Some(got_role),
                    claim_token,
                    ..
                } if session_id == self.session_id && got_role == role => {
                    self.out_of_step = false;
                    return claim_stream(&self.sockets.streams, &claim_token)
                        .await
                        .map_err(|e| bus_err(&e));
                }
                BusResponse::StreamReady { role: None, .. } => {
                    // Discard unsolicited inbound stream notification on an outbound dial socket.
                }
                other => {
                    self.out_of_step = !matches!(other, BusResponse::Error { .. });
                    return Err(unexpected(&other));
                }
            }
        }
        Err(SpaceError::Io(std::io::Error::other(
            "exceeded unsolicited bus notification bound during OpenStream",
        )))
    }

    /// Close the QUIC session on `kleyad` (best effort).
    ///
    /// That takes a connection of its own: `kleyad` reads no further request on the one of the
    /// session while a stream does not open, which this ends.
    pub async fn close(&self) {
        let closing = close_sessions(&self.sockets, vec![self.session_id.clone()]);
        let _ = tokio::time::timeout(KLEYAD_FAREWELL_TIMEOUT, closing).await;
    }
}

/// A [`DialedSession`] on which several tasks open streams, one after another.
///
/// All of them use its one connection to `kleyad`. Each exchange runs to its end or its time
/// limit even if the task that wants the stream is dropped, or the next one would read the rest
/// of its answer.
pub struct SharedSession {
    session: Arc<Mutex<DialedSession>>,
    session_id: String,
    given_up: Arc<watch::Sender<bool>>,
}

impl SharedSession {
    /// Share `session`.
    #[must_use]
    pub fn new(session: DialedSession) -> Self {
        Self {
            session_id: session.session_id.clone(),
            session: Arc::new(Mutex::new(session)),
            given_up: Arc::default(),
        }
    }

    /// Whether the session was ended because a stream did not open.
    #[must_use]
    pub fn is_given_up(&self) -> bool {
        *self.given_up.borrow()
    }

    /// Wait until it is.
    pub fn given_up(&self) -> impl Future<Output = ()> + Send + 'static {
        let mut given_up = self.given_up.subscribe();
        async move {
            if given_up.wait_for(|given_up| *given_up).await.is_err() {
                // It was dropped before, and never will be.
                std::future::pending::<()>().await;
            }
        }
    }

    /// `kleyad` session handle, with which [`close_sessions`] ends the session at any time, also
    /// while a stream does not open.
    #[must_use]
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// [`DialedSession::open_bi`], as soon as the streams asked for earlier are open.
    pub async fn open_bi(&self, role: u8) -> Result<UnixStream> {
        let mut session = Arc::clone(&self.session).lock_owned().await;
        let given_up = Arc::clone(&self.given_up);
        let opening = tokio::spawn(async move {
            let opened = session.open_bi(role).await;
            if session.out_of_step {
                given_up.send_replace(true);
            }
            opened
        });
        opening
            .await
            .map_err(|e| SpaceError::Io(std::io::Error::other(e)))?
    }
}

/// Raw `BLAKE3` route key bytes for a bus-encoded descriptor field.
pub fn descriptor_route_key(desc: &CapabilityDescriptor) -> Result<Option<Blake3Digest>> {
    desc.route_key
        .as_ref()
        .map(|rk| from_bus_digest(rk).map(Blake3Digest::from_bytes))
        .transpose()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use kleya_ipc::{read_frame, write_frame, PrivateUnixListener, StreamClaimToken};
    use std::time::Duration;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    /// Read a request for a stream, and encode the answer that names the token `number`.
    async fn answer_to_next(kleyad: &mut UnixStream, number: u8) -> Vec<u8> {
        let asked: BusRequest = read_frame(kleyad).await.unwrap();
        assert!(matches!(asked, BusRequest::OpenStream { .. }), "{asked:?}");
        let ready = BusResponse::StreamReady {
            session_id: "session".into(),
            stream_id: u64::from(number),
            direction: StreamDirection::Bi,
            role: Some(1),
            claim_token: StreamClaimToken::from_bytes(&[number; 32]),
        };
        let mut answer = Vec::new();
        write_frame(&mut answer, &ready).await.unwrap();
        answer
    }

    /// `kleyad` with one session, whose own connection the test answers itself.
    pub(crate) struct Kleyad {
        _dir: tempfile::TempDir,
        pub(crate) sockets: KleyadSockets,
        pub(crate) session: DialedSession,
        connection: UnixStream,
    }

    impl Kleyad {
        pub(crate) fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let run_dir = dir.path().join("run");
            kleya_ipc::ensure_private_dir(&run_dir).unwrap();
            let sockets = KleyadSockets::in_run_dir(&run_dir);
            let (near, connection) = UnixStream::pair().unwrap();
            let session = DialedSession {
                client: BusClient::from_stream(near),
                sockets: sockets.clone(),
                out_of_step: false,
                session_id: "session".into(),
                peer: IrohEndpointId::from_bytes([1; 32]),
                channel_binding: [2; 32],
            };
            Self {
                _dir: dir,
                sockets,
                session,
                connection,
            }
        }
    }

    /// Accept a connection that asks to close the session, and confirm that.
    async fn close_request(control: &PrivateUnixListener) {
        let mut stream = control.accept().await;
        let _: BusHello = read_frame(&mut stream).await.unwrap();
        let asked: BusRequest = read_frame(&mut stream).await.unwrap();
        let session_id = "session".to_owned();
        assert_eq!(asked, BusRequest::CloseSession { session_id });
        write_frame(&mut stream, &BusResponse::Ok).await.unwrap();
    }

    #[tokio::test]
    async fn a_dropped_request_for_a_stream_does_not_spoil_the_next_one() {
        let mut kleyad = Kleyad::new();
        let listener = PrivateUnixListener::bind(kleyad.sockets.streams.clone()).unwrap();
        // Each stream begins with the number of the token that claimed it.
        let bridge = tokio::spawn(async move {
            loop {
                let mut stream = listener.accept().await;
                let mut token = [0; 32];
                stream.read_exact(&mut token).await.unwrap();
                // Nobody may be left to read it.
                let _ = stream.write_all(&[0, token[0]]).await;
            }
        });
        let session = SharedSession::new(kleyad.session);
        let kleyad = &mut kleyad.connection;

        for cut in [0, 2, 4, 9] {
            let answer = tokio::select! {
                _ = session.open_bi(1) => panic!("there was no whole answer"),
                answer = async {
                    let answer = answer_to_next(kleyad, 1).await;
                    kleyad.write_all(&answer[..cut]).await.unwrap();
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    answer
                } => answer,
            };
            kleyad.write_all(&answer[cut..]).await.unwrap();
            let second = async {
                let answer = answer_to_next(kleyad, 2).await;
                kleyad.write_all(&answer).await.unwrap();
            };
            let both = async { tokio::join!(session.open_bi(1), second).0 };
            let opened = tokio::time::timeout(Duration::from_secs(10), both).await;
            let mut stream = opened.unwrap().unwrap();
            assert_eq!(stream.read_u8().await.unwrap(), 2, "{cut}");
        }
        bridge.abort();
    }

    /// The peer lets this host open no more streams, so `kleyad` does not answer.
    #[tokio::test(start_paused = true)]
    async fn a_stream_that_never_opens_ends_the_session_and_holds_nobody_up() {
        let mut kleyad = Kleyad::new();
        let control = PrivateUnixListener::bind(kleyad.sockets.control.clone()).unwrap();
        let session = SharedSession::new(kleyad.session);
        assert!(!session.is_given_up());
        let started = tokio::time::Instant::now();
        // The first is dropped at once, and its exchange goes on. Two more wait for that.
        let dropped = tokio::time::timeout(Duration::from_secs(1), session.open_bi(1)).await;
        assert!(dropped.is_err());
        let closed = close_request(&control);
        let (first, second, ()) = tokio::join!(session.open_bi(1), session.open_bi(1), closed);
        assert!(first.is_err() && second.is_err());
        assert!(session.is_given_up());
        let waited = started.elapsed();
        assert!(waited >= STREAM_OPEN_TIMEOUT, "{waited:?}");
        assert!(waited < STREAM_OPEN_TIMEOUT + KLEYAD_FAREWELL_TIMEOUT);

        // The answer that comes after all is not taken for the one to a later request.
        let answer = answer_to_next(&mut kleyad.connection, 1).await;
        kleyad.connection.write_all(&answer).await.unwrap();
        let refused = session.open_bi(1).await.unwrap_err();
        assert!(refused.to_string().contains("given up"), "{refused}");
    }

    #[tokio::test]
    async fn a_refused_stream_does_not_end_the_session_but_a_wrong_answer_does() {
        let refused = BusResponse::Error {
            code: kleya_ipc::BusErrorCode::Io,
            reason: "refused".into(),
        };
        for (answer, ends) in [(refused, false), (BusResponse::Ok, true)] {
            let Kleyad {
                _dir,
                sockets,
                mut session,
                mut connection,
            } = Kleyad::new();
            let control = PrivateUnixListener::bind(sockets.control).unwrap();
            write_frame(&mut connection, &answer).await.unwrap();
            if ends {
                let (opened, ()) = tokio::join!(session.open_bi(1), close_request(&control));
                opened.unwrap_err();
            } else {
                session.open_bi(1).await.unwrap_err();
            }
            assert_eq!(session.out_of_step, ends);
        }
    }
}
