//! Reading, judging and replacing the roots of the two shared slices.
//!
//! What a root holds is merged elsewhere, see [`crate::shared`]. This module decides whether the
//! stored root counts, what a host may do if it does not, and whether a root that was written
//! will keep its snapshot.

use crate::{
    access::KnownAccess,
    authority::{put_record, seal_record, AcceptedRoot, RecordAuthority, SLICE_ROOT_AAD},
    crypto::{sign_slice_root, verify_slice_root, HybridSigningKeyPair},
    error::{Result, SpaceError},
    leases::missing_object,
    limits::FLUSH_COMMIT_SECONDS_MAX,
    model::{IrohEndpointId, RootMark, RootMarks, SharedSlice, SliceRoot, SpaceGrant},
    ports::{ObjectStore, PutCondition, RootMarkStore},
    record_time::StoreTime,
    shared::RootPosition,
};

/// When one publication of shared data began, by the store's time.
///
/// Everything it uploads is stored after this moment. As long as a root names it within
/// `FLUSH_COMMIT_SECONDS_MAX`, garbage collection still counts it as recent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PublicationStart {
    at: StoreTime,
}

impl PublicationStart {
    /// Begin a publication. Call this before the first upload.
    ///
    /// Fails with `AccessChanged` if `access` is no longer what the store has.
    pub async fn sample(store: &dyn ObjectStore, access: &KnownAccess) -> Result<Self> {
        let at = StoreTime::sample(store, access).await?;
        Ok(Self { at })
    }

    /// Fail if too much time has passed at `now` to name what was uploaded.
    fn check(self, slice: SharedSlice, now: StoreTime) -> Result<()> {
        let elapsed = now.unix().saturating_sub(self.at.unix());
        if elapsed <= FLUSH_COMMIT_SECONDS_MAX {
            return Ok(());
        }
        Err(SpaceError::PublicationIncomplete {
            slice,
            reason: format!("it took {elapsed} s, longer than {FLUSH_COMMIT_SECONDS_MAX} s"),
        })
    }
}

/// What the store has at the key of a root, judged by every rule and this host's mark.
#[derive(Debug)]
pub enum StoredRoot {
    /// There is no object.
    Missing,
    /// The root counts.
    Accepted(Box<AcceptedRoot>),
    /// The object does not count.
    Refused(RefusedRoot),
}

/// An object at the key of a root that does not count.
#[derive(Debug)]
pub struct RefusedRoot {
    /// `ETag` of the object. A write with this condition replaces only what was judged, or
    /// nothing.
    pub etag: String,
    /// Mark of the root, if it passes every rule except this host's mark.
    pub found: Option<RootMark>,
    /// Why it does not count.
    pub error: SpaceError,
}

impl StoredRoot {
    /// Condition that ties a write to what was judged.
    #[must_use]
    pub fn condition(&self) -> PutCondition {
        match self {
            Self::Missing => PutCondition::IfNoneMatchStar,
            Self::Accepted(root) => PutCondition::IfMatch(root.etag().to_owned()),
            Self::Refused(refused) => PutCondition::IfMatch(refused.etag.clone()),
        }
    }

    /// The root, if it counts.
    #[must_use]
    pub const fn accepted(&self) -> Option<&AcceptedRoot> {
        match self {
            Self::Accepted(root) => Some(root),
            Self::Missing | Self::Refused(_) => None,
        }
    }

    /// Whether there is no object.
    #[must_use]
    pub const fn is_missing(&self) -> bool {
        matches!(self, Self::Missing)
    }
}

/// What a host with full access may do with the root of one slice.
#[derive(Debug)]
pub enum RootStanding {
    /// Merge with this root and replace it.
    Merge(Box<AcceptedRoot>),
    /// Write the first root of the slice.
    Create,
    /// Merge with nothing and replace what is there: the root was lost, or does not count, and
    /// this host has seen a newer one.
    Repair {
        /// Condition for the write.
        condition: PutCondition,
        /// Highest `seq` that is known, which the new root has to exceed.
        replaced_seq: u64,
    },
    /// Publish nothing. Someone else has the data, or an operator decides.
    Blocked(SpaceError),
}

/// Both roots as they were read.
#[derive(Debug)]
pub struct StoredRoots {
    /// What the store has for `union-cas`.
    pub union_cas: StoredRoot,
    /// What the store has for `coord`.
    pub coord: StoredRoot,
}

impl StoredRoots {
    /// Whether the Space has never had shared data, as far as a host with `marks` can tell.
    #[must_use]
    pub const fn is_new(&self, marks: &RootMarks) -> bool {
        self.union_cas.is_missing() && self.coord.is_missing() && marks.is_empty()
    }

