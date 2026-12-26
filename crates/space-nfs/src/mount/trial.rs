//! A mount that cannot succeed, to find out whether this host could make one that can.

#[cfg(target_os = "linux")]
use super::{
    linux_mount_args, privileged, remove_late_mount, run_command, CommandFailure, MountRequest,
};
use space_core::model::{MountSupport, SpaceName};
#[cfg(target_os = "linux")]
use space_core::{
    limits::COPY_PROBE_TIMEOUT_SECONDS,
    mount_support::{from_trial, without_trial},
    Result,
};
use std::path::Path;
#[cfg(target_os = "linux")]
use std::{fs, net::Ipv4Addr, time::Duration};

/// Stands for the export token. Nobody serves it.
#[cfg(target_os = "linux")]
const TRIAL_TOKEN: &str = "trial";
/// Does not let `mount.nfs` repeat a refused connection for minutes.
#[cfg(target_os = "linux")]
const TRIAL_OPTIONS: &str = ",retry=0";

/// Find out whether this host can mount a Space.
///
/// `dir` is where the trial would be mounted. It is created and removed again.
#[cfg(target_os = "linux")]
pub async fn try_mounting(space: &SpaceName, dir: &Path) -> MountSupport {
    let status = fs::read_to_string("/proc/self/status").unwrap_or_default();
    if let Some(support) = without_trial(&status) {
        return support;
    }
    let limit = Duration::from_secs(COPY_PROBE_TIMEOUT_SECONDS);
    match trial(space, dir, limit, &[]).await {
        Ok(support) => support,
        Err(err) => MountSupport::failed(&format!("the trial could not begin: {err}")),
    }
}

/// macOS has an NFS client, and lets every user mount.
#[cfg(not(target_os = "linux"))]
#[allow(clippy::unused_async)] // The form for Linux waits for a command.
pub async fn try_mounting(_space: &SpaceName, _dir: &Path) -> MountSupport {
    MountSupport::Yes
}

/// Mount a port on which nothing listens, and see how far that gets. `replaced` has mount options
/// that a test wants in place of the usual ones.
#[cfg(target_os = "linux")]
async fn trial(
    space: &SpaceName,
    dir: &Path,
    limit: Duration,
    replaced: &[(&str, &str)],
) -> Result<MountSupport> {
    assert!(!limit.is_zero());
    // Without `listen`, the port refuses connections, and no other program can get it.
    let unused = tokio::net::TcpSocket::new_v4()?;
    unused.bind((Ipv4Addr::LOCALHOST, 0).into())?;
    let port = unused.local_addr()?.port();
    fs::create_dir_all(dir)?;
    let request = MountRequest {
        space,
        token: TRIAL_TOKEN,
        mountpoint: dir,
    };
    let mut args = linux_mount_args(port, request);
    args[3].push_str(TRIAL_OPTIONS);
    for (usual, other) in replaced {
        assert!(args[3].contains(usual));
        args[3] = args[3].replace(usual, other);
    }
    let ended = run_command(privileged("mount").args(args), limit).await;
    if ended.is_ok() || matches!(ended, Err(CommandFailure::TimedOut(_))) {
        remove_late_mount(request).await?;
    }
    // Not with its content: there is none, unless something is still mounted there.
    let _ = fs::remove_dir(dir);
    Ok(match ended {
        Ok(()) => MountSupport::failed("the trial mounted a server that does not exist"),
        Err(failure) => read_failure(&failure),
    })
}

#[cfg(target_os = "linux")]
fn read_failure(failure: &CommandFailure) -> MountSupport {
    let decided = match failure {
        CommandFailure::Failed { message, .. } => from_trial(message),
        CommandFailure::NotRun(_) | CommandFailure::TimedOut(_) => None,
    };
    decided.unwrap_or_else(|| MountSupport::failed(&format!("the trial mount {failure}")))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::process::Command;

    /// What `mount.nfs` 2.8 says of version 2.
    const REFUSED_BY_MOUNT_NFS: &str =
        "mount.nfs: requested NFS version or transport protocol is not supported";

    /// Whether this host has what a trial needs. In CI it must.
    fn can_try() -> bool {
        let sudo = Command::new("sudo").args(["-n", "true"]).status();
        let able =
            sudo.is_ok_and(|status| status.success()) && Path::new("/usr/sbin/mount.nfs").exists();
        assert!(able || std::env::var_os("CI").is_none(), "CI must be able");
        able
    }

    #[tokio::test]
    async fn a_kernel_without_the_protocol_makes_it_impossible() {
        if !can_try() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let space = SpaceName::new("alpha").unwrap();
        let limit = Duration::from_secs(20);
        let dir = tmp.path().join("trials/alpha");
        // A directory that a daemon has left when it was killed is used again.
        fs::create_dir_all(&dir).unwrap();
        let usual = trial(&space, &dir, limit, &[]).await.unwrap();
        assert_eq!(usual, MountSupport::Yes);
        assert!(!dir.exists());
        // No kernel of today has version 2, as that of a MicroVM does not have version 3.
        let old = trial(&space, &dir, limit, &[("vers=3", "vers=2")]).await;
        match old.unwrap() {
            // A later `mount.nfs` refuses version 2 by itself, and does not ask the kernel.
            MountSupport::Failed { reason } if reason.contains(REFUSED_BY_MOUNT_NFS) => {}
            old => assert_eq!(old, MountSupport::impossible("Protocol not supported")),
        }
        assert!(!dir.exists());
    }

    #[tokio::test]
    async fn a_trial_that_cannot_begin_or_end_decides_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let space = SpaceName::new("alpha").unwrap();
        let file = tmp.path().join("file");
        fs::write(&file, b"kept").unwrap();
        for dir in [file.join("below"), file.clone()] {
            let failed = try_mounting(&space, &dir).await;
            assert!(!matches!(failed, MountSupport::Yes), "{failed:?}");
        }
        assert_eq!(fs::read(&file).unwrap(), b"kept");
        let stopped = CommandFailure::TimedOut(Duration::from_secs(5));
        let MountSupport::Failed { reason } = read_failure(&stopped) else {
            panic!("an answer that is missing says nothing about the host");
        };
        assert_eq!(reason, "the trial mount was stopped after 5000 ms");
    }
}
