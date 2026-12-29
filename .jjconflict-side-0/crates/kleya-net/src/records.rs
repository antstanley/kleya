//! Trust record writes under one lock, and the records of the Nodes this host controls.
//!
//! A `kleyad` reads, checks and writes every record through one [`TrustRecords`], so that a
//! handshake which overlaps a revocation cannot restore what was revoked. Whoever also needs the
//! router's state takes this lock first. Nobody holds it across a network wait.

use crate::{
    identity::{load_host_binding, save_host_binding},
    parse_endpoint_id,
    storage::failure,
};
use iroh::EndpointId;
use kleya_core::{remote::Enrollment, Blake3Digest, Error, IrohEndpointId, Result};
use kleya_ipc::{HostBinding, HostBindingState};
use std::{
    collections::{HashMap, HashSet},
    fs, io,
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard, PoisonError},
};

/// Directory of the records of this host's Nodes, inside the state directory of `kleyad`.
pub const NODE_RECORDS_DIR: &str = "bindings";

const REPLACED_PATH_CONTEXT: &str = "kleya 2026-12-22 replaced host-binding path v1";

fn revoked() -> Error {
    failure("the host binding has been revoked")
}

/// Where a revoked record goes when the record at `path` is that of another pairing. The name is
/// that of a record, so [`node_record_paths`] finds it.
fn replaced_record_path(path: &Path, nonce: &Blake3Digest) -> PathBuf {
    let mut hasher = blake3::Hasher::new_derive_key(REPLACED_PATH_CONTEXT);
    hasher.update(path.file_name().unwrap_or_default().as_encoded_bytes());
    hasher.update(nonce.as_str().as_bytes());
    let digest = Blake3Digest::from_bytes(hasher.finalize().as_bytes());
    let replaced = path.with_file_name(format!("{digest}.json"));
    assert_ne!(replaced, path);
    replaced
}

/// What this process has revoked, which holds even if a record cannot be written.
#[derive(Debug, Default)]
struct Revocations {
    nonces: HashSet<Blake3Digest>,
    /// Each revoked Node with the value of `count` at its last revocation.
    nodes: HashMap<IrohEndpointId, u64>,
    count: u64,
}

/// The lock on every trust record of one `kleyad`.
#[derive(Debug, Default)]
pub struct TrustRecords {
    revocations: Mutex<Revocations>,
}

impl TrustRecords {
    /// Wait for the lock. No holder does more than a few file operations.
    pub fn lock(&self) -> LockedRecords<'_> {
        let guard = self.revocations.lock();
        LockedRecords {
            revocations: guard.unwrap_or_else(PoisonError::into_inner),
        }
    }

    /// The record at `path`, for a handshake that begins now. A Node that is revoked after this
    /// call cannot be committed through the returned value.
    #[must_use]
    pub fn at<'a>(&'a self, path: &'a Path) -> TrustRecord<'a> {
        TrustRecord {
            records: self,
            path,
            began: self.lock().revocations.count,
        }
    }
}

/// Exclusive access to the trust records.
#[derive(Debug)]
pub struct LockedRecords<'a> {
    revocations: MutexGuard<'a, Revocations>,
}

