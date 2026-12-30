//! What the format record of a Space means: whether a host may use what others have stored.
//!
//! "Format of the shared data" in `03-sparse-storage-and-s3.md` has the rules.

use crate::{
    access::saved::read_file,
    crypto::format::verify_space_format,
    error::{Result, SpaceError},
    limits::{FORMAT_RECORD_BYTES_MAX, SPACE_FORMAT_FIRST},
    model::{HybridSigningPublicKey, SpaceFormat, SpaceId, SpaceName},
    ports::{ConditionalObject, PutCondition},
};
use std::{fmt, path::Path};

/// A format record whose root signature was checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedFormat(SpaceFormat);

impl VerifiedFormat {
    /// Verify `record` as one of the Space `space_id`.
    pub fn verify(
        record: SpaceFormat,
        space_id: &SpaceId,
        root_public_key: &HybridSigningPublicKey,
    ) -> Result<Self> {
        verify_space_format(&record, space_id, root_public_key)?;
        assert!(record.format > SPACE_FORMAT_FIRST);
        Ok(Self(record))
    }

    /// Decode and verify the JSON of a stored or saved record.
    pub fn decode(
        bytes: &[u8],
        space_id: &SpaceId,
        root_public_key: &HybridSigningPublicKey,
    ) -> Result<Self> {
        if bytes.len() > FORMAT_RECORD_BYTES_MAX {
            return Err(SpaceError::PayloadTooLarge {
                kind: "format record",
                bytes: bytes.len(),
                max: FORMAT_RECORD_BYTES_MAX,
            });
        }
        let record = serde_json::from_slice(bytes).map_err(|e| SpaceError::Serialization {
            reason: format!("format record JSON decoding failed: {e}"),
        })?;
        Self::verify(record, space_id, root_public_key)
    }

    /// The bytes that are stored and saved.
    pub fn encode(&self) -> Result<Vec<u8>> {
        let bytes = serde_json::to_vec(&self.0).map_err(|e| SpaceError::Serialization {
            reason: format!("format record JSON encoding failed: {e}"),
        })?;
        assert!(bytes.len() <= FORMAT_RECORD_BYTES_MAX);
        Ok(bytes)
    }

    /// The format.
    #[must_use]
    pub const fn number(&self) -> u32 {
        self.0.format
    }
}

/// The format that `record` says, or the first one.
#[must_use]
pub fn number_of(record: Option<&VerifiedFormat>) -> u32 {
    record.map_or(SPACE_FORMAT_FIRST, VerifiedFormat::number)
}

/// The higher one of two records.
#[must_use]
pub fn highest(a: Option<VerifiedFormat>, b: Option<VerifiedFormat>) -> Option<VerifiedFormat> {
    if number_of(a.as_ref()) >= number_of(b.as_ref()) {
        a
    } else {
        b
    }
}

/// What `format.signed` was when it was read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredFormat {
    /// `ETag` of the object, if there is one.
    pub etag: Option<String>,
    /// The record, if it verified.
    pub record: Option<VerifiedFormat>,
    /// What is wrong with an object that is no record of this Space.
    pub unusable: Option<String>,
}

impl StoredFormat {
    /// Verify the object that was read as `format.signed`. One that is unchanged counts as absent,
    /// so the caller has to look for that first.
    #[must_use]
    pub fn judge(
        object: ConditionalObject,
        space_id: &SpaceId,
        root_public_key: &HybridSigningPublicKey,
    ) -> Self {
        let ConditionalObject::Found(object) = object else {
            return Self {
                etag: None,
                record: None,
                unusable: None,
            };
        };
        let (record, unusable) =
            match VerifiedFormat::decode(&object.bytes, space_id, root_public_key) {
                Ok(record) => (Some(record), None),
                Err(err) => (None, Some(err.to_string())),
            };
        Self {
            etag: Some(object.etag),
            record,
            unusable,
        }
    }

    /// Condition under which a write replaces exactly what was read.
    #[must_use]
    pub fn replace_condition(&self) -> PutCondition {
        let etag = self.etag.clone();
        etag.map_or(PutCondition::IfNoneMatchStar, PutCondition::IfMatch)
    }
}

