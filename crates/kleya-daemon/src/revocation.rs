//! Revocation of a Node on its controller: the local step of `BusRequest::RevokeHost`, the
//! notice to the Node, and the checks that keep a handshake from outliving a revocation.

use crate::{
    core_session::{endpoint_of, CoreCall, DaemonCoreHandler, Greeted, ParkedSession},
    push::{self, failure, CoreRpcResult, CORE_RPC_TIMEOUT},
};
use kleya_core::{
    limits::REVOKE_NOTICE_TIMEOUT_SECONDS, Blake3Digest, Error, IrohEndpointId, Result,
};
use kleya_ipc::{BusErrorCode, CoreFrame, HostBinding, HostBindingState};
use kleya_net::{
    parse_endpoint_id,
    peers::{CoreRegistration, PeerRole},
    records::{load_node_record, node_record_paths, LockedRecords},
    revision,
    router::{BusRouter, RemoteCoreAnswer, RevokedHost},
    Connection, EndpointId,
};
use std::{future::Future, path::Path, sync::Arc, time::Duration};

const NOTICE_LIMIT: Duration = Duration::from_secs(REVOKE_NOTICE_TIMEOUT_SECONDS);

const _: () = assert!(REVOKE_NOTICE_TIMEOUT_SECONDS > 0);
const _: () = assert!(REVOKE_NOTICE_TIMEOUT_SECONDS < CORE_RPC_TIMEOUT.as_secs());

type Refusal = (BusErrorCode, String);

fn refused(code: BusErrorCode, reason: &str) -> Refusal {
    (code, reason.to_owned())
}

fn revoked() -> Refusal {
    refused(
        BusErrorCode::Unauthorized,
        "the Node has been revoked on this host",
    )
}

fn replaced() -> Refusal {
    refused(
        BusErrorCode::Unauthorized,
        "another pairing has replaced this one under the same name; use the new host binding",
    )
}

fn unstored(error: &Error) -> Refusal {
    (BusErrorCode::Io, error.to_string())
}

/// Run a whole notice for at most [`NOTICE_LIMIT`].
async fn bounded_notice<T>(exchange: impl Future<Output = CoreRpcResult<T>>) -> CoreRpcResult<T> {
    let ended = tokio::time::timeout(NOTICE_LIMIT, exchange).await;
    ended.unwrap_or_else(|_| {
        let reason = format!("no answer within {REVOKE_NOTICE_TIMEOUT_SECONDS} s");
        Err((BusErrorCode::Io, reason))
    })
}

impl DaemonCoreHandler {
    /// Revoke the Node of `binding` on this host. Takes no lock that is held across a network
    /// wait, so a request in flight cannot delay it.
    pub async fn revoke_host(
        &self,
        binding: &HostBinding,
        router: &BusRouter,
    ) -> CoreRpcResult<RevokedHost> {
        binding
            .validate()
            .map_err(|e| (BusErrorCode::Invalid, e.to_string()))?;
        let path = self.binding_path(binding);
        let (node, stored, closed_sessions) = {
            let mut records = self.records.lock();
            let target = revocation_target(&records, binding, &path)?;
            let pinned = target.node_endpoint.as_ref();
            let node = pinned.and_then(|id| parse_endpoint_id(id).ok());
            let node = node.ok_or_else(|| {
                refused(BusErrorCode::Invalid, "the binding names no valid endpoint")
            })?;
            records.revoke_nonce(&binding.nonce);
            records.revoke_node(&IrohEndpointId::from_bytes(node.as_bytes()));
            let stored = self.store_revocation(&mut records, &target, &path);
            (node, stored.map(|()| target), router.revoke_node(&node))
        };
        self.drop_parked_sessions(node).await;
        let binding = stored.map_err(|e| unstored(&e))?;
        assert_eq!(binding.state, HostBindingState::Revoked);
        Ok(RevokedHost {
            binding,
            closed_sessions: closed_sessions as u64,
        })
    }

    /// Store `target` and every other paired record of its endpoint as revoked. Goes on after a
    /// failure and returns the first one.
    fn store_revocation(
        &self,
        records: &mut LockedRecords<'_>,
        target: &HostBinding,
        path: &Path,
    ) -> Result<()> {
        records.revoke_nonce(&target.nonce);
        let mut outcome = store_target(records, target, path);
        let paths = match node_record_paths(&self.state_dir) {
            Ok(paths) => paths,
            Err(e) => return outcome.and(Err(e)),
        };
        for other in paths {
            let stored = load_node_record(&other).and_then(|record| match record {
                Some(mut record)
                    if record.state == HostBindingState::Paired
                        && record.node_endpoint == target.node_endpoint =>
                {
                    records.revoke_nonce(&record.nonce);
                    record.state = HostBindingState::Revoked;
                    records.store(&record, &other)
                }
                _ => Ok(()),
            });
            outcome = outcome.and(stored);
        }
        outcome
    }

