//! What this host remembers in its local store about the shared slices.

use crate::contributions::repository::RepositoryFacts;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use space_core::{
    crypto::canonical_cbor,
    model::{Blake3Digest, SharedSlice},
    shared::{
        Bases, ConfigKey, Head, Oid, RefBases, RefFiles, RefName, RefValue, SharedBases,
        SharedEntry, SliceBases,
    },
    Result, SpaceError,
};
use space_nfs::{storage::StoreTx, EncryptedLocalStore, SharedChange, SpaceVfs};
use std::collections::BTreeSet;

/// Bases of what `union-cas` holds that can change.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnionBases {
    /// Paths below `artifacts/`.
    pub area: Bases<String, SharedEntry>,
}

/// Bases of what `coord` holds.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CoordBases {
    /// Git refs.
    pub refs: RefBases,
    /// Keys of the Git config.
    pub config: Bases<ConfigKey, Vec<String>>,
    /// Heads among the commit tables of `jj`.
    pub tables: Bases<String, Head>,
    /// Paths below `shared/`.
    pub area: Bases<String, SharedEntry>,
    /// The repository that all of this but `area` is about.
    pub repository: RepositoryMarks,
}

/// Tells a repository in which something was deleted from another one that has taken its place, or
/// from one that is damaged.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepositoryMarks {
    /// Inode number of `.git/refs`, which Git makes once.
    refs: Option<u64>,
    /// Whether it has `.git/packed-refs`, which Git replaces and never removes.
    is_packed: bool,
    /// Inode number of `.jj/repo/store/type`, which `jj` writes once.
    jj: Option<u64>,
}

impl SharedBases for UnionBases {
    fn settle(&mut self, outcome: &dyn Fn(&Blake3Digest) -> Option<bool>) {
        self.area.settle(outcome);
    }
}

impl SharedBases for CoordBases {
    fn settle(&mut self, outcome: &dyn Fn(&Blake3Digest) -> Option<bool>) {
        self.refs.settle(outcome);
        self.config.settle(outcome);
        self.tables.settle(outcome);
        self.area.settle(outcome);
    }
}

impl CoordBases {
    /// Forget what this host had of the parts of the repository that are not those of the last
    /// pass, so that it takes everything there from the store. Whatever they lack was never
    /// deleted in them. Returns which parts these are.
    pub(crate) fn compare_repository(&mut self, now: &RepositoryFacts) -> NewParts {
        let known = self.repository.clone();
        let is_other = |known: Option<u64>, now: Option<u64>| known.is_some() && now != known;
        // An empty repository would look as if every branch had been deleted in it.
        let is_emptied = now.is_unused && self.refs.has_refs();
        let has_no_config = !now.has_config && self.config.names().next().is_some();
        let new = NewParts {
            git: is_emptied
                || has_no_config
                || is_other(known.refs, now.refs_dir)
                || known.is_packed && !now.is_packed,
            jj: is_emptied || now.jj_type.is_some() && is_other(known.jj, now.jj_type),
        };
        if new.git {
            self.refs = RefBases::default();
            self.config = Bases::default();
        }
        if new.jj {
            self.tables = Bases::default();
        }
        self.repository = RepositoryMarks {
            refs: now.refs_dir,
            is_packed: now.is_packed,
            jj: now.jj_type.or(known.jj),
        };
        new
    }
}

/// Parts of the repository that have taken the place of others.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NewParts {
    pub(crate) git: bool,
    pub(crate) jj: bool,
}

/// Bases of one slice.
pub trait StoredBases: SharedBases + Clone + Serialize + DeserializeOwned {
    /// The slice.
    const SLICE: SharedSlice;
    /// Name in the local store.
    const NAME: &'static str;

    /// Bases of the paths in the area of the slice.
    fn area(&mut self) -> &mut Bases<String, SharedEntry>;
}

impl StoredBases for UnionBases {
    const SLICE: SharedSlice = SharedSlice::UnionCas;
    const NAME: &'static str = "shared/union-cas";

