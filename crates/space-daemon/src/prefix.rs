//! Whether the prefix of a Space is empty, as "Empty prefix" in `03-sparse-storage-and-s3.md`
//! defines it.

use space_core::{
    model::LayoutName,
    ports::{ObjectMeta, ObjectStore},
    Result, SpaceError,
};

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
