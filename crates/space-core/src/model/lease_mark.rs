//! Marks: the newest lease a host has accepted for a workspace, and the order between them.

use crate::{
    error::{Result, SpaceError},
    model::{Blake3Digest, WorkspaceLease},
};
use serde::{Deserialize, Serialize};
use std::{fmt, str::FromStr};

/// `epoch`, `updated_at` and `root_snapshot` of one [`WorkspaceLease`].
///
/// [`LeaseMark::is_newer_than`] and [`LeaseMark::passes`] are the only comparisons of leases
/// and marks; nothing else compares the fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LeaseMark {
    /// Fencing epoch of the lease (`>= 1`).
    pub epoch: u64,
    /// `WorkspaceLease.updated_at` in Unix seconds.
    pub updated_at: u64,
    /// Snapshot named by the lease.
    pub root_snapshot: Blake3Digest,
}

impl LeaseMark {
    /// Return the mark of `lease`.
    #[must_use]
    pub const fn of(lease: &WorkspaceLease) -> Self {
        Self {
            epoch: lease.epoch,
            updated_at: lease.updated_at,
            root_snapshot: lease.root_snapshot,
        }
    }

    /// Whether `self` has the higher epoch or, on the same epoch, the later `updated_at`.
    ///
    /// Two marks that differ only in the snapshot are not ordered: neither is newer.
    #[must_use]
    pub const fn is_newer_than(&self, other: &Self) -> bool {
        self.epoch > other.epoch
            || (self.epoch == other.epoch && self.updated_at > other.updated_at)
    }

    /// Whether a lease with the mark `self` may be accepted by a host that holds `mark`.
    #[must_use]
    pub fn passes(&self, mark: &Self) -> bool {
        self.is_newer_than(mark) || self == mark
    }

    /// Validate bounds that the serialized form cannot express.
    pub fn validate(&self) -> Result<()> {
        if self.epoch == 0 {
            return Err(invalid("epoch must be >= 1"));
        }
        Ok(())
    }
}

fn invalid(reason: &str) -> SpaceError {
    SpaceError::InvalidIdentifier {
        kind: "lease mark",
        reason: format!("{reason}; expected <epoch>:<updated_at>:<root_snapshot>"),
    }
}

/// Parse a decimal integer without a sign, spaces or leading zeros.
pub(super) fn parse_decimal(field: &str) -> Result<u64> {
    let digits_only = !field.is_empty() && field.bytes().all(|b| b.is_ascii_digit());
    let padded = field.len() > 1 && field.starts_with('0');
    if !digits_only || padded {
        return Err(invalid(
            "numbers must be decimal digits without leading zeros",
        ));
    }
    field.parse().map_err(|_| invalid("number out of range"))
}

impl fmt::Display for LeaseMark {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}:{}:{}",
            self.epoch, self.updated_at, self.root_snapshot
        )
    }
}

impl FromStr for LeaseMark {
    type Err = SpaceError;

    fn from_str(s: &str) -> Result<Self> {
        let mut fields = s.split(':');
        let (Some(epoch), Some(updated_at), Some(digest), None) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            return Err(invalid("must have exactly three fields"));
        };
        let mark = Self {
            epoch: parse_decimal(epoch)?,
            updated_at: parse_decimal(updated_at)?,
            root_snapshot: Blake3Digest::from_hex(digest)
                .map_err(|_| invalid("snapshot must be 64 lowercase hexadecimal characters"))?,
        };
        mark.validate()?;
        debug_assert_eq!(mark.to_string(), s);
        Ok(mark)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::merkle::empty_workspace_digest;

    fn mark(epoch: u64, updated_at: u64, snapshot: u8) -> LeaseMark {
        LeaseMark {
            epoch,
            updated_at,
            root_snapshot: Blake3Digest::from_bytes([snapshot; 32]),
        }
    }

    #[test]
    fn order_uses_epoch_then_time_and_never_the_snapshot() {
        let held = mark(5, 1_000, 1);
        for refused in [
            mark(4, 1_000, 1),
            mark(4, 9_000, 2),
            mark(5, 999, 1),
            mark(5, 1_000, 2),
        ] {
            assert!(!refused.passes(&held), "{refused} passed {held}");
            assert!(!refused.is_newer_than(&held));
        }
        assert!(held.passes(&held) && !held.is_newer_than(&held));
        for newer in [mark(5, 1_001, 2), mark(6, 1_000, 2), mark(6, 10, 2)] {
            assert!(newer.passes(&held) && newer.is_newer_than(&held));
            assert!(!held.is_newer_than(&newer));
        }
        assert!(!mark(5, 1_000, 2).is_newer_than(&held));
    }

    #[test]
    fn written_form_round_trips_and_rejects_every_other_form() {
        let empty = LeaseMark {
            epoch: 1,
            updated_at: 0,
            root_snapshot: empty_workspace_digest(),
        };
        for good in [empty, mark(1, 1, 7), mark(u64::MAX, u64::MAX, 0xff)] {
            assert_eq!(good.to_string().parse::<LeaseMark>().unwrap(), good);
        }
        let hex = "ab".repeat(32);
        assert!(format!("3:1700000000:{hex}").parse::<LeaseMark>().is_ok());
        for bad in [
            String::new(),
            format!("3:{hex}"),
            format!("3:4:{hex}:5"),
            format!(":4:{hex}"),
            format!("3::{hex}"),
            "3:4:".to_owned(),
            format!("+3:4:{hex}"),
            format!("3:-4:{hex}"),
            format!("03:4:{hex}"),
            format!("3:04:{hex}"),
            format!("3:00:{hex}"),
            format!(" 3:4:{hex}"),
            format!("3: 4:{hex}"),
            format!("3:4:{hex} "),
            format!("0:4:{hex}"),
            format!("18446744073709551616:4:{hex}"),
            format!("3:18446744073709551616:{hex}"),
            format!("3:4:{}", &hex[1..]),
            format!("3:4:{hex}a"),
            format!("3:4:{}", hex.to_uppercase()),
        ] {
            assert!(bad.parse::<LeaseMark>().is_err(), "accepted {bad:?}");
        }
        assert!(mark(0, 1, 1).validate().is_err());
    }
}
