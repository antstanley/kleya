//! Owner-only `0700` runtime directory resolution and `SUN_LEN` fallback.

use crate::protocol::validate_instance_id;
use kleya_core::{CapabilityName, Error, Result};
use std::{
    fs::{self, DirBuilder},
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
};

/// Control RPC socket name for `kleyad`.
pub const KLEYAD_SOCKET_NAME: &str = "kleyad.sock";

/// Raw stream-claim bridge socket name for `kleyad`.
pub const KLEYAD_STREAMS_SOCKET_NAME: &str = "kleyad-streams.sock";

/// Runtime directory of the daemons on a Node, where systemd starts them with `--system-node`.
pub const SYSTEM_RUNTIME_DIR: &str = "/run/kleya";

/// Subdirectory holding per-capability control sockets (`caps/<cap>/<instance>.sock`).
pub const CAP_SOCKETS_SUBDIR: &str = "caps";

/// Maximum byte length of a Unix socket path excluding the trailing NUL terminator
/// (107 bytes on Linux, 103 bytes on macOS).
pub const SUN_PATH_MAX: usize = if cfg!(target_os = "linux") { 107 } else { 103 };

const _: () = assert!(SUN_PATH_MAX == 107 || SUN_PATH_MAX == 103);

fn io_err(msg: &str) -> Error {
    Error::Io(std::io::Error::other(msg))
}

/// Return whether `path` fits inside the platform's `sockaddr_un.sun_path` limit.
#[must_use]
pub fn socket_path_fits(path: &Path) -> bool {
    path.as_os_str().as_encoded_bytes().len() <= SUN_PATH_MAX
}

fn is_private_owned_dir(dir: &Path, uid: u32) -> bool {
    if !dir.is_absolute() {
        return false;
    }
    let Ok(meta) = fs::symlink_metadata(dir) else {
        return false;
    };
    !meta.is_symlink() && meta.is_dir() && meta.mode().trailing_zeros() >= 6 && meta.uid() == uid
}

/// Create `dir` (recursively) with mode `0700` and verify it is a real directory
/// (never a symlink), owned by the effective UID, with no group/world access bits.
pub fn ensure_private_dir(dir: &Path) -> Result<()> {
    if !dir.is_absolute() {
        return Err(Error::ConfigInvalid {
            reason: "runtime directory must be an absolute path".into(),
        });
    }
    DirBuilder::new().mode(0o700).recursive(true).create(dir)?;
    let meta = fs::symlink_metadata(dir)?;
    let uid = rustix::process::geteuid().as_raw();
    if meta.is_symlink() || !meta.is_dir() || (meta.mode() & 0o077 != 0) || meta.uid() != uid {
        return Err(io_err("expected an owner-only 0700 non-symlink directory"));
    }
    debug_assert_eq!(meta.uid(), uid);
    debug_assert_eq!(meta.mode() & 0o077, 0);
    Ok(())
}

/// Default base directory for local Space state, one subdirectory per Space.
///
/// `kleya-spaced`, its one-shot worker and `kleya` share it: the worker reads the lease marks
/// there, and `kleya` finds a local store without a running daemon.
///
/// It does not follow `XDG_STATE_HOME`, because every program of the owner has to find the same
/// record of where a store is.
pub fn spaces_state_dir(system_node: bool) -> Result<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    state_dir_for(system_node, home)
}

fn state_dir_for(system_node: bool, home: Option<PathBuf>) -> Result<PathBuf> {
    if system_node {
        return Ok(PathBuf::from("/var/lib/kleya/spaces"));
    }
    let home = home.filter(|home| home.is_absolute());
    let home = home.ok_or_else(|| Error::ConfigInvalid {
        reason: "HOME must be set to an absolute path to find the state of Spaces".into(),
    })?;
    Ok(home.join(".config/kleya/spaces"))
}

/// Whether `runtime_dir` is that of the daemons on a Node, which systemd starts and restarts.
#[must_use]
pub fn is_system_runtime_dir(runtime_dir: &Path) -> bool {
    runtime_dir == Path::new(SYSTEM_RUNTIME_DIR)
}

/// Where the daemons that use `runtime_dir` have the state of Spaces.
pub fn spaces_state_dir_beside(runtime_dir: &Path) -> Result<PathBuf> {
    spaces_state_dir(is_system_runtime_dir(runtime_dir))
}

