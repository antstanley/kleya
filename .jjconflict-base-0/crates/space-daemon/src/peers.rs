//! Connecting to the other hosts of a Space without being asked.
//!
//! While a Space is attached, one task lists `peers/` every [`PEER_REFRESH_SECONDS`], reads the
//! presence records that have changed, and dials the peers that this host has no session to. A
//! peer whose session has ended is dialed again without waiting for that.

use crate::{
    limits::{
        OUTBOUND_PEERS_MAX, PEER_ADDRS_MAX, PEER_DIAL_TIMEOUT, PEER_READ_CONCURRENCY,
        PEER_READ_TIMEOUT, PEER_RECORDS_MAX,
    },
    mesh::Mesh,
    packlets::{all_done, all_ended, is_damage, lock, Reader},
};
use space_core::{
    access::KnownAccess,
    authority::RecordAuthority,
    crypto::{s3_keys, SpaceDomainKeys},
    limits::PEER_REFRESH_SECONDS,
    model::{
        HybridSigningPublicKey, IrohEndpointId, PeerPresence, SpaceId, SpaceName, StoreCopyWindow,
    },
    ports::{Clock, ObjectMeta, ObjectStore},
    Result, SpaceError,
};
use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
    future::Future,
    io,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};
use tokio::{
    task::{JoinHandle, JoinSet},
    time::Instant,
};
use tracing::{debug, warn};

mod redial;
use redial::Redials;

const REFRESH_INTERVAL: Duration = Duration::from_secs(PEER_REFRESH_SECONDS);

/// Where the presence records of an attached Space are read, and by what they are judged.
pub struct PeerSource {
    /// Object store of the Space.
    pub store: Arc<dyn ObjectStore>,
    /// Domain subkeys. Only peers with the same key generation are dialed.
    pub keys: Arc<SpaceDomainKeys>,
    /// Space identity.
    pub space_id: SpaceId,
    /// Space handle, for messages.
    pub space_name: SpaceName,
    /// Root verifying key.
    pub root_public_key: HybridSigningPublicKey,
    /// Copy windows of the verified manifest.
    pub store_copies: Vec<StoreCopyWindow>,
    /// The access record that this host follows.
    pub known: KnownAccess,
    /// This host, which is not dialed.
    pub own_endpoint: IrohEndpointId,
    /// Judges whether a grant is live.
    pub clock: Arc<dyn Clock>,
}

/// Keeps this host connected to the others while a Space is attached.
pub struct PeerConnector {
    mesh: Arc<Mesh>,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for PeerConnector {
    fn drop(&mut self) {
        self.set_source(None);
    }
}

impl PeerConnector {
    /// Create a connector for `mesh`, which is idle until it has a source.
    #[must_use]
    pub const fn new(mesh: Arc<Mesh>) -> Self {
        Self {
            mesh,
            task: Mutex::new(None),
        }
    }

    /// Look for peers in `source` now and at every interval from now on, or stop looking.
    ///
    /// Sessions that are open stay open. Has to be called within a `tokio` runtime.
    pub fn set_source(&self, source: Option<PeerSource>) {
        let next = source.map(|source| {
            let refresher = Refresher {
                mesh: Arc::clone(&self.mesh),
                source,
                read: Mutex::default(),
            };
            tokio::spawn(Arc::new(refresher).run())
        });
        let mut task = self.task.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(previous) = std::mem::replace(&mut *task, next) {
            previous.abort();
        }
    }
}

/// A presence record as it was read at `etag`: `None` if it is of no use.
struct Read {
    etag: String,
    presence: Option<PeerPresence>,
}

struct Refresher {
    mesh: Arc<Mesh>,
    source: PeerSource,
    /// By object key.
    read: Mutex<BTreeMap<String, Read>>,
}

impl Refresher {
    async fn run(self: Arc<Self>) {
        tokio::join!(self.refresh(), self.redial());
    }

