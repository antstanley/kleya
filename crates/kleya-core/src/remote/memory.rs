//! Size of the memory that a session on a Node may use.

use super::invalid;
use crate::{
    limits::{SESSION_MEMORY_BYTES_MAX, SESSION_MEMORY_BYTES_MIN},
    Error, Result,
};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::{fmt, str::FromStr};

const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;
/// Most digits of a size. No number of them overflows in either unit.
const DIGITS_MAX: usize = 8;

const _: () = assert!(SESSION_MEMORY_BYTES_MIN.is_multiple_of(MIB));
const _: () = assert!(SESSION_MEMORY_BYTES_MAX.is_multiple_of(GIB));

/// A whole number of `MiB` or `GiB`, for example `8GiB`, from [`SESSION_MEMORY_BYTES_MIN`] to
/// [`SESSION_MEMORY_BYTES_MAX`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemorySize {
    bytes: u64,
}

impl MemorySize {
    /// The size in bytes.
    #[must_use]
    pub const fn bytes(self) -> u64 {
        self.bytes
    }
}

impl FromStr for MemorySize {
    type Err = Error;

    fn from_str(text: &str) -> Result<Self> {
        let units = [("MiB", MIB), ("GiB", GIB)];
        let parts = units
            .iter()
            .find_map(|(name, unit)| Some((text.strip_suffix(name)?, *unit)));
        let number = parts.filter(|(digits, _)| {
            (1..=DIGITS_MAX).contains(&digits.len())
                && digits.bytes().all(|b| b.is_ascii_digit())
                && !digits.starts_with('0')
        });
        let bytes = number.and_then(|(digits, unit)| digits.parse::<u64>().ok()?.checked_mul(unit));
        let bytes = bytes.ok_or_else(|| {
            invalid("expected a memory size such as 512MiB or 8GiB, without a fraction or space")
        })?;
        if !(SESSION_MEMORY_BYTES_MIN..=SESSION_MEMORY_BYTES_MAX).contains(&bytes) {
            return Err(invalid("expected a memory size from 64MiB to 16384GiB"));
        }
        Ok(Self { bytes })
    }
}

impl fmt::Display for MemorySize {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.bytes.is_multiple_of(GIB) {
            write!(f, "{}GiB", self.bytes / GIB)
        } else {
            write!(f, "{}MiB", self.bytes / MIB)
        }
    }
}

impl Serialize for MemorySize {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for MemorySize {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse().map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn sizes_from_the_smallest_to_the_largest_are_read() {
        for (text, bytes, shown) in [
            ("64MiB", 64 * MIB, "64MiB"),
            ("65MiB", 65 * MIB, "65MiB"),
            ("1024MiB", GIB, "1GiB"),
            ("1025MiB", GIB + MIB, "1025MiB"),
            ("8GiB", 8 * GIB, "8GiB"),
            ("16383GiB", 16_383 * GIB, "16383GiB"),
            ("16384GiB", 1 << 44, "16384GiB"),
            ("16777216MiB", 1 << 44, "16384GiB"),
        ] {
            let size: MemorySize = text.parse().unwrap();
            assert_eq!((size.bytes(), size.to_string().as_str()), (bytes, shown));
            let json = serde_json::to_string(&size).unwrap();
            assert_eq!(json, format!("\"{shown}\""));
            assert_eq!(serde_json::from_str::<MemorySize>(&json).unwrap(), size);
        }
    }

    #[test]
    fn everything_else_is_refused_with_the_reason() {
        for text in ["1MiB", "63MiB", "16385GiB", "16777217MiB", "99999999GiB"] {
            let refused = text.parse::<MemorySize>().unwrap_err().to_string();
            assert!(refused.contains("from 64MiB to 16384GiB"), "{refused}");
        }
        for text in [
            "",
            "GiB",
            "0GiB",
            "08GiB",
            "8",
            "8GB",
            "8G",
            "8gib",
            "8TiB",
            "1.5GiB",
            "-8GiB",
            "+8GiB",
            " 8GiB",
            "8 GiB",
            "8GiB\n",
            "\u{668}GiB",
            "100000000MiB",
            "18446744073709551616GiB",
        ] {
            let refused = text.parse::<MemorySize>().unwrap_err().to_string();
            assert!(refused.contains("such as 512MiB"), "{text:?}: {refused}");
        }
        assert!(serde_json::from_str::<MemorySize>("8589934592").is_err());
    }
}
