//! Reading `.spack` headers without reading the chunks behind them.

use space_core::{
    crypto::SpaceDomainKeys,
    limits::{PACKLET_HEADER_DECOMPRESSED_BYTES_MAX, PACKLET_PREFIX_BYTES},
    model::{Blake3Digest, PackletHeader},
    packlet::{decode_header, parse_prefix, SealedUnder},
    ports::ObjectStore,
    Result, SpaceError,
};
use std::{
    future::Future,
    pin::Pin,
    sync::{Mutex, MutexGuard, PoisonError},
    task::Poll,
};

/// Decrypted header of one stored packlet.
pub struct StoredPacklet {
    /// Salt and key generation that the frames are sealed under.
    pub sealed_under: SealedUnder,
    /// Chunk index of the packlet.
    pub header: PackletHeader,
    /// Object size that the header implies.
    pub size: u64,
}

/// Digest in an object key of the form `<prefix><digest><suffix>`.
pub(crate) fn parse_digest_key(key: &str, prefix: &str, suffix: &str) -> Option<Blake3Digest> {
    let hex = key.strip_prefix(prefix)?.strip_suffix(suffix)?;
    Blake3Digest::from_hex(hex).ok()
}

/// Read and verify the header of the packlet at `key` with two `Range GET`s.
///
/// `size`, when it is known from a listing, keeps the ranges inside the object, so that a cut-off
/// packlet is reported as damaged and not as a request that the store refused.
pub async fn read_packlet_header(
    store: &dyn ObjectStore,
    keys: &SpaceDomainKeys,
    key: &str,
    expected: &Blake3Digest,
    size: Option<u64>,
) -> Result<StoredPacklet> {
    let prefix_len = u64::try_from(PACKLET_PREFIX_BYTES).unwrap_or(u64::MAX);
    let prefix = read_range(store, key, 0, prefix_len, size).await?;
    let (header_len, sealed_under) = parse_prefix(&prefix)?;
    if header_len == 0 {
        return Err(damaged(key, "has an empty header"));
    }
    // The prefix is not authenticated, and the header is read into memory as a whole.
    if header_len as usize > PACKLET_HEADER_DECOMPRESSED_BYTES_MAX {
        return Err(SpaceError::PayloadTooLarge {
            kind: "packlet header",
            bytes: header_len as usize,
            max: PACKLET_HEADER_DECOMPRESSED_BYTES_MAX,
        });
    }
    let header_len = u64::from(header_len);
    let header_bytes = read_range(store, key, prefix_len, header_len, size).await?;
    let header = decode_header(keys, &sealed_under, &header_bytes)?;
    if header.packlet_blake3 != *expected {
        return Err(SpaceError::IntegrityMismatch {
            expected: expected.to_hex(),
            actual: header.packlet_blake3.to_hex(),
        });
    }
    // Decoding has checked that the frames follow each other without a gap.
    let last = header.entries.last();
    let end = last.map(|entry| {
        let frame_len = u64::from(entry.frame_len);
        entry.frame_offset.saturating_add(frame_len)
    });
    let size = end.ok_or_else(|| damaged(key, "holds no chunk"))?;
    assert!(size >= prefix_len + header_len);
    Ok(StoredPacklet {
        sealed_under,
        header,
        size,
    })
}

async fn read_range(
    store: &dyn ObjectStore,
    key: &str,
    start: u64,
    len: u64,
    size: Option<u64>,
) -> Result<Vec<u8>> {
    assert!(len > 0);
    let end = start.saturating_add(len);
    if size.is_some_and(|size| size < end) {
        return Err(damaged(key, "is shorter than its header says"));
    }
    let bytes = store.get_range(key, start, end - 1).await?;
    bytes.ok_or_else(|| SpaceError::NotFound {
        key: key.to_owned(),
    })
}

fn damaged(key: &str, reason: &str) -> SpaceError {
    SpaceError::Validation {
        reason: format!("packlet '{key}' {reason}"),
    }
}

/// Whether `err` says something about the bytes of an object, and not about the request for it.
pub(crate) const fn is_damage(err: &SpaceError) -> bool {
    matches!(
        err,
        SpaceError::Crypto { .. }
            | SpaceError::SignatureInvalid { .. }
            | SpaceError::Unauthorized { .. }
            | SpaceError::RecordTimeRejected { .. }
            | SpaceError::UnknownKeyId { .. }
            | SpaceError::Compression { .. }
            | SpaceError::Serialization { .. }
            | SpaceError::IntegrityMismatch { .. }
            | SpaceError::PayloadTooLarge { .. }
            | SpaceError::Validation { .. }
    )
}

