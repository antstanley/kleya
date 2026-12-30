//! The record that says up to which format hosts may store data in a Space.

use crate::{
    error::{Result, SpaceError},
    limits::SPACE_FORMAT_FIRST,
    model::{HybridSignature, SpaceId},
};
use serde::{Deserialize, Serialize};

/// Root-signed `format.signed`. A Space without it has the first format.
///
/// Its fields never change, in no format, because a host of any version has to read it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpaceFormat {
    /// The Space.
    pub space_id: SpaceId,
    /// Highest format that a host may store, at least 2.
    pub format: u32,
    /// Signature of the root key.
    pub signature: HybridSignature,
}

impl SpaceFormat {
    /// Refuse a number that no record can have.
    pub fn validate(&self) -> Result<()> {
        if self.format <= SPACE_FORMAT_FIRST {
            return Err(SpaceError::Validation {
                reason: format!("a format record cannot say {}", self.format),
            });
        }
        Ok(())
    }
}