    fn area(&mut self) -> &mut Bases<String, SharedEntry> {
        &mut self.area
    }
}

impl StoredBases for CoordBases {
    const SLICE: SharedSlice = SharedSlice::Coord;
    const NAME: &'static str = "shared/coord";

    fn area(&mut self) -> &mut Bases<String, SharedEntry> {
        &mut self.area
    }
}

/// The refs that this host knows to be shared.
#[derive(Debug, Default)]
pub struct CoordRefs(RefBases);

impl CoordRefs {
    /// Read them in a transaction.
    pub fn read(change: &SharedChange<'_>) -> Result<Self> {
        let stored = change.meta(CoordBases::NAME)?;
        let bases: SliceBases<CoordBases> = decode(CoordBases::NAME, stored)?;
        Ok(Self(bases.bases.refs))
    }

    /// Whether `oid` is the shared value of `name`.
    #[must_use]
    pub fn holds(&self, name: &RefName, oid: Oid) -> bool {
        self.0.holds(name, &RefValue::Oid(oid))
    }
}

/// What a host that is limited to workspaces need not contribute, because the shared slices hold
/// it.
#[derive(Debug, Default)]
pub struct SharedNames {
    coord: CoordBases,
    heads: Bases<String, Head>,
}

impl SharedNames {
    /// Read them from the local store.
    pub fn read(store: &EncryptedLocalStore) -> Result<Self> {
        let coord: SliceBases<CoordBases> = read_slice(store)?;
        Ok(Self {
            coord: coord.bases,
            heads: read(store, OPERATION_HEADS)?,
        })
    }

    /// The refs that this host has made or moved.
    #[must_use]
    pub fn own_refs(&self, files: &RefFiles) -> RefFiles {
        let mut own = files.clone();
        own.refs
            .retain(|name, value| !self.coord.refs.holds(name, value));
        own
    }

    /// Whether `oid` is the value of the ref `name` for all hosts.
    #[must_use]
    pub fn has_ref(&self, name: &RefName, oid: Oid) -> bool {
        self.coord.refs.holds(name, &RefValue::Oid(oid))
    }

    /// Whether the key of the Git config has these values for all hosts.
    #[must_use]
    pub fn has_config(&self, key: &ConfigKey, values: &Vec<String>) -> bool {
        self.coord.config.holds(key, values)
    }

    /// The operations of `jj` that are heads for all hosts.
    pub fn heads(&self) -> impl Iterator<Item = &String> {
        self.heads.names().filter(|id| self.has_head(id))
    }

    /// Whether the operation of `jj` is a head for all hosts.
    #[must_use]
    pub fn has_head(&self, id: &String) -> bool {
        self.heads.holds(id, &Head::Here)
    }

    /// Whether the commit table of `jj` is a head for all hosts.
    #[must_use]
    pub fn has_table(&self, id: &String) -> bool {
        self.coord.tables.holds(id, &Head::Here)
    }

    /// The commits of the shared branches.
    #[must_use]
    pub fn branch_tips(&self) -> BTreeSet<Oid> {
        self.coord.refs.branch_tips()
    }
}

/// Which listings of `union-cas` have all their files here.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Adopted {
    /// The snapshot that a root named.
    pub snapshot: Option<Blake3Digest>,
    /// Its parts.
    pub parts: BTreeSet<Blake3Digest>,
}

/// Name of [`Adopted`] in the local store.
pub const ADOPTED: &str = "shared/adopted";
/// Bases of the heads among the operations of `jj`, which belong to no slice.
pub const OPERATION_HEADS: &str = "shared/operation-heads";
/// Says that this host found no shared data and has begun to write the first roots.
pub const CREATING: &str = "shared/creating";

/// Name of the kind of grant that the marks of edits are for.
const SCOPE: &str = "shared/scope";
const SCOPE_SHARED: &[u8] = b"shared";
const SCOPE_WORKSPACES: &[u8] = b"workspaces";

