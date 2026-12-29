//! What each connected peer is to this host: the roles of authenticated `kleya/core/1` sessions,
//! the open capability sessions, and the endpoints of revoked Nodes.

use crate::{
    dials::{Attempt, Place},
    router::Registration,
};
use iroh::{endpoint::Connection, EndpointId};
use kleya_core::Blake3Digest;
use kleya_ipc::CapabilityAuthPolicy;
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};
use tokio_util::sync::{CancellationToken, DropGuard};

/// What the peer of one authenticated `kleya/core/1` session is to this host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeerRole {
    /// This host ran the Node side of the handshake with its own `binding.json`.
    Controller,
    /// This host ran the controller side.
    Node {
        /// Pinned digest of the Node's ML-DSA-65 key.
        pqc: Blake3Digest,
    },
}

struct CoreSession {
    conn: Connection,
    role: PeerRole,
}

/// An open capability session.
pub(crate) struct ActiveSession {
    pub(crate) conn: Connection,
    pub(crate) pending_outbound_route_key: Option<[u8; 32]>,
    pub(crate) next_stream_id: u64,
    pub(crate) owner_registration: Option<Registration>,
    pub(crate) owner_cli_client_id: Option<u64>,
    /// Set until the capability reports that it has authenticated the peer. The receive limits
    /// are raised when this is taken.
    pub(crate) unauthenticated: Option<Unauthenticated>,
    /// Ends the relays and the unclaimed tokens of the session's streams when cancelled.
    pub(crate) relays: CancellationToken,
}

/// What a session holds while its peer is not authenticated. Dropping it with the session ends
/// the relays of its streams, however long the capability keeps its end of them.
pub(crate) struct Unauthenticated {
    place: Place<Connection>,
    attempt: Attempt,
    relays: DropGuard,
}

impl Unauthenticated {
    pub(crate) fn new(
        place: Place<Connection>,
        attempt: Attempt,
        relays: &CancellationToken,
    ) -> Self {
        assert!(!relays.is_cancelled());
        Self {
            place,
            attempt,
            relays: relays.clone().drop_guard(),
        }
    }

    /// Leave the queue and let the relays outlive the session, so that they deliver what the
    /// peer sent last. `false` means that the queue has already ended the connection.
    pub(crate) fn authenticated(self) -> bool {
        let live = self.place.leave();
        if live {
            self.attempt.succeed();
            self.relays.disarm();
        }
        live
    }
}

/// State that admission checks and revocation must see as one, behind one mutex.
#[derive(Default)]
pub(crate) struct PeerTable {
    pub(crate) sessions: HashMap<String, ActiveSession>,
    core: HashMap<u64, CoreSession>,
    next_core_id: u64,
    pub(crate) revoked: HashSet<EndpointId>,
}

impl PeerTable {
    fn open_roles(&self, peer: EndpointId) -> impl Iterator<Item = &PeerRole> {
        let core = self.core.values();
        core.filter(move |s| s.conn.remote_id() == peer && s.conn.close_reason().is_none())
            .map(|s| &s.role)
    }

    /// Whether `peer` is this host's controller now.
    pub(crate) fn holds_controller(&self, peer: EndpointId) -> bool {
        self.open_roles(peer)
            .any(|role| *role == PeerRole::Controller)
    }

    /// Pinned key digest of `peer` if it is this host's Node now.
    pub(crate) fn node_pqc(&self, peer: EndpointId) -> Option<Blake3Digest> {
        self.open_roles(peer).find_map(|role| match role {
            PeerRole::Node { pqc } => Some(pqc.clone()),
            PeerRole::Controller => None,
        })
    }

    /// Whether `peer` is a revoked Node that is not also this host's controller.
    pub(crate) fn refuses(&self, peer: EndpointId) -> bool {
        self.revoked.contains(&peer) && !self.holds_controller(peer)
    }

    /// Whether `peer` may open a session with a capability of this policy.
    pub(crate) fn admits(&self, peer: EndpointId, policy: CapabilityAuthPolicy) -> bool {
        match policy {
            CapabilityAuthPolicy::PairedControllerOnly => self.holds_controller(peer),
            CapabilityAuthPolicy::CapabilityE2e => !self.refuses(peer),
        }
    }

    /// Remove the capability sessions that `matches` selects and return their connections.
    pub(crate) fn take_sessions(
        &mut self,
        matches: impl Fn(&ActiveSession) -> bool,
    ) -> Vec<Connection> {
        let taken = self.sessions.extract_if(|_, session| matches(session));
        taken.map(|(_, session)| session.conn).collect()
    }

    /// Remove every session of `peer`, of every kind, and return the connections.
    pub(crate) fn take_peer(&mut self, peer: EndpointId) -> Vec<Connection> {
        let mut conns = self.take_sessions(|s| s.conn.remote_id() == peer);
        let core = self.core.extract_if(|_, s| s.conn.remote_id() == peer);
        conns.extend(core.map(|(_, session)| session.conn));
        assert!(!self.holds_controller(peer));
        assert!(self.node_pqc(peer).is_none());
        conns
    }

    pub(crate) fn core_session_count(&self) -> usize {
        self.core.len()
    }
}

/// The shared [`PeerTable`].
#[derive(Clone, Default)]
pub(crate) struct Peers(Arc<Mutex<PeerTable>>);

impl Peers {
    pub(crate) fn lock(&self) -> MutexGuard<'_, PeerTable> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Register an authenticated `kleya/core/1` session, unless its peer is a revoked Node.
    pub(crate) fn register(&self, conn: Connection, role: PeerRole) -> Option<CoreRegistration> {
        let mut table = self.lock();
        if role != PeerRole::Controller && table.revoked.contains(&conn.remote_id()) {
            return None;
        }
        let id = table.next_core_id;
        table.next_core_id += 1;
        let replaced = table.core.insert(id, CoreSession { conn, role });
        assert!(replaced.is_none());
        Some(CoreRegistration {
            peers: self.clone(),
            id,
        })
    }
}

/// The role that one `kleya/core/1` session gives its peer. Dropping it ends that role.
pub struct CoreRegistration {
    peers: Peers,
    id: u64,
}

impl CoreRegistration {
    /// Whether the session is still registered. A revocation removes it.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.peers.lock().core.contains_key(&self.id)
    }
}

impl Drop for CoreRegistration {
    fn drop(&mut self) {
        // The connection may close when it is dropped, which needs no lock.
        let removed = self.peers.lock().core.remove(&self.id);
        drop(removed);
    }
}
