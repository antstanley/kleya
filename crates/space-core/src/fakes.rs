//! Deterministic in-memory S3 store and multi-geo partition mesh fakes for testing.

use crate::{
    access::{AccessState, StoredAccess},
    crypto::SpaceDomainKeys,
    error::{Result, SpaceError},
    model::{
        ControlFrame, IrohEndpointId, LeaseMark, RootMark, RootMarks, SharedSlice, WorkspaceName,
    },
    ports::{
        Clock, Conditional, ConditionalObject, LeaseMarkStore, Moment, ObjectData, ObjectMeta,
        ObjectStore, PutCondition, RootMarkStore, StoredRecord,
    },
    RecordTimeReason,
};
use async_trait::async_trait;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, RwLock, RwLockReadGuard, RwLockWriteGuard,
    },
    time::Duration,
};

/// Access state of a Space without an access record.
#[must_use]
pub fn first_access(keys: &SpaceDomainKeys) -> AccessState {
    AccessState::accept(None, &StoredAccess::Absent, None, keys).state
}

/// Deterministic manual clock for testing expiry and strict lease grace windows.
#[derive(Debug)]
pub struct FakeClock {
    now: AtomicU64,
    awake: AtomicU64,
}

impl FakeClock {
    /// Construct a clock pinned to `initial_unix`.
    #[must_use]
    pub const fn new(initial_unix: u64) -> Self {
        Self {
            now: AtomicU64::new(initial_unix),
            awake: AtomicU64::new(0),
        }
    }

    /// Let `seconds` pass, on both clocks of the host.
    pub fn advance(&self, seconds: u64) {
        self.awake.fetch_add(seconds, Ordering::SeqCst);
        self.now.fetch_add(seconds, Ordering::SeqCst);
    }

    /// Let the host sleep for `seconds`, during which its monotonic clock stops.
    pub fn sleep(&self, seconds: u64) {
        self.now.fetch_add(seconds, Ordering::SeqCst);
    }

    /// Set the wall clock to an exact Unix timestamp.
    pub fn set(&self, unix_secs: u64) {
        self.now.store(unix_secs, Ordering::SeqCst);
    }
}

impl Clock for FakeClock {
    fn now_unix(&self) -> u64 {
        self.now.load(Ordering::SeqCst)
    }

    fn moment(&self) -> Moment {
        Moment {
            monotonic: Duration::from_secs(self.awake.load(Ordering::SeqCst)),
            wall: Duration::from_secs(self.now_unix()),
        }
    }
}

#[derive(Debug, Clone)]
struct StoredObject {
    bytes: Vec<u8>,
    etag: String,
    stored_at_unix: u64,
    multipart: bool,
}

/// Deterministic in-memory [`ObjectStore`] enforcing atomic `If-None-Match: "*"`,
/// `If-Match: <etag>`, exact byte-range `GET`, storage times from its own [`Clock`], and
/// simulated offline outages.
pub struct InMemoryObjectStore {
    clock: Arc<dyn Clock>,
    objects: RwLock<BTreeMap<String, StoredObject>>,
    etag_seq: AtomicU64,
    offline: AtomicBool,
}