    /// Tell a Node that this host has revoked it, on a connection of its own that gives the Node
    /// no role, and store its answer.
    pub(crate) async fn notify_revoked(
        &self,
        call: &CoreCall<'_>,
        router: &Arc<BusRouter>,
    ) -> CoreRpcResult<RemoteCoreAnswer> {
        assert_eq!(call.frame, CoreFrame::Revoke);
        let path = self.binding_path(&call.binding);
        let record = self.revoked_record(&call.binding, &path)?;
        if record.revoke_acknowledged {
            return Ok(acknowledged_before(record));
        }
        bounded_notice(self.send_notice(call, &path, router)).await
    }

    fn revoked_record(&self, given: &HostBinding, path: &Path) -> CoreRpcResult<HostBinding> {
        let stored = self.records.lock().load(path, &given.nonce);
        let record = stored.map_err(|e| unstored(&e))?;
        record
            .filter(|record| record.state == HostBindingState::Revoked)
            .ok_or_else(|| {
                refused(
                    BusErrorCode::Invalid,
                    "revoke needs a binding that revoke-host has already revoked",
                )
            })
    }

    async fn send_notice(
        &self,
        call: &CoreCall<'_>,
        path: &Path,
        router: &Arc<BusRouter>,
    ) -> CoreRpcResult<RemoteCoreAnswer> {
        let turns = &self.runtime.turns;
        let _wish = turns.wish(endpoint_of(call.binding.node_endpoint.as_ref())?);
        let _handle_turn = turns.handle(&call.binding).await;
        let pinned = self.revoked_record(&call.binding, path)?.node_endpoint;
        let _endpoint_turn = turns.endpoint(endpoint_of(pinned.as_ref())?).await;
        // Another notice may have been answered during the wait.
        let mut record = self.revoked_record(&call.binding, path)?;
        if record.revoke_acknowledged {
            return Ok(acknowledged_before(record));
        }
        let mut greeted = self
            .acquire_fresh_controller_session(&mut record, call, path, router)
            .await?;
        let frame = push::request(&mut greeted.session.control, &call.frame).await?;
        greeted.conn.close(0u32.into(), b"notice ended");
        if frame == CoreFrame::Ok {
            record.revoke_acknowledged = true;
            let stored = self.records.lock().store(&record, path);
            stored.map_err(|e| unstored(&e))?;
        }
        Ok(RemoteCoreAnswer {
            binding: record,
            frame,
            node_revision: greeted.session.node_revision,
        })
    }

    /// The binding to use for a request about `given`: the stored one if it is paired under the
    /// same nonce, unless the request enrolls the Node anew. A pairing that another one has
    /// replaced is refused here, because no handshake would refuse it when a session is reused.
    pub(crate) fn unrevoked_binding(
        &self,
        given: &HostBinding,
        path: &Path,
        enrolls: bool,
        router: &BusRouter,
    ) -> CoreRpcResult<HostBinding> {
        let records = self.records.lock();
        let stored = records.load(path, &given.nonce).map_err(|e| unstored(&e))?;
        let is = |state| stored.as_ref().is_some_and(|r| r.state == state);
        if records.is_revoked(&given.nonce) || is(HostBindingState::Revoked) {
            return Err(revoked());
        }
        if given.state == HostBindingState::Paired && is_replaced(&given.nonce, path)? {
            return Err(replaced());
        }
        let binding = match stored {
            Some(stored) if stored.state == HostBindingState::Paired && !enrolls => stored,
            _ => given.clone(),
        };
        let node = binding.node_endpoint.as_ref();
        if node
            .and_then(|id| parse_endpoint_id(id).ok())
            .is_some_and(|node| router.is_revoked_node(&node))
        {
            return Err(revoked());
        }
        Ok(binding)
    }