/// Read a saved format record. Only a missing file means that there is no copy.
///
/// Any other file that cannot be used stops the caller with `Validation`, which names the file: a
/// lower record in the store must not be taken in its place.
pub fn read_saved_format(
    path: &Path,
    space_id: &SpaceId,
    root_public_key: &HybridSigningPublicKey,
) -> Result<Option<VerifiedFormat>> {
    let unusable = |reason: String| SpaceError::Validation {
        reason: format!(
            "the saved format record '{}' cannot be used: {reason}; delete it only if it is \
             certain that the Space was not used with a newer Kleya than this one, and then \
             repeat the command",
            path.display()
        ),
    };
    let Some(bytes) = read_file(path, FORMAT_RECORD_BYTES_MAX).map_err(unusable)? else {
        return Ok(None);
    };
    let record = VerifiedFormat::decode(&bytes, space_id, root_public_key);
    record.map(Some).map_err(|e| unusable(e.to_string()))
}

/// Why a host neither uses what others share nor gives them anything but its own work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outdated {
    /// Space handle.
    pub space: SpaceName,
    /// Format of the Space.
    pub format: u32,
    /// Newest format that the host knows.
    pub known: u32,
    /// Whether changes in the shared areas wait on the host.
    pub changes_wait: bool,
}

impl Outdated {
    /// The last sentence of the message, which says how to update the host.
    ///
    /// It is a constant part, so that `kleya` can put the commands for a Node in its place.
    #[must_use]
    pub fn advice(space: &SpaceName, changes_wait: bool) -> String {
        let offline = if changes_wait { OFFLINE } else { "" };
        format!(
            "Update Kleya here, then run: kleya space unmount {space}{offline}, and mount it again"
        )
    }
}

/// Part of the message with which changes in the shared areas wait.
const OFFLINE: &str = " --offline";

impl Outdated {
    /// Whether `message` is that of a host on which changes in the shared areas wait.
    #[must_use]
    pub fn says_that_changes_wait(message: &str) -> bool {
        message.contains(OFFLINE)
    }
}

impl fmt::Display for Outdated {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        assert!(self.format > self.known);
        write!(
            f,
            "this host is outdated: the Space is used with a newer Kleya, whose shared branches \
             and files this one could damage (format {}, this host has {}). Your edits and commits \
             here are kept. {}",
            self.format,
            self.known,
            Self::advice(&self.space, self.changes_wait)
        )
    }
}

impl From<Outdated> for SpaceError {
    fn from(outdated: Outdated) -> Self {
        Self::Outdated(Box::new(outdated))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        crypto::{sign_space_format, HybridSigningKeyPair},
        limits::ACCESS_RECORD_BYTES_MAX,
        ports::ObjectData,
    };

    struct Keys {
        root: HybridSigningKeyPair,
        other: HybridSigningKeyPair,
    }

    fn keys() -> Keys {
        let new = || HybridSigningKeyPair::generate().unwrap();
        Keys {
            root: new(),
            other: new(),
        }
    }

    fn decode(keys: &Keys, bytes: &[u8]) -> Result<VerifiedFormat> {
        VerifiedFormat::decode(bytes, &keys.root.space_id(), keys.root.public_key())
    }

    fn json(record: &SpaceFormat) -> Vec<u8> {
        serde_json::to_vec(record).unwrap()
    }

    #[test]
    fn a_record_counts_only_as_the_root_key_signed_it() {
        let keys = keys();
        let record = sign_space_format(&keys.root, 3).unwrap();
        let read = decode(&keys, &json(&record)).unwrap();
        assert_eq!(read.number(), 3);
        assert_eq!(decode(&keys, &read.encode().unwrap()).unwrap(), read);
        assert!(read.encode().unwrap().len() * 2 < FORMAT_RECORD_BYTES_MAX);

        // Another number, another Space, another signer, and a field that this build does not know.
        let mut raised = record.clone();
        raised.format = 4;
        let foreign = sign_space_format(&keys.other, 3).unwrap();
        let mut renamed = foreign.clone();
        renamed.space_id = keys.root.space_id();
        for bad in [raised, foreign, renamed] {
            assert!(decode(&keys, &json(&bad)).is_err(), "{bad:?}");
        }
        let mut wider = serde_json::to_value(&record).unwrap();
        wider["note"] = "x".into();
        assert!(decode(&keys, &serde_json::to_vec(&wider).unwrap()).is_err());
        assert!(decode(&keys, b"").is_err());
    }

