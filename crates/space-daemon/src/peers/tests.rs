//! Which presence records are read, and which peers are dialed.

use super::*;
use crate::{
    access::CurrentAccess, bus::KleyadSockets, content::ContentStore, records::put_sealed,
    wire::PeerAuth,
};
use async_trait::async_trait;
use kleya_ipc::{read_frame, write_frame, BusHello, BusRequest, BusResponse, PrivateUnixListener};
use space_core::{
    authority::PEER_PRESENCE_AAD,
    crypto::{sign_peer_presence, sign_space_grant, HybridSigningKeyPair, MlKem768KeyPair},
    fakes::{first_access, FakeClock, InMemoryObjectStore},
    model::{Blake3Digest, GrantRole, KeyId, SpaceGrant},
    ports::{Conditional, ObjectData, PutCondition, StoredRecord},
};
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::net::UnixStream;

const NOW: u64 = 1_000_000;
const EXPIRES: u64 = NOW + 1_000;
const PATIENCE: Duration = Duration::from_secs(20);

/// Store that counts listings and the records that are read, and can refuse one of them.
struct Counting {
    inner: InMemoryObjectStore,
    listings: AtomicUsize,
    read: Mutex<Vec<String>>,
    refused: Mutex<Option<String>>,
    /// Key of an object that is no record.
    no_record: Mutex<Option<String>>,
}

#[async_trait]
impl ObjectStore for Counting {
    async fn get(&self, key: &str) -> Result<Option<ObjectData>> {
        self.inner.get(key).await
    }

    async fn get_record(&self, key: &str) -> Result<Option<StoredRecord>> {
        lock(&self.read).push(key.to_owned());
        if lock(&self.refused).as_deref() == Some(key) {
            return Err(SpaceError::Io(io::Error::other("scripted failure")));
        }
        if lock(&self.no_record).as_deref() == Some(key) {
            let reason = "record is empty".into();
            return Err(SpaceError::Serialization { reason });
        }
        self.inner.get_record(key).await
    }

    async fn get_if_changed(&self, key: &str, etag: Option<&str>) -> Result<Conditional> {
        self.inner.get_if_changed(key, etag).await
    }

    async fn get_range(&self, key: &str, start: u64, end: u64) -> Result<Option<Vec<u8>>> {
        self.inner.get_range(key, start, end).await
    }

    async fn put(&self, key: &str, body: Vec<u8>, condition: PutCondition) -> Result<String> {
        self.inner.put(key, body, condition).await
    }

    async fn delete(&self, key: &str) -> Result<()> {
        self.inner.delete(key).await
    }

    async fn list(&self, prefix: &str) -> Result<Vec<ObjectMeta>> {
        self.listings.fetch_add(1, Ordering::SeqCst);
        self.inner.list(prefix).await
    }
}

/// A Space, and one host in it whose `kleyad` the test plays.
struct Fixture {
    _dir: tempfile::TempDir,
    root: HybridSigningKeyPair,
    member: Arc<HybridSigningKeyPair>,
    encaps_key: String,
    keys: Arc<SpaceDomainKeys>,
    store: Arc<Counting>,
    clock: Arc<FakeClock>,
    kleyad: PrivateUnixListener,
    mesh: Arc<Mesh>,
}

fn endpoint(number: usize) -> IrohEndpointId {
    IrohEndpointId::from_bytes(*Blake3Digest::hash(&number.to_be_bytes()).as_bytes())
}

const OWN: usize = 0;