    /// Stop refusing the Node that an enrollment has just stored as paired under a new nonce.
    pub(crate) fn accept_paired_again(
        &self,
        binding: &HostBinding,
        path: &Path,
        node: &EndpointId,
        router: &BusRouter,
    ) {
        assert_eq!(binding.state, HostBindingState::Paired);
        let records = self.records.lock();
        let stored = records.load(path, &binding.nonce);
        if !records.is_revoked(&binding.nonce)
            && matches!(stored, Ok(Some(r)) if r.state == HostBindingState::Paired)
        {
            router.accept_node(node);
        }
    }

    /// Give the Node of an authenticated connection its role, unless it was revoked meanwhile.
    /// A binding that this `kleyad` holds no record of is admitted as the request carried it.
    pub(crate) fn admit_node(
        &self,
        greeted: Greeted,
        binding: HostBinding,
        path: &Path,
        router: &BusRouter,
    ) -> CoreRpcResult<ParkedSession> {
        let role = binding.node_pqc.clone().map(|pqc| PeerRole::Node { pqc });
        let registration = {
            let records = self.records.lock();
            let is_replaced = is_replaced(&binding.nonce, path)?;
            let stored = records.load(path, &binding.nonce);
            let stored = stored.map_err(|e| unstored(&e))?;
            let live = !records.is_revoked(&binding.nonce)
                && !is_replaced
                && stored.is_none_or(|r| r.state == HostBindingState::Paired);
            role.filter(|_| live)
                .and_then(|role| router.register_core_session(&greeted.conn, role))
        };
        let Some(registration) = registration else {
            greeted.reject();
            return Err(revoked());
        };
        Ok(ParkedSession::new(binding, greeted, registration))
    }

    /// Give this host's controller its role on an authenticated connection, if `binding.json` is
    /// still paired.
    pub(crate) fn admit_controller(
        &self,
        conn: &Connection,
        binding: &HostBinding,
        path: &Path,
        router: &BusRouter,
    ) -> Result<CoreRegistration> {
        let records = self.records.lock();
        let paired = records
            .load(path, &binding.nonce)?
            .is_some_and(|r| r.state == HostBindingState::Paired);
        let live = paired && !records.is_revoked(&binding.nonce);
        live.then(|| router.register_core_session(conn, PeerRole::Controller))
            .flatten()
            .ok_or_else(|| failure("the host binding is no longer paired"))
    }

    async fn drop_parked_sessions(&self, node: EndpointId) {
        let mut parked = self.runtime.parked.lock().await;
        parked.retain(|session| session.peer() != node);
    }

    /// End the parked sessions of the pairings that `binding` has just replaced. The caller has
    /// the turn of the handle, so no request puts one back afterwards.
    pub(crate) async fn drop_replaced_sessions(&self, binding: &HostBinding) {
        assert_eq!(binding.state, HostBindingState::Paired);
        let path = self.binding_path(binding);
        let mut parked = self.runtime.parked.lock().await;
        parked.retain(|session| {
            let old = session.binding();
            old.nonce == binding.nonce || self.binding_path(old) != path
        });
    }
}

/// Whether the record at `path` is that of another pairing than `nonce`. The caller holds the
/// lock of the records.
fn is_replaced(nonce: &Blake3Digest, path: &Path) -> CoreRpcResult<bool> {
    let current = load_node_record(path).map_err(|e| unstored(&e))?;
    Ok(current.is_some_and(|record| record.nonce != *nonce))
}

/// The answer to a notice that is not needed: the Node does not answer its former controller.
fn acknowledged_before(record: HostBinding) -> RemoteCoreAnswer {
    assert!(record.revoke_acknowledged);
    RemoteCoreAnswer {
        binding: record,
        frame: CoreFrame::Ok,
        node_revision: revision::UNKNOWN.to_owned(),
    }
}

/// The binding to store as revoked for a request that names `given`: this host's own record of
/// the pairing or of the machine if there is one, else `given`.
fn revocation_target(
    records: &LockedRecords<'_>,
    given: &HostBinding,
    path: &Path,
) -> CoreRpcResult<HostBinding> {
    let never_paired = given.state == HostBindingState::Pending;
    let same = |record: &HostBinding| {
        record.nonce == given.nonce || !never_paired && record.node_endpoint == given.node_endpoint
    };
    let found = load_node_record(path).and_then(|current| match current.filter(same) {
        Some(current) => Ok(Some(current)),
        None => records.load(path, &given.nonce),
    });
    let stored = match found {
        Ok(stored) => stored.filter(|r| r.state != HostBindingState::Pending),
        Err(e) if never_paired => return Err(unstored(&e)),
        // Sessions with the Node are closed all the same. Storing the record fails and says so.
        Err(_) => None,
    };
    let mut target = match stored {
        Some(stored) => stored,
        None if never_paired => {
            return Err(refused(BusErrorCode::Invalid, "the Node was never paired"));
        }
        None => HostBinding {
            revoke_acknowledged: false,
            ..given.clone()
        },
    };
    target.state = HostBindingState::Revoked;
    assert!(target.node_endpoint.is_some());
    Ok(target)
}