impl InMemoryObjectStore {
    /// Create a fresh empty in-memory object store whose time is `clock`.
    #[must_use]
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        Self {
            clock,
            objects: RwLock::new(BTreeMap::new()),
            etag_seq: AtomicU64::new(0),
            offline: AtomicBool::new(false),
        }
    }

    /// Change the storage time of the object at `key`, as a copy or a provider could.
    pub fn set_stored_at(&self, key: &str, stored_at_unix: u64) -> Result<()> {
        self.update(key, |obj| obj.stored_at_unix = stored_at_unix)
    }

    /// Mark the object at `key` as written by a multipart upload.
    pub fn set_multipart(&self, key: &str, multipart: bool) -> Result<()> {
        self.update(key, |obj| obj.multipart = multipart)
    }

    fn update(&self, key: &str, change: impl FnOnce(&mut StoredObject)) -> Result<()> {
        let mut guard = self.write_objects()?;
        let obj = guard.get_mut(key).ok_or_else(|| SpaceError::NotFound {
            key: key.to_owned(),
        })?;
        change(obj);
        Ok(())
    }

    fn read_objects(&self) -> Result<RwLockReadGuard<'_, BTreeMap<String, StoredObject>>> {
        self.objects
            .read()
            .map_err(|_| SpaceError::Io(std::io::Error::other("lock poisoned")))
    }

    fn write_objects(&self) -> Result<RwLockWriteGuard<'_, BTreeMap<String, StoredObject>>> {
        self.objects
            .write()
            .map_err(|_| SpaceError::Io(std::io::Error::other("lock poisoned")))
    }

    /// Simulate total S3 outage (`true`) or restore reachability (`false`).
    pub fn set_offline(&self, offline: bool) {
        self.offline.store(offline, Ordering::SeqCst);
    }

    /// Return whether the store is currently simulating an outage.
    #[must_use]
    pub fn is_offline(&self) -> bool {
        self.offline.load(Ordering::SeqCst)
    }

    fn check_online(&self) -> Result<()> {
        if self.offline.load(Ordering::SeqCst) {
            return Err(SpaceError::storage(
                "in-memory-s3",
                std::io::Error::new(std::io::ErrorKind::NotConnected, "simulated S3 partition"),
            ));
        }
        Ok(())
    }

    fn next_etag(&self) -> String {
        let seq = self.etag_seq.fetch_add(1, Ordering::SeqCst) + 1;
        format!("\"etag-{seq:016x}\"")
    }
}

#[async_trait]
impl ObjectStore for InMemoryObjectStore {
    async fn get(&self, key: &str) -> Result<Option<ObjectData>> {
        self.check_online()?;
        let guard = self.read_objects()?;
        Ok(guard.get(key).map(|obj| ObjectData {
            bytes: obj.bytes.clone(),
            etag: obj.etag.clone(),
        }))
    }

    async fn get_record(&self, key: &str) -> Result<Option<StoredRecord>> {
        self.check_online()?;
        let guard = self.read_objects()?;
        let Some(obj) = guard.get(key) else {
            return Ok(None);
        };
        if obj.multipart {
            return Err(SpaceError::RecordTimeRejected {
                key: key.to_owned(),
                reason: RecordTimeReason::Multipart,
            });
        }
        Ok(Some(StoredRecord {
            bytes: obj.bytes.clone(),
            etag: obj.etag.clone(),
            stored_at_unix: obj.stored_at_unix,
        }))
    }

    async fn get_if_changed(&self, key: &str, etag: Option<&str>) -> Result<Conditional> {
        self.check_online()?;
        let guard = self.read_objects()?;
        let object = match guard.get(key) {
            None => ConditionalObject::Absent,
            Some(obj) if etag == Some(obj.etag.as_str()) => ConditionalObject::Unchanged,
            Some(obj) => ConditionalObject::Found(ObjectData {
                bytes: obj.bytes.clone(),
                etag: obj.etag.clone(),
            }),
        };
        Ok(Conditional {
            store_time_unix: self.clock.now_unix(),
            object,
        })
    }

    async fn get_range(
        &self,
        key: &str,
        start: u64,
        end_inclusive: u64,
    ) -> Result<Option<Vec<u8>>> {
        self.check_online()?;
        if end_inclusive < start {
            return Err(SpaceError::Validation {
                reason: "Range end_inclusive must be >= start".into(),
            });
        }
        let guard = self.read_objects()?;
        let Some(obj) = guard.get(key) else {
            return Ok(None);
        };
        let len = obj.bytes.len() as u64;
        if start >= len {
            return Err(SpaceError::Validation {
                reason: format!("Range start {start} >= object length {len}"),
            });
        }
        let clamped_end = end_inclusive.min(len - 1);
        let s = usize::try_from(start).map_err(|_| SpaceError::Validation {
            reason: "range start overflow".into(),
        })?;
        let e = usize::try_from(clamped_end).map_err(|_| SpaceError::Validation {
            reason: "range end overflow".into(),
        })?;
        Ok(Some(obj.bytes[s..=e].to_vec()))
    }