    /// Whether `coord` is there and `union-cas` is not. The objects that its refs name are then
    /// lost, or their list is.
    #[must_use]
    pub const fn lacks_objects(&self) -> bool {
        self.union_cas.is_missing() && !self.coord.is_missing()
    }
}

impl StoredRoot {
    /// Decide what this host, whose mark is `mark`, may do with the root of `slice`.
    ///
    /// `is_creating` says that the host found no shared data at all when it began to write the
    /// first roots. Without that, and without a mark, a missing root may be one that was lost.
    #[must_use]
    pub fn standing(
        self,
        slice: SharedSlice,
        mark: Option<RootMark>,
        is_creating: bool,
    ) -> RootStanding {
        let condition = self.condition();
        match (self, mark) {
            (Self::Accepted(root), _) => RootStanding::Merge(root),
            (Self::Missing, None) if is_creating => RootStanding::Create,
            (Self::Missing, None) => RootStanding::Blocked(SpaceError::PublicationIncomplete {
                slice,
                reason: "its stored root is missing, but the Space has shared data; unless \
                         another host is about to write it, run `kleya space recover --shared`"
                    .into(),
            }),
            (Self::Refused(refused), None) => RootStanding::Blocked(refused.error),
            (Self::Missing, Some(mark)) => RootStanding::Repair {
                condition,
                replaced_seq: mark.seq,
            },
            (Self::Refused(refused), Some(mark)) => RootStanding::Repair {
                condition,
                replaced_seq: refused
                    .found
                    .map_or(mark.seq, |found| found.seq.max(mark.seq)),
            },
        }
    }
}

/// Contents of a root that is about to be signed; its time is chosen by the manager.
pub struct RootDraft<'d> {
    /// Key that signs the root.
    pub signer: &'d HybridSigningKeyPair,
    /// Grant that is not limited to workspaces.
    pub grant: Option<SpaceGrant>,
    /// Endpoint of this host.
    pub author: IrohEndpointId,
    /// Slice of the root.
    pub slice: SharedSlice,
    /// Snapshot and place in the history.
    pub position: RootPosition,
    /// Root that is replaced, if it counts.
    pub replaced: Option<&'d SliceRoot>,
    /// Condition that ties the write to what was judged.
    pub condition: PutCondition,
}

/// Reads and writes the roots of the shared slices.
///
/// Every root is dated by the store's time, sampled immediately before it is signed, and every
/// root that is read must pass this host's mark.
pub struct SliceRootManager<'a> {
    authority: RecordAuthority<'a>,
    store: &'a dyn ObjectStore,
    marks: &'a dyn RootMarkStore,
}

impl<'a> SliceRootManager<'a> {
    /// Construct a manager from what judges stored records, the store, and the marks.
    #[must_use]
    pub const fn new(
        authority: RecordAuthority<'a>,
        store: &'a dyn ObjectStore,
        marks: &'a dyn RootMarkStore,
    ) -> Self {
        Self {
            authority,
            store,
            marks,
        }
    }

    /// Read and judge the root of `slice`, and save its mark if it counts.
    pub async fn read(&self, slice: SharedSlice) -> Result<StoredRoot> {
        // Read the mark first: a root that is stored and marked while this read is under way must
        // not make the one that was current when it began look like an older one.
        let mark = self.marks.root_mark(slice)?;
        let judged = self.judge(slice, mark).await?;
        if let StoredRoot::Accepted(root) = &judged {
            assert_eq!(root.root().slice, slice.kind());
            self.marks.save_root(slice, root.mark())?;
        }
        Ok(judged)
    }

    /// Read both roots, `coord` first: whatever it names was stored before it.
    pub async fn read_both(&self) -> Result<StoredRoots> {
        let coord = self.read(SharedSlice::Coord).await?;
        let union_cas = self.read(SharedSlice::UnionCas).await?;
        Ok(StoredRoots { union_cas, coord })
    }

    /// Judge the root of `slice` by `mark` without saving anything.
    pub async fn judge(&self, slice: SharedSlice, mark: Option<RootMark>) -> Result<StoredRoot> {
        let key = slice.root_key();
        let first = self.judge_once(slice, mark).await?;
        let Judged::Refused { .. } = &first else {
            return Ok(first.into_stored(None));
        };
        // Read the ETag before the object is judged again, so that a write with this condition
        // can never replace an object that came after it.
        let Some(object) = self.store.get(key).await? else {
            return Ok(StoredRoot::Missing);
        };
        let second = self.judge_once(slice, mark).await?;
        Ok(second.into_stored(Some(object.etag)))
    }

