//! Owner-only local `HostBinding` trust store (`~/.config/kleya/bindings/`).

use kleya_core::{remote::FRAME_MAX, Error, Result};
use kleya_ipc::{ensure_private_dir, validate_host_id, HostBinding};
use nix::libc::{O_NOCTTY, O_NOFOLLOW, O_NONBLOCK};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{Read as _, Write as _},
    os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _},
    path::{Path, PathBuf},
};
use zeroize::Zeroizing;

const ALIASES_FILE: &str = "aliases.json";

/// Private local store for [`HostBinding`] records and handle aliases.
#[derive(Debug, Clone)]
pub struct BindingStore {
    dir: PathBuf,
}

impl BindingStore {
    /// Open or create the default binding store under `$HOME/.config/kleya/bindings`
    /// (or `$KLEYA_BINDINGS_DIR` when explicitly set for tests).
    pub fn open_default() -> Result<Self> {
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
        Self::open_at(dir)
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

    /// Persist a validated [`HostBinding`] atomically with `0600` permissions,
    /// optionally recording a human-friendly alias handle.
    pub fn save(&self, binding: &HostBinding, alias: Option<&str>) -> Result<()> {
        binding.validate()?;
        let path = self.binding_path(&binding.host_id)?;
        let raw = serde_json::to_vec_pretty(binding).map_err(std::io::Error::other)?;
        let bytes = Zeroizing::new(raw);
        write_private_atomic(&self.dir, &path, &bytes)?;
        if let Some(name) = alias {
            if !name.is_empty() && name != binding.host_id {
                let mut aliases = self.load_aliases()?;
                aliases.insert(name.to_owned(), binding.host_id.clone());
                self.save_aliases(&aliases)?;
            }
        }
        Ok(())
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
        Ok(Some(binding))
    }

    /// Remove a [`HostBinding`] and any aliases pointing to it.
    pub fn remove(&self, host_id: &str) -> Result<bool> {
        let path = self.binding_path(host_id)?;
        let existed = if path.exists() {
            fs::remove_file(&path)?;
            true
        } else {
            false
        };
        let mut aliases = self.load_aliases()?;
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

pub(crate) fn write_private_atomic(dir: &Path, dest: &Path, bytes: &[u8]) -> Result<()> {
    let mut tmp = tempfile::Builder::new()
        .prefix(".kleya-tmp-")
        .tempfile_in(dir)?;
    fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o600))?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist(dest).map_err(|e| Error::Io(e.error))?;
    File::open(dir)?.sync_all()?;
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use kleya_core::{remote::Enrollment, Blake3Digest, IrohEndpointId, PluginName};
    use kleya_ipc::{HostBindingState, NodeKind};

    #[test]
    fn binding_store_roundtrips_and_resolves_alias() -> Result<()> {
        let tmp = tempfile::tempdir_in("/tmp")?;
        let store = BindingStore::open_at(tmp.path().join("bindings"))?;
        let binding = HostBinding {
            node_kind: NodeKind::BareMetal,
            provider: PluginName::new("manual")?,
            scope: "local".into(),
            host_id: "mac-studio-1".into(),
            nonce: Blake3Digest::new("1".repeat(64))?,
            delivery_key: None,
            controller: IrohEndpointId::new("a".repeat(64))?,
            node_endpoint: Some(IrohEndpointId::new("b".repeat(64))?),
            node_pqc: Some(Blake3Digest::new("c".repeat(64))?),
            pairing_key: Some(Blake3Digest::new("d".repeat(64))?),
            enrollment: Enrollment::Fingerprint,
            state: HostBindingState::Paired,
        };
        store.save(&binding, Some("studio"))?;
        assert_eq!(store.resolve("mac-studio-1")?, Some(binding.clone()));
        assert_eq!(store.resolve("studio")?, Some(binding));
        assert!(store.remove("mac-studio-1")?);
        assert!(store.resolve("studio")?.is_none());
        Ok(())
    }
}
