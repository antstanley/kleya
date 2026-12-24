//! A bucket behind a slow link, whose bandwidth the requests share.

use super::*;
use crate::store_time::SampledStore;
use space_core::{
    crypto::s3_keys,
    fakes::InMemoryObjectStore,
    merkle::build_file_entry,
    model::{KeyId, SpaceName},
    packlet::PackletBuilder,
    ports::{
        Conditional, ObjectData, ObjectMeta, PutCondition, RangeParts, StoredRecord, SystemClock,
    },
};
use space_nfs::{ColdReadPolicy, EncryptedLocalStore, Kept, SpaceVfs};
use std::{
    sync::atomic::{AtomicU32, Ordering},
    time::Duration,
};

const TICK: Duration = Duration::from_millis(20);
const FILE_BYTES: usize = 8 * 1_024 * 1_024;

/// Store whose range requests get equal shares of the bandwidth.
struct SlowLink {
    inner: InMemoryObjectStore,
    bits_per_second: u32,
    running: Arc<AtomicU32>,
}

/// The rest of a range that comes over the link.
struct Trickle {
    bytes: Vec<u8>,
    bits_per_second: u32,
    running: Arc<AtomicU32>,
}

impl Drop for Trickle {
    fn drop(&mut self) {
        self.running.fetch_sub(1, Ordering::SeqCst);
    }
}

#[async_trait]
impl RangeParts for Trickle {
    async fn next(&mut self) -> Result<Option<Vec<u8>>> {
        if self.bytes.is_empty() {
            return Ok(None);
        }
        tokio::time::sleep(TICK).await;
        let ticks_per_second = 1_000 / u32::try_from(TICK.as_millis()).unwrap();
        let shares = self.running.load(Ordering::SeqCst);
        let len = (self.bits_per_second / 8 / ticks_per_second / shares).max(1);
        let len = usize::try_from(len).unwrap().min(self.bytes.len());
        let behind = self.bytes.split_off(len);
        Ok(Some(std::mem::replace(&mut self.bytes, behind)))
    }
}

#[async_trait]
impl ObjectStore for SlowLink {
    async fn get(&self, key: &str) -> Result<Option<ObjectData>> {
        self.inner.get(key).await
    }

    async fn get_record(&self, key: &str) -> Result<Option<StoredRecord>> {
        self.inner.get_record(key).await
    }

    async fn get_if_changed(&self, key: &str, etag: Option<&str>) -> Result<Conditional> {
        self.inner.get_if_changed(key, etag).await
    }

    async fn get_range(&self, key: &str, start: u64, end: u64) -> Result<Option<Vec<u8>>> {
        self.inner.get_range(key, start, end).await
    }

    async fn get_range_parts(
        &self,
        key: &str,
        start: u64,
        end: u64,
    ) -> Result<Option<Box<dyn RangeParts>>> {
        let whole = self.inner.get_range(key, start, end).await?;
        let parts = whole.map(|bytes| {
            self.running.fetch_add(1, Ordering::SeqCst);
            Trickle {
                bytes,
                bits_per_second: self.bits_per_second,
                running: Arc::clone(&self.running),
            }
        });
        Ok(parts.map(|parts| Box::new(parts) as Box<dyn RangeParts>))
    }

    async fn put(&self, key: &str, body: Vec<u8>, condition: PutCondition) -> Result<String> {
        self.inner.put(key, body, condition).await
    }

    async fn delete(&self, key: &str) -> Result<()> {
        self.inner.delete(key).await
    }

    async fn list(&self, prefix: &str) -> Result<Vec<ObjectMeta>> {
        self.inner.list(prefix).await
    }
}

/// Bytes that look random and are the same every time.
fn random(len: usize) -> Vec<u8> {
    let block = |number: usize| *Blake3Digest::hash(&number.to_be_bytes()).as_bytes();
    (0..len.div_ceil(32)).flat_map(block).take(len).collect()
}

/// All chunks at once would each take longer than an attempt may.
#[tokio::test(start_paused = true)]
async fn a_large_file_is_copied_whole_over_a_slow_link() {
    let content = random(FILE_BYTES);
    let built = build_file_entry("large.bin", 0o644, 1, &content).unwrap();
    let keys = Arc::new(SpaceDomainKeys::derive_from_master(&[2; 32], KeyId::FIRST));
    let store = Arc::new(SlowLink {
        inner: InMemoryObjectStore::new(Arc::new(SystemClock)),
        bits_per_second: 1_000_000,
        running: Arc::default(),
    });
    let mut builder = PackletBuilder::new();
    for (digest, chunk) in built.chunks {
        builder.push_chunk(digest, chunk).unwrap();
    }
    let packlet = builder.finish(&keys).unwrap();
    let key = s3_keys::packlet(&packlet.packlet_blake3);
    let any = PutCondition::Unconditional;
    store.inner.put(&key, packlet.bytes, any).await.unwrap();

    let dir = tempfile::tempdir().unwrap();
    let name = SpaceName::new("alpha").unwrap();
    let hydrator = super::tests::hydrator(dir.path());
    // As a mounted Space does it.
    let store = Arc::new(SampledStore::new(store, Arc::default()));
    hydrator.set_s3(Some(S3Access { store, keys }));
    let local = EncryptedLocalStore::open(&dir.path().join("store"), [3; 32], 1 << 20).unwrap();
    let policy = ColdReadPolicy::default();
    let vfs = SpaceVfs::new(name, Arc::new(local), Arc::new(hydrator), policy).unwrap();
    let refs = built.manifest.map(|(_, refs)| refs);
    let (size, payload) = (FILE_BYTES as u64, built.entry.payload);
    let ino = vfs
        .seed_remote_file("shared/large.bin", 0o644, size, payload, refs, false)
        .unwrap();
    let kept = vfs.store_content(ino).await.unwrap();
    assert!(matches!(kept, Kept::Here), "{kept:?}");
    let count = u32::try_from(FILE_BYTES).unwrap();
    assert!(vfs.read(ino, 0, count).await.unwrap().data == content);
}
