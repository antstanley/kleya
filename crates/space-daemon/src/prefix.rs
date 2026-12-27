//! Whether the prefix of a Space is empty, as "Empty prefix" in `03-sparse-storage-and-s3.md`
//! defines it.

use crate::records::open_manifest;
use serde::de::IgnoredAny;
use space_core::{
    access::VerifiedAccess,
    authority::{open_record, LEASE_AAD, PEER_PRESENCE_AAD, SLICE_ROOT_AAD},
    crypto::{s3_keys, AttachSubkeys},
    limits::{ACCESS_RECORD_BYTES_MAX, INIT_RECORDS_READ_MAX},
    model::{InitState, LayoutName, SpaceId},
    ports::{ObjectMeta, ObjectStore},
    Result, SpaceError,
};

/// Records that every Space has which was used, and what they are sealed with.
const RECORDS: [(&str, &[u8]); 3] = [
    ("roots/", SLICE_ROOT_AAD),
    ("leases/", LEASE_AAD),
    (s3_keys::PEERS_PREFIX, PEER_PRESENCE_AAD),
];

/// The first name of the layout that is in use, or `None` if the prefix is empty.
///
/// Fails if a name before that one cannot be listed: an unknown prefix is not an empty one.
pub(crate) async fn first_in_use(store: &dyn ObjectStore) -> Result<Option<LayoutName>> {
    for name in LayoutName::all() {
        let listed = store.list_first(name.as_str(), 1).await?;
        if is_in_use(name, &listed)? {
            return Ok(Some(name));
        }
    }
    Ok(None)
}

/// What the prefix is for the Space `id`, whose root key and first keys an earlier `init` made.
///
/// Fails if anything that decides this cannot be listed or read.
pub(crate) async fn state_for(
    store: &dyn ObjectStore,
    id: &SpaceId,
    subkeys: &AttachSubkeys,
) -> Result<(InitState, Option<LayoutName>)> {
    let Some(found) = first_in_use(store).await? else {
        return Ok((InitState::Empty, None));
    };
    let has_manifest = found.as_str() == s3_keys::manifest();
    if has_manifest {
        let manifest = read(store, s3_keys::manifest()).await?;
        if open_manifest(&subkeys.domain_keys, id, &manifest).is_ok() {
            return Ok((InitState::Complete, Some(found)));
        }
    }
    let state = match access_records(store, id, subkeys).await? {
        // A manifest that this key replaced opens only with the later keys.
        Access::Own if has_manifest => InitState::Complete,
        Access::Own => InitState::KeysChanged,
        Access::None if !has_manifest && records_open(store, subkeys).await? => {
            InitState::Unfinished
        }
        Access::None | Access::Foreign => InitState::Occupied,
    };
    Ok((state, Some(found)))
}

/// The access records in a prefix, in relation to one root key.
enum Access {
    None,
    /// At least one is signed by it.
    Own,
    Foreign,
}

async fn access_records(
    store: &dyn ObjectStore,
    id: &SpaceId,
    subkeys: &AttachSubkeys,
) -> Result<Access> {
    let mut outcome = Access::None;
    // One that is only held aside also says that the first keys are not the current ones.
    for (name, max) in [
        (s3_keys::access(), 1),
        (s3_keys::ACCESS_HELD_PREFIX, INIT_RECORDS_READ_MAX),
    ] {
        for object in store.list_first(name, max).await? {
            if object.key != name && !name.ends_with('/') {
                continue;
            }
            if let Some(bytes) = read_record(store, &object).await? {
                if VerifiedAccess::decode(&bytes, id, &subkeys.root_public_key).is_ok() {
                    return Ok(Access::Own);
                }
            }
            outcome = Access::Foreign;
        }
    }
    Ok(outcome)
}

/// Whether there are records and `subkeys` open them, as far as `INIT_RECORDS_READ_MAX` tells.
///
/// Fails if they open only some of them. Another Space is then not what is there, and `init`
/// can neither tell that the first keys are the current ones.
async fn records_open(store: &dyn ObjectStore, subkeys: &AttachSubkeys) -> Result<bool> {
    let (mut opened, mut refused) = (0_usize, 0_usize);
    for (name, aad) in RECORDS {
        let listed = store.list_first(name, INIT_RECORDS_READ_MAX).await?;
        assert!(listed.len() <= INIT_RECORDS_READ_MAX);
        for object in listed {
            let (keys, key) = (&subkeys.domain_keys, &object.key);
            let opens = read_record(store, &object)
                .await?
                .is_some_and(|bytes| open_record::<IgnoredAny>(keys, key, aad, &bytes).is_ok());
            opened += usize::from(opens);
            refused += usize::from(!opens);
        }
    }
    if opened > 0 && refused > 0 {
        let reason = format!(
            "of the records there, the root key opens {opened} and does not open {refused}, so \
             init does not store a manifest for them. The Space can be mounted without one, with \
             default settings"
        );
        return Err(SpaceError::Validation { reason });
    }
    Ok(opened > 0)
}

/// The object that was listed as `meta`, or `None` if it is too large for a record.
///
/// Whoever may write to the bucket decides how large it is.
async fn read_record(store: &dyn ObjectStore, meta: &ObjectMeta) -> Result<Option<Vec<u8>>> {
    if meta.size > ACCESS_RECORD_BYTES_MAX as u64 {
        return Ok(None);
    }
    read(store, &meta.key).await.map(Some)
}

/// The object at `key`, which was just listed.
async fn read(store: &dyn ObjectStore, key: &str) -> Result<Vec<u8>> {
    let object = store.get(key).await?;
    object.map(|object| object.bytes).ok_or_else(|| {
        let reason = "an object was deleted while the prefix was looked at";
        SpaceError::storage("object-store", std::io::Error::other(reason))
    })
}

/// Whether `listed`, the first object whose key begins with `name`, has this name.
///
/// The object with the shortest key comes first, so another key after `manifest.sealed` means
/// that there is no such object.
fn is_in_use(name: LayoutName, listed: &[ObjectMeta]) -> Result<bool> {
    let Some(first) = listed.first() else {
        return Ok(false);
    };
    if !first.key.starts_with(name.as_str()) {
        let reason = format!("the store answered a listing of '{name}' with another object");
        let answer = std::io::Error::other(reason);
        return Err(SpaceError::storage("object-store", answer));
    }
    Ok(name.covers(&first.key))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listed(key: &str) -> [ObjectMeta; 1] {
        [ObjectMeta {
            key: key.into(),
            etag: String::new(),
            size: 0,
            stored_at_unix: 0,
        }]
    }

    #[test]
    fn an_answer_about_something_else_is_no_answer() {
        let manifest = LayoutName::all().next().unwrap();
        assert!(!is_in_use(manifest, &[]).unwrap());
        assert!(is_in_use(manifest, &listed("manifest.sealed")).unwrap());
        assert!(!is_in_use(manifest, &listed("manifest.sealed.bak")).unwrap());
        for other in ["README", "leases/x", ""] {
            assert!(is_in_use(manifest, &listed(other)).is_err(), "{other}");
        }
    }
}
