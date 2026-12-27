//! Owner-only local `HostBinding` trust store (`~/.config/kleya/bindings/`).

use kleya_core::{
    limits::NODE_RECORD_SETTLE_SECONDS, remote::FRAME_MAX, Error, IrohEndpointId, PluginName,
    Result,
};
use kleya_ipc::{ensure_private_dir, validate_host_id, HostBinding, HostBindingState};
use nix::libc::{O_NOCTTY, O_NOFOLLOW, O_NONBLOCK};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Read as _, Write as _},
    os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _},
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};
use zeroize::Zeroizing;

const ALIASES_FILE: &str = "aliases.json";
const LOCK_FILE: &str = "lock";
/// Begin of the name of a file that is not in its place yet.
pub(crate) const TEMPORARY_PREFIX: &str = ".kleya-tmp-";
/// Provider in the binding of a Node that was enrolled by hand.
const MANUAL_PROVIDER: &str = "manual";

/// Whether an ID of `provider` can mean the Node of `binding`. An ID is unique only at its own
/// provider, and a Node that was enrolled by hand names none.
pub(crate) fn can_be_of(binding: &HostBinding, provider: &PluginName) -> bool {
    binding.provider == *provider || is_manual(&binding.provider)
}

/// Whether `provider` stands for Nodes that were enrolled by hand, which none is known to have.
pub(crate) fn is_manual(provider: &PluginName) -> bool {
    provider.as_str() == MANUAL_PROVIDER
}

/// Whether a record that was written at `written` was old enough at `asked_at` for a provider that
/// did not know the Node then to be right. A time in the future is no age.
pub(crate) fn is_settled(written: SystemTime, asked_at: SystemTime) -> bool {
    let settled = Duration::from_secs(NODE_RECORD_SETTLE_SECONDS);
    asked_at
        .duration_since(written)
        .is_ok_and(|age| age >= settled)
}

/// Refuse a binding that this host has revoked.
pub(crate) fn refuse_revoked(binding: &HostBinding) -> Result<()> {
    if binding.state == HostBindingState::Revoked {
        return Err(Error::ConfigInvalid {
            reason: format!("node '{}' has been revoked on this host", binding.host_id),
        });
    }
    Ok(())
}

/// Refuse to enroll the machine behind `asked` as `handle` if `known`, which has that handle, is
/// paired with another one.
pub(crate) fn refuse_other_endpoint(
    handle: &str,
    known: &HostBinding,
    asked: Option<&IrohEndpointId>,
) -> Result<()> {
    match (asked, &known.node_endpoint) {
        (Some(asked), Some(paired)) if asked != paired => Err(Error::ConfigInvalid {
            reason: format!(
                "'{handle}' is paired with another endpoint on this host. Choose another handle"
            ),
        }),
        _ => Ok(()),
    }
}

/// Private local store for [`HostBinding`] records and handle aliases.
#[derive(Debug, Clone)]
pub struct BindingStore {
    dir: PathBuf,
}

impl BindingStore {
    /// Open or create the default binding store under `$HOME/.config/kleya/bindings`
    /// (or `$KLEYA_BINDINGS_DIR` when explicitly set for tests).
    pub fn open_default() -> Result<Self> {
        Self::open_at(Self::default_dir()?)
    }

    /// Open the default binding store if there is one. Creates nothing.
    pub(crate) fn open_existing() -> Result<Option<Self>> {
        let dir = Self::default_dir()?;
        if dir.try_exists()? {
            return Self::open_at(dir).map(Some);
        }
        Ok(None)
    }

    fn default_dir() -> Result<PathBuf> {
        let dir = if let Some(override_dir) =
            std::env::var_os("KLEYA_BINDINGS_DIR").filter(|v| !v.is_empty())
        {
            PathBuf::from(override_dir)
        } else {
            let home = std::env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .ok_or_else(|| Error::ConfigInvalid {
                    reason: "HOME must be set to an absolute path".into(),
                })?;
            home.join(".config/kleya/bindings")
        };
        Ok(dir)
    }

    /// Open or create a binding store at `dir` (owner-only `0700`).
    pub fn open_at(dir: PathBuf) -> Result<Self> {
        ensure_private_dir(&dir)?;
        Ok(Self { dir })
    }

    fn binding_path(&self, host_id: &str) -> Result<PathBuf> {
        validate_host_id(host_id)?;
        Ok(self.dir.join(format!("{host_id}.json")))
    }

