//! The plaintext record that says where a host has files of a local copy.

use crate::{
    crypto::random_bytes,
    error::{Result, SpaceError},
    limits::{COPY_RECORD_BYTES_MAX, MOUNTPOINT_BYTES_MAX},
    model::{SpaceId, SpaceName},
};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{ErrorKind, Read as _},
    path::{Path, PathBuf},
};

const COPY_ID_BYTES: usize = 16;

/// The record of a local copy. It needs no key, so that the files can be found and deleted without
/// one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalCopyRecord {
    /// Always `1`.
    pub version: u32,
    /// Identity of the Space.
    pub space_id: SpaceId,
    /// Absolute path of the copy.
    pub path: PathBuf,
    /// 16 random bytes as hex, also in the copy itself.
    pub copy_id: String,
    /// The boot in which the copy was made. After another one its files may be older than what the
    /// store has, and nothing tells which are, so no pass reads them any more.
    pub boot_id: String,
}

fn invalid(reason: String) -> SpaceError {
    SpaceError::Validation { reason }
}

fn is_hex(text: &str, len: usize) -> bool {
    let is_digit = |digit: u8| digit.is_ascii_digit() || (b'a'..=b'f').contains(&digit);
    text.len() == len && text.bytes().all(is_digit)
}

fn is_boot_id(id: &str) -> bool {
    let parts: Vec<&str> = id.split('-').collect();
    let lengths = [8, 4, 4, 4, 12];
    parts.len() == lengths.len()
        && parts
            .iter()
            .zip(lengths)
            .all(|(part, len)| is_hex(part, len))
}

impl LocalCopyRecord {
    /// Name of the record in the state directory of the Space.
    pub const FILE: &'static str = "copy.json";
    /// Version that this program writes and reads.
    pub const VERSION: u32 = 1;

    /// A record for a new copy at `path`, which has to be absolute, made in the boot `boot_id`.
    pub fn new(space_id: SpaceId, path: PathBuf, boot_id: String) -> Result<Self> {
        let id: [u8; COPY_ID_BYTES] = random_bytes()?;
        let record = Self {
            version: Self::VERSION,
            space_id,
            path,
            copy_id: format!("{:032x}", u128::from_be_bytes(id)),
            boot_id,
        };
        record.validate()?;
        Ok(record)
    }

    /// Fail if this is no record that a daemon has written.
    pub fn validate(&self) -> Result<()> {
        let is_valid = self.version == Self::VERSION
            && self.path.is_absolute()
            && self.path.as_os_str().len() <= MOUNTPOINT_BYTES_MAX
            && is_hex(&self.copy_id, COPY_ID_BYTES * 2)
            && is_boot_id(&self.boot_id);
        if is_valid {
            return Ok(());
        }
        Err(invalid("the record of the local copy is damaged".into()))
    }

    /// Where the state of `space` is below the base directory for Space state, with this record.
    #[must_use]
    pub fn space_dir(state_dir: &Path, space: &SpaceName) -> PathBuf {
        state_dir.join(space.as_str())
    }

    /// Read the record in `space_dir`. `None` if this host has no copy of the Space.
    pub fn read(space_dir: &Path) -> Result<Option<Self>> {
        let path = space_dir.join(Self::FILE);
        // Whatever else is in its place is not read, and opening it must not block.
        match fs::symlink_metadata(&path) {
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err.into()),
            Ok(there) if !there.is_file() => {
                return Err(invalid(format!("{} is no regular file", path.display())));
            }
            Ok(_) => {}
        }
        let mut json = Vec::new();
        let limit = COPY_RECORD_BYTES_MAX + 1;
        fs::File::open(&path)?.take(limit).read_to_end(&mut json)?;
        let damaged = |reason: String| invalid(format!("{}: {reason}", path.display()));
        if json.len() as u64 > COPY_RECORD_BYTES_MAX {
            return Err(damaged("the record is too large".into()));
        }
        let record: Self = serde_json::from_slice(&json).map_err(|err| damaged(err.to_string()))?;
        record.validate().map_err(|err| damaged(err.to_string()))?;
        Ok(Some(record))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Blake3Digest;

    const BOOT: &str = "0f3c2a10-1b2c-4d5e-8f90-0a1b2c3d4e5f";

    fn record(path: &str) -> Result<LocalCopyRecord> {
        let id = Blake3Digest::hash(b"a Space");
        let space_id = serde_json::from_value(serde_json::json!(id.to_hex())).unwrap();
        LocalCopyRecord::new(space_id, path.into(), BOOT.into())
    }

    #[test]
    fn a_record_is_read_as_it_was_written_and_a_damaged_one_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(LocalCopyRecord::read(dir.path()).unwrap(), None);
        let written = record("/somewhere").unwrap();
        let json = serde_json::to_string(&written).unwrap();
        let path = dir.path().join(LocalCopyRecord::FILE);
        fs::write(&path, &json).unwrap();
        assert_eq!(LocalCopyRecord::read(dir.path()).unwrap(), Some(written));
        for (from, to) in [
            ("\"version\":1", "\"version\":2"),
            ("/somewhere", "somewhere"),
            ("\"copy_id\":\"", "\"copy_id\":\"f"),
            ("\"boot_id\":\"", "\"boot_id\":\"f"),
            ("{", "{\"x\":1,"),
        ] {
            fs::write(&path, json.replacen(from, to, 1)).unwrap();
            assert!(LocalCopyRecord::read(dir.path()).is_err(), "{from}");
        }
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(LocalCopyRecord::read(dir.path()).is_err());
    }

    #[test]
    fn a_record_is_read_up_to_its_limit() {
        let dir = tempfile::tempdir().unwrap();
        let json = serde_json::to_string(&record("/x").unwrap()).unwrap();
        let limit = usize::try_from(COPY_RECORD_BYTES_MAX).unwrap();
        for (len, fits) in [(limit - 1, true), (limit, true), (limit + 1, false)] {
            let padded = format!("{json}{}", " ".repeat(len - json.len()));
            fs::write(dir.path().join(LocalCopyRecord::FILE), padded).unwrap();
            assert_eq!(LocalCopyRecord::read(dir.path()).is_ok(), fits, "{len}");
        }
    }

    #[test]
    fn a_path_has_a_limit() {
        for (len, fits) in [
            (MOUNTPOINT_BYTES_MAX - 1, true),
            (MOUNTPOINT_BYTES_MAX, true),
            (MOUNTPOINT_BYTES_MAX + 1, false),
        ] {
            assert_eq!(record(&format!("/{}", "x".repeat(len - 1))).is_ok(), fits);
        }
    }
}