/// Whether the marks in the local store are those of a host that publishes what all hosts share,
/// or `None` if there are none yet.
pub fn scope(store: &EncryptedLocalStore) -> Result<Option<bool>> {
    let stored = store.get_meta(SCOPE)?;
    Ok(stored.map(|stored| stored == SCOPE_SHARED))
}

/// Note for which kind of grant edits are marked from now on.
pub fn put_scope(tx: &mut StoreTx<'_>, writes_shared: bool) -> Result<()> {
    let value = if writes_shared {
        SCOPE_SHARED
    } else {
        SCOPE_WORKSPACES
    };
    tx.put_meta(SCOPE, value)
}

fn decode<T: DeserializeOwned + Default>(name: &str, stored: Option<Vec<u8>>) -> Result<T> {
    let stored = stored.filter(|stored| !stored.is_empty());
    stored.map_or_else(
        || Ok(T::default()),
        |stored| {
            let read = ciborium::from_reader(stored.as_slice());
            read.map_err(|err| SpaceError::Serialization {
                reason: format!("'{name}' in the local store is damaged: {err}"),
            })
        },
    )
}

/// Read a value.
pub fn read<T: DeserializeOwned + Default>(store: &EncryptedLocalStore, name: &str) -> Result<T> {
    decode(name, store.get_meta(name)?)
}

/// Change a value together with what else `change` does.
pub fn update<T: DeserializeOwned + Default + Serialize, R>(
    change: &mut SharedChange<'_>,
    name: &str,
    edit: impl FnOnce(&mut T) -> Result<R>,
) -> Result<R> {
    let mut value = decode(name, change.meta(name)?)?;
    let result = edit(&mut value)?;
    change.put_meta(name, &canonical_cbor(&value)?)?;
    Ok(result)
}

/// Change a value in a transaction of the local store.
pub fn update_in<T: DeserializeOwned + Default + Serialize>(
    tx: &mut StoreTx<'_>,
    name: &str,
    edit: impl FnOnce(&mut T),
) -> Result<()> {
    let mut value = decode(name, tx.meta(name)?)?;
    edit(&mut value);
    tx.put_meta(name, &canonical_cbor(&value)?)
}

/// Read the bases of a slice.
pub fn read_slice<T: StoredBases>(store: &EncryptedLocalStore) -> Result<SliceBases<T>>
where
    SliceBases<T>: DeserializeOwned,
{
    read(store, T::NAME)
}

/// Whether this host had shared settings in its Git config at the last pass.
pub fn has_shared_config(store: &EncryptedLocalStore) -> Result<bool> {
    let known: SliceBases<CoordBases> = read_slice(store)?;
    let has_any = known.bases.config.names().next().is_some();
    Ok(has_any)
}

/// Whether this host is writing the first roots of the Space.
pub fn is_creating(vfs: &SpaceVfs) -> Result<bool> {
    let noted = vfs.store().get_meta(CREATING)?;
    Ok(noted.is_some_and(|noted| !noted.is_empty()))
}

/// Note whether this host is writing the first roots of the Space.
pub fn set_creating(vfs: &SpaceVfs, is_creating: bool) -> Result<()> {
    let value: &[u8] = if is_creating { b"1" } else { b"" };
    vfs.store().put_meta(CREATING, value)
}

/// Change a value and nothing else.
pub fn update_alone<T: DeserializeOwned + Default + Serialize + PartialEq, R>(
    vfs: &SpaceVfs,
    name: &str,
    edit: impl Fn(&mut T) -> Result<R>,
) -> Result<R> {
    let known: T = read(vfs.store(), name)?;
    let mut changed: T = read(vfs.store(), name)?;
    let result = edit(&mut changed)?;
    if changed == known {
        return Ok(result);
    }
    let edited = vfs.change_shared(|change| update(change, name, edit).map(Some))?;
    edited.ok_or_else(|| SpaceError::Conflict {
        reason: format!("'{name}' was not stored"),
    })
}