    /// Wait for the exclusive lock on writes to this store. Closing the file releases it.
    fn lock(&self) -> Result<File> {
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(O_NOFOLLOW)
            .open(self.dir.join(LOCK_FILE))?;
        file.lock()?;
        Ok(file)
    }

    /// Write `binding`, unless that would restore a revoked `nonce`. The caller holds the lock.
    fn write(&self, binding: &HostBinding) -> Result<()> {
        binding.validate()?;
        let path = self.binding_path(&binding.host_id)?;
        let mut next = binding.clone();
        let revoked = self
            .read_by_id(&binding.host_id)?
            .filter(|old| old.nonce == next.nonce && old.state == HostBindingState::Revoked);
        if let Some(old) = revoked {
            if next.state != HostBindingState::Revoked {
                return refuse_revoked(&old);
            }
            next.revoke_acknowledged |= old.revoke_acknowledged;
        }
        let raw = serde_json::to_vec_pretty(&next).map_err(std::io::Error::other)?;
        write_private_atomic(&self.dir, &path, &Zeroizing::new(raw))
    }

    /// Persist a validated [`HostBinding`] atomically with `0600` permissions,
    /// optionally recording a human-friendly alias handle. A `revoked` binding is never replaced
    /// with another state under the same `nonce`.
    ///
    /// Returns `false` if the binding is stored without `alias`, because that means another Node
    /// of this host. A name does not move as long as the record of its Node is there.
    pub fn save(&self, binding: &HostBinding, alias: Option<&str>) -> Result<bool> {
        let _lock = self.lock()?;
        self.write_named(binding, alias)
    }

    /// [`Self::save`] for a Node that was just enrolled as `handle`, which another command can
    /// have given to another Node since it was looked up.
    ///
    /// Then nothing is stored if the record would take the place or the name of that Node. The
    /// record of a launched Node is stored without the name, and this returns `false`.
    pub(crate) fn save_enrolled(&self, paired: &HostBinding, handle: &str) -> Result<bool> {
        assert_eq!(paired.state, HostBindingState::Paired);
        let _lock = self.lock()?;
        let id = &paired.host_id;
        if let Some(known) = self.read_by_id(id)? {
            refuse_other_endpoint(handle, &known, paired.node_endpoint.as_ref())?;
        }
        let known = self.host_ids()?;
        let owner = self.load_aliases()?.remove(handle);
        let is_named = owner.is_some_and(|owner| owner != *id && known.contains(&owner));
        // An ID comes before a name, so that this record would hide the other Node.
        if handle == id && is_named {
            return Err(Error::ConfigInvalid {
                reason: format!(
                    "'{handle}' became the name of another Node on this host meanwhile. Choose \
                     another handle"
                ),
            });
        }
        self.write_named(paired, Some(handle))
    }

    /// Write `binding`, and give it the name `alias` unless that means another Node. The caller
    /// holds the lock.
    fn write_named(&self, binding: &HostBinding, alias: Option<&str>) -> Result<bool> {
        self.write(binding)?;
        let id = &binding.host_id;
        let Some(name) = alias.filter(|name| !name.is_empty() && name != id) else {
            return Ok(true);
        };
        let mut aliases = self.load_aliases()?;
        // Also a record that cannot be read keeps its name.
        let known = self.host_ids()?;
        let owner = aliases.get(name).filter(|owner| *owner != id);
        if known
            .iter()
            .any(|known| known == name || Some(known) == owner)
        {
            return Ok(false);
        }
        aliases.insert(name.to_owned(), id.clone());
        self.save_aliases(&aliases)?;
        Ok(true)
    }

    /// The first name that was given to the Node `host_id`, if any.
    pub fn name_of(&self, host_id: &str) -> Result<Option<String>> {
        let mut aliases = self.load_aliases()?.into_iter();
        let found = aliases.find(|(_, id)| id == host_id);
        Ok(found.map(|(name, _)| name))
    }

    /// Mark every paired binding of the machine behind `binding` as revoked. Goes on after a
    /// failure and returns the first one. Changes nothing for a binding that was never paired.
    pub fn revoke_machine(&self, binding: &HostBinding) -> Result<()> {
        if binding.node_endpoint.is_none() {
            return Ok(());
        }
        let _lock = self.lock()?;
        let mut outcome = Ok(());
        for host_id in self.host_ids()? {
            let marked = self.read_by_id(&host_id).and_then(|found| match found {
                Some(mut found)
                    if found.state == HostBindingState::Paired
                        && found.node_endpoint == binding.node_endpoint =>
                {
                    found.state = HostBindingState::Revoked;
                    self.write(&found)
                }
                _ => Ok(()),
            });
            outcome = outcome.and(marked);
        }
        outcome
    }