/// Names of the Spaces that have a directory for their state below `state_dir`, in order. Which
/// of them has a local store, [`crate::has_local_store`] says.
pub fn spaces_with_state(state_dir: &Path) -> Result<Vec<String>> {
    let entries = match fs::read_dir(state_dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        entries => entries?,
    };
    let mut spaces = Vec::new();
    for entry in entries {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if entry.file_type()?.is_dir() && validate_instance_id(&name).is_ok() {
            spaces.push(name);
        }
    }
    spaces.sort();
    Ok(spaces)
}

/// Resolve the runtime directory for `kleyad` sockets with automatic `SUN_LEN` fallback
/// to `/tmp/kleya-<uid>/`.
///
/// Order:
/// 1. Explicit `override_dir` if provided.
/// 2. `$XDG_RUNTIME_DIR/kleya` when set, absolute, and `$XDG_RUNTIME_DIR` is an existing
///    owner-only (`0700`) non-symlink directory owned by the effective UID.
/// 3. `/run/kleya` when `system_node` is true, else `$HOME/.config/kleya/run`.
/// 4. Automatic fallback to `/tmp/kleya-<uid>` when the primary candidate exceeds `SUN_PATH_MAX`
///    for `kleyad.sock` or `kleyad-streams.sock`.
pub fn resolve_runtime_dir(override_dir: Option<&Path>, system_node: bool) -> Result<PathBuf> {
    let uid = rustix::process::geteuid().as_raw();
    let candidate = if let Some(dir) = override_dir {
        dir.to_path_buf()
    } else if let Some(xdg) = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| is_private_owned_dir(p, uid))
    {
        xdg.join("kleya")
    } else if system_node {
        PathBuf::from(SYSTEM_RUNTIME_DIR)
    } else {
        let home = std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .ok_or_else(|| io_err("HOME must be set to an absolute path"))?;
        home.join(".config/kleya/run")
    };

    let selected = if dir_fits_core_sockets(&candidate) {
        candidate
    } else {
        let fallback = PathBuf::from(format!("/tmp/kleya-{uid}"));
        if !dir_fits_core_sockets(&fallback) {
            return Err(io_err("fallback runtime directory exceeds SUN_LEN"));
        }
        fallback
    };

    ensure_private_dir(&selected)?;
    assert!(dir_fits_core_sockets(&selected));
    Ok(selected)
}

fn dir_fits_core_sockets(dir: &Path) -> bool {
    socket_path_fits(&dir.join(KLEYAD_SOCKET_NAME))
        && socket_path_fits(&dir.join(KLEYAD_STREAMS_SOCKET_NAME))
}

/// Compute and validate `<run_dir>/caps/<capability>/<instance>.sock`.
pub fn capability_socket_path(
    run_dir: &Path,
    capability: &CapabilityName,
    instance: &str,
) -> Result<PathBuf> {
    if !run_dir.is_absolute() {
        return Err(Error::ConfigInvalid {
            reason: "runtime directory must be an absolute path".into(),
        });
    }
    validate_instance_id(instance)?;
    let path = run_dir
        .join(CAP_SOCKETS_SUBDIR)
        .join(capability.as_str())
        .join(format!("{instance}.sock"));
    if !socket_path_fits(&path) {
        return Err(io_err("capability socket path exceeds platform SUN_LEN"));
    }
    Ok(path)
}