impl Fixture {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let run_dir = dir.path().join("run");
        kleya_ipc::ensure_private_dir(&run_dir).unwrap();
        let sockets = KleyadSockets::in_run_dir(&run_dir);
        let kleyad = PrivateUnixListener::bind(sockets.control.clone()).unwrap();
        let clock = Arc::new(FakeClock::new(NOW));
        let mesh = Mesh::new(
            sockets,
            SpaceName::new("alpha").unwrap(),
            dir.path().join("alpha.sock"),
            Arc::new(ContentStore::new()),
            Arc::clone(&clock) as Arc<dyn Clock>,
        );
        let fixture = Self {
            _dir: dir,
            root: HybridSigningKeyPair::generate().unwrap(),
            member: Arc::new(HybridSigningKeyPair::generate().unwrap()),
            encaps_key: MlKem768KeyPair::generate().unwrap().encapsulation_key_b64(),
            keys: Arc::new(SpaceDomainKeys::derive_from_master(&[4; 32], KeyId::FIRST)),
            store: Arc::new(Counting {
                inner: InMemoryObjectStore::new(Arc::clone(&clock) as Arc<dyn Clock>),
                listings: AtomicUsize::new(0),
                read: Mutex::default(),
                refused: Mutex::default(),
                no_record: Mutex::default(),
            }),
            clock,
            kleyad,
            mesh: mesh.unwrap(),
        };
        let access = CurrentAccess::default();
        let state = first_access(&fixture.keys);
        access.set(KeyId::FIRST, || state.revocations().clone());
        let auth = PeerAuth {
            space_id: fixture.root.space_id(),
            root_public_key: fixture.root.public_key().clone(),
            grant: fixture.grant(OWN, EXPIRES),
            signer: Arc::clone(&fixture.member),
            keys: Arc::clone(&fixture.keys),
            access: Arc::new(access),
        };
        fixture.mesh.set_auth(Some(Arc::new(auth))).await.unwrap();
        fixture
    }

    fn grant(&self, number: usize, expires: u64) -> SpaceGrant {
        let member = self.member.public_key().clone();
        let access = first_access(&self.keys);
        let (role, from) = (GrantRole::Reader, NOW - 100);
        sign_space_grant(
            &self.root,
            &access,
            endpoint(number),
            member,
            role,
            vec![],
            from,
            expires,
        )
        .unwrap()
    }

    /// Store the presence of host `number`, updated at `updated_at`. Returns its key.
    async fn announce(
        &self,
        number: usize,
        grant: Option<SpaceGrant>,
        key_id: KeyId,
        updated_at: u64,
    ) -> String {
        let id = endpoint(number);
        let presence = sign_peer_presence(
            if grant.is_some() {
                &self.member
            } else {
                &self.root
            },
            self.root.space_id(),
            id,
            grant,
            None,
            vec![format!("127.0.0.1:{}", 1_000 + number)],
            vec![],
            key_id,
            self.encaps_key.clone(),
            None,
            updated_at,
        )
        .unwrap();
        let key = s3_keys::peer_presence(&self.keys, &id);
        let any = PutCondition::Unconditional;
        let store = self.store.as_ref();
        put_sealed(store, &self.keys, &key, PEER_PRESENCE_AAD, &presence, any)
            .await
            .unwrap();
        key
    }

    /// Store the presence of a peer that is to be dialed.
    async fn announce_peer(&self, number: usize, updated_at: u64) -> String {
        let grant = self.grant(number, EXPIRES);
        self.announce(number, Some(grant), KeyId::FIRST, updated_at)
            .await
    }

    fn source(&self) -> PeerSource {
        PeerSource {
            store: Arc::clone(&self.store) as Arc<dyn ObjectStore>,
            keys: Arc::clone(&self.keys),
            space_id: self.root.space_id(),
            space_name: SpaceName::new("alpha").unwrap(),
            root_public_key: self.root.public_key().clone(),
            store_copies: Vec::new(),
            known: first_access(&self.keys).known(None),
            own_endpoint: endpoint(OWN),
            clock: Arc::clone(&self.clock) as Arc<dyn Clock>,
        }
    }

    fn refresher(&self) -> Refresher {
        Refresher {
            mesh: Arc::clone(&self.mesh),
            source: self.source(),
            read: Mutex::default(),
        }
    }

    /// Endpoints of the peers that are known by now.
    fn known(refresher: &Refresher) -> BTreeSet<IrohEndpointId> {
        let read = lock(&refresher.read);
        let known = read.values().filter_map(|read| read.presence.as_ref());
        known.map(|peer| peer.endpoint_id).collect()
    }
}

/// Answer one request for a dial with a failure.
async fn refuse(mut dial: UnixStream) {
    let refused = BusResponse::Error {
        code: kleya_ipc::BusErrorCode::Io,
        reason: "scripted".into(),
    };
    write_frame(&mut dial, &refused).await.unwrap();
}

/// Read who is to be dialed on a new connection to `kleyad`.
async fn next_dial(kleyad: &PrivateUnixListener) -> (UnixStream, IrohEndpointId, Vec<String>) {
    let mut stream = kleyad.accept().await;
    let _: BusHello = read_frame(&mut stream).await.unwrap();
    match read_frame(&mut stream).await.unwrap() {
        BusRequest::DialPeer {
            peer, direct_addrs, ..
        } => {
            let peer = IrohEndpointId::from_bytes(peer.to_bytes().unwrap());
            (stream, peer, direct_addrs)
        }
        other => panic!("unexpected request {other:?}"),
    }
}

