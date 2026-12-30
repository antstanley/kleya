//! The format of the Space as one host follows it.
//!
//! [`FormatFollower`] reads `format.signed`, keeps this host's copy of the record in
//! `<state_dir>/<space>/format.signed`, and stores it again where the store has an older one. Like
//! the follower of the access record, it never needs the daemon's state.
//!
//! Whoever has read what another host has stored calls [`FormatFollower::check`] afterwards, and
//! only then uses the data. "Format of the shared data" in `03-sparse-storage-and-s3.md` says why
//! that order is enough.

use crate::{access::in_time, lease_marks::replace_file};
use space_core::{
    authority::put_record,
    crypto::s3_keys,
    format::{highest, number_of, read_saved_format, Outdated, StoredFormat, VerifiedFormat},
    limits::SPACE_FORMAT_FIRST,
    model::{HybridSigningPublicKey, SpaceName},
    ports::{ConditionalObject, ObjectStore},
    Result,
};
use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicU32, Ordering},
};
use tracing::{info, warn};

/// File name inside `<state_dir>/<space>/`.
pub const FORMAT_FILE: &str = "format.signed";

/// Path of this host's copy of the format record.
#[must_use]
pub fn saved_format_path(state_dir: &Path, space: &SpaceName) -> PathBuf {
    state_dir.join(space.as_str()).join(FORMAT_FILE)
}

/// Store `record` in place of what `stored` was read as. Returns its `ETag`.
pub async fn put_format(
    store: &dyn ObjectStore,
    record: &VerifiedFormat,
    stored: &StoredFormat,
) -> Result<String> {
    let condition = stored.replace_condition();
    put_record(store, s3_keys::format_record(), record.encode()?, condition).await
}

/// What only a reader of the record needs.
#[derive(Default)]
struct Reading {
    /// The highest record that this host has seen. It is in the file.
    record: Option<VerifiedFormat>,
    /// `ETag` of the object that says the same. Without it, the next answer must not be shortened
    /// to "unchanged".
    etag: Option<String>,
}

/// Follows the format record of one Space.
pub struct FormatFollower {
    path: PathBuf,
    space: SpaceName,
    /// Newest format that this host knows.
    known: u32,
    /// Format of the Space, as far as this host has read it. It only goes up.
    format: AtomicU32,
    /// Held from a read until its result is saved.
    reading: tokio::sync::Mutex<Reading>,
}

impl FormatFollower {
    /// Follow the record of `space` that is saved at `path`, on a host that knows the format
    /// `known` and all before it.
    ///
    /// # Panics
    ///
    /// If `known` is 0, which is no format.
    #[must_use]
    pub fn new(path: PathBuf, space: SpaceName, known: u32) -> Self {
        assert!(known >= SPACE_FORMAT_FIRST);
        Self {
            path,
            space,
            known,
            format: AtomicU32::new(SPACE_FORMAT_FIRST),
            reading: tokio::sync::Mutex::default(),
        }
    }

    /// Newest format that this host knows.
    #[must_use]
    pub const fn known(&self) -> u32 {
        self.known
    }

    /// Why this host may use nothing of the others, if it is known to be outdated. That lasts for
    /// as long as this process, because the format never goes down.
    #[must_use]
    pub fn outdated(&self) -> Option<Outdated> {
        let format = self.format.load(Ordering::Acquire);
        (format > self.known).then(|| Outdated {
            space: self.space.clone(),
            format,
            known: self.known,
            changes_wait: false,
        })
    }

    /// Fail if this host is known to be outdated, without a request.
    pub fn check_known(&self) -> Result<()> {
        self.outdated()
            .map_or(Ok(()), |outdated| Err(outdated.into()))
    }

    /// Read the saved copy for a new attach. A file that cannot be used stops the attach.
    pub async fn load(&self, root: &HybridSigningPublicKey) -> Result<()> {
        let mut reading = self.reading.lock().await;
        let saved = read_saved_format(&self.path, &root.space_id()?, root)?;
        let is_older = number_of(saved.as_ref()) < number_of(reading.record.as_ref());
        reading.etag = None;
        if is_older {
            // Somebody has deleted or replaced the file.
            return self.save(reading.record.as_ref());
        }
        reading.record = saved;
        self.note(&reading);
        Ok(())
    }

    /// Read `format.signed`, and fail with `Outdated` if this host does not know the format.
    ///
    /// Also fails if the store cannot be reached, or if a new record cannot be saved.
    ///
    /// # Panics
    ///
    /// Never: that the format does not go down is an invariant of this type.
    pub async fn check(
        &self,
        store: &dyn ObjectStore,
        root: &HybridSigningPublicKey,
    ) -> Result<()> {
        let mut reading = self.reading.lock().await;
        let asked = store.get_if_changed(s3_keys::format_record(), reading.etag.as_deref());
        let object = in_time(asked).await?.object;
        if reading.etag.is_some() && object == ConditionalObject::Unchanged {
            return self.check_known();
        }
        reading.etag = None;
        let stored = StoredFormat::judge(object, &root.space_id()?, root);
        let before = number_of(reading.record.as_ref());
        let now = number_of(stored.record.as_ref());
        if let Some(reason) = &stored.unusable {
            warn!(%reason, "format.signed does not verify, and does not count");
        }
        if now > before {
            self.save(stored.record.as_ref())?;
            info!(format = now, "the Space has another format");
        }
        let known = reading.record.take();
        reading.record = highest(known, stored.record.clone());
        self.note(&reading);
        reading.etag = match &reading.record {
            Some(record) if now < before => put_back(store, record, &stored).await,
            _ => stored.etag,
        };
        assert!(self.format.load(Ordering::Acquire) >= before.max(now));
        self.check_known()
    }

    fn save(&self, record: Option<&VerifiedFormat>) -> Result<()> {
        record.map_or(Ok(()), |record| replace_file(&self.path, &record.encode()?))
    }

    fn note(&self, reading: &Reading) {
        let format = number_of(reading.record.as_ref());
        self.format.fetch_max(format, Ordering::AcqRel);
    }
}

/// Store the newer record of this host again. Returns the `ETag` it has then, or `None` if that
/// has to be tried once more.
async fn put_back(
    store: &dyn ObjectStore,
    record: &VerifiedFormat,
    stored: &StoredFormat,
) -> Option<String> {
    warn!(
        format = record.number(),
        "the store has a lower format, none, or one that does not verify; storing the record of \
         this host again"
    );
    let put = in_time(put_format(store, record, stored)).await;
    put.inspect_err(|error| warn!(%error, "the format record was not stored again"))
        .ok()
}

#[cfg(test)]
mod tests;