    /// Host IDs of all bindings, readable or not.
    fn host_ids(&self) -> Result<Vec<String>> {
        let mut host_ids = Vec::new();
        for entry in fs::read_dir(&self.dir)? {
            let name = entry?.file_name();
            let host_id = name.to_str().and_then(|name| name.strip_suffix(".json"));
            let host_id = host_id.filter(|id| validate_host_id(id).is_ok());
            if name != ALIASES_FILE {
                host_ids.extend(host_id.map(str::to_owned));
            }
        }
        host_ids.sort();
        Ok(host_ids)
    }

    /// Every binding by its host ID, also those that cannot be read.
    pub(crate) fn every(&self) -> Result<Vec<(String, Result<HostBinding>)>> {
        let mut bindings = Vec::new();
        for host_id in self.host_ids()? {
            if let Some(binding) = self.read_by_id(&host_id).transpose() {
                bindings.push((host_id, binding));
            }
        }
        Ok(bindings)
    }

    /// The host IDs of the Nodes by the names that were given to them.
    pub(crate) fn aliases(&self) -> Result<BTreeMap<String, String>> {
        self.load_aliases()
    }

    /// Every binding that can be read. The others are named in a warning, because a damaged one
    /// must not stand in the way of a command about another Node.
    pub fn list(&self) -> Result<Vec<HostBinding>> {
        let mut bindings = Vec::new();
        for host_id in self.host_ids()? {
            match self.read_by_id(&host_id) {
                Ok(binding) => bindings.extend(binding),
                Err(err) => tracing::warn!(%host_id, error = %err, "binding is ignored"),
            }
        }
        Ok(bindings)
    }

    /// Load a [`HostBinding`] by exact `host_id` or friendly alias for a command that needs this
    /// host to trust the Node.
    pub fn resolve_trusted(&self, handle: &str) -> Result<HostBinding> {
        let binding = self
            .resolve(handle)?
            .ok_or_else(|| Error::InstanceNotFound {
                name: handle.to_owned(),
                region: "local-bindings".into(),
            })?;
        refuse_revoked(&binding)?;
        Ok(binding)
    }

    /// Load a [`HostBinding`] by exact `host_id` or friendly alias.
    pub fn resolve(&self, handle: &str) -> Result<Option<HostBinding>> {
        if validate_host_id(handle).is_ok() {
            if let Some(b) = self.read_by_id(handle)? {
                return Ok(Some(b));
            }
        }
        let aliases = self.load_aliases()?;
        if let Some(host_id) = aliases.get(handle) {
            return self.read_by_id(host_id);
        }
        Ok(None)
    }

    /// The name that [`Self::name_of`] gives, if the Node is one of `provider`.
    pub fn name_at(&self, provider: &str, host_id: &str) -> Result<Option<String>> {
        let known = self.of_machine(host_id)?;
        if known.is_none_or(|binding| binding.provider.as_str() != provider) {
            return Ok(None);
        }
        self.name_of(host_id)
    }

    /// Load the [`HostBinding`] of the machine that a provider knows by `id`, and never that of
    /// another one that has this text as its name on this host.
    pub(crate) fn of_machine(&self, id: &str) -> Result<Option<HostBinding>> {
        // An ID that no binding can have is not one of this host.
        if validate_host_id(id).is_err() {
            return Ok(None);
        }
        self.read_by_id(id)
    }

    /// Load a [`HostBinding`] by exact `host_id`.
    pub fn read_by_id(&self, host_id: &str) -> Result<Option<HostBinding>> {
        let path = self.binding_path(host_id)?;
        if !path.exists() {
            return Ok(None);
        }
        let bytes = read_private_secret_file(&path, FRAME_MAX)?;
        let binding: HostBinding =
            serde_json::from_slice(&bytes).map_err(|e| Error::ConfigInvalid {
                reason: format!("corrupt host binding '{}': {e}", path.display()),
            })?;
        binding.validate()?;
        // A file system that ignores case, as on macOS, also opens `dev.json` for `DEV`.
        Ok((binding.host_id == host_id).then_some(binding))
    }

