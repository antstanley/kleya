//! What `kleya-spaced` tells `kleyad` about the inbound `kleya/space/1` sessions it accepts,
//! refuses and ends.

use super::*;
use space_core::Result;
use space_daemon::{
    bus::{close_sessions, report_authenticated, DialedSession},
    limits::{HANDSHAKE_TIMEOUT, INBOUND_SESSIONS_MAX},
    wire::{dialer_handshake, PeerAuth, SessionCrypto, ROLE_CONTROL},
};
use tokio::{io::AsyncReadExt, net::UnixStream};

/// Shorter than any deadline of the handshake, after which a session would end by itself.
const PROMPT: Duration = Duration::from_secs(5);
const DIALS_MAX: usize = 3;
const _: () = assert!(PROMPT.as_secs() < HANDSHAKE_TIMEOUT.as_secs());

/// A Space that one host serves, and a second host whose `kleyad` the test uses itself.
struct Pair {
    tmp: [TempDir; 2],
    serving: TestKleyad,
    dialing: TestKleyad,
    authority: SpaceAuthority,
    daemon: RunningDaemon,
    clock: Arc<FakeClock>,
}

impl Pair {
    async fn start() -> Self {
        let tmp = [short_tmp(), short_tmp()];
        let serving = TestKleyad::start(tmp[0].path().join("run")).await;
        let dialing = TestKleyad::start(tmp[1].path().join("run")).await;
        let authority = SpaceAuthority::new("alpha", 0x51);
        let clock = Arc::new(FakeClock::new(SystemClock.now_unix()));
        let daemon = spawn_daemon_with_clock(
            "alpha",
            &serving.run_dir,
            &tmp[0].path().join("state"),
            Arc::new(InMemoryObjectStore::new(
                Arc::clone(&clock) as Arc<dyn Clock>
            )),
            Arc::clone(&clock) as Arc<dyn Clock>,
        );
        attach_via_ipc(&daemon, &authority, None).await;
        let key = derive_route_key(&authority.config.space_id);
        let key = kleya_core::Blake3Digest::from_bytes(&key);
        let cap = CapabilityName::new("spaces").unwrap();
        wait_until(PROMPT, || {
            let registered = serving.router.find_capability(&cap, "alpha");
            let found = registered.and_then(|d| d.route_key) == Some(key.clone());
            async move { found }
        })
        .await;
        Self {
            tmp,
            serving,
            dialing,
            authority,
            daemon,
            clock,
        }
    }

    fn sockets(&self) -> KleyadSockets {
        KleyadSockets::in_run_dir(&self.dialing.run_dir)
    }

    /// Credentials of a member at the dialing host, whose grant lasts `seconds`.
    fn member(&self, seconds: u64) -> PeerAuth {
        let signer = HybridSigningKeyPair::generate().unwrap();
        let now = self.clock.now_unix();
        let grant = sign_space_grant(
            &self.authority.root,
            self.dialing.endpoint_id,
            signer.public_key().clone(),
            GrantRole::Reader,
            vec![],
            now - 10,
            now + seconds,
        )
        .unwrap();
        PeerAuth {
            space_id: self.authority.config.space_id,
            root_public_key: self.authority.root.public_key().clone(),
            grant,
            signer: Arc::new(signer),
            keys: Arc::new(self.authority.keys.clone()),
        }
    }

    /// Open a session with the Space and its control stream.
    async fn dial(&self) -> Result<(DialedSession, UnixStream)> {
        let key = derive_route_key(&self.authority.config.space_id);
        let peer = self.serving.endpoint_id;
        let addrs = self.serving.direct_addrs.clone();
        let mut session = DialedSession::dial(&self.sockets(), &peer, &key, None, addrs).await?;
        let stream = session.open_bi(ROLE_CONTROL).await?;
        Ok((session, stream))
    }

    async fn join(&self, member: &PeerAuth) -> Result<(DialedSession, UnixStream, SessionCrypto)> {
        let (session, mut stream) = self.dial().await?;
        let peer = self.serving.endpoint_id;
        let binding = session.channel_binding;
        let now = self.clock.now_unix();
        let crypto = dialer_handshake(&mut stream, member, &peer, &binding, now).await?;
        Ok((session, stream, crypto))
    }

    /// Join as [`Self::join`] does, and dial again if the serving host does not answer at all.
    ///
    /// The QUIC library picks the connection ID of a Retry packet from 2^24 without checking
    /// that it is free. If it belongs to an open connection, the dial is never answered. With
    /// hundreds of open connections this happens now and then. An answer is final.
    async fn join_answered(
        &self,
        member: &PeerAuth,
    ) -> Result<(DialedSession, UnixStream, SessionCrypto)> {
        for _ in 1..DIALS_MAX {
            if let Ok(answer) = tokio::time::timeout(PROMPT, self.join(member)).await {
                return answer;
            }
        }
        let last = tokio::time::timeout(PROMPT, self.join(member)).await;
        last.expect("the serving host answers one of the dials")
    }

