//! Marks: the newest root a host has accepted for a shared slice, and the order between them.

use crate::{
    error::{Result, SpaceError},
    model::{lease_mark::parse_decimal, Blake3Digest, SliceKind, SliceRoot},
};
use serde::{Deserialize, Serialize};
use std::{fmt, str::FromStr};

/// One of the two slices that every host shares.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SharedSlice {
    /// Objects that are never changed, and `artifacts/`.
    UnionCas,
    /// Names that change: refs, heads, config and `shared/`.
    Coord,
}

impl SharedSlice {
    /// Both slices, in the order in which they are written.
    pub const ALL: [Self; 2] = [Self::UnionCas, Self::Coord];

    /// Kind that records and snapshot headers use.
    #[must_use]
    pub const fn kind(self) -> SliceKind {
        match self {
            Self::UnionCas => SliceKind::UnionCas,
            Self::Coord => SliceKind::Coord,
        }
    }

    /// Object key of the root.
    #[must_use]
    pub const fn root_key(self) -> &'static str {
        match self {
            Self::UnionCas => "roots/union_cas.sealed",
            Self::Coord => "roots/coord.sealed",
        }
    }

    /// Written form used in options, messages and on the wire.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::UnionCas => "union-cas",
            Self::Coord => "coord",
        }
    }
}

impl fmt::Display for SharedSlice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for SharedSlice {
    type Err = SpaceError;

    fn from_str(s: &str) -> Result<Self> {
        let known = Self::ALL.into_iter().find(|slice| slice.as_str() == s);
        known.ok_or_else(|| invalid("slice must be 'union-cas' or 'coord'"))
    }
}

/// `seq`, `updated_at` and `root_snapshot` of one [`SliceRoot`].
///
/// [`RootMark::is_newer_than`] and [`RootMark::passes`] are the only comparisons of roots and
/// marks; nothing else compares the fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RootMark {
    /// Sequence number of the root (`>= 1`).
    pub seq: u64,
    /// `SliceRoot.updated_at` in Unix seconds.
    pub updated_at: u64,
    /// Snapshot named by the root.
    pub root_snapshot: Blake3Digest,
}

impl RootMark {
    /// Return the mark of `root`.
    #[must_use]
    pub const fn of(root: &SliceRoot) -> Self {
        Self {
            seq: root.seq,
            updated_at: root.updated_at,
            root_snapshot: root.root_snapshot,
        }
    }

    /// Whether `self` has the higher `seq` or, on the same one, the later `updated_at`.
    ///
    /// Two marks that differ only in the snapshot are not ordered: neither is newer.
    #[must_use]
    pub const fn is_newer_than(&self, other: &Self) -> bool {
        self.seq > other.seq || (self.seq == other.seq && self.updated_at > other.updated_at)
    }

    /// Whether a root with the mark `self` may be accepted by a host that holds `mark`.
    #[must_use]
    pub fn passes(&self, mark: &Self) -> bool {
        self.is_newer_than(mark) || self == mark
    }

    /// Validate bounds that the serialized form cannot express.
    pub fn validate(&self) -> Result<()> {
        if self.seq == 0 {
            return Err(invalid("seq must be >= 1"));
        }
        Ok(())
    }
}

fn invalid(reason: &str) -> SpaceError {
    SpaceError::InvalidIdentifier {
        kind: "root mark",
        reason: format!("{reason}; expected <slice>:<seq>:<updated_at>:<root_snapshot>"),
    }
}

impl fmt::Display for RootMark {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}:{}", self.seq, self.updated_at, self.root_snapshot)
    }
}

/// A mark with the slice it is for, as the operator writes it after `--mark`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NamedRootMark {
    /// Slice of the root.
    pub slice: SharedSlice,
    /// Mark of the root.
    pub mark: RootMark,
}

impl fmt::Display for NamedRootMark {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.slice, self.mark)
    }
}

impl FromStr for NamedRootMark {
    type Err = SpaceError;

    fn from_str(s: &str) -> Result<Self> {
        let mut fields = s.split(':');
        let mut next = || fields.next();
        let (Some(slice), Some(seq), Some(updated_at), Some(digest), None) =
            (next(), next(), next(), next(), next())
        else {
            return Err(invalid("must have exactly four fields"));
        };
        let number = |field| parse_decimal(field).map_err(|_| invalid("not a decimal number"));
        let mark = RootMark {
            seq: number(seq)?,
            updated_at: number(updated_at)?,
            root_snapshot: Blake3Digest::from_hex(digest)
                .map_err(|_| invalid("snapshot must be 64 lowercase hexadecimal characters"))?,
        };
        mark.validate()?;
        let named = Self {
            slice: slice.parse()?,
            mark,
        };
        debug_assert_eq!(named.to_string(), s);
        Ok(named)
    }
}

/// The marks of both roots, as far as a host has any.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct RootMarks {
    /// Mark of `roots/union_cas.sealed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub union_cas: Option<RootMark>,
    /// Mark of `roots/coord.sealed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coord: Option<RootMark>,
}