    /// Remove a [`HostBinding`] and any aliases pointing to it.
    pub fn remove(&self, host_id: &str) -> Result<bool> {
        let _lock = self.lock()?;
        self.forget(host_id)
    }

    /// Remove `record` and its names, unless it has changed since it was read or was not
    /// [settled](is_settled) at `asked_at`. Returns whether it is removed.
    pub(crate) fn remove_settled(
        &self,
        record: &HostBinding,
        asked_at: SystemTime,
    ) -> Result<bool> {
        let _lock = self.lock()?;
        let id = &record.host_id;
        let is_same = self.of_machine(id)?.as_ref() == Some(record);
        let written = self.written_at(id)?;
        if !is_same || !written.is_some_and(|written| is_settled(written, asked_at)) {
            return Ok(false);
        }
        self.forget(id)
    }

    /// When the record of `host_id` was written last, if there is one.
    pub(crate) fn written_at(&self, host_id: &str) -> Result<Option<SystemTime>> {
        match fs::symlink_metadata(self.binding_path(host_id)?) {
            Ok(found) => Ok(Some(found.modified()?)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err.into()),
        }
    }

    /// Remove the record of `host_id` and its names. The caller holds the lock.
    fn forget(&self, host_id: &str) -> Result<bool> {
        // Names that cannot be read are found before anything is removed.
        let mut aliases = self.load_aliases()?;
        // By the names as they are written: a file system that ignores case, as on macOS, would
        // also remove `dev.json` for `DEV`.
        let existed = self.host_ids()?.iter().any(|known| known == host_id);
        if existed {
            fs::remove_file(self.binding_path(host_id)?)?;
        }
        let before = aliases.len();
        aliases.retain(|_, v| v != host_id);
        if aliases.len() != before {
            self.save_aliases(&aliases)?;
        }
        Ok(existed)
    }

    fn load_aliases(&self) -> Result<BTreeMap<String, String>> {
        let path = self.dir.join(ALIASES_FILE);
        if !path.exists() {
            return Ok(BTreeMap::new());
        }
        let bytes = read_bounded_file(&path, FRAME_MAX)?;
        serde_json::from_slice(&bytes).map_err(|e| Error::ConfigInvalid {
            reason: format!("corrupt binding aliases: {e}"),
        })
    }

    fn save_aliases(&self, aliases: &BTreeMap<String, String>) -> Result<()> {
        let path = self.dir.join(ALIASES_FILE);
        let bytes =
            serde_json::to_vec_pretty(aliases).map_err(|e| Error::Io(std::io::Error::other(e)))?;
        write_private_atomic(&self.dir, &path, &bytes)
    }
}

/// Read a regular file with `O_NONBLOCK | O_NOCTTY`, enforcing `max_bytes` before allocation.
pub(crate) fn read_bounded_file(path: &Path, max_bytes: usize) -> Result<Vec<u8>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(O_NONBLOCK | O_NOCTTY)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(Error::ConfigInvalid {
            reason: format!("'{}' is not a regular file", path.display()),
        });
    }
    let max_u64 = max_bytes as u64;
    if meta.len() > max_u64 {
        return Err(Error::ConfigInvalid {
            reason: format!(
                "file '{}' ({} bytes) exceeds {max_bytes}-byte limit",
                path.display(),
                meta.len()
            ),
        });
    }
    let cap = usize::try_from(meta.len()).unwrap_or(0);
    let mut buf = Vec::with_capacity(cap);
    file.take(max_u64 + 1).read_to_end(&mut buf)?;
    if buf.len() > max_bytes {
        return Err(Error::ConfigInvalid {
            reason: format!("file '{}' exceeds {max_bytes}-byte limit", path.display()),
        });
    }
    Ok(buf)
}

/// Read an owner-only (`0600`/`0400`) non-symlink secret file into [`Zeroizing`] memory.
pub(crate) fn read_private_secret_file(
    path: &Path,
    max_bytes: usize,
) -> Result<Zeroizing<Vec<u8>>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(O_NONBLOCK | O_NOCTTY | O_NOFOLLOW)
        .open(path)?;
    let meta = file.metadata()?;
    let euid = rustix::process::geteuid().as_raw();
    if !meta.is_file() || meta.uid() != euid || (meta.mode() & 0o077 != 0) {
        return Err(Error::ConfigInvalid {
            reason: format!(
                "secret file '{}' must be an owner-only (0600) regular file",
                path.display()
            ),
        });
    }
    let max_u64 = max_bytes as u64;
    if meta.len() > max_u64 {
        return Err(Error::ConfigInvalid {
            reason: format!(
                "secret file '{}' exceeds {max_bytes}-byte limit",
                path.display()
            ),
        });
    }
    let cap = usize::try_from(meta.len()).unwrap_or(0);
    let mut buf = Zeroizing::new(Vec::with_capacity(cap));
    file.take(max_u64 + 1).read_to_end(&mut buf)?;
    if buf.len() > max_bytes {
        return Err(Error::ConfigInvalid {
            reason: format!(
                "secret file '{}' exceeds {max_bytes}-byte limit",
                path.display()
            ),
        });
    }
    Ok(buf)
}