/// Create and verify every directory level (`<run_dir>`, `<run_dir>/caps`,
/// `<run_dir>/caps/<capability>`) with `0700` owner-only non-symlink permissions,
/// returning `<run_dir>/caps/<capability>/<instance>.sock`.
pub fn ensure_capability_socket_dir(
    run_dir: &Path,
    capability: &CapabilityName,
    instance: &str,
) -> Result<PathBuf> {
    let sock = capability_socket_path(run_dir, capability, instance)?;
    ensure_private_dir(run_dir)?;
    let caps_root = run_dir.join(CAP_SOCKETS_SUBDIR);
    ensure_private_dir(&caps_root)?;
    let capability_dir = caps_root.join(capability.as_str());
    ensure_private_dir(&capability_dir)?;
    Ok(sock)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::has_local_store;
    use std::os::unix::fs::{symlink, PermissionsExt};

    #[test]
    fn only_spaces_with_a_record_have_a_store() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("spaces");
        let spaces_with_local_store = || {
            let mut spaces = spaces_with_state(&state).unwrap();
            spaces.retain(|space| has_local_store(&state, space));
            spaces
        };
        assert_eq!(spaces_with_local_store(), [""; 0]);
        // Of these, one is attached to nothing, one was deleted halfway, and one is no Space.
        for (dir, has_record) in [
            ("work/store", true),
            ("docs/store", true),
            ("idle/marks", false),
            ("gone/store", false),
            ("Not_A.Space/store", true),
        ] {
            fs::create_dir_all(state.join(dir)).unwrap();
            if has_record {
                fs::write(state.join(dir).join("store.json"), "{}").unwrap();
            }
        }
        fs::write(state.join("file"), "").unwrap();
        assert_eq!(spaces_with_local_store(), ["docs", "work"]);
        assert!(has_local_store(&state, "work"));
        for none in ["idle", "gone", "other"] {
            assert!(!has_local_store(&state, none), "{none}");
        }
        // A record that cannot be read may still belong to edits.
        assert!(has_local_store(&state, "file"));
    }

    #[test]
    fn state_of_spaces_is_where_the_daemons_of_the_runtime_directory_keep_it() {
        let node = PathBuf::from("/var/lib/kleya/spaces");
        for system in ["/run/kleya", "/run/kleya/"] {
            assert_eq!(spaces_state_dir_beside(Path::new(system)).unwrap(), node);
        }
        for other in ["", "/run/kleya-other", "/run", "/tmp/kleya-1000"] {
            let state = spaces_state_dir_beside(Path::new(other)).unwrap();
            assert_eq!(state, spaces_state_dir(false).unwrap(), "{other}");
            assert_ne!(state, node, "{other}");
        }
    }

    #[test]
    fn without_a_home_there_is_no_state_directory() {
        let of = |system, home: Option<&str>| state_dir_for(system, home.map(PathBuf::from));
        let found = of(false, Some("/home/a")).unwrap();
        assert_eq!(found, PathBuf::from("/home/a/.config/kleya/spaces"));
        for home in [None, Some(""), Some("relative")] {
            assert!(matches!(of(false, home), Err(Error::ConfigInvalid { .. })));
            assert_eq!(
                of(true, home).unwrap(),
                PathBuf::from("/var/lib/kleya/spaces")
            );
        }
    }

    #[test]
    fn ensure_private_dir_rejects_symlinks_and_group_writable_dirs() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let real = tmp.path().join("real");
        ensure_private_dir(&real)?;

        let link = tmp.path().join("link");
        symlink(&real, &link)?;
        assert!(ensure_private_dir(&link).is_err());

        fs::set_permissions(&real, fs::Permissions::from_mode(0o750))?;
        assert!(ensure_private_dir(&real).is_err());
        fs::set_permissions(&real, fs::Permissions::from_mode(0o700))?;
        assert!(ensure_private_dir(&real).is_ok());
        Ok(())
    }

    #[test]
    fn overlong_override_falls_back_to_tmp_uid_dir() -> Result<()> {
        let long_path = PathBuf::from(format!("/tmp/{}", "a".repeat(SUN_PATH_MAX)));
        assert!(!dir_fits_core_sockets(&long_path));
        let resolved = resolve_runtime_dir(Some(&long_path), false)?;
        let expected = format!("/tmp/kleya-{}", rustix::process::geteuid().as_raw());
        assert_eq!(resolved, PathBuf::from(expected));
        assert!(dir_fits_core_sockets(&resolved));
        Ok(())
    }

    #[test]
    fn capability_socket_path_validates_instance_and_length() -> Result<()> {
        let cap = CapabilityName::new("spaces")?;
        let tmp = tempfile::tempdir_in("/tmp")?;
        let base = tmp.path().join("run");
        let path = ensure_capability_socket_dir(&base, &cap, "my-space")?;
        assert_eq!(path, base.join("caps/spaces/my-space.sock"));
        for dir in [&base, &base.join("caps"), &base.join("caps/spaces")] {
            let meta = fs::symlink_metadata(dir)?;
            assert_eq!(meta.mode() & 0o777, 0o700);
        }
        assert!(capability_socket_path(&base, &cap, "../escape").is_err());
        assert!(capability_socket_path(Path::new("relative/run"), &cap, "ok").is_err());
        Ok(())
    }

    #[test]
    fn untrusted_xdg_runtime_dir_is_ignored() -> Result<()> {
        let tmp = tempfile::tempdir_in("/tmp")?;
        let bad_xdg = tmp.path().join("xdg-open");
        fs::create_dir(&bad_xdg)?;
        fs::set_permissions(&bad_xdg, fs::Permissions::from_mode(0o755))?;
        assert!(!is_private_owned_dir(
            &bad_xdg,
            rustix::process::geteuid().as_raw()
        ));
        fs::set_permissions(&bad_xdg, fs::Permissions::from_mode(0o700))?;
        assert!(is_private_owned_dir(
            &bad_xdg,
            rustix::process::geteuid().as_raw()
        ));
        Ok(())
    }
}