    #[test]
    fn the_numbers_of_a_record_are_two_to_the_largest() {
        let keys = keys();
        for (number, is_valid) in [
            (0, false),
            (1, false),
            (2, true),
            (3, true),
            (u32::MAX, true),
        ] {
            let signed = sign_space_format(&keys.root, number);
            assert_eq!(signed.is_ok(), is_valid, "{number}");
        }
        let record = sign_space_format(&keys.root, u32::MAX).unwrap();
        let beyond = String::from_utf8(json(&record)).unwrap();
        let beyond = beyond.replace("4294967295", "4294967296");
        assert!(decode(&keys, beyond.as_bytes()).is_err());
    }

    #[test]
    fn an_object_is_read_up_to_the_limit() {
        let keys = keys();
        let mut bytes = json(&sign_space_format(&keys.root, 2).unwrap());
        for (len, is_read) in [
            (FORMAT_RECORD_BYTES_MAX - 1, true),
            (FORMAT_RECORD_BYTES_MAX, true),
            (FORMAT_RECORD_BYTES_MAX + 1, false),
            (ACCESS_RECORD_BYTES_MAX, false),
        ] {
            bytes.resize(len, b' ');
            assert_eq!(decode(&keys, &bytes).is_ok(), is_read, "{len}");
        }
    }

    #[test]
    fn what_was_read_is_exactly_what_a_write_replaces() {
        let keys = keys();
        let judge =
            |object| StoredFormat::judge(object, &keys.root.space_id(), keys.root.public_key());
        let found = |bytes: Vec<u8>| {
            let etag = "e1".to_owned();
            judge(ConditionalObject::Found(ObjectData { bytes, etag }))
        };
        let absent = judge(ConditionalObject::Absent);
        assert_eq!(absent.replace_condition(), PutCondition::IfNoneMatchStar);
        assert_eq!(number_of(absent.record.as_ref()), SPACE_FORMAT_FIRST);
        assert_eq!(absent.unusable, None);

        let good = found(json(&sign_space_format(&keys.root, 7).unwrap()));
        assert_eq!(number_of(good.record.as_ref()), 7);
        assert_eq!(good.unusable, None);
        let damaged = found(b"{".to_vec());
        assert!(damaged.record.is_none() && damaged.unusable.is_some());
        for stored in [good, damaged] {
            let condition = stored.replace_condition();
            assert_eq!(condition, PutCondition::IfMatch("e1".into()));
        }
    }

    #[test]
    fn the_highest_record_counts() {
        let keys = keys();
        let record = |number| {
            let record = sign_space_format(&keys.root, number).unwrap();
            let (id, root) = (keys.root.space_id(), keys.root.public_key());
            Some(VerifiedFormat::verify(record, &id, root).unwrap())
        };
        for (a, b, expected) in [
            (None, None, 1),
            (record(2), None, 2),
            (None, record(2), 2),
            (record(3), record(2), 3),
            (record(2), record(3), 3),
        ] {
            assert_eq!(number_of(highest(a, b).as_ref()), expected);
        }
    }

    #[test]
    fn only_a_missing_copy_means_that_there_is_none() {
        let keys = keys();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("format.signed");
        let read = || read_saved_format(&path, &keys.root.space_id(), keys.root.public_key());
        assert_eq!(read().unwrap(), None);
        std::fs::write(&path, json(&sign_space_format(&keys.root, 2).unwrap())).unwrap();
        assert_eq!(number_of(read().unwrap().as_ref()), 2);
        std::fs::write(&path, b"damaged").unwrap();
        let refused = read().unwrap_err();
        assert_eq!(refused.exit_code().code(), 2);
        let text = refused.to_string();
        assert!(text.contains("format.signed") && text.contains("delete it only if"));
    }

    #[test]
    fn the_message_says_what_is_kept_and_what_helps() {
        let mut outdated = Outdated {
            space: SpaceName::new("work").unwrap(),
            format: 3,
            known: 2,
            changes_wait: false,
        };
        let expected = "this host is outdated: the Space is used with a newer Kleya, whose shared \
                        branches and files this one could damage (format 3, this host has 2). Your \
                        edits and commits here are kept. Update Kleya here, then run: kleya space \
                        unmount work, and mount it again";
        assert_eq!(outdated.to_string(), expected);
        outdated.changes_wait = true;
        let waiting = outdated.to_string();
        assert!(waiting.ends_with("kleya space unmount work --offline, and mount it again"));
        assert_eq!(SpaceError::from(outdated).exit_code().code(), 2);
        let command = SpaceError::OutdatedCommand {
            space: SpaceName::new("work").unwrap(),
            format: 3,
            known: 2,
        };
        assert_eq!(command.exit_code().code(), 2);
        assert!(command.to_string().contains("(format 3, this kleya has 2)"));
    }
}
