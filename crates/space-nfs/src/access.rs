//! The life of one server instance, and which requests it answers at each stage.

use crate::{
    peer::may_connect,
    proto::{nfs_proc, NfsStat3},
    rpc::{AuthStat, Credential},
};

/// Stage of a server instance. It only ever moves to a later one, except from `Claimed` back to
/// `AwaitingMount`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Phase {
    /// The export token has not been used.
    AwaitingMount,
    /// The token has been used, and it is not known yet for which user.
    Claimed,
    /// The owner or root goes on with the mount, and the mount command has not finished.
    Mounting,
    /// The Space is mounted.
    Active,
    /// The grant has ended. What the owner has written is still taken, and no content is shown.
    Ending,
    /// Nothing is served any more.
    Revoked,
}

/// How an `NFSv3` request is answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// Carry it out.
    Full,
    /// Answer `ACCESS` with an empty permission mask.
    NoPermissions,
    /// Return this status and do nothing.
    Refused(NfsStat3),
    /// Refuse the credential in the RPC reply.
    Denied(AuthStat),
}

/// Procedures that show attributes and limits but no content. Mounting, unmounting and `statfs`
/// use them, partly as root.
const fn is_metadata(proc_num: u32) -> bool {
    matches!(
        proc_num,
        nfs_proc::GETATTR | nfs_proc::FSINFO | nfs_proc::FSSTAT | nfs_proc::PATHCONF
    )
}

/// Procedures that return what files, links or directories contain.
const fn shows_content(proc_num: u32) -> bool {
    matches!(
        proc_num,
        nfs_proc::READ | nfs_proc::READLINK | nfs_proc::READDIR | nfs_proc::READDIRPLUS
    )
}

/// Stage that follows from the first request about the root directory after a claim.
///
/// Apple's kernel sends `MNT` as uid 0 whoever mounts, and what follows as the mounting user. If
/// that is somebody else, their mount fails and the owner can still use the token.
#[must_use]
pub const fn settle_claim(
    phase: Phase,
    (proc_num, on_root): (u32, bool),
    cred: Credential,
    owner_uid: u32,
) -> Phase {
    match (phase, cred) {
        (Phase::Claimed, Credential::Sys { uid }) if on_root && is_metadata(proc_num) => {
            if may_connect(uid, owner_uid) {
                Phase::Mounting
            } else {
                Phase::AwaitingMount
            }
        }
        _ => phase,
    }
}

/// Decide about the `NFSv3` procedure `proc_num`, called on the root handle if `on_root`.
#[must_use]
pub fn authorize(
    phase: Phase,
    (proc_num, on_root): (u32, bool),
    cred: Credential,
    owner_uid: u32,
) -> Access {
    if proc_num == nfs_proc::NULL {
        return Access::Full;
    }
    match phase {
        Phase::Ending if shows_content(proc_num) => return Access::Refused(NfsStat3::Acces),
        Phase::Active | Phase::Ending => {}
        Phase::Revoked => return Access::Refused(NfsStat3::Stale),
        Phase::AwaitingMount | Phase::Claimed | Phase::Mounting => {
            if !on_root || !is_metadata(proc_num) {
                return Access::Refused(NfsStat3::Jukebox);
            }
        }
    }
    let uid = match cred {
        Credential::Sys { uid } => uid,
        Credential::MalformedSys => return Access::Denied(AuthStat::BadCred),
        Credential::Other => return Access::Denied(AuthStat::TooWeak),
    };
    // Until the Space is mounted, a request of anyone else belongs to a mount of their own.
    let metadata_for_all = matches!(phase, Phase::Active | Phase::Ending);
    if uid == owner_uid || (is_metadata(proc_num) && (metadata_for_all || uid == 0)) {
        Access::Full
    } else if proc_num == nfs_proc::ACCESS {
        Access::NoPermissions
    } else {
        Access::Refused(NfsStat3::Acces)
    }
}