/// Write `dest` in `dir` whole, with mode `0600`. Replaces a file that has the name.
pub(crate) fn write_private_atomic(dir: &Path, dest: &Path, bytes: &[u8]) -> Result<()> {
    let staged = stage_private(dir, dest, bytes)?;
    staged.persist(dest).map_err(|e| Error::Io(e.error))?;
    File::open(dir)?.sync_all()?;
    Ok(())
}

/// Write `dest` in `dir` whole, with mode `0600`, unless something has the name.
///
/// Then the error is `Io` of the kind `AlreadyExists`, also for a symbolic link that leads nowhere.
/// After every other error the name is free again.
pub(crate) fn create_private(dir: &Path, dest: &Path, bytes: &[u8]) -> Result<()> {
    place_private(dir, dest, bytes)?;
    sync_entry(dir).map_err(|e| {
        // This call has created the file, and nobody has been told that it is there.
        let _ = fs::remove_file(dest);
        Error::Io(e)
    })
}

/// [`create_private`] without its last step: a crash of the host can take the name away again
/// until [`sync_entry`] has succeeded for `dir`.
pub(crate) fn place_private(dir: &Path, dest: &Path, bytes: &[u8]) -> Result<()> {
    let staged = stage_private(dir, dest, bytes)?;
    match staged.persist_noclobber(dest) {
        Ok(_) => {}
        // On macOS some file systems, for example NFS, cannot rename without replacing.
        Err(e) if e.error.kind() == ErrorKind::Unsupported => link_new(e.file.path(), dest)?,
        Err(e) => return Err(Error::Io(e.error)),
    }
    Ok(())
}

/// Write a file, or the names in a directory, to the disk.
pub(crate) fn sync_entry(path: &Path) -> std::io::Result<()> {
    File::open(path)?.sync_all()
}

/// Give the file `staged` the second name `dest`, unless something has it.
fn link_new(staged: &Path, dest: &Path) -> Result<()> {
    debug_assert_eq!(staged.parent(), dest.parent());
    Ok(fs::hard_link(staged, dest)?)
}