    /// Wait until the serving `kleyad` has `count` sessions of the Space open.
    async fn sessions(&self, count: usize) {
        let router = &self.serving.router;
        wait_until(
            PROMPT,
            || async move { router.active_session_count() == count },
        )
        .await;
    }

    async fn authenticated(&self, count: usize) {
        let mesh = self.daemon.daemon().mesh();
        wait_until(PROMPT, || async move {
            mesh.authenticated_inbound_count() == count
        })
        .await;
    }

    async fn stop(self) {
        self.daemon.shutdown().await.unwrap();
        self.serving.stop().await;
        self.dialing.stop().await;
        drop(self.tmp);
    }
}

async fn ends(stream: &mut UnixStream) -> bool {
    let mut rest = Vec::new();
    let read = tokio::time::timeout(PROMPT, stream.read_to_end(&mut rest)).await;
    read.is_ok()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_handshake_closes_the_connection_on_kleyad() {
    let pair = Pair::start().await;
    let (_session, mut stream) = pair.dial().await.unwrap();
    pair.sessions(1).await;
    stream.write_all(&5u32.to_be_bytes()).await.unwrap();
    stream.write_all(b"hello").await.unwrap();
    assert!(ends(&mut stream).await);
    pair.sessions(0).await;

    // A member of another Space that knows the route key is refused as well.
    let mut stranger = pair.member(600);
    stranger.keys = Arc::new(SpaceDomainKeys::derive_from_master(&[9; 32]));
    let refused = tokio::time::timeout(PROMPT, pair.join(&stranger)).await;
    assert!(refused.unwrap().is_err());
    pair.sessions(0).await;
    pair.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_beyond_a_full_table_is_closed_on_kleyad() {
    let pair = Pair::start().await;
    let member = pair.member(600);
    let mut open = Vec::new();
    for _ in 0..INBOUND_SESSIONS_MAX {
        open.push(pair.join_answered(&member).await.unwrap());
    }
    pair.authenticated(INBOUND_SESSIONS_MAX).await;
    pair.sessions(INBOUND_SESSIONS_MAX).await;

    assert!(pair.join_answered(&member).await.is_err());
    pair.sessions(INBOUND_SESSIONS_MAX).await;

    // The place of a session that ends is free again.
    let (mut session, _stream, _crypto) = open.pop().unwrap();
    session.close().await;
    pair.authenticated(INBOUND_SESSIONS_MAX - 1).await;
    assert!(pair.join_answered(&member).await.is_ok());
    pair.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn expired_and_unmounted_sessions_are_closed_on_kleyad() {
    let pair = Pair::start().await;
    let (_session, mut expiring, _crypto) = pair.join(&pair.member(60)).await.unwrap();
    pair.authenticated(1).await;
    pair.clock.set(pair.clock.now_unix() + 61);
    pair.authenticated(0).await;
    let (_next, mut staying, _crypto) = pair.join(&pair.member(600)).await.unwrap();
    assert!(ends(&mut expiring).await);
    pair.sessions(1).await;
    pair.authenticated(1).await;

    pair.daemon.daemon().mesh().disconnect_all().await;
    pair.sessions(0).await;
    assert!(ends(&mut staying).await);
    pair.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reports_about_unknown_sessions_fail_and_closing_them_does_not() {
    let pair = Pair::start().await;
    let unknown = "sess-0-none";
    assert!(report_authenticated(&pair.sockets(), unknown)
        .await
        .is_err());
    let closed = close_sessions(&pair.sockets(), vec![unknown.into()]).await;
    assert!(closed.is_ok());
    pair.stop().await;
}

/// `kleyad` revokes the token of a session that it ends first. The entry must not keep a place
/// in the table of the Space until the deadline of the handshake.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_whose_control_stream_cannot_be_claimed_is_dropped_at_once() {
    let pair = Pair::start().await;
    let streams = KleyadSockets::in_run_dir(&pair.serving.run_dir).streams;
    let aside = streams.with_extension("aside");
    std::fs::rename(&streams, &aside).unwrap();
    let (_session, mut stream) = pair.dial().await.unwrap();
    assert!(ends(&mut stream).await);
    pair.sessions(0).await;

    std::fs::rename(&aside, &streams).unwrap();
    let member = pair.member(600);
    let _joined = pair.join(&member).await.unwrap();
    pair.authenticated(1).await;
    pair.stop().await;
}
