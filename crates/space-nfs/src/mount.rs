//! Platform mount/unmount helpers for macOS (`mount_nfs`) and Linux (`mount -t nfs`).

use space_core::{model::SpaceName, Result, SpaceError};
use std::path::Path;
use tokio::process::Command;

/// Build exact macOS `mount_nfs` arguments from `05-loopback-nfs-and-recovery.md`:
/// `mount_nfs -o vers=3,tcp,port=<P>,mountport=<P>,locallocks,nobrowse,acregmin=1,acregmax=3,acdirmin=1,acdirmax=3 127.0.0.1:/<space> <mountpoint>`
#[must_use]
pub fn macos_mount_args(port: u16, space: &SpaceName, mountpoint: &Path) -> Vec<String> {
    assert_ne!(port, 0);
    vec![
        "-o".to_owned(),
        format!(
            "vers=3,tcp,port={port},mountport={port},locallocks,nobrowse,acregmin=1,acregmax=3,acdirmin=1,acdirmax=3"
        ),
        format!("127.0.0.1:/{space}"),
        mountpoint.display().to_string(),
    ]
}

/// Build exact Linux `mount -t nfs` arguments from `05-loopback-nfs-and-recovery.md`:
/// `mount -t nfs -o vers=3,tcp,port=<P>,mountport=<P>,nolock,local_lock=all,noresvport,noacl,acregmin=1,acregmax=3,acdirmin=1,acdirmax=3 127.0.0.1:/<space> <mountpoint>`
#[must_use]
pub fn linux_mount_args(port: u16, space: &SpaceName, mountpoint: &Path) -> Vec<String> {
    assert_ne!(port, 0);
    vec![
        "-t".to_owned(),
        "nfs".to_owned(),
        "-o".to_owned(),
        format!(
            "vers=3,tcp,port={port},mountport={port},nolock,local_lock=all,noresvport,noacl,acregmin=1,acregmax=3,acdirmin=1,acdirmax=3"
        ),
        format!("127.0.0.1:/{space}"),
        mountpoint.display().to_string(),
    ]
}

#[cfg(target_os = "linux")]
fn is_effective_root() -> bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata("/proc/self").is_ok_and(|m| m.uid() == 0)
}

#[cfg(not(target_os = "linux"))]
const fn is_effective_root() -> bool {
    false
}

/// Mount a loopback `NFSv3` Space at `mountpoint` using the host OS mount utility.
pub async fn mount_space(port: u16, space: &SpaceName, mountpoint: &Path) -> Result<()> {
    if port == 0 {
        return Err(SpaceError::Validation {
            reason: "NFSv3 loopback port must be non-zero".into(),
        });
    }
    if !mountpoint.is_dir() {
        std::fs::create_dir_all(mountpoint)?;
    }
    let output = if cfg!(target_os = "macos") {
        let args = macos_mount_args(port, space, mountpoint);
        Command::new("/sbin/mount_nfs").args(&args).output().await?
    } else if cfg!(target_os = "linux") {
        let args = linux_mount_args(port, space, mountpoint);
        if is_effective_root() {
            Command::new("mount").args(&args).output().await?
        } else {
            let mut cmd = Command::new("sudo");
            cmd.arg("-n").arg("mount").args(&args);
            cmd.output().await?
        }
    } else {
        return Err(SpaceError::Validation {
            reason: "unsupported OS for loopback NFSv3 mount".into(),
        });
    };

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(SpaceError::Io(std::io::Error::other(format!(
            "NFSv3 mount failed ({}): {}",
            output.status,
            stderr.trim()
        ))));
    }
    Ok(())
}

/// Unmount a loopback `NFSv3` Space mountpoint cleanly (with optional force).
pub async fn unmount_space(mountpoint: &Path, force: bool) -> Result<()> {
    let output = if cfg!(target_os = "macos") {
        let mut cmd = Command::new("/sbin/umount");
        if force {
            cmd.arg("-f");
        }
        cmd.arg(mountpoint);
        cmd.output().await?
    } else if cfg!(target_os = "linux") {
        let mut cmd = if is_effective_root() {
            Command::new("umount")
        } else {
            let mut c = Command::new("sudo");
            c.arg("-n").arg("umount");
            c
        };
        if force {
            cmd.arg("-l");
        }
        cmd.arg(mountpoint);
        cmd.output().await?
    } else {
        return Err(SpaceError::Validation {
            reason: "unsupported OS for loopback NFSv3 unmount".into(),
        });
    };

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(SpaceError::Io(std::io::Error::other(format!(
            "NFSv3 unmount failed ({}): {}",
            output.status,
            stderr.trim()
        ))));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mount_args_match_spec_for_macos_and_linux() {
        let space = SpaceName::new("alpha").unwrap();
        let mp = Path::new("/tmp/mnt/alpha");
        let mac = macos_mount_args(20490, &space, mp);
        assert!(mac[1].contains("locallocks"));
        assert!(!mac[1].contains("nolocks"));
        assert!(mac[1].contains("port=20490,mountport=20490"));
        assert_eq!(mac[2], "127.0.0.1:/alpha");

        let linux = linux_mount_args(20490, &space, mp);
        assert_eq!(linux[0], "-t");
        assert_eq!(linux[1], "nfs");
        assert!(linux[3].contains("nolock,local_lock=all,noresvport,noacl"));
        assert_eq!(linux[4], "127.0.0.1:/alpha");
    }
}
