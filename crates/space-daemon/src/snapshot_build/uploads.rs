//! Packlets that attempts to store one snapshot have uploaded.

use crate::{hydrate::PackletIndex, packlets::StoredPacklet};
use space_core::{
    crypto::s3_keys,
    leases::FlushStart,
    limits::{FLUSH_COMMIT_SECONDS_MAX, PACKLET_PREFIX_BYTES},
    model::{Blake3Digest, KeyId},
    packlet::EncodedPacklet,
    ports::{ObjectStore, PutCondition},
    Result,
};
use std::{collections::BTreeSet, time::Duration};
use tokio::time::Instant;
use tracing::warn;

/// Longest time for which an attempt goes on with the uploads of failed ones before it. It leaves
/// as much time again to finish.
const RESUME_LIMIT: Duration = Duration::from_secs(FLUSH_COMMIT_SECONDS_MAX / 2);

struct Attempt<S> {
    start: S,
    /// The same moment by the clock of this host, which nobody can set.
    began: Instant,
    /// And by the wall clock, which goes on while the host sleeps.
    began_unix: u64,
    /// Generation of the keys that everything is sealed under.
    key_id: KeyId,
}

/// What the bucket has of a snapshot that is not committed yet.
///
/// When the connection breaks, the next attempt names the same objects, so it does not have to
/// start again from nothing. All of them were stored after `start`, and they are only used while
/// the garbage collection of another host counts them as recent.
pub struct UploadProgress<S = FlushStart> {
    attempt: Option<Attempt<S>>,
    /// Chunks in the uploaded packlets.
    pub(super) chunks: BTreeSet<Blake3Digest>,
    /// Keys of these packlets.
    pub(super) objects: Vec<String>,
}

impl<S> Default for UploadProgress<S> {
    fn default() -> Self {
        Self {
            attempt: None,
            chunks: BTreeSet::new(),
            objects: Vec::new(),
        }
    }
}

impl<S> UploadProgress<S> {
    /// When the attempts began whose uploads can still be used with the keys of `key_id`.
    /// Otherwise all of them are forgotten.
    pub fn resume(&mut self, key_id: KeyId, now_unix: u64) -> Option<&S> {
        let is_usable = |attempt: &Attempt<S>| {
            // A wall clock that was set back tells nothing, so the uploads count as too old.
            let slept = now_unix.checked_sub(attempt.began_unix);
            attempt.key_id == key_id
                && attempt.began.elapsed() < RESUME_LIMIT
                && slept.is_some_and(|seconds| seconds < RESUME_LIMIT.as_secs())
        };
        if !self.attempt.as_ref().is_some_and(is_usable) {
            self.forget();
        }
        self.attempt.as_ref().map(|attempt| &attempt.start)
    }

    /// Begin anew at `start`, which was sampled at `began`, or `began_unix`, or later.
    pub fn begin(&mut self, start: S, began: Instant, began_unix: u64, key_id: KeyId) {
        self.forget();
        self.attempt = Some(Attempt {
            start,
            began,
            began_unix,
            key_id,
        });
    }

    /// Forget every upload, because a snapshot with it is committed, or it may be gone.
    pub fn forget(&mut self) {
        *self = Self::default();
    }

    /// When the attempts began that this belongs to.
    pub fn start(&self) -> Option<&S> {
        self.attempt.as_ref().map(|attempt| &attempt.start)
    }

    /// Note that an object was stored that is no packlet.
    pub(crate) fn note_object(&mut self, key: String) {
        assert!(self.attempt.is_some());
        self.objects.push(key);
    }

    /// Keys of everything that is uploaded.
    #[must_use]
    pub fn objects(&self) -> &[String] {
        &self.objects
    }

    /// Digests of the chunks that are uploaded.
    pub(crate) const fn chunks(&self) -> &BTreeSet<Blake3Digest> {
        &self.chunks
    }

    /// Whether anything is uploaded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.objects.is_empty()
    }

    /// Store a packlet and note where its chunks are.
    pub(super) async fn upload(
        &mut self,
        store: &dyn ObjectStore,
        index: &PackletIndex,
        packlet: EncodedPacklet,
    ) -> Result<()> {
        assert!(self.attempt.is_some());
        assert!(packlet.bytes.len() > PACKLET_PREFIX_BYTES);
        let key = s3_keys::packlet(&packlet.packlet_blake3);
        let size = packlet.bytes.len() as u64;
        let any = PutCondition::Unconditional;
        store.put(&key, packlet.bytes, any).await?;
        space_nfs::crash_point();
        self.objects.push(key);
        let chunks = packlet.header.entries.iter().map(|entry| entry.chunk);
        self.chunks.extend(chunks);
        let stored = StoredPacklet {
            sealed_under: packlet.sealed_under,
            header: packlet.header,
            size,
        };
        if let Err(err) = index.insert(&packlet.packlet_blake3, &stored) {
            // Files with these chunks keep their content here.
            warn!(error = %err, "the chunks of an uploaded packlet are not indexed");
        }
        Ok(())
    }
}