fn store_target(records: &LockedRecords<'_>, target: &HostBinding, path: &Path) -> Result<()> {
    if let Some(dir) = path.parent() {
        kleya_net::storage::private_dir(dir)?;
    }
    records.store(target, path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kleya_core::{remote::Enrollment, Blake3Digest, PluginName};
    use kleya_ipc::NodeKind;
    use kleya_net::{
        handshake::node_handshake,
        identity::{load_host_binding, HostIdentity},
        records::TrustRecords,
        transport::{bind_endpoint, close_endpoint},
    };
    use tokio::time::{sleep, Instant};

    const CORE: &[u8] = kleya_core::model::primitives::ALPN_CORE_V1.as_bytes();

    #[tokio::test(start_paused = true)]
    async fn notice_has_thirty_seconds_in_all() {
        assert_eq!(NOTICE_LIMIT.as_secs(), 30);
        for (seconds, passes) in [(29, true), (30, true), (31, false)] {
            let started = Instant::now();
            let answer = bounded_notice(async {
                sleep(Duration::from_secs(seconds)).await;
                Ok(CoreFrame::Ok)
            })
            .await;
            assert_eq!(answer.is_ok(), passes, "{seconds} s");
            assert_eq!(started.elapsed().as_secs(), seconds.min(30));
            if let Err((code, reason)) = answer {
                assert_eq!(code, BusErrorCode::Io);
                assert!(reason.contains("30 s"), "{reason}");
            }
        }
    }

    fn paired(controller: &HostIdentity, node: &HostIdentity) -> Result<HostBinding> {
        Ok(HostBinding {
            node_kind: NodeKind::BareMetal,
            provider: PluginName::new("manual")?,
            scope: "lab".into(),
            host_id: "box-1".into(),
            nonce: Blake3Digest::from_bytes(&[1; 32]),
            delivery_key: None,
            controller: controller.endpoint_id(),
            node_endpoint: Some(node.endpoint_id()),
            node_pqc: Some(node.pqc_digest()),
            pairing_key: Some(Blake3Digest::from_bytes(&[2; 32])),
            enrollment: Enrollment::Fingerprint,
            state: HostBindingState::Paired,
            revoke_acknowledged: false,
        })
    }

    /// A controller and its Node after the handshake, before the Node is admitted.
    struct Met {
        handler: DaemonCoreHandler,
        router: Arc<BusRouter>,
        node: kleya_net::Endpoint,
        node_id: HostIdentity,
        node_conn: Connection,
        binding: HostBinding,
        path: std::path::PathBuf,
        _tmp: tempfile::TempDir,
    }

    async fn meet() -> Result<(Met, Greeted)> {
        let tmp = tempfile::tempdir()?;
        let id = Arc::new(HostIdentity::generate_ephemeral()?);
        let node_id = HostIdentity::generate_ephemeral()?;
        let alpns = || vec![CORE.to_vec()];
        let endpoint = bind_endpoint(id.transport.clone(), alpns(), true).await?;
        let node = bind_endpoint(node_id.transport.clone(), alpns(), true).await?;
        let router = Arc::new(BusRouter::new(endpoint, Arc::clone(&id), "r".into()));
        let sockets = node.bound_sockets().into_iter();
        let ports = sockets.filter(std::net::SocketAddr::is_ipv4);
        let addrs = ports.map(|s| format!("127.0.0.1:{}", s.port())).collect();
        router.set_peer_addr_hints(node_id.iroh_id(), None, addrs);

        let mut handler = DaemonCoreHandler::new(tmp.path().join("ctrl"));
        handler.revision = "r".into();
        let binding = paired(&id, &node_id)?;
        let path = handler.binding_path(&binding);
        let call = CoreCall::new(binding.clone(), CoreFrame::Park);
        let mut greeted_as = binding.clone();
        let greet =
            handler.acquire_fresh_controller_session(&mut greeted_as, &call, &path, &router);
        let node_records = TrustRecords::default();
        let node_path = tmp.path().join("node.json");
        let mut own = binding.clone();
        let prove = async {
            let conn = node.accept().await.unwrap().await.unwrap();
            let record = node_records.at(&node_path);
            let proved = node_handshake(&conn, &node_id, &mut own, record, "b", "r", None).await;
            assert!(proved.is_ok());
            conn
        };
        let (greeted, node_conn) = tokio::join!(greet, prove);
        assert_eq!(greeted_as, binding);
        let met = Met {
            handler,
            router,
            node,
            node_id,
            node_conn,
            binding,
            path,
            _tmp: tmp,
        };
        Ok((met, greeted.unwrap()))
    }

    impl Met {
        async fn part(self) {
            close_endpoint(self.router.endpoint()).await;
            close_endpoint(&self.node).await;
        }
    }

    /// The Node has proved the pairing, and the revocation comes before its admission.
    #[tokio::test]
    async fn node_revoked_between_proof_and_admission_is_refused() -> Result<()> {
        for paired_again in [false, true] {
            let (met, greeted) = meet().await?;
            let (handler, router) = (&met.handler, &met.router);
            let revoked = handler.revoke_host(&met.binding, router).await.unwrap();
            assert_eq!(revoked.closed_sessions, 0);
            if paired_again {
                // Its endpoint is accepted under a new pairing, but the old proof counts no more.
                router.accept_node(&met.node_id.iroh_id());
            }
            let refused = handler.admit_node(greeted, met.binding.clone(), &met.path, router);
            assert_eq!(refused.err().unwrap().0, BusErrorCode::Unauthorized);
            assert_eq!(router.core_session_count(), 0);
            let closed = tokio::time::timeout(Duration::from_secs(5), met.node_conn.closed());
            assert!(closed.await.is_ok());
            assert_eq!(load_host_binding(&met.path)?, Some(revoked.binding));
            met.part().await;
        }
        Ok(())
    }

    /// The Node has answered, and the revocation comes before the session is parked.
    #[tokio::test]
    async fn session_revoked_at_the_end_of_its_request_is_not_parked() -> Result<()> {
        let (met, greeted) = meet().await?;
        let (handler, router) = (&met.handler, &met.router);
        let session = handler.admit_node(greeted, met.binding.clone(), &met.path, router);
        let session = session.ok().unwrap();
        let revoked = handler.revoke_host(&met.binding, router).await.unwrap();
        assert_eq!(revoked.closed_sessions, 1);
        handler.store_parked_session(session).await;
        assert_eq!(handler.parked_session_count().await, 0);
        met.part().await;
        Ok(())
    }

    /// An enrollment of the machine under a new nonce does not undo a revocation that came later.
    #[tokio::test]
    async fn enrollment_begun_before_the_revocation_is_not_committed() -> Result<()> {
        let (met, _greeted) = meet().await?;
        let mut anew = HostBinding {
            host_id: "box-2".into(),
            nonce: Blake3Digest::from_bytes(&[3; 32]),
            node_endpoint: None,
            node_pqc: None,
            pairing_key: None,
            state: HostBindingState::Pending,
            ..met.binding.clone()
        };
        let path = met.handler.binding_path(&anew);
        let begun = met.handler.records.at(&path);
        let revoked = met.handler.revoke_host(&met.binding, &met.router).await;
        assert!(revoked.is_ok());
        let (peer, pqc) = (met.node_id.iroh_id(), met.node_id.pqc_digest());
        assert!(begun.commit(&mut anew, peer, &pqc, &[4; 32]).is_err());
        assert!(!path.exists());
        assert!(met.router.is_revoked_node(&peer));
        met.part().await;
        Ok(())
    }

    /// Another session of the Node can store a revocation after this one has proved the pairing.
    #[tokio::test]
    async fn controller_gets_its_role_only_from_a_paired_record() -> Result<()> {
        let (met, greeted) = meet().await?;
        let (conn, own) = (&greeted.conn, &met.binding);
        let path = met.path.with_file_name("binding.json");
        let admit = || met.handler.admit_controller(conn, own, &path, &met.router);
        let is_controller = || met.router.is_controller(&conn.remote_id());
        assert!(admit().is_err(), "no record");
        met.handler.records.lock().store(own, &path)?;
        let role = admit()?;
        assert!(is_controller());
        drop(role);
        met.handler.records.at(&path).revoke(&mut own.clone())?;
        assert!(admit().is_err(), "revoked");
        assert!(!is_controller());
        met.part().await;
        Ok(())
    }
}