impl RootMarks {
    /// The mark of `slice`.
    #[must_use]
    pub const fn get(&self, slice: SharedSlice) -> Option<RootMark> {
        match slice {
            SharedSlice::UnionCas => self.union_cas,
            SharedSlice::Coord => self.coord,
        }
    }

    /// Set the mark of `slice`.
    pub const fn set(&mut self, slice: SharedSlice, mark: Option<RootMark>) {
        match slice {
            SharedSlice::UnionCas => self.union_cas = mark,
            SharedSlice::Coord => self.coord = mark,
        }
    }

    /// Take `mark` if it is newer than the one of `slice`. Returns whether it was.
    pub fn raise(&mut self, slice: SharedSlice, mark: RootMark) -> bool {
        let is_newer = self.get(slice).is_none_or(|old| mark.is_newer_than(&old));
        if is_newer {
            self.set(slice, Some(mark));
        }
        is_newer
    }

    /// Whether there is no mark.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.union_cas.is_none() && self.coord.is_none()
    }

    /// Every mark with its slice.
    pub fn named(&self) -> impl Iterator<Item = NamedRootMark> + '_ {
        SharedSlice::ALL.into_iter().filter_map(|slice| {
            let mark = self.get(slice)?;
            Some(NamedRootMark { slice, mark })
        })
    }

    /// Validate every mark.
    pub fn validate(&self) -> Result<()> {
        self.named().try_for_each(|named| named.mark.validate())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mark(seq: u64, updated_at: u64, snapshot: u8) -> RootMark {
        RootMark {
            seq,
            updated_at,
            root_snapshot: Blake3Digest::from_bytes([snapshot; 32]),
        }
    }

    #[test]
    fn order_uses_seq_then_time_and_never_the_snapshot() {
        let held = mark(5, 1_000, 1);
        for refused in [
            mark(4, 9_000, 2),
            mark(5, 999, 1),
            mark(5, 1_000, 2),
            mark(4, 1_000, 1),
        ] {
            assert!(!refused.passes(&held), "{refused} passed {held}");
            assert!(!refused.is_newer_than(&held));
        }
        assert!(held.passes(&held) && !held.is_newer_than(&held));
        for newer in [mark(5, 1_001, 2), mark(6, 10, 2)] {
            assert!(newer.passes(&held) && newer.is_newer_than(&held));
        }
        assert!(mark(0, 1, 1).validate().is_err() && mark(1, 0, 1).validate().is_ok());
    }

    #[test]
    fn a_mark_only_goes_up_and_only_for_its_slice() {
        let mut marks = RootMarks::default();
        assert!(marks.is_empty() && marks.named().next().is_none());
        assert!(marks.raise(SharedSlice::Coord, mark(3, 5, 1)));
        assert!(!marks.raise(SharedSlice::Coord, mark(3, 5, 2)));
        assert!(!marks.raise(SharedSlice::Coord, mark(2, 9, 1)));
        assert!(marks.raise(SharedSlice::Coord, mark(3, 6, 2)));
        assert_eq!(marks.get(SharedSlice::Coord), Some(mark(3, 6, 2)));
        assert_eq!(marks.get(SharedSlice::UnionCas), None);
        assert!(!marks.is_empty() && marks.validate().is_ok());
        marks.set(SharedSlice::UnionCas, Some(mark(0, 6, 2)));
        assert!(marks.validate().is_err());
    }

    #[test]
    fn written_form_round_trips_and_rejects_every_other_form() {
        for slice in SharedSlice::ALL {
            let named = NamedRootMark {
                slice,
                mark: mark(u64::MAX, 0, 0xff),
            };
            assert_eq!(named.to_string().parse::<NamedRootMark>().unwrap(), named);
            assert_eq!(
                crate::crypto::s3_keys::slice_root(slice.kind()),
                Some(slice.root_key())
            );
        }
        let hex = "ab".repeat(32);
        assert!(format!("coord:3:4:{hex}").parse::<NamedRootMark>().is_ok());
        for bad in [
            String::new(),
            format!("3:4:{hex}"),
            format!("leased-workspace:3:4:{hex}"),
            format!("Coord:3:4:{hex}"),
            format!("coord:0:4:{hex}"),
            format!("coord:03:4:{hex}"),
            format!("coord:3:+4:{hex}"),
            format!("coord:3:4:{hex}:"),
            format!("coord:3:4:{}", hex.to_uppercase()),
            format!("coord:3::{hex}"),
        ] {
            assert!(bad.parse::<NamedRootMark>().is_err(), "accepted {bad:?}");
        }
        let json = serde_json::to_string(&RootMarks {
            union_cas: Some(mark(1, 2, 3)),
            coord: None,
        });
        assert!(json.unwrap().starts_with("{\"union-cas\":{\"seq\":1"));
    }
}
