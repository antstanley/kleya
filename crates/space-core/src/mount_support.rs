//! Whether a Linux host can mount a Space, from what its kernel and its mount command say.
//!
//! Only an answer that will be the same for the life of the daemon counts as impossible.
//! Everything else is a failure, after which the next question is worth another trial.

use crate::model::MountSupport;

/// Number of `CAP_SYS_ADMIN` in the capability sets of Linux.
const CAP_SYS_ADMIN_BIT: u32 = 21;
/// What `mount.nfs` puts before each of its messages.
const MOUNT_NFS_PREFIX: &str = "mount.nfs: ";

const NO_CAPABILITY: &str = "the host does not allow CAP_SYS_ADMIN";
const NO_NEW_PRIVILEGES: &str = "the host does not allow new privileges (NoNewPrivs)";

/// What is known without a trial, from `/proc/self/status` of the daemon.
///
/// `None` asks for a trial. So does a line that is missing or cannot be read.
#[must_use]
pub fn without_trial(status: &str) -> Option<MountSupport> {
    let bounding = field(status, "CapBnd").and_then(|hex| u64::from_str_radix(hex, 16).ok());
    if bounding.is_some_and(|set| set & (1 << CAP_SYS_ADMIN_BIT) == 0) {
        return Some(MountSupport::impossible(NO_CAPABILITY));
    }
    // The second of the four numbers is the effective one.
    let user = field(status, "Uid").and_then(|ids| ids.split_whitespace().nth(1));
    let is_not_root = user.is_some_and(|user| user != "0");
    if is_not_root && field(status, "NoNewPrivs") == Some("1") {
        return Some(MountSupport::impossible(NO_NEW_PRIVILEGES));
    }
    None
}

fn field<'a>(status: &'a str, name: &str) -> Option<&'a str> {
    let mut lines = status.lines();
    lines.find_map(|line| Some(line.strip_prefix(name)?.strip_prefix(':')?.trim()))
}

/// What the error output of a trial says, which was a mount of a port on which nothing listens.
///
/// `None` if `mount.nfs` has not said anything that decides. `sudo` and `mount` have messages
/// with the same words that mean something else.
#[must_use]
pub fn from_trial(errors: &str) -> Option<MountSupport> {
    let mut messages = errors
        .lines()
        .filter_map(|line| line.trim().strip_prefix(MOUNT_NFS_PREFIX));
    messages.find_map(|message| {
        let begins = |words: &str| {
            let start = message.get(..words.len());
            start.is_some_and(|start| start.eq_ignore_ascii_case(words))
        };
        if begins("Connection refused") {
            return Some(MountSupport::Yes);
        }
        let known = [
            "Protocol not supported",
            "Operation not permitted",
            "Permission denied",
        ];
        let reason = known.into_iter().find(|words| begins(words))?;
        Some(MountSupport::impossible(reason))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: &str = "000001ffffffffff";
    /// Capabilities of a task on Fargate.
    const FARGATE: &str = "00000000a80425fb";

    fn status(uid: &str, no_new_privs: &str, bounding: &str) -> String {
        format!(
            "Name:\tkleya-spaced\nUid:\t{uid}\nGid:\t0\t0\t0\t0\nCapEff:\t0000000000000000\n\
             CapBnd:\t{bounding}\nNoNewPrivs:\t{no_new_privs}\n"
        )
    }

    fn reason(support: Option<MountSupport>) -> String {
        match support {
            Some(MountSupport::Impossible { reason }) => reason,
            other => panic!("expected impossible, got {other:?}"),
        }
    }

    #[test]
    fn a_process_that_can_never_mount_needs_no_trial() {
        let (user, root) = ("1000\t1000\t1000\t1000", "0\t0\t0\t0");
        for uid in [user, root] {
            for no_new_privs in ["0", "1"] {
                let found = without_trial(&status(uid, no_new_privs, FARGATE));
                assert_eq!(reason(found), NO_CAPABILITY);
            }
        }
        let found = without_trial(&status(user, "1", ALL));
        assert_eq!(reason(found), NO_NEW_PRIVILEGES);
        assert_eq!(without_trial(&status(user, "0", ALL)), None);
        assert_eq!(without_trial(&status(root, "1", ALL)), None);
        // What a program can do now counts, and not who has started it.
        let now_root = "1000\t0\t0\t0";
        assert_eq!(without_trial(&status(now_root, "1", ALL)), None);
    }

    #[test]
    fn only_the_bit_of_the_capability_counts() {
        let user = "1000\t1000\t1000\t1000";
        let only = format!("{:016x}", 1_u64 << CAP_SYS_ADMIN_BIT);
        assert_eq!(only, "0000000000200000");
        assert_eq!(without_trial(&status(user, "0", &only)), None);
        for others in [
            1_u64 << (CAP_SYS_ADMIN_BIT - 1),
            1 << (CAP_SYS_ADMIN_BIT + 1),
        ] {
            let found = without_trial(&status(user, "0", &format!("{others:016x}")));
            assert_eq!(reason(found), NO_CAPABILITY);
        }
    }

    #[test]
    fn a_status_that_cannot_be_read_decides_nothing() {
        let user = "1000\t1000\t1000\t1000";
        for text in [
            "",
            "CapBnd",
            "CapBnd:\nNoNewPrivs:\n",
            "Uid:\nNoNewPrivs:\t1\n",
        ] {
            assert_eq!(without_trial(text), None, "{text}");
        }
        assert_eq!(without_trial(&status(user, "0", "zz")), None);
        // A name that only begins in the same way is another field.
        assert_eq!(without_trial("CapBndX:\t0\n"), None);
    }

    #[test]
    fn the_answer_of_mount_nfs_decides() {
        for text in [
            "mount.nfs: Connection refused",
            "mount.nfs: Connection refused for 127.0.0.1:/a/b on /run/x",
            "sudo: unable to resolve host box\nmount.nfs: Connection refused\n",
        ] {
            assert_eq!(from_trial(text), Some(MountSupport::Yes), "{text}");
        }
        for (text, expected) in [
            (
                "mount.nfs: Protocol not supported",
                "Protocol not supported",
            ),
            (
                "mount.nfs: Protocol not supported for 127.0.0.1:/a/b on /run/x",
                "Protocol not supported",
            ),
            (
                "mount.nfs: Operation not permitted",
                "Operation not permitted",
            ),
            ("mount.nfs: permission denied", "Permission denied"),
            ("mount.nfs: Permission denied", "Permission denied"),
        ] {
            assert_eq!(reason(from_trial(text)), expected, "{text}");
        }
    }

    #[test]
    fn anything_else_leaves_the_question_open() {
        for text in [
            "",
            "mount.nfs: ",
            "mount.nfs: Connection timed out",
            // `mount.nfs` says this by itself. A kernel without the protocol has another error.
            "mount.nfs: requested NFS version or transport protocol is not supported for /run/x",
            "mount.nfs: mount point /run/Operation not permitted does not exist",
            "sudo: a password is required",
            "sudo: Operation not permitted",
            "sudo: unable to open /etc/sudoers: Permission denied",
            "mount: /run/x: permission denied.",
            "mount: /run/x: bad option; for several filesystems (e.g. nfs, cifs) you might need a \
             /sbin/mount.<type> helper program.",
            "mount.nfs: Connection refuseé",
        ] {
            assert_eq!(from_trial(text), None, "{text}");
        }
    }
}