impl LockedRecords<'_> {
    /// The record of the pairing `nonce`: the one at `path`, or the revoked one that another
    /// pairing has replaced there. An error names the file.
    pub fn load(&self, path: &Path, nonce: &Blake3Digest) -> Result<Option<HostBinding>> {
        for candidate in [path, &replaced_record_path(path, nonce)] {
            let found = load_node_record(candidate)?.filter(|record| &record.nonce == nonce);
            if found.is_some() {
                return Ok(found);
            }
        }
        Ok(None)
    }

    /// Whether this process revoked `nonce`, whatever the record on disk says.
    #[must_use]
    pub fn is_revoked(&self, nonce: &Blake3Digest) -> bool {
        self.revocations.nonces.contains(nonce)
    }

    /// Revoke `nonce` until this process ends, whether or not its record can be written.
    pub fn revoke_nonce(&mut self, nonce: &Blake3Digest) {
        self.revocations.nonces.insert(nonce.clone());
        assert!(self.is_revoked(nonce));
    }

    /// Refuse to commit `node` in any handshake that has already begun.
    pub fn revoke_node(&mut self, node: &IrohEndpointId) {
        self.revocations.count += 1;
        let count = self.revocations.count;
        self.revocations.nodes.insert(node.clone(), count);
        assert!(self.revoked_since(node, count - 1));
    }

    fn revoked_since(&self, node: &IrohEndpointId, began: u64) -> bool {
        self.revocations
            .nodes
            .get(node)
            .is_some_and(|at| *at > began)
    }

    /// Write `binding`, unless that would restore a revoked `nonce`. It goes to `path`, except
    /// that a revoked binding never replaces the record of another pairing. A revoked record that
    /// a new pairing replaces is kept beside it.
    pub fn store(&self, binding: &HostBinding, path: &Path) -> Result<()> {
        let revokes = binding.state == HostBindingState::Revoked;
        let same = self.load(path, &binding.nonce)?;
        let restores = self.is_revoked(&binding.nonce)
            || same.is_some_and(|record| record.state == HostBindingState::Revoked);
        if restores && !revokes {
            return Err(revoked());
        }
        match load_node_record(path)?.filter(|record| record.nonce != binding.nonce) {
            Some(_) if revokes => {
                save_host_binding(binding, &replaced_record_path(path, &binding.nonce))
            }
            Some(old) if old.state == HostBindingState::Revoked => {
                save_host_binding(&old, &replaced_record_path(path, &old.nonce))?;
                save_host_binding(binding, path)
            }
            _ => save_host_binding(binding, path),
        }
    }
}

/// One trust record. Each method reads it again under the lock before it writes.
#[derive(Debug, Clone, Copy)]
pub struct TrustRecord<'a> {
    records: &'a TrustRecords,
    path: &'a Path,
    /// Count of revocations when the handshake began.
    began: u64,
}

impl TrustRecord<'_> {
    /// Switch a pending [`HostBinding`] to manual fingerprint enrollment and persist it.
    pub fn switch_to_manual(self, binding: &mut HostBinding) -> Result<()> {
        let records = self.records.lock();
        let stored = records.load(self.path, &binding.nonce)?;
        if binding.state != HostBindingState::Pending
            || stored.is_some_and(|r| r.state != HostBindingState::Pending)
        {
            return Err(failure("manual enrollment requires a pending binding"));
        }
        let mut next = binding.clone();
        next.enrollment = Enrollment::Fingerprint;
        next.delivery_key = None;
        records.store(&next, self.path)?;
        *binding = next;
        Ok(())
    }

    /// Pin a verified `node_endpoint`, `node_pqc`, and 32-byte `pairing_key`, and persist them.
    pub fn commit(
        self,
        binding: &mut HostBinding,
        node_endpoint: EndpointId,
        node_pqc: &Blake3Digest,
        pairing_key: &[u8; 32],
    ) -> Result<()> {
        let endpoint_id = IrohEndpointId::from_bytes(node_endpoint.as_bytes());
        let pinned = binding.node_endpoint.as_ref();
        if binding.state == HostBindingState::Revoked
            || pinned.is_some_and(|pin| pin != &endpoint_id)
            || binding.node_pqc.as_ref().is_some_and(|pin| pin != node_pqc)
        {
            return Err(failure("host endpoint identity mismatch or revoked"));
        }
        let mut next = binding.clone();
        next.node_endpoint = Some(endpoint_id.clone());
        next.node_pqc = Some(node_pqc.clone());
        next.pairing_key = Some(Blake3Digest::from_bytes(pairing_key));
        next.state = HostBindingState::Paired;
        next.delivery_key = None;
        let records = self.records.lock();
        if records.revoked_since(&endpoint_id, self.began) {
            return Err(revoked());
        }
        if binding.state == HostBindingState::Paired {
            // Only a new pairing may replace the record of another one.
            self.refuse_other_pairing(&binding.nonce)?;
        }
        records.store(&next, self.path)?;
        assert_eq!(next.state, HostBindingState::Paired);
        assert!(next.node_pqc.is_some() && next.pairing_key.is_some());
        *binding = next;
        Ok(())
    }

    /// The caller holds the lock.
    fn refuse_other_pairing(self, nonce: &Blake3Digest) -> Result<()> {
        if load_node_record(self.path)?.is_some_and(|record| &record.nonce != nonce) {
            return Err(failure("the trust record is that of another pairing"));
        }
        Ok(())
    }

    /// Permanently revoke this host's own paired [`HostBinding`] and persist it. A binding that
    /// has been replaced meanwhile is left alone.
    pub fn revoke(self, binding: &mut HostBinding) -> Result<()> {
        if binding.state != HostBindingState::Paired {
            return Err(failure("revocation requires a paired host binding"));
        }
        let mut next = binding.clone();
        next.state = HostBindingState::Revoked;
        let records = self.records.lock();
        self.refuse_other_pairing(&binding.nonce)?;
        records.store(&next, self.path)?;
        *binding = next;
        assert_eq!(binding.state, HostBindingState::Revoked);
        Ok(())
    }
}