#[tokio::test]
async fn the_peers_updated_last_are_dialed_first_up_to_the_limit() {
    let fixture = Fixture::new().await;
    let count = OUTBOUND_PEERS_MAX + 2;
    for number in 1..=count {
        fixture.announce_peer(number, NOW - number as u64).await;
    }
    let refresher = fixture.refresher();
    refresher.read_changed().await.unwrap();
    assert_eq!(Fixture::known(&refresher).len(), count);

    let answers = async {
        let mut waiting = Vec::new();
        let mut dialed = BTreeSet::new();
        for _ in 0..OUTBOUND_PEERS_MAX {
            let (stream, peer, _) = next_dial(&fixture.kleyad).await;
            waiting.push(stream);
            dialed.insert(peer);
        }
        let newest: BTreeSet<_> = (1..=OUTBOUND_PEERS_MAX).map(endpoint).collect();
        assert_eq!(dialed, newest);
        // The next one waits until a dial has failed.
        let early = tokio::time::timeout(Duration::from_millis(200), fixture.kleyad.accept());
        assert!(early.await.is_err());
        for (number, stream) in (OUTBOUND_PEERS_MAX + 1..=count).zip(waiting.split_off(62)) {
            refuse(stream).await;
            let (stream, peer, addrs) = next_dial(&fixture.kleyad).await;
            assert_eq!(peer, endpoint(number));
            assert_eq!(addrs, [format!("127.0.0.1:{}", 1_000 + number)]);
            waiting.push(stream);
        }
        for stream in waiting {
            refuse(stream).await;
        }
    };
    let both = async { tokio::join!(refresher.dial_missing(), answers) };
    tokio::time::timeout(PATIENCE, both).await.unwrap();
}

#[tokio::test]
async fn only_peers_with_a_live_grant_and_the_same_keys_are_dialed() {
    let fixture = Fixture::new().await;
    fixture.announce_peer(OWN, NOW).await;
    fixture.announce_peer(1, NOW).await;
    let expired = fixture.grant(2, NOW);
    fixture
        .announce(2, Some(expired), KeyId::FIRST, NOW - 1)
        .await;
    let ending = fixture.grant(3, NOW + 1);
    fixture
        .announce(3, Some(ending), KeyId::FIRST, NOW - 1)
        .await;
    let other = KeyId::from_bytes([5; 16]);
    let grant = fixture.grant(4, EXPIRES);
    fixture.announce(4, Some(grant), other, NOW).await;
    fixture.announce(5, None, KeyId::FIRST, NOW).await;
    let any = PutCondition::Unconditional;
    fixture
        .store
        .put("peers/junk", vec![1; 90], any)
        .await
        .unwrap();

    let refresher = fixture.refresher();
    refresher.read_changed().await.unwrap();
    assert!(!Fixture::known(&refresher).contains(&endpoint(OWN)));
    let answers = async {
        let mut dialed = BTreeSet::new();
        for _ in 0..2 {
            let (stream, peer, _) = next_dial(&fixture.kleyad).await;
            dialed.insert(peer);
            refuse(stream).await;
        }
        dialed
    };
    let both = async { tokio::join!(refresher.dial_missing(), answers) };
    let ((), dialed) = tokio::time::timeout(PATIENCE, both).await.unwrap();
    assert_eq!(dialed, BTreeSet::from([endpoint(1), endpoint(3)]));
}

#[tokio::test]
async fn only_changed_records_are_read_again_and_a_failure_keeps_the_others() {
    let fixture = Fixture::new().await;
    let mut keys = Vec::new();
    for number in 1..4 {
        keys.push(fixture.announce_peer(number, NOW).await);
    }
    let refresher = fixture.refresher();
    let read = || std::mem::take(&mut *lock(&fixture.store.read));
    refresher.read_changed().await.unwrap();
    assert_eq!(read().len(), 3);
    refresher.read_changed().await.unwrap();
    assert_eq!(read(), [""; 0]);

    fixture.announce_peer(2, NOW).await;
    fixture.store.delete(&keys[2]).await.unwrap();
    refresher.read_changed().await.unwrap();
    assert_eq!(read(), [keys[1].clone()]);
    let known = Fixture::known(&refresher);
    assert_eq!(known, BTreeSet::from([endpoint(1), endpoint(2)]));

    // The record that cannot be read now is read at the next refresh.
    *lock(&fixture.store.refused) = Some(keys[2].clone());
    fixture.announce_peer(3, NOW).await;
    assert!(refresher.read_changed().await.is_err());
    assert_eq!(Fixture::known(&refresher), known);
    *lock(&fixture.store.refused) = None;
    refresher.read_changed().await.unwrap();
    assert_eq!(Fixture::known(&refresher).len(), 3);
}

