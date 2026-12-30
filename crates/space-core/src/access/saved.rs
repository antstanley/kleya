//! The copy of the access record that a host or machine keeps in a file.

use super::VerifiedAccess;
use crate::{
    error::{Result, SpaceError},
    limits::ACCESS_RECORD_BYTES_MAX,
    model::{HybridSigningPublicKey, SpaceId},
};
use std::{fs::File, io::Read as _, path::Path};

/// Read a saved access record. Only a missing file means that there is no copy.
///
/// Any other file that cannot be used stops the caller with `Validation`, which names the file
/// and gives `advice`: the record in the store must not be taken in its place.
pub fn read_saved_access(
    path: &Path,
    space_id: &SpaceId,
    root_public_key: &HybridSigningPublicKey,
    advice: &str,
) -> Result<Option<VerifiedAccess>> {
    let unusable = |reason: String| SpaceError::Validation {
        reason: format!(
            "the saved access record '{}' cannot be used: {reason}; {advice}",
            path.display()
        ),
    };
    let Some(bytes) = read_file(path, ACCESS_RECORD_BYTES_MAX).map_err(unusable)? else {
        return Ok(None);
    };
    let record = VerifiedAccess::decode(&bytes, space_id, root_public_key);
    record.map(Some).map_err(|e| unusable(e.to_string()))
}

/// Read a regular file of at most `bytes_max` bytes.
pub(crate) fn read_file(
    path: &Path,
    bytes_max: usize,
) -> std::result::Result<Option<Vec<u8>>, String> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => return Err("it is not a regular file".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
    }
    let file = File::open(path).map_err(|e| e.to_string())?;
    let limit = bytes_max as u64;
    let mut bytes = Vec::new();
    let read = file.take(limit + 1).read_to_end(&mut bytes);
    read.map_err(|e| e.to_string())?;
    if bytes.len() as u64 > limit {
        return Err(format!("it is larger than {limit} bytes"));
    }
    Ok(Some(bytes))
}
