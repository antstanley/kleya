//! A bucket in a directory, which outlives the process that uses it.

use space_core::{
    model::Blake3Digest,
    ports::{
        Clock, Conditional, ConditionalObject, ObjectData, ObjectMeta, ObjectStore, PutCondition,
        StoredRecord,
    },
    Result, SpaceError,
};
use space_nfs::crash_point;
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

/// Each object is one file, which begins with its storage time. The `ETag` is the digest of the
/// content, as with S3. The process may be killed after each change.
pub struct Bucket {
    dir: PathBuf,
    clock: Arc<dyn Clock>,
    writing: Mutex<()>,
}

impl Bucket {
    pub fn open(dir: &Path, clock: Arc<dyn Clock>) -> Self {
        fs::create_dir_all(dir).unwrap();
        Self {
            dir: dir.to_path_buf(),
            clock,
            writing: Mutex::new(()),
        }
    }

    fn path(&self, key: &str) -> PathBuf {
        assert!(!key.contains('%'));
        self.dir.join(key.replace('/', "%"))
    }

    fn read(&self, key: &str) -> Result<Option<StoredRecord>> {
        let raw = match fs::read(self.path(key)) {
            Ok(raw) => raw,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err.into()),
        };
        let (time, bytes) = raw.split_first_chunk::<8>().unwrap();
        Ok(Some(StoredRecord {
            bytes: bytes.to_vec(),
            etag: Blake3Digest::hash(bytes).to_hex(),
            stored_at_unix: u64::from_be_bytes(*time),
        }))
    }
}

#[async_trait::async_trait]
impl ObjectStore for Bucket {
    async fn get(&self, key: &str) -> Result<Option<ObjectData>> {
        let found = self.read(key)?;
        Ok(found.map(|StoredRecord { bytes, etag, .. }| ObjectData { bytes, etag }))
    }

    async fn get_record(&self, key: &str) -> Result<Option<StoredRecord>> {
        self.read(key)
    }

    async fn get_if_changed(&self, key: &str, etag: Option<&str>) -> Result<Conditional> {
        let object = match self.get(key).await? {
            None => ConditionalObject::Absent,
            Some(object) if etag == Some(object.etag.as_str()) => ConditionalObject::Unchanged,
            Some(object) => ConditionalObject::Found(object),
        };
        Ok(Conditional {
            store_time_unix: self.clock.now_unix(),
            object,
        })
    }

    async fn get_range(&self, key: &str, start: u64, last: u64) -> Result<Option<Vec<u8>>> {
        let Some(object) = self.read(key)? else {
            return Ok(None);
        };
        let start = usize::try_from(start).unwrap();
        let end = usize::try_from(last).unwrap() + 1;
        let end = end.min(object.bytes.len());
        Ok(Some(object.bytes[start..end].to_vec()))
    }

    async fn put(&self, key: &str, body: Vec<u8>, condition: PutCondition) -> Result<String> {
        let etag = Blake3Digest::hash(&body).to_hex();
        {
            let _writing = self.writing.lock().unwrap();
            let current = self.read(key)?.map(|object| object.etag);
            let key = key.to_owned();
            match condition {
                PutCondition::IfNoneMatchStar if current.is_some() => {
                    return Err(SpaceError::AlreadyExists { key });
                }
                PutCondition::IfMatch(expected) if current != Some(expected.clone()) => {
                    return Err(SpaceError::PreconditionFailed { key });
                }
                _ => {}
            }
            let mut raw = self.clock.now_unix().to_be_bytes().to_vec();
            raw.extend(body);
            // Only the process ends, not the machine, so a rename is enough.
            let new = self.dir.join("new%");
            fs::write(&new, raw)?;
            fs::rename(new, self.path(&key))?;
        }
        crash_point();
        Ok(etag)
    }

    async fn delete(&self, key: &str) -> Result<()> {
        match fs::remove_file(self.path(key)) {
            Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err.into()),
            _ => {}
        }
        crash_point();
        Ok(())
    }

    async fn list(&self, prefix: &str) -> Result<Vec<ObjectMeta>> {
        let mut found = Vec::new();
        for file in fs::read_dir(&self.dir)? {
            let name = file?.file_name().into_string().unwrap();
            let key = name.replace('%', "/");
            if name == "new%" || !key.starts_with(prefix) {
                continue;
            }
            if let Some(object) = self.read(&key)? {
                found.push(ObjectMeta {
                    key,
                    etag: object.etag,
                    size: object.bytes.len() as u64,
                    stored_at_unix: object.stored_at_unix,
                });
            }
        }
        found.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(found)
    }
}