/// Decide whether a `MOUNTv3` procedure other than `NULL` may be called with `cred`.
pub const fn authorize_mount(cred: Credential) -> Result<u32, AuthStat> {
    match cred {
        Credential::Sys { uid } => Ok(uid),
        Credential::MalformedSys => Err(AuthStat::BadCred),
        Credential::Other => Err(AuthStat::TooWeak),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWNER: Credential = Credential::Sys { uid: 501 };
    const STRANGER: Credential = Credential::Sys { uid: 502 };
    const ROOT: Credential = Credential::Sys { uid: 0 };
    const UNMOUNTED: [Phase; 3] = [Phase::AwaitingMount, Phase::Claimed, Phase::Mounting];

    fn all_procedures() -> impl Iterator<Item = u32> {
        nfs_proc::NULL..=nfs_proc::COMMIT
    }

    #[test]
    fn the_owner_has_full_access_only_while_the_space_is_mounted() {
        for proc_num in all_procedures() {
            for on_root in [true, false] {
                let at = |phase| authorize(phase, (proc_num, on_root), OWNER, 501);
                assert_eq!(at(Phase::Active), Access::Full);
                let null = proc_num == nfs_proc::NULL;
                for phase in UNMOUNTED {
                    let open = null || (on_root && [1, 18, 19, 20].contains(&proc_num));
                    let waits = Access::Refused(NfsStat3::Jukebox);
                    assert_eq!(at(phase), if open { Access::Full } else { waits });
                }
                let stale = Access::Refused(NfsStat3::Stale);
                assert_eq!(at(Phase::Revoked), if null { Access::Full } else { stale });
            }
        }
    }

    #[test]
    fn everyone_else_sees_metadata_and_nothing_more() {
        for proc_num in all_procedures() {
            let expected = match proc_num {
                0 | 1 | 18 | 19 | 20 => Access::Full,
                4 => Access::NoPermissions,
                _ => Access::Refused(NfsStat3::Acces),
            };
            for cred in [STRANGER, ROOT] {
                let access = authorize(Phase::Active, (proc_num, false), cred, 501);
                assert_eq!(access, expected, "{proc_num}");
            }
            let own_root = authorize(Phase::Active, (proc_num, false), ROOT, 0);
            assert_eq!(own_root, Access::Full);
        }
    }

    #[test]
    fn nobody_else_can_go_on_with_a_mount() {
        for phase in UNMOUNTED {
            for proc_num in [1, 18, 19, 20] {
                let as_user = |cred| authorize(phase, (proc_num, true), cred, 501);
                assert_eq!(as_user(STRANGER), Access::Refused(NfsStat3::Acces));
                assert_eq!(as_user(ROOT), Access::Full);
            }
        }
    }

    #[test]
    fn the_first_request_about_the_root_settles_a_claim() {
        let settle = |phase, target, cred| settle_claim(phase, target, cred, 501);
        for proc_num in all_procedures() {
            let settles = [1, 18, 19, 20].contains(&proc_num);
            for (cred, next) in [
                (OWNER, Phase::Mounting),
                (ROOT, Phase::Mounting),
                (STRANGER, Phase::AwaitingMount),
                (Credential::MalformedSys, Phase::Claimed),
                (Credential::Other, Phase::Claimed),
            ] {
                let expected = if settles { next } else { Phase::Claimed };
                assert_eq!(settle(Phase::Claimed, (proc_num, true), cred), expected);
                let elsewhere = settle(Phase::Claimed, (proc_num, false), cred);
                assert_eq!(elsewhere, Phase::Claimed);
                for phase in [
                    Phase::AwaitingMount,
                    Phase::Mounting,
                    Phase::Active,
                    Phase::Revoked,
                ] {
                    assert_eq!(settle(phase, (proc_num, true), cred), phase);
                }
            }
        }
    }

    #[test]
    fn a_request_without_a_uid_is_denied() {
        for (cred, stat) in [
            (Credential::MalformedSys, AuthStat::BadCred),
            (Credential::Other, AuthStat::TooWeak),
        ] {
            for proc_num in all_procedures().skip(1) {
                let access = authorize(Phase::Active, (proc_num, true), cred, 0);
                assert_eq!(access, Access::Denied(stat), "{proc_num}");
            }
            let null = authorize(Phase::Active, (nfs_proc::NULL, false), cred, 0);
            assert_eq!(null, Access::Full);
            assert_eq!(authorize_mount(cred), Err(stat));
        }
        assert_eq!(authorize_mount(OWNER), Ok(501));
    }

    #[test]
    fn an_ending_server_takes_writes_and_shows_no_content() {
        for proc_num in all_procedures() {
            for cred in [OWNER, STRANGER, ROOT] {
                let at = |phase| authorize(phase, (proc_num, false), cred, 501);
                let expected = match proc_num {
                    nfs_proc::READ
                    | nfs_proc::READLINK
                    | nfs_proc::READDIR
                    | nfs_proc::READDIRPLUS => Access::Refused(NfsStat3::Acces),
                    _ => at(Phase::Active),
                };
                assert_eq!(at(Phase::Ending), expected, "{proc_num} {cred:?}");
            }
        }
        let write = authorize(Phase::Ending, (nfs_proc::WRITE, false), OWNER, 501);
        assert_eq!(write, Access::Full);
    }

    #[test]
    fn phases_are_ordered() {
        assert!(Phase::AwaitingMount < Phase::Claimed);
        assert!(Phase::Claimed < Phase::Mounting && Phase::Mounting < Phase::Active);
        assert!(Phase::Active < Phase::Ending && Phase::Ending < Phase::Revoked);
    }
}