    async fn judge_once(&self, slice: SharedSlice, mark: Option<RootMark>) -> Result<Judged> {
        let key = slice.root_key();
        let stored = match self.store.get_record(key).await {
            Ok(Some(stored)) => stored,
            Ok(None) => return Ok(Judged::Missing),
            // The object is no record at all.
            Err(e @ (SpaceError::RecordTimeRejected { .. } | SpaceError::Serialization { .. })) => {
                return Ok(Judged::Refused {
                    found: None,
                    error: e,
                });
            }
            Err(e) => return Err(e),
        };
        let root = match self.authority.slice_root(key, &stored) {
            Ok(root) => root,
            Err(error) => return Ok(Judged::Refused { found: None, error }),
        };
        let found = Some(RootMark::of(root.record()));
        match self.authority.check_root_mark(slice, Some(root), mark) {
            Ok(Some(root)) => Ok(Judged::Accepted(Box::new(root))),
            Ok(None) => Ok(Judged::Missing),
            Err(error) => Ok(Judged::Refused { found, error }),
        }
    }

    /// Date, sign and store a root.
    ///
    /// Fails with `PublicationIncomplete` and writes nothing if too much time has passed since
    /// `start`, and with `PreconditionFailed` or `AlreadyExists` if another host was first. The
    /// mark is not saved: nothing has confirmed yet that the snapshot will last.
    pub async fn write(
        &self,
        start: PublicationStart,
        draft: RootDraft<'_>,
    ) -> Result<AcceptedRoot> {
        let (slice, key) = (draft.slice, draft.slice.root_key());
        let time = StoreTime::sample(self.store, self.authority.access).await?;
        start.check(slice, time)?;
        // Not later than the replaced one: `seq` orders them, and there can be several each second.
        let not_before = draft.replaced.map(|root| root.updated_at);
        let updated_at = time.date_record(key, draft.grant.as_ref(), not_before)?;
        let root = sign_slice_root(
            draft.signer,
            self.authority.space_id,
            slice.kind(),
            draft.position,
            updated_at,
            draft.author,
            draft.grant,
        )?;
        verify_slice_root(
            &root,
            &self.authority.space_id,
            self.authority.root_public_key,
            self.authority.revocations(),
            &time.record_time(key),
        )?;
        assert!(draft.replaced.is_none_or(|old| root.seq > old.seq));
        assert!(draft
            .replaced
            .is_none_or(|old| root.updated_at >= old.updated_at));
        let body = seal_record(self.authority.keys, SLICE_ROOT_AAD, &root)?;
        let etag = put_record(self.store, key, body, draft.condition).await?;
        Ok(AcceptedRoot::written(root, etag))
    }

    /// Check that `written` will keep its snapshot: the store received it in time, and every
    /// object in `uploaded` still exists. Then save its mark.
    ///
    /// A failure, whatever its cause, means that the publication has to be repeated.
    pub async fn confirm(
        &self,
        start: PublicationStart,
        slice: SharedSlice,
        written: &AcceptedRoot,
        uploaded: &[String],
    ) -> Result<()> {
        assert_ne!(
            uploaded, [""; 0],
            "a publication uploads at least its `.snap`"
        );
        assert_eq!(written.root().slice, slice.kind());
        let now = StoreTime::sample(self.store, self.authority.access).await?;
        start.check(slice, now)?;
        let time = now.record_time(slice.root_key());
        time.check_record(written.root().updated_at)?;
        if let Some(object) = missing_object(self.store, uploaded).await? {
            return Err(SpaceError::PublicationIncomplete {
                slice,
                reason: format!("'{object}' is gone from the store"),
            });
        }
        if let Err(err) = self.marks.save_root(slice, written.mark()) {
            // The root is stored, so failing now would misreport it. The next read saves it.
            tracing::warn!(error = %err, %slice, "root mark not saved");
        }
        Ok(())
    }
}

/// Outcome of one look at a root. The `ETag` of a refused one is read separately.
enum Judged {
    Missing,
    Accepted(Box<AcceptedRoot>),
    Refused {
        found: Option<RootMark>,
        error: SpaceError,
    },
}

impl Judged {
    fn into_stored(self, refused_etag: Option<String>) -> StoredRoot {
        match self {
            Self::Missing => StoredRoot::Missing,
            Self::Accepted(root) => StoredRoot::Accepted(root),
            Self::Refused { found, error } => StoredRoot::Refused(RefusedRoot {
                etag: refused_etag.unwrap_or_default(),
                found,
                error,
            }),
        }
    }
}