    async fn put(&self, key: &str, body: Vec<u8>, condition: PutCondition) -> Result<String> {
        self.check_online()?;
        let mut guard = self.write_objects()?;
        match condition {
            PutCondition::Unconditional => {}
            PutCondition::IfNoneMatchStar => {
                if guard.contains_key(key) {
                    return Err(SpaceError::AlreadyExists {
                        key: key.to_owned(),
                    });
                }
            }
            PutCondition::IfMatch(expected_etag) => match guard.get(key) {
                Some(existing) if existing.etag == expected_etag => {}
                _ => {
                    return Err(SpaceError::PreconditionFailed {
                        key: key.to_owned(),
                    });
                }
            },
        }
        let etag = self.next_etag();
        guard.insert(
            key.to_owned(),
            StoredObject {
                bytes: body,
                etag: etag.clone(),
                stored_at_unix: self.clock.now_unix(),
                multipart: false,
            },
        );
        Ok(etag)
    }

    async fn delete(&self, key: &str) -> Result<()> {
        self.check_online()?;
        let mut guard = self.write_objects()?;
        guard.remove(key);
        Ok(())
    }

    async fn list(&self, prefix: &str) -> Result<Vec<ObjectMeta>> {
        self.check_online()?;
        let guard = self.read_objects()?;
        let mut out = Vec::new();
        for (k, v) in guard.iter() {
            if k.starts_with(prefix) {
                out.push(ObjectMeta {
                    key: k.clone(),
                    etag: v.etag.clone(),
                    size: v.bytes.len() as u64,
                    stored_at_unix: v.stored_at_unix,
                });
            }
        }
        Ok(out)
    }
}

/// [`LeaseMarkStore`] that keeps marks in memory, or refuses to save them.
#[derive(Debug, Default)]
pub struct InMemoryLeaseMarks {
    marks: RwLock<BTreeMap<WorkspaceName, LeaseMark>>,
    roots: RwLock<RootMarks>,
    fail_saves: AtomicBool,
}

impl InMemoryLeaseMarks {
    /// Create an empty mark store, as on a host without history.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Make every later save fail (`true`) or succeed (`false`).
    pub fn set_fail_saves(&self, fail: bool) {
        self.fail_saves.store(fail, Ordering::SeqCst);
    }
}

impl RootMarkStore for InMemoryLeaseMarks {
    fn root_mark(&self, slice: SharedSlice) -> Result<Option<RootMark>> {
        let guard = self.roots.read();
        let guard = guard.map_err(|_| SpaceError::Io(std::io::Error::other("lock poisoned")))?;
        Ok(guard.get(slice))
    }

    fn save_root(&self, slice: SharedSlice, mark: RootMark) -> Result<()> {
        if self.fail_saves.load(Ordering::SeqCst) {
            return Err(SpaceError::Io(std::io::Error::other("simulated full disk")));
        }
        let guard = self.roots.write();
        let mut guard =
            guard.map_err(|_| SpaceError::Io(std::io::Error::other("lock poisoned")))?;
        guard.raise(slice, mark);
        Ok(())
    }
}

impl LeaseMarkStore for InMemoryLeaseMarks {
    fn mark(&self, workspace: &WorkspaceName) -> Result<Option<LeaseMark>> {
        let guard = self
            .marks
            .read()
            .map_err(|_| SpaceError::Io(std::io::Error::other("lock poisoned")))?;
        Ok(guard.get(workspace).copied())
    }

    fn ensure_room(&self, _workspace: &WorkspaceName) -> Result<()> {
        Ok(())
    }

    fn save(&self, workspace: &WorkspaceName, mark: LeaseMark) -> Result<()> {
        if self.fail_saves.load(Ordering::SeqCst) {
            return Err(SpaceError::Io(std::io::Error::other("simulated full disk")));
        }
        let mut guard = self
            .marks
            .write()
            .map_err(|_| SpaceError::Io(std::io::Error::other("lock poisoned")))?;
        if guard
            .get(workspace)
            .is_none_or(|old| mark.is_newer_than(old))
        {
            guard.insert(workspace.clone(), mark);
        }
        Ok(())
    }
}

