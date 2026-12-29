use kleya_core::Error;
use std::{os::unix::process::ExitStatusExt as _, process::ExitStatus};

/// Status of a process that a signal ended, without the number of the signal.
pub(crate) const SIGNAL_STATUS_BASE: i32 = 128;

/// The status of a program that `kleya` ran in the foreground, as a shell reports it.
pub(crate) fn of_program(ended: ExitStatus) -> i32 {
    let by_signal = || ended.signal().map(|signal| SIGNAL_STATUS_BASE + signal);
    ended.code().or_else(by_signal).unwrap_or(1)
}

/// Map a domain error to the process exit code documented in `.specs/07-error-model.md`.
#[must_use]
pub fn code_for(err: &Error) -> i32 {
    match err {
        Error::UserDataTooLarge { .. } => 1,
        Error::ConfigInvalid { .. }
        | Error::UserDataNotUtf8 { .. }
        | Error::BootstrapRender { .. } => 2,
        Error::InstanceNotFound { .. }
        | Error::NoDefaultVpc { .. }
        | Error::NoSubnetInDefaultVpc { .. } => 3,
        Error::AmbiguousHandle { .. } | Error::AmbiguousNodeHandle { .. } => 4,
        Error::LaunchWaitTimeout { .. } | Error::NodeWaitTimeout { .. } => 6,
        Error::CloudInitFailed { .. } => 8,
        Error::UnmanagedInstance { .. } | Error::UnmanagedNode { .. } => 9,
        Error::UserAborted => 10,
        Error::Adapter { .. } | Error::PluginFailed { .. } => 70,
        Error::CapacityUnavailable { .. } => 71,
        Error::QuotaExceeded { .. } => 72,
        Error::Io(_) | Error::RevisionMismatch { .. } => 74,
        Error::LeaseFenced { .. } => 75,
        Error::RevokeNotAcknowledged { .. } => 76,
        Error::MemoryExhausted { .. } => 77,
        Error::Cancelled { .. } | Error::NodeWaitCancelled { .. } => 130,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_program_keeps_its_status_and_a_signal_adds_128() {
        for (raw, code) in [(0, 0), (7 << 8, 7), (255 << 8, 255), (9, 137), (15, 143)] {
            assert_eq!(of_program(ExitStatus::from_raw(raw)), code);
        }
    }

    #[test]
    fn cancelled_maps_to_130() {
        let e = Error::Cancelled {
            instance: kleya_core::model::instance::InstanceId::new("i-cafef00d").unwrap(),
        };
        assert_eq!(code_for(&e), 130);
    }

    #[test]
    fn user_aborted_maps_to_10() {
        assert_eq!(code_for(&Error::UserAborted), 10);
    }

    #[test]
    fn cloud_init_maps_to_8() {
        let status = "the Node is not ready: cloud-init is between two stages".to_owned();
        let e = Error::CloudInitFailed {
            status: status.clone(),
        };
        assert_eq!(code_for(&e), 8);
        assert_eq!(e.to_string(), status);
    }

    #[test]
    fn unmanaged_maps_to_9() {
        let e = Error::UnmanagedInstance {
            instance: kleya_core::model::instance::InstanceId::new("i-cafef00d").unwrap(),
        };
        assert_eq!(code_for(&e), 9);
    }

    #[test]
    fn revision_mismatch_maps_to_74_and_prints_its_reason() {
        let reason = "kleya-noded on box-1 runs another revision".to_owned();
        let e = Error::RevisionMismatch { reason };
        assert_eq!(code_for(&e), 74);
        assert_eq!(e.to_string(), "kleya-noded on box-1 runs another revision");
    }

    #[test]
    fn capacity_maps_to_71_and_quota_to_72() {
        let (provider, message) = ("aws".to_owned(), "none".to_owned());
        let capacity = Error::CapacityUnavailable {
            provider: provider.clone(),
            message: message.clone(),
        };
        assert_eq!(code_for(&capacity), 71);
        assert_eq!(code_for(&Error::QuotaExceeded { provider, message }), 72);
    }

    #[test]
    fn revoke_not_acknowledged_maps_to_76() {
        let e = Error::RevokeNotAcknowledged {
            node: "box-1".into(),
            reason: "offline".into(),
        };
        assert_eq!(code_for(&e), 76);
    }

    #[test]
    fn memory_exhausted_maps_to_77() {
        let reason = "the kernel ended 1 process".into();
        let e = Error::MemoryExhausted { reason };
        assert_eq!(code_for(&e), 77);
        assert_eq!(e.to_string(), "memory ran out: the kernel ended 1 process");
    }

    #[test]
    fn lease_fenced_and_plugin_failed_exit_codes() {
        assert_eq!(
            code_for(&Error::LeaseFenced {
                space: "s".into(),
                workspace: "w".into(),
                reason: "epoch".into(),
            }),
            75
        );
        assert_eq!(
            code_for(&Error::PluginFailed {
                plugin: "aws".into(),
                code: "provider".into(),
                message: "boom".into(),
            }),
            70
        );
    }
}