#[tokio::test]
async fn a_record_that_can_never_be_read_does_not_hide_the_others() {
    let fixture = Fixture::new().await;
    let count = 3 * PEER_READ_CONCURRENCY;
    let mut newest = String::new();
    for number in 1..=count {
        newest = fixture.announce_peer(number, NOW).await;
        // The last one is asked for first.
        let stored_at = NOW + number as u64;
        fixture
            .store
            .inner
            .set_stored_at(&newest, stored_at)
            .unwrap();
    }
    let refresher = fixture.refresher();
    *lock(&fixture.store.refused) = Some(newest.clone());
    assert!(refresher.read_changed().await.is_err());
    assert_eq!(Fixture::known(&refresher).len(), count - 1);

    // What is no record at all is not asked for again.
    *lock(&fixture.store.refused) = None;
    *lock(&fixture.store.no_record) = Some(newest.clone());
    lock(&fixture.store.read).clear();
    refresher.read_changed().await.unwrap();
    refresher.read_changed().await.unwrap();
    assert_eq!(*lock(&fixture.store.read), [newest]);
    assert_eq!(Fixture::known(&refresher).len(), count - 1);
}

#[tokio::test]
async fn only_the_newest_presence_records_are_considered() {
    let fixture = Fixture::new().await;
    let refresher = fixture.refresher();
    let key = |number: usize| format!("peers/{number:04}.sealed");
    for number in 0..=PEER_RECORDS_MAX {
        let any = PutCondition::Unconditional;
        fixture
            .store
            .put(&key(number), vec![1; 90], any)
            .await
            .unwrap();
        // The first ones are the newest.
        let stored_at = NOW - number as u64;
        fixture
            .store
            .inner
            .set_stored_at(&key(number), stored_at)
            .unwrap();
        if number + 2 >= PEER_RECORDS_MAX {
            refresher.read_changed().await.unwrap();
            let considered = lock(&refresher.read).len();
            assert_eq!(considered, (number + 1).min(PEER_RECORDS_MAX));
        }
    }
    assert!(!lock(&refresher.read).contains_key(&key(PEER_RECORDS_MAX)));
}

#[tokio::test(start_paused = true)]
async fn peers_are_looked_for_at_once_and_then_every_minute_until_it_stops() {
    let fixture = Fixture::new().await;
    let connector = PeerConnector::new(Arc::clone(&fixture.mesh));
    connector.set_source(Some(fixture.source()));
    let listings = || fixture.store.listings.load(Ordering::SeqCst);
    let milli = Duration::from_millis(1);
    tokio::time::sleep(milli).await;
    assert_eq!(listings(), 1);
    tokio::time::sleep(REFRESH_INTERVAL.checked_sub(2 * milli).unwrap()).await;
    assert_eq!(listings(), 1);
    tokio::time::sleep(2 * milli).await;
    assert_eq!(listings(), 2);
    // A new source starts at once, and only one task is left.
    connector.set_source(Some(fixture.source()));
    tokio::time::sleep(milli).await;
    assert_eq!(listings(), 3);
    tokio::time::sleep(REFRESH_INTERVAL).await;
    assert_eq!(listings(), 4);
    connector.set_source(None);
    tokio::time::sleep(3 * REFRESH_INTERVAL).await;
    assert_eq!(listings(), 4);
    connector.set_source(Some(fixture.source()));
    tokio::time::sleep(milli).await;
    assert_eq!(listings(), 5);
    drop(connector);
    tokio::time::sleep(3 * REFRESH_INTERVAL).await;
    assert_eq!(listings(), 5);
}

#[tokio::test]
async fn lost_peers_are_dialed_side_by_side_and_again_after_a_failure() {
    let fixture = Fixture::new().await;
    for number in 1..=2 {
        fixture.announce_peer(number, NOW).await;
    }
    let refresher = Arc::new(fixture.refresher());
    refresher.read_changed().await.unwrap();
    let redial = Arc::clone(&refresher);
    let redial = tokio::spawn(async move { redial.redial().await });
    // One that is not known is not dialed.
    for number in 1..=3 {
        fixture.mesh.note_ended(endpoint(number));
    }
    let (first, second) = (
        next_dial(&fixture.kleyad).await,
        next_dial(&fixture.kleyad).await,
    );
    let expected = BTreeSet::from([endpoint(1), endpoint(2)]);
    assert_eq!(BTreeSet::from([first.1, second.1]), expected);
    let refused = Instant::now();
    refuse(first.0).await;
    let again = tokio::time::timeout(PATIENCE, next_dial(&fixture.kleyad));
    let again = again.await.unwrap();
    assert_eq!(again.1, first.1);
    assert!(refused.elapsed() >= crate::limits::PEER_REDIAL_BACKOFF_MIN);
    // The other one still waits for its answer.
    assert!(!redial.is_finished());
    redial.abort();
}