/// Region tag for simulated multi-geo nodes.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GeoRegion(pub String);

/// Envelope delivered across [`SimulatedGeoMesh`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveredFrame {
    /// Sender endpoint identifier.
    pub from: IrohEndpointId,
    /// Recipient endpoint identifier.
    pub to: IrohEndpointId,
    /// Simulated one-way latency in milliseconds.
    pub latency_ms: u64,
    /// Delivered control frame.
    pub frame: ControlFrame,
}

/// Deterministic multi-geo peer mesh supporting symmetric/asymmetric network partitions
/// and per-node S3 isolation for split-brain & reconciliation tests.
#[derive(Debug, Default)]
pub struct SimulatedGeoMesh {
    nodes: BTreeMap<IrohEndpointId, GeoRegion>,
    partitioned_links: BTreeSet<(IrohEndpointId, IrohEndpointId)>,
    s3_isolated: BTreeSet<IrohEndpointId>,
    inboxes: BTreeMap<IrohEndpointId, Vec<DeliveredFrame>>,
}

impl SimulatedGeoMesh {
    /// Create an empty multi-geo mesh simulator.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a peer in a named geographic region (e.g. `"eu-west-1"`, `"us-east-1"`).
    pub fn add_node(&mut self, endpoint: IrohEndpointId, region: impl Into<String>) {
        self.nodes.insert(endpoint, GeoRegion(region.into()));
        self.inboxes.entry(endpoint).or_default();
    }

    /// Sever peer-to-peer connectivity between `a` and `b` in both directions.
    pub fn partition_peers(&mut self, a: IrohEndpointId, b: IrohEndpointId) {
        self.partitioned_links.insert((a, b));
        self.partitioned_links.insert((b, a));
    }

    /// Isolate `node` from S3 object storage (while optionally still or not reaching peers).
    pub fn isolate_from_s3(&mut self, node: IrohEndpointId) {
        self.s3_isolated.insert(node);
    }

    /// Restore S3 reachability for `node`.
    pub fn reconnect_to_s3(&mut self, node: IrohEndpointId) {
        self.s3_isolated.remove(&node);
    }

    /// Heal all peer partitions and S3 isolations.
    pub fn heal_all(&mut self) {
        self.partitioned_links.clear();
        self.s3_isolated.clear();
    }

    /// Return whether `node` can currently reach S3.
    #[must_use]
    pub fn can_reach_s3(&self, node: &IrohEndpointId) -> bool {
        !self.s3_isolated.contains(node)
    }

    /// Return whether `from` can deliver frames to `to`.
    #[must_use]
    pub fn can_reach_peer(&self, from: &IrohEndpointId, to: &IrohEndpointId) -> bool {
        from != to && !self.partitioned_links.contains(&(*from, *to))
    }

    /// Broadcast `frame` from `sender` to all reachable peers, returning delivered count.
    pub fn broadcast(&mut self, sender: IrohEndpointId, frame: &ControlFrame) -> usize {
        let sender_region = self.nodes.get(&sender).cloned();
        let targets: Vec<(IrohEndpointId, GeoRegion)> = self
            .nodes
            .iter()
            .filter(|(peer, _)| self.can_reach_peer(&sender, peer))
            .map(|(peer, reg)| (*peer, reg.clone()))
            .collect();
        let count = targets.len();
        for (peer, peer_region) in targets {
            let latency_ms = if sender_region.as_ref() == Some(&peer_region) {
                2
            } else {
                85
            };
            if let Some(inbox) = self.inboxes.get_mut(&peer) {
                inbox.push(DeliveredFrame {
                    from: sender,
                    to: peer,
                    latency_ms,
                    frame: frame.clone(),
                });
            }
        }
        count
    }

    /// Drain all queued frames delivered to `node`.
    pub fn drain_inbox(&mut self, node: &IrohEndpointId) -> Vec<DeliveredFrame> {
        self.inboxes.get_mut(node).map_or_default(std::mem::take)
    }
}