/// Whether `err` says that the content itself is of no use.
///
/// If a packlet has a key that is not known, or the index has no room for it, the content may be
/// in there.
pub(crate) const fn is_unusable(err: &SpaceError) -> bool {
    let may_be_elsewhere = matches!(
        err,
        SpaceError::UnknownKeyId { .. } | SpaceError::PayloadTooLarge { .. }
    );
    is_damage(err) && !may_be_elsewhere
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One of several tasks that read packlet headers side by side.
pub(crate) type Reader<'a> = Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>;

/// Drive all `readers` at the same time until every one is done or the first fails.
pub(crate) async fn all_done(readers: Vec<Reader<'_>>) -> Result<()> {
    drive(readers, true).await
}

/// Drive all `readers` at the same time until every one has ended. One that fails does not stop
/// the others, so that they get past an object that cannot be read. Returns the first failure.
pub(crate) async fn all_ended(readers: Vec<Reader<'_>>) -> Result<()> {
    drive(readers, false).await
}

async fn drive(mut readers: Vec<Reader<'_>>, stop_at_failure: bool) -> Result<()> {
    let mut failure = None;
    std::future::poll_fn(move |cx| {
        let mut index = 0;
        while index < readers.len() {
            match readers[index].as_mut().poll(cx) {
                Poll::Ready(Ok(())) => drop(readers.swap_remove(index)),
                Poll::Ready(Err(err)) if stop_at_failure => return Poll::Ready(Err(err)),
                Poll::Ready(Err(err)) => {
                    drop(readers.swap_remove(index));
                    failure.get_or_insert(err);
                }
                Poll::Pending => index += 1,
            }
        }
        if readers.is_empty() {
            Poll::Ready(failure.take().map_or(Ok(()), Err))
        } else {
            Poll::Pending
        }
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use space_core::{
        fakes::InMemoryObjectStore,
        limits::PACKLET_MAGIC,
        model::KeyId,
        ports::{PutCondition, SystemClock},
    };
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };

    #[tokio::test]
    async fn a_failure_stops_the_others_only_if_all_have_to_succeed() {
        for stop_at_failure in [true, false] {
            let has_ended = AtomicBool::new(false);
            let fails: Reader<'_> = Box::pin(async { Err(damaged("a", "is empty")) });
            let slow: Reader<'_> = Box::pin(async {
                tokio::task::yield_now().await;
                has_ended.store(true, Ordering::SeqCst);
                Ok(())
            });
            let readers = vec![fails, slow];
            let result = if stop_at_failure {
                all_done(readers).await
            } else {
                all_ended(readers).await
            };
            assert!(result.unwrap_err().to_string().contains("is empty"));
            assert_eq!(has_ended.load(Ordering::SeqCst), !stop_at_failure);
        }
    }

    #[tokio::test]
    async fn a_header_that_claims_to_be_too_long_is_not_read() {
        let store = InMemoryObjectStore::new(Arc::new(SystemClock));
        let keys = SpaceDomainKeys::derive_from_master(&[2; 32], KeyId::FIRST);
        let digest = Blake3Digest::hash(b"packlet");
        let max = PACKLET_HEADER_DECOMPRESSED_BYTES_MAX;
        for (claimed, is_read) in [(max - 1, true), (max, true), (max + 1, false)] {
            let mut object = PACKLET_MAGIC.to_vec();
            object.extend(u32::try_from(claimed).unwrap().to_be_bytes());
            object.resize(PACKLET_PREFIX_BYTES + max + 1, 7);
            let size = object.len() as u64;
            let any = PutCondition::Unconditional;
            store.put("packlets/long", object, any).await.unwrap();
            let read = read_packlet_header(&store, &keys, "packlets/long", &digest, Some(size));
            let err = read.await.err().unwrap();
            // What is read cannot be opened.
            let is_refused = matches!(err, SpaceError::PayloadTooLarge { .. });
            assert_eq!(is_refused, !is_read, "{claimed}: {err}");
            assert!(is_damage(&err), "{err}");
        }
    }
}