/// Paths of all records in `state_dir/bindings/<provider>/<64-hex>.json`. Files with other names,
/// such as those an interrupted write leaves, are no records.
pub fn node_record_paths(state_dir: &Path) -> Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for provider in entries(&state_dir.join(NODE_RECORDS_DIR))? {
        let provider = provider.path();
        // Follows a link, because records behind one count as well.
        let kind = fs::metadata(&provider).map_err(|e| unreadable(&provider, &e.into()))?;
        if !kind.is_dir() {
            continue;
        }
        for entry in entries(&provider)? {
            let path = entry.path();
            let digest = path.file_stem().and_then(|stem| stem.to_str());
            if path.extension().is_some_and(|kind| kind == "json")
                && digest.is_some_and(|name| Blake3Digest::new(name).is_ok())
            {
                paths.push(path);
            }
        }
    }
    Ok(paths)
}

fn entries(dir: &Path) -> Result<Vec<fs::DirEntry>> {
    let named = |e: io::Error| unreadable(dir, &e.into());
    match fs::read_dir(dir) {
        Ok(found) => found.map(|entry| entry.map_err(named)).collect(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(named(e)),
    }
}

fn unreadable(path: &Path, error: &Error) -> Error {
    let reason = format!("cannot read trust record {}: {error}", path.display());
    Error::Io(io::Error::other(reason))
}

/// Load the record at a path from [`node_record_paths`]. An error names the file.
pub fn load_node_record(path: &Path) -> Result<Option<HostBinding>> {
    load_host_binding(path).map_err(|e| unreadable(path, &e))
}

/// Endpoints that have a `revoked` record in `state_dir` and no `paired` one.
pub fn revoked_nodes(state_dir: &Path) -> Result<HashSet<EndpointId>> {
    let mut paired = HashSet::new();
    let mut revoked = HashSet::new();
    for path in node_record_paths(state_dir)? {
        let Some(record) = load_node_record(&path)? else {
            continue;
        };
        let Some(node) = &record.node_endpoint else {
            continue;
        };
        let node = parse_endpoint_id(node).map_err(|e| unreadable(&path, &e))?;
        match record.state {
            HostBindingState::Paired => paired.insert(node),
            HostBindingState::Revoked => revoked.insert(node),
            HostBindingState::Pending => false,
        };
    }
    revoked.retain(|node| !paired.contains(node));
    assert!(revoked.is_disjoint(&paired));
    Ok(revoked)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::HostIdentity;
    use kleya_core::PluginName;
    use kleya_ipc::NodeKind;

    fn pending(nonce: u8) -> Result<HostBinding> {
        Ok(HostBinding {
            node_kind: NodeKind::BareMetal,
            provider: PluginName::new("manual")?,
            scope: "lab".into(),
            host_id: "box-1".into(),
            nonce: Blake3Digest::from_bytes(&[nonce; 32]),
            delivery_key: Some("key".into()),
            controller: HostIdentity::generate_ephemeral()?.endpoint_id(),
            node_endpoint: None,
            node_pqc: None,
            pairing_key: None,
            enrollment: Enrollment::Secret,
            state: HostBindingState::Pending,
            revoke_acknowledged: false,
        })
    }

    #[test]
    fn paired_replaces_a_revoked_record_only_under_a_new_nonce() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("record.json");
        let node = HostIdentity::generate_ephemeral()?;
        let (peer, pqc) = (node.iroh_id(), node.pqc_digest());
        let records = TrustRecords::default();
        let record = records.at(&path);

        // Two handshakes hold the pending binding when a revocation comes between them.
        let start = pending(1)?;
        let (mut first, mut late, mut switched) = (start.clone(), start.clone(), start);
        record.commit(&mut first, peer, &pqc, &[7; 32])?;
        let mut rekeyed = first.clone();
        record.revoke(&mut first)?;
        let revoked = std::fs::read(&path)?;
        assert!(record.commit(&mut late, peer, &pqc, &[8; 32]).is_err());
        assert!(record.commit(&mut rekeyed, peer, &pqc, &[9; 32]).is_err());
        assert!(record.switch_to_manual(&mut switched).is_err());
        assert_eq!(late.state, HostBindingState::Pending);
        assert_eq!(switched.enrollment, Enrollment::Secret);
        assert_eq!(std::fs::read(&path)?, revoked);

        let mut again = pending(2)?;
        record.commit(&mut again, peer, &pqc, &[8; 32])?;
        assert_eq!(load_host_binding(&path)?, Some(again));
        Ok(())
    }

    #[test]
    fn nonce_stays_revoked_when_its_record_could_not_be_written() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("record.json");
        let node = HostIdentity::generate_ephemeral()?;
        let records = TrustRecords::default();
        let (mut one, mut two) = (pending(1)?, pending(2)?);
        records.lock().revoke_nonce(&one.nonce);
        let (peer, pqc) = (node.iroh_id(), node.pqc_digest());
        let record = records.at(&path);
        assert!(record.commit(&mut one, peer, &pqc, &[7; 32]).is_err());
        assert!(!path.exists());
        assert!(record.commit(&mut two, peer, &pqc, &[7; 32]).is_ok());
        Ok(())
    }

    /// A provider can give a new machine the name of an old one.
    #[test]
    fn revocation_outlasts_a_new_pairing_under_the_same_handle() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path().join(NODE_RECORDS_DIR).join("manual");
        crate::storage::private_dir(&dir)?;
        let path = dir.join(format!("{}.json", Blake3Digest::from_bytes(&[1; 32])));
        let (old, new) = (
            HostIdentity::generate_ephemeral()?,
            HostIdentity::generate_ephemeral()?,
        );
        let records = TrustRecords::default();
        let record = records.at(&path);
        let mut first = pending(1)?;
        record.commit(&mut first, old.iroh_id(), &old.pqc_digest(), &[7; 32])?;
        let mut stale = first.clone();
        record.revoke(&mut first)?;
        let mut second = pending(2)?;
        record.commit(&mut second, new.iroh_id(), &new.pqc_digest(), &[7; 32])?;

        // As after a restart, only the files tell what was revoked.
        let records = TrustRecords::default();
        let record = records.at(&path);
        assert_eq!(revoked_nodes(tmp.path())?, HashSet::from([old.iroh_id()]));
        let locked = records.lock();
        assert_eq!(locked.load(&path, &first.nonce)?, Some(first.clone()));
        first.revoke_acknowledged = true;
        locked.store(&first, &path)?;
        assert_eq!(locked.load(&path, &first.nonce)?, Some(first.clone()));
        drop(locked);
        for binding in [&mut pending(1)?, &mut stale] {
            let (peer, pqc) = (old.iroh_id(), old.pqc_digest());
            assert!(record.commit(binding, peer, &pqc, &[8; 32]).is_err());
        }
        assert_eq!(load_host_binding(&path)?, Some(second));
        Ok(())
    }

    #[test]
    fn record_of_another_pairing_is_replaced_only_by_a_new_one() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("binding.json");
        let node = HostIdentity::generate_ephemeral()?;
        let (peer, pqc) = (node.iroh_id(), node.pqc_digest());
        let records = TrustRecords::default();
        let record = records.at(&path);
        let mut held = pending(1)?;
        record.commit(&mut held, peer, &pqc, &[7; 32])?;
        // An operator puts a new binding in place while a session still uses the old one.
        let next = pending(2)?;
        save_host_binding(&next, &path)?;
        assert!(record.revoke(&mut held).is_err());
        assert!(record.commit(&mut held, peer, &pqc, &[8; 32]).is_err());
        assert_eq!(held.state, HostBindingState::Paired);
        assert_eq!(load_host_binding(&path)?, Some(next));
        Ok(())
    }

    #[test]
    fn handshake_that_overlaps_a_revocation_of_the_machine_commits_nothing() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("record.json");
        let (node, other) = (
            HostIdentity::generate_ephemeral()?,
            HostIdentity::generate_ephemeral()?,
        );
        let records = TrustRecords::default();
        let begun = records.at(&path);
        records.lock().revoke_node(&node.endpoint_id());
        let mut binding = pending(1)?;
        let (peer, pqc) = (node.iroh_id(), node.pqc_digest());
        assert!(begun.commit(&mut binding, peer, &pqc, &[7; 32]).is_err());
        assert!(!path.exists());
        // Another machine, and a handshake that begins later, are not concerned.
        let mut beside = pending(2)?;
        begun.commit(&mut beside, other.iroh_id(), &other.pqc_digest(), &[7; 32])?;
        let after = records.at(&path);
        after.commit(&mut binding, peer, &pqc, &[7; 32])?;
        assert_eq!(load_host_binding(&path)?, Some(binding));
        Ok(())
    }

    #[test]
    fn records_behind_a_linked_provider_directory_count() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let (bindings, moved) = (tmp.path().join(NODE_RECORDS_DIR), tmp.path().join("moved"));
        crate::storage::private_dir(&bindings)?;
        crate::storage::private_dir(&moved)?;
        let node = HostIdentity::generate_ephemeral()?;
        let records = TrustRecords::default();
        let path = moved.join(format!("{}.json", Blake3Digest::from_bytes(&[1; 32])));
        let record = records.at(&path);
        let mut binding = pending(1)?;
        record.commit(&mut binding, node.iroh_id(), &node.pqc_digest(), &[7; 32])?;
        record.revoke(&mut binding)?;
        std::os::unix::fs::symlink(&moved, bindings.join("manual"))?;
        assert_eq!(revoked_nodes(tmp.path())?, HashSet::from([node.iroh_id()]));
        Ok(())
    }

    #[test]
    fn revoked_nodes_have_a_revoked_record_and_no_paired_one() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        assert!(revoked_nodes(tmp.path())?.is_empty());
        let dir = tmp.path().join(NODE_RECORDS_DIR).join("manual");
        crate::storage::private_dir(&dir)?;
        let records = TrustRecords::default();
        let (gone, back) = (
            HostIdentity::generate_ephemeral()?,
            HostIdentity::generate_ephemeral()?,
        );
        for (name, node, revoke) in [(1, &gone, true), (2, &back, true), (3, &back, false)] {
            let path = dir.join(format!("{}.json", Blake3Digest::from_bytes(&[name; 32])));
            let mut binding = pending(name)?;
            let record = records.at(&path);
            record.commit(&mut binding, node.iroh_id(), &node.pqc_digest(), &[7; 32])?;
            if revoke {
                record.revoke(&mut binding)?;
            }
        }
        for stray in [".tmpAbC", "notes.json", "lock"] {
            std::fs::write(dir.join(stray), b"{")?;
        }
        std::fs::write(tmp.path().join(NODE_RECORDS_DIR).join("lock"), b"")?;
        assert_eq!(revoked_nodes(tmp.path())?, HashSet::from([gone.iroh_id()]));

        let broken = dir.join(format!("{}.json", "0".repeat(64)));
        std::fs::write(&broken, b"{")?;
        let error = revoked_nodes(tmp.path()).unwrap_err().to_string();
        assert!(error.contains(broken.to_str().unwrap()), "{error}");
        Ok(())
    }
}