    /// Look for peers at every interval.
    async fn refresh(&self) {
        let mut interval = tokio::time::interval(REFRESH_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut last_failed = false;
        loop {
            interval.tick().await;
            let result = self.read_changed().await;
            match &result {
                Err(err) if !last_failed => warn!(error = %err, "cannot look for peers"),
                Err(err) => debug!(error = %err, "still cannot look for peers"),
                Ok(()) => {}
            }
            last_failed = result.is_err();
            // Peers that were read before can be dialed although the store is out of reach.
            self.dial_missing().await;
        }
    }

    /// Bring what is known of `peers/` up to date.
    async fn read_changed(&self) -> Result<()> {
        let mut listed = in_time(self.source.store.list("peers/")).await?;
        let own = s3_keys::peer_presence(&self.source.keys, &self.source.own_endpoint);
        listed.retain(|meta| meta.key != own);
        listed.sort_by_key(|meta| Reverse(meta.stored_at_unix));
        if listed.len() > PEER_RECORDS_MAX {
            debug!(
                records = listed.len(),
                "only the newest presence records are considered"
            );
            listed.truncate(PEER_RECORDS_MAX);
        }
        let changed = {
            let mut read = lock(&self.read);
            let keys: BTreeSet<&String> = listed.iter().map(|meta| &meta.key).collect();
            read.retain(|key, _| keys.contains(key));
            assert!(read.len() <= PEER_RECORDS_MAX);
            listed.retain(|meta| read.get(&meta.key).is_none_or(|at| at.etag != meta.etag));
            listed
        };
        let unread = Mutex::new(changed.into_iter());
        let read_next = || async {
            loop {
                let next = lock(&unread).next();
                let Some(meta) = next else { return Ok(()) };
                self.read_one(meta).await?;
            }
        };
        let readers = (0..PEER_READ_CONCURRENCY)
            .map(|_| -> Reader<'_> { Box::pin(read_next()) })
            .collect();
        // A record that cannot be read does not hide the others.
        all_ended(readers).await
    }

    /// Read and verify one presence record. One that is gone or refused is of no use until it is
    /// replaced.
    async fn read_one(&self, meta: ObjectMeta) -> Result<()> {
        let ObjectMeta { key, etag, .. } = meta;
        let refused = |err: &SpaceError| debug!(%key, error = %err, "peer record refused");
        let (etag, presence) = match in_time(self.source.store.get_record(&key)).await {
            Ok(None) => (etag, None),
            Ok(Some(stored)) => {
                let accepted = self.source.authority().peer_presence(&key, &stored);
                let accepted = accepted.inspect_err(refused).ok();
                (stored.etag, accepted.map(|a| a.record().clone()))
            }
            // Something that is no record, such as an empty object.
            Err(err) if is_damage(&err) => {
                refused(&err);
                (etag, None)
            }
            Err(err) => return Err(err),
        };
        lock(&self.read).insert(key, Read { etag, presence });
        Ok(())
    }

    /// Dial the peers that this host has no session to, the ones updated last first.
    async fn dial_missing(&self) {
        let connected = self.mesh.outbound_peers().await;
        let now = self.source.clock.now_unix();
        let mut missing: Vec<PeerPresence> = {
            let read = lock(&self.read);
            let known = read.values().filter_map(|read| read.presence.as_ref());
            known
                .filter(|peer| !connected.contains(&peer.endpoint_id))
                .filter(|peer| self.source.may_dial(peer, now))
                .cloned()
                .collect()
        };
        missing.sort_by_key(|peer| Reverse(peer.updated_at));
        let missing = Mutex::new(missing.into_iter());
        let dial_next = || async {
            // Read again each time, because other dials have ended meanwhile.
            while self.mesh.outbound_peers().await.len() < OUTBOUND_PEERS_MAX {
                let next = lock(&missing).next();
                let Some(peer) = next else { break };
                self.dial(peer).await;
            }
            Ok(())
        };
        let free = OUTBOUND_PEERS_MAX.saturating_sub(connected.len());
        let dialers = (0..free).map(|_| -> Reader<'_> { Box::pin(dial_next()) });
        // No dialer fails.
        let _ = all_done(dialers.collect()).await;
    }

    /// Dial peers whose sessions have ended. None of them waits for the dial of another.
    async fn redial(self: &Arc<Self>) {
        let mut redials = Redials::default();
        let mut dials = JoinSet::new();
        loop {
            let due = redials.next_due();
            tokio::select! {
                ended = self.mesh.ended_sessions() => {
                    redials.retain(|peer| self.presence(peer).is_some());
                    for (peer, began) in ended {
                        redials.ended(peer, began, Instant::now());
                    }
                }
                Some(dialed) = dials.join_next() => {
                    if let Ok((peer, false)) = dialed {
                        redials.failed(&peer, Instant::now());
                    }
                }
                () = until(due) => {}
            }
            for peer in redials.take_due(Instant::now()) {
                let refresher = Arc::clone(self);
                dials.spawn(async move { (peer, refresher.dial_again(&peer).await) });
            }
            assert!(dials.len() <= PEER_RECORDS_MAX + OUTBOUND_PEERS_MAX);
        }
    }

    /// What is known of `peer`.
    fn presence(&self, peer: &IrohEndpointId) -> Option<PeerPresence> {
        let read = lock(&self.read);
        let mut known = read.values().filter_map(|read| read.presence.as_ref());
        known.find(|known| known.endpoint_id == *peer).cloned()
    }

    /// Dial `peer` if it still may be dialed. Returns whether there is nothing more to do.
    async fn dial_again(&self, peer: &IrohEndpointId) -> bool {
        let now = self.source.clock.now_unix();
        let known = self.presence(peer);
        match known.filter(|known| self.source.may_dial(known, now)) {
            Some(presence) => self.dial(presence).await,
            None => true,
        }
    }

    /// Dial `peer`. Returns whether there is a session to it now.
    async fn dial(&self, peer: PeerPresence) -> bool {
        let endpoint = peer.endpoint_id;
        let mut addrs = peer.direct_addrs;
        addrs.truncate(PEER_ADDRS_MAX);
        let dial = self.mesh.connect_peer(endpoint, peer.relay_url, addrs);
        let dialed = tokio::time::timeout(PEER_DIAL_TIMEOUT, dial).await;
        match &dialed {
            Ok(Ok(_)) => debug!(peer = %endpoint.to_hex(), "connected to a peer"),
            Ok(Err(err)) => {
                debug!(peer = %endpoint.to_hex(), error = %err, "cannot connect to a peer");
            }
            Err(_) => debug!(peer = %endpoint.to_hex(), "a peer does not answer"),
        }
        matches!(dialed, Ok(Ok(_)))
    }
}

impl PeerSource {
    fn authority(&self) -> RecordAuthority<'_> {
        RecordAuthority {
            space_id: self.space_id,
            space_name: &self.space_name,
            root_public_key: &self.root_public_key,
            keys: &self.keys,
            store_copies: &self.store_copies,
            access: &self.known,
        }
    }

    /// Whether `peer` holds the same key generation and a grant that is live at `now`. If its
    /// grant was revoked, or it is not who it says, the handshake finds that out.
    fn may_dial(&self, peer: &PeerPresence, now: u64) -> bool {
        let live = peer
            .grant
            .as_ref()
            .is_some_and(|grant| now < grant.expires_at);
        live && peer.key_id == self.keys.key_id && peer.endpoint_id != self.own_endpoint
    }
}

/// Wait until `due`, for ever if there is no such time.
async fn until(due: Option<Instant>) {
    match due {
        Some(due) => tokio::time::sleep_until(due).await,
        None => std::future::pending().await,
    }
}

async fn in_time<T>(request: impl Future<Output = Result<T>>) -> Result<T> {
    let answer = tokio::time::timeout(PEER_READ_TIMEOUT, request).await;
    answer.unwrap_or_else(|_| {
        let late = io::Error::from(io::ErrorKind::TimedOut);
        Err(SpaceError::storage("object-store", late))
    })
}

#[cfg(test)]
mod tests;