/// Write `bytes` to the disk under a temporary name in the directory of `dest`.
fn stage_private(dir: &Path, dest: &Path, bytes: &[u8]) -> Result<tempfile::NamedTempFile> {
    debug_assert_eq!(dest.parent(), Some(dir));
    let mut staged = tempfile::Builder::new()
        .prefix(TEMPORARY_PREFIX)
        .tempfile_in(dir)?;
    fs::set_permissions(staged.path(), fs::Permissions::from_mode(0o600))?;
    staged.write_all(bytes)?;
    staged.as_file().sync_all()?;
    Ok(staged)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use kleya_core::{remote::Enrollment, Blake3Digest, IrohEndpointId, PluginName};
    use kleya_ipc::NodeKind;

    fn paired(host_id: &str, endpoint: char) -> Result<HostBinding> {
        Ok(HostBinding {
            node_kind: NodeKind::BareMetal,
            provider: PluginName::new("manual")?,
            scope: "local".into(),
            host_id: host_id.into(),
            nonce: Blake3Digest::new("1".repeat(64))?,
            delivery_key: None,
            controller: IrohEndpointId::new("a".repeat(64))?,
            node_endpoint: Some(IrohEndpointId::new(endpoint.to_string().repeat(64))?),
            node_pqc: Some(Blake3Digest::new("c".repeat(64))?),
            pairing_key: Some(Blake3Digest::new("d".repeat(64))?),
            enrollment: Enrollment::Fingerprint,
            state: HostBindingState::Paired,
            revoke_acknowledged: false,
        })
    }

    #[test]
    fn a_name_belongs_to_the_provider_of_the_binding() -> Result<()> {
        let tmp = tempfile::tempdir_in("/tmp")?;
        let store = BindingStore::open_at(tmp.path().join("bindings"))?;
        let binding = paired("box-1", 'b')?;
        store.save(&binding, None)?;
        assert_eq!(store.name_at("manual", "box-1")?, None);
        store.save(&binding, Some("zoo"))?;
        store.save(&binding, Some("attic"))?;
        assert_eq!(store.name_at("manual", "box-1")?.as_deref(), Some("attic"));
        assert_eq!(store.name_at("aws", "box-1")?, None);
        for unknown in ["box-2", "", "../aliases", "a/b"] {
            assert_eq!(store.name_at("manual", unknown)?, None, "{unknown}");
        }
        Ok(())
    }

    #[test]
    fn save_never_restores_a_revoked_nonce() -> Result<()> {
        let tmp = tempfile::tempdir_in("/tmp")?;
        let store = BindingStore::open_at(tmp.path().join("bindings"))?;
        let before = paired("box-1", 'b')?;
        store.save(&before, Some("box"))?;
        assert_eq!(store.resolve_trusted("box")?, before);
        let mut revoked = before.clone();
        revoked.state = HostBindingState::Revoked;
        revoked.revoke_acknowledged = true;
        store.save(&revoked, None)?;

        let refused = store.save(&before, Some("other"));
        assert!(matches!(refused, Err(Error::ConfigInvalid { .. })));
        assert!(store.resolve("other")?.is_none());
        assert!(matches!(
            store.resolve_trusted("box"),
            Err(Error::ConfigInvalid { .. })
        ));
        let mut unaware = revoked.clone();
        unaware.revoke_acknowledged = false;
        store.save(&unaware, None)?;
        assert_eq!(store.resolve("box")?, Some(revoked));

        let mut again = before;
        again.nonce = Blake3Digest::new("2".repeat(64))?;
        store.save(&again, None)?;
        assert_eq!(store.resolve_trusted("box")?, again);
        Ok(())
    }

    #[test]
    fn revoking_a_machine_covers_all_its_handles_and_no_other() -> Result<()> {
        let tmp = tempfile::tempdir_in("/tmp")?;
        let dir = tmp.path().join("bindings");
        let store = BindingStore::open_at(dir.clone())?;
        for (host_id, endpoint) in [("one", 'b'), ("two", 'b'), ("other", 'e')] {
            store.save(
                &paired(host_id, endpoint)?,
                Some(&format!("alias-{host_id}")),
            )?;
        }
        store.revoke_machine(&paired("one", 'b')?)?;
        let state = |id| Ok::<_, Error>(store.read_by_id(id)?.map(|b| b.state));
        assert_eq!(state("one")?, Some(HostBindingState::Revoked));
        assert_eq!(state("two")?, Some(HostBindingState::Revoked));
        assert_eq!(state("other")?, Some(HostBindingState::Paired));

        // A file that cannot be read is reported, and the others are revoked all the same.
        fs::write(dir.join("broken.json"), b"{")?;
        assert!(store.revoke_machine(&paired("other", 'e')?).is_err());
        assert_eq!(state("other")?, Some(HostBindingState::Revoked));
        Ok(())
    }

    /// It was read, and then somebody paired the Node or launched another one.
    #[test]
    fn a_record_that_has_changed_or_is_new_is_not_removed() -> Result<()> {
        let tmp = tempfile::tempdir_in("/tmp")?;
        let dir = tmp.path().join("bindings");
        let store = BindingStore::open_at(dir.clone())?;
        let record = paired("one", 'b')?;
        let asked_at = SystemTime::now();
        let write = |record: &HostBinding, age: u64| -> Result<()> {
            store.save(record, Some("dev"))?;
            let file = File::options().write(true).open(dir.join("one.json"))?;
            Ok(file.set_modified(asked_at - Duration::from_secs(age))?)
        };
        let mut other = record.clone();
        other.nonce = Blake3Digest::new("2".repeat(64))?;
        for (stored, age) in [(&other, 3_600), (&record, NODE_RECORD_SETTLE_SECONDS - 1)] {
            write(stored, age)?;
            let before = fs::read(dir.join("one.json"))?;
            assert!(!store.remove_settled(&record, asked_at)?);
            assert_eq!(fs::read(dir.join("one.json"))?, before);
            assert!(store.resolve("dev")?.is_some());
        }
        write(&record, NODE_RECORD_SETTLE_SECONDS)?;
        assert!(store.remove_settled(&record, asked_at)?);
        assert!(store.resolve("dev")?.is_none() && store.resolve("one")?.is_none());
        // Another command was faster.
        assert!(!store.remove_settled(&record, asked_at)?);
        Ok(())
    }

    #[test]
    fn a_name_does_not_move_while_the_record_of_its_node_is_there() -> Result<()> {
        let tmp = tempfile::tempdir_in("/tmp")?;
        let dir = tmp.path().join("bindings");
        let store = BindingStore::open_at(dir.clone())?;
        let (one, two) = (paired("one", 'b')?, paired("two", 'c')?);
        assert!(store.save(&one, Some("dev"))?);
        // A second time is the same, and `one` is its name anyway.
        assert!(store.save(&one, Some("dev"))? && store.save(&one, Some("one"))?);
        for taken in ["dev", "one"] {
            assert!(!store.save(&two, Some(taken))?, "{taken}");
            assert_eq!(store.resolve(taken)?.as_ref(), Some(&one));
        }
        assert_eq!(store.resolve("two")?.as_ref(), Some(&two));
        assert_eq!(store.name_of("two")?, None);
        // Another case is another name, also where files ignore it.
        assert!(store.save(&two, Some("Dev"))? && store.save(&two, Some("ONE"))?);

        fs::write(dir.join("one.json"), b"{")?;
        assert!(!store.save(&two, Some("dev"))?, "it may still run");
        // By hand, which leaves the name.
        fs::remove_file(dir.join("one.json"))?;
        assert!(store.save(&two, Some("dev"))?);
        assert_eq!(store.resolve("dev")?, Some(two));
        Ok(())
    }

    #[test]
    fn of_two_launches_at_one_time_one_gets_the_name() -> Result<()> {
        let tmp = tempfile::tempdir_in("/tmp")?;
        let dir = tmp.path().join("bindings");
        let writers: Vec<_> = (0..8)
            .map(|n| {
                let (dir, id) = (dir.clone(), format!("n-{n}"));
                std::thread::spawn(move || {
                    let store = BindingStore::open_at(dir)?;
                    store.save(&paired(&id, 'b')?, Some("dev"))
                })
            })
            .collect();
        let mut named = Vec::new();
        for (n, writer) in writers.into_iter().enumerate() {
            let Ok(saved) = writer.join() else {
                return Err(std::io::Error::other("a writer panicked").into());
            };
            if saved? {
                named.push(format!("n-{n}"));
            }
        }
        let store = BindingStore::open_at(dir)?;
        assert_eq!(store.list()?.len(), 8, "no record is lost");
        let owner = store.resolve("dev")?.map(|record| record.host_id);
        assert_eq!(named, owner.into_iter().collect::<Vec<_>>());
        Ok(())
    }

    /// Each has looked before the other one was there.
    #[test]
    fn of_two_enrollments_with_one_handle_the_first_stays() -> Result<()> {
        let tmp = tempfile::tempdir_in("/tmp")?;
        let store = BindingStore::open_at(tmp.path().join("bindings"))?;
        let (first, second) = (paired("mac", 'b')?, paired("mac", 'c')?);
        assert!(store.save_enrolled(&first, "mac")?);
        let refused = store.save_enrolled(&second, "mac");
        assert!(matches!(refused, Err(Error::ConfigInvalid { .. })));
        assert_eq!(store.resolve("mac")?.as_ref(), Some(&first));
        // The same Node can be enrolled again.
        assert!(store.save_enrolled(&first, "mac")?);

        // A launch was faster.
        let launched = paired("n-1", 'd')?;
        assert!(store.save(&launched, Some("dev"))?);
        let refused = store.save_enrolled(&paired("dev", 'e')?, "dev");
        assert!(matches!(refused, Err(Error::ConfigInvalid { .. })));
        assert_eq!(store.resolve("dev")?.as_ref(), Some(&launched));
        assert_eq!(store.read_by_id("dev")?, None);

        // The record of a machine that costs money is kept in any case.
        let other = paired("n-2", 'f')?;
        assert!(!store.save_enrolled(&other, "dev")?);
        assert_eq!(store.resolve("n-2")?, Some(other));
        assert_eq!(store.resolve("dev")?, Some(launched));

        // Somebody has deleted the file of the Node that had the name.
        fs::remove_file(tmp.path().join("bindings/n-1.json"))?;
        let third = paired("dev", 'e')?;
        assert!(store.save_enrolled(&third, "dev")?);
        assert_eq!(store.resolve("dev")?, Some(third));
        Ok(())
    }

    #[test]
    fn names_that_cannot_be_read_keep_the_record() -> Result<()> {
        let tmp = tempfile::tempdir_in("/tmp")?;
        let dir = tmp.path().join("bindings");
        let store = BindingStore::open_at(dir.clone())?;
        store.save(&paired("one", 'b')?, None)?;
        fs::write(dir.join(ALIASES_FILE), b"{")?;
        assert!(store.remove("one").is_err());
        assert!(store.read_by_id("one")?.is_some());
        Ok(())
    }

    #[test]
    fn writers_wait_for_the_store_lock() -> Result<()> {
        let tmp = tempfile::tempdir_in("/tmp")?;
        let store = BindingStore::open_at(tmp.path().join("bindings"))?;
        let held = store.lock()?;
        let (sender, saved) = std::sync::mpsc::channel();
        let (writer, binding) = (store.clone(), paired("one", 'b')?);
        let thread = std::thread::spawn(move || sender.send(writer.save(&binding, None).is_ok()));
        let wait = std::time::Duration::from_millis(200);
        assert!(saved.recv_timeout(wait).is_err());
        assert!(store.read_by_id("one")?.is_none());
        drop(held);
        assert!(saved.recv().unwrap());
        thread.join().unwrap().unwrap();
        assert!(store.read_by_id("one")?.is_some());
        Ok(())
    }

    #[test]
    fn only_the_replacing_writer_takes_a_name_that_is_in_use() -> Result<()> {
        let tmp = tempfile::tempdir_in("/tmp")?;
        let (dir, dest) = (tmp.path(), tmp.path().join("file"));
        create_private(dir, &dest, b"first")?;
        assert_eq!(fs::metadata(&dest)?.mode() & 0o777, 0o600);
        let refused = create_private(dir, &dest, b"second").unwrap_err();
        assert!(
            matches!(&refused, Error::Io(e) if e.kind() == ErrorKind::AlreadyExists),
            "{refused}"
        );
        assert_eq!(fs::read(&dest)?, b"first");
        write_private_atomic(dir, &dest, b"second")?;
        assert_eq!(fs::read(&dest)?, b"second");

        let link = dir.join("link");
        std::os::unix::fs::symlink(dir.join("nowhere"), &link)?;
        assert!(create_private(dir, &link, b"third").is_err());
        assert!(fs::symlink_metadata(&link)?.is_symlink());
        for taken in [&dest, &link] {
            let staged = stage_private(dir, taken, b"fourth")?;
            let refused = link_new(staged.path(), taken).unwrap_err();
            assert!(
                matches!(&refused, Error::Io(e) if e.kind() == ErrorKind::AlreadyExists),
                "{refused}"
            );
        }
        // Neither writer leaves its temporary file behind.
        assert_eq!(fs::read_dir(dir)?.count(), 2);
        Ok(())
    }

    #[test]
    fn a_handle_in_another_case_is_another_handle() -> Result<()> {
        let tmp = tempfile::tempdir_in("/tmp")?;
        let dir = tmp.path().join("bindings");
        let store = BindingStore::open_at(dir.clone())?;
        store.save(&paired("dev", 'b')?, Some("box"))?;
        // What a file system that ignores case shows.
        if !dir.join("DEV.json").exists() {
            fs::copy(dir.join("dev.json"), dir.join("DEV.json"))?;
        }
        for other in ["DEV", "Box", "box ", "bo*"] {
            assert!(store.resolve(other)?.is_none(), "{other}");
        }
        assert!(store.resolve("dev")?.is_some() && store.resolve("box")?.is_some());
        Ok(())
    }

    #[test]
    fn binding_store_roundtrips_and_resolves_alias() -> Result<()> {
        let tmp = tempfile::tempdir_in("/tmp")?;
        let store = BindingStore::open_at(tmp.path().join("bindings"))?;
        let binding = paired("mac-studio-1", 'b')?;
        store.save(&binding, Some("studio"))?;
        assert_eq!(store.resolve("mac-studio-1")?, Some(binding.clone()));
        assert_eq!(store.resolve("studio")?, Some(binding));
        assert!(store.remove("mac-studio-1")?);
        assert!(store.resolve("studio")?.is_none());
        for unknown in ["mac-studio-1", "zone/7", ""] {
            assert!(!store.remove(unknown)?, "{unknown}");
        }
        Ok(())
    }
}
