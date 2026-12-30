//! `shared/claims/`: a flat directory whose files are the claims of the Space.
//!
//! Neither the directory nor its files are in the local store. They have inode numbers of their
//! own, and what a client asks about them goes to the [`SharedClaims`] port. The metadata lock
//! is not needed for them, and is never held while the port waits.

use super::{
    name_cookie, validate_entry_name, CreatedEntry, DirEntryItem, ReadDirResult, ReadResult,
    SpaceVfs, WriteResult,
};
use crate::{
    claims::{ClaimEdit, ClaimFile, ClaimMode, ClaimRefusal, DirChange, SharedClaims},
    proto::{access3, CreateHow3, FAttr3, FType3, NfsStat3, NfsTime3, SAttr3, WccData},
    storage::{Room, ROOT_INO, VIRTUAL_CLAIMS_DIR_INO},
};
use space_core::{limits::CLAIM_BYTES_MAX, model::ClaimName, Result as SpaceResult};
use std::sync::Arc;
use tracing::warn;

/// Name of the directory in `shared/`.
const CLAIMS_DIR: &str = "claims";
/// Path of the directory that it is in.
const SHARED_DIR: &str = "shared";
/// Inode number of the file with number 0. The local store counts up from a small number, and
/// never gets there.
const CLAIM_INO_MIN: u64 = 1 << 62;
const NANOS_PER_SECOND: u64 = 1_000_000_000;
/// Size that the directory shows, in bytes.
const DIR_SIZE_BYTES: u64 = 4_096;

/// An object of this directory, by its inode number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Object {
    Directory,
    File(u64),
}

/// Where a name in some directory is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Place {
    /// It has nothing to do with claims.
    Elsewhere,
    /// It is `shared` itself, which always has that directory in it.
    Shared,
    /// It is `shared/claims` itself.
    ClaimsDir,
    /// It is in that directory.
    Claim,
}

const fn object(ino: u64) -> Option<Object> {
    if ino == VIRTUAL_CLAIMS_DIR_INO {
        Some(Object::Directory)
    } else if ino >= CLAIM_INO_MIN {
        Some(Object::File(ino - CLAIM_INO_MIN))
    } else {
        None
    }
}

/// Whether an inode number is that of the directory or of a file in it.
pub(super) const fn is_claims(ino: u64) -> bool {
    object(ino).is_some()
}

const fn ino_of(file: &ClaimFile) -> u64 {
    assert!(file.number < CLAIM_INO_MIN);
    CLAIM_INO_MIN + file.number
}

const fn status(refusal: ClaimRefusal) -> NfsStat3 {
    match refusal {
        ClaimRefusal::Exists => NfsStat3::Exist,
        ClaimRefusal::NotFound => NfsStat3::NoEnt,
        ClaimRefusal::Gone => NfsStat3::Stale,
        ClaimRefusal::Denied => NfsStat3::Acces,
        ClaimRefusal::ReadOnly => NfsStat3::RoFs,
        ClaimRefusal::TooMany => NfsStat3::DQuot,
        ClaimRefusal::TooLarge => NfsStat3::FBig,
        ClaimRefusal::NoSpace => NfsStat3::NoSpc,
        ClaimRefusal::Undecided => NfsStat3::Io,
    }
}

fn wcc(before: &FAttr3, after: FAttr3) -> WccData {
    WccData {
        before: Some(before.to_wcc_attr()),
        after: Some(after),
    }
}

/// Whether a request with these times can be carried out at all.
fn has_valid_times(sattr: &SAttr3) -> bool {
    let times = [sattr.atime.flatten(), sattr.mtime.flatten()];
    let mut nanos = times.iter().flatten().map(|time| time.nseconds);
    nanos.all(|nanos| u64::from(nanos) < NANOS_PER_SECOND)
}

impl SpaceVfs {
    /// Show the claims of `claims` in `shared/claims/`. Without it the directory is empty and
    /// takes no changes.
    #[must_use]
    pub fn with_claims(mut self, claims: Arc<dyn SharedClaims>) -> Self {
        self.claims = Some(claims);
        self
    }

    /// Give an entry `shared/claims` in the local store another name. The files in it are on this
    /// host only, and the directory of the claims would hide them.
    pub(super) fn uncover_local_claims(&self) -> SpaceResult<()> {
        let Some(shared) = self.lookup_rel_path(SHARED_DIR)? else {
            return Ok(());
        };
        let mut tx = self.store.begin(Room::Reserve)?;
        let mut entries = tx.dirents(shared)?;
        let Some(ino) = entries.remove(CLAIMS_DIR) else {
            return Ok(());
        };
        let mut name = format!("{CLAIMS_DIR}.local");
        let mut number = 1_u64;
        while entries.contains_key(&name) {
            number += 1;
            name = format!("{CLAIMS_DIR}.local-{number}");
        }
        warn!("'{SHARED_DIR}/{CLAIMS_DIR}' of this host is now '{SHARED_DIR}/{name}'");
        let before = entries.insert(name, ino);
        assert!(before.is_none());
        tx.put_dirents(shared, &entries)?;
        tx.commit()
    }

    /// Where `name` in the directory `dir_ino` is.
    pub(super) fn claims_place(&self, dir_ino: u64, name: &str) -> Place {
        if object(dir_ino).is_some() {
            Place::Claim
        } else if dir_ino == ROOT_INO && name == SHARED_DIR {
            Place::Shared
        } else if name == CLAIMS_DIR && self.rel_path_for(dir_ino, None) == SHARED_DIR {
            Place::ClaimsDir
        } else {
            Place::Elsewhere
        }
    }

    /// Whether `ino` is the directory or one of its files.
    pub(super) const fn is_claims_object(ino: u64) -> bool {
        object(ino).is_some()
    }

    fn claims_attr(&self, ftype: FType3, fileid: u64, time: NfsTime3) -> FAttr3 {
        let (mode, nlink) = match ftype {
            FType3::Dir => (0o755, 2),
            _ => (0o644, 1),
        };
        FAttr3 {
            ftype,
            mode,
            nlink,
            uid: self.store.owner_uid(),
            gid: self.store.owner_gid(),
            size: DIR_SIZE_BYTES,
            used: DIR_SIZE_BYTES,
            fileid,
            atime: time,
            mtime: time,
            ctime: time,
        }
    }

    /// Attributes of the directory when it changed at `changed_at`.
    fn claims_dir_attr_at(&self, changed_at: u64) -> FAttr3 {
        let time = NfsTime3::from_nanos(changed_at);
        self.claims_attr(FType3::Dir, VIRTUAL_CLAIMS_DIR_INO, time)
    }

    pub(super) fn claims_dir_attr(&self) -> FAttr3 {
        let changed_at = self.claims.as_ref().map_or(0, |claims| claims.changed_at());
        self.claims_dir_attr_at(changed_at)
    }

    /// Attributes of a file. Clients see from the times that the content is another one, so the
    /// fraction of the second tells changes within one second apart.
    fn claim_attr(&self, file: &ClaimFile) -> FAttr3 {
        assert!(file.content.len() <= CLAIM_BYTES_MAX);
        let nanos = file.claimed_at.saturating_mul(NANOS_PER_SECOND);
        let time = NfsTime3::from_nanos(nanos.saturating_add(file.change % NANOS_PER_SECOND));
        let mut attr = self.claims_attr(FType3::Reg, ino_of(file), time);
        attr.size = file.content.len() as u64;
        attr
    }

    fn unchanged_claims_dir(&self) -> WccData {
        let attr = self.claims_dir_attr();
        wcc(&attr, attr)
    }

    fn changed_claims_dir(&self, change: DirChange) -> WccData {
        let before = self.claims_dir_attr_at(change.before);
        wcc(&before, self.claims_dir_attr_at(change.after))
    }

    fn claim_file(&self, number: u64) -> Result<ClaimFile, NfsStat3> {
        let claims = self.claims.as_ref();
        let file = claims.and_then(|claims| claims.file(number));
        file.ok_or(NfsStat3::Stale)
    }

    /// `GETATTR` of an object here, or `None` for any other.
    pub(super) fn claims_getattr(&self, ino: u64) -> Option<Result<FAttr3, NfsStat3>> {
        Some(match object(ino)? {
            Object::Directory => Ok(self.claims_dir_attr()),
            Object::File(number) => self.claim_file(number).map(|file| self.claim_attr(&file)),
        })
    }

    pub(super) fn claims_access(&self, ino: u64) -> Option<Result<(u32, FAttr3), NfsStat3>> {
        let (is_changeable, attr) = match object(ino)? {
            Object::Directory => (self.claims.is_some(), self.claims_dir_attr()),
            Object::File(number) => match self.claim_file(number) {
                Ok(file) => (file.is_changeable, self.claim_attr(&file)),
                Err(stat) => return Some(Err(stat)),
            },
        };
        let allowed = if is_changeable {
            access3::ALL_RW
        } else {
            access3::ALL_READ
        };
        Some(Ok((allowed, attr)))
    }

    /// `LOOKUP` of `shared/claims` itself, or of a name in it.
    #[allow(clippy::type_complexity)] // The result of `lookup`, or `None` for any other place.
    pub(super) fn claims_lookup(
        &self,
        dir_ino: u64,
        name: &str,
    ) -> Option<Result<(u64, FAttr3, FAttr3), (NfsStat3, Option<FAttr3>)>> {
        match self.claims_place(dir_ino, name) {
            Place::Elsewhere | Place::Shared => return None,
            Place::ClaimsDir => {
                let found = self.getattr(dir_ino).map_err(|stat| (stat, None));
                let attr = self.claims_dir_attr();
                return Some(found.map(|shared| (VIRTUAL_CLAIMS_DIR_INO, attr, shared)));
            }
            Place::Claim => {}
        }
        if dir_ino != VIRTUAL_CLAIMS_DIR_INO {
            let attr = self.getattr(dir_ino).ok();
            return Some(Err((NfsStat3::NotDir, attr)));
        }
        let dir_attr = self.claims_dir_attr();
        let found = match name {
            "." => Ok((dir_ino, dir_attr)),
            ".." => self.shared_dir(),
            _ => self
                .find_claim(name)
                .map(|file| (ino_of(&file), self.claim_attr(&file))),
        };
        Some(match found {
            Ok((ino, attr)) => Ok((ino, attr, dir_attr)),
            Err(stat) => Err((stat, Some(dir_attr))),
        })
    }

    fn find_claim(&self, name: &str) -> Result<ClaimFile, NfsStat3> {
        validate_entry_name(name)?;
        // Nothing here has a name that no claim can have.
        let name = ClaimName::new(name).map_err(|_| NfsStat3::NoEnt)?;
        let found = self.claims.as_ref().and_then(|claims| claims.find(&name));
        found.ok_or(NfsStat3::NoEnt)
    }

    /// `shared/`, which the directory is in.
    fn shared_dir(&self) -> Result<(u64, FAttr3), NfsStat3> {
        let found = self.lookup_rel_path(SHARED_DIR);
        let ino = found.map_err(|_| NfsStat3::Io)?.ok_or(NfsStat3::Io)?;
        Ok((ino, self.getattr(ino)?))
    }

    pub(super) fn claims_read(
        &self,
        ino: u64,
        offset: u64,
        count: u32,
    ) -> Option<Result<ReadResult, (NfsStat3, Option<FAttr3>)>> {
        let number = match object(ino)? {
            Object::File(number) => number,
            Object::Directory => {
                return Some(Err((NfsStat3::IsDir, Some(self.claims_dir_attr()))));
            }
        };
        let file = match self.claim_file(number) {
            Ok(file) => file,
            Err(stat) => return Some(Err((stat, None))),
        };
        let content = &file.content;
        let start = usize::try_from(offset).unwrap_or(usize::MAX);
        let start = start.min(content.len());
        let end = start.saturating_add(count as usize).min(content.len());
        Some(Ok(ReadResult {
            attr: self.claim_attr(&file),
            data: content[start..end].to_vec(),
            eof: end == content.len(),
        }))
    }

    /// Change the content of a file here, or return `None` for any other object.
    async fn change_claim(
        &self,
        ino: u64,
        edit: ClaimEdit,
    ) -> Option<Result<WccData, (NfsStat3, WccData)>> {
        let number = match object(ino)? {
            Object::File(number) => number,
            Object::Directory => {
                return Some(Err((NfsStat3::IsDir, self.unchanged_claims_dir())));
            }
        };
        let before = match self.claim_file(number) {
            Ok(file) => self.claim_attr(&file),
            Err(stat) => return Some(Err((stat, WccData::NONE))),
        };
        let claims = self.claims.as_ref()?;
        Some(match claims.change(number, edit).await {
            Ok([old, new]) => Ok(wcc(&self.claim_attr(&old), self.claim_attr(&new))),
            Err(refusal) => {
                let now = self.claim_file(number);
                let now = now.map_or(before, |file| self.claim_attr(&file));
                Err((status(refusal), wcc(&now, now)))
            }
        })
    }

    pub(super) async fn claims_write(
        &self,
        ino: u64,
        offset: u64,
        data: &[u8],
    ) -> Option<Result<WriteResult, (NfsStat3, WccData)>> {
        object(ino)?;
        let count = u32::try_from(data.len()).unwrap_or(u32::MAX);
        let edit = ClaimEdit::Write {
            offset,
            data: data.to_vec(),
        };
        let changed = self.change_claim(ino, edit).await?;
        Some(changed.map(|file_wcc| WriteResult { file_wcc, count }))
    }

    /// `SETATTR` of an object here. Modes and times are accepted and not kept.
    pub(super) async fn claims_setattr(
        &self,
        ino: u64,
        sattr: &SAttr3,
        guard_ctime: Option<NfsTime3>,
    ) -> Option<Result<WccData, (NfsStat3, WccData)>> {
        let attr = match self.claims_getattr(ino)? {
            Ok(attr) => attr,
            Err(stat) => return Some(Err((stat, WccData::NONE))),
        };
        let same = wcc(&attr, attr);
        let keeps_owner = sattr.uid.is_none_or(|uid| uid == attr.uid)
            && sattr.gid.is_none_or(|gid| gid == attr.gid);
        let refusal = if guard_ctime.is_some_and(|expected| attr.ctime != expected) {
            Some(NfsStat3::NotSync)
        } else if !has_valid_times(sattr) || (sattr.size.is_some() && attr.ftype == FType3::Dir) {
            Some(NfsStat3::Inval)
        } else if !keeps_owner {
            Some(NfsStat3::Perm)
        } else {
            None
        };
        if let Some(stat) = refusal {
            return Some(Err((stat, same)));
        }
        match sattr.size {
            Some(size) => self.change_claim(ino, ClaimEdit::Resize(size)).await,
            None => Some(Ok(same)),
        }
    }

    /// `CREATE` in the directory. The caller has found that it is there.
    pub(super) async fn claims_create(
        &self,
        dir_ino: u64,
        name: &str,
        how: CreateHow3,
    ) -> Result<CreatedEntry, (NfsStat3, WccData)> {
        let dir_wcc = self.unchanged_claims_dir();
        let refused = |stat| (stat, dir_wcc);
        if dir_ino != VIRTUAL_CLAIMS_DIR_INO {
            return Err((NfsStat3::NotDir, WccData::NONE));
        }
        let name = ClaimName::new(name).map_err(|_| refused(NfsStat3::Perm))?;
        let (mode, size) = match how {
            CreateHow3::Exclusive(verifier) => (ClaimMode::Exclusive(verifier), None),
            CreateHow3::Guarded(sattr) => (ClaimMode::Guarded, sattr.size),
            CreateHow3::Unchecked(sattr) => (ClaimMode::Unchecked, sattr.size),
        };
        let bytes = usize::try_from(size.unwrap_or(0)).ok();
        let bytes = bytes.filter(|bytes| *bytes <= CLAIM_BYTES_MAX);
        let bytes = bytes.ok_or_else(|| refused(NfsStat3::FBig))?;
        let claims = self.claims.as_ref();
        let claims = claims.ok_or_else(|| refused(NfsStat3::Io))?;
        let created = claims.create(name, mode, bytes).await;
        let (mut file, change) = created.map_err(|refusal| {
            // The refusal may have come with news about the directory.
            (status(refusal), self.unchanged_claims_dir())
        })?;
        let dir_wcc = self.changed_claims_dir(change);
        if let Some(size) = size.filter(|_| file.content.len() != bytes) {
            let sized = claims.change(file.number, ClaimEdit::Resize(size)).await;
            [_, file] = sized.map_err(|refusal| (status(refusal), dir_wcc))?;
        }
        Ok(CreatedEntry {
            ino: ino_of(&file),
            attr: self.claim_attr(&file),
            dir_wcc,
        })
    }

    /// `REMOVE` in the directory, or of the directory. The caller has found that it is there.
    pub(super) async fn claims_remove(
        &self,
        dir_ino: u64,
        name: &str,
    ) -> Result<WccData, (NfsStat3, WccData)> {
        match object(dir_ino) {
            None => return Err((NfsStat3::IsDir, WccData::NONE)),
            Some(Object::File(_)) => return Err((NfsStat3::NotDir, WccData::NONE)),
            Some(Object::Directory) => {}
        }
        let refused = |stat| (stat, self.unchanged_claims_dir());
        let name = ClaimName::new(name).map_err(|_| refused(NfsStat3::NoEnt))?;
        let claims = self.claims.as_ref();
        let claims = claims.ok_or_else(|| refused(NfsStat3::Io))?;
        let released = claims.release(name).await;
        let change = released.map_err(|refusal| refused(status(refusal)))?;
        Ok(self.changed_claims_dir(change))
    }

    /// Refuse a directory, link or rename that would be `shared/claims` or in it.
    pub(super) fn refuse_in_claims(&self, dir_ino: u64, name: &str) -> Result<(), NfsStat3> {
        match self.claims_place(dir_ino, name) {
            Place::Elsewhere | Place::Shared => Ok(()),
            Place::ClaimsDir => Err(NfsStat3::Exist),
            Place::Claim => Err(NfsStat3::Perm),
        }
    }

    /// The entry of the directory itself, if `dir_ino` is `shared/`.
    pub(super) fn claims_dir_entry(&self, dir_ino: u64) -> Option<DirEntryItem> {
        let place = self.claims_place(dir_ino, CLAIMS_DIR);
        (place == Place::ClaimsDir).then(|| DirEntryItem {
            ino: VIRTUAL_CLAIMS_DIR_INO,
            name: CLAIMS_DIR.to_owned(),
            cookie: name_cookie(CLAIMS_DIR),
            attr: self.claims_dir_attr(),
        })
    }

    pub(super) fn claims_readdir(
        &self,
        dir_ino: u64,
        cookie: u64,
    ) -> Option<Result<ReadDirResult, (NfsStat3, Option<FAttr3>)>> {
        if let Object::File(_) = object(dir_ino)? {
            return Some(Err((NfsStat3::NotDir, self.getattr(dir_ino).ok())));
        }
        // Read first, so that a file that comes meanwhile makes the next listing look newer.
        let dir_attr = self.claims_dir_attr();
        let (shared_ino, shared_attr) = self.shared_dir().unwrap_or((dir_ino, dir_attr));
        let own = |ino, name: &str, cookie, attr| DirEntryItem {
            ino,
            name: name.to_owned(),
            cookie,
            attr,
        };
        let mut entries = vec![
            own(dir_ino, ".", 1, dir_attr),
            own(shared_ino, "..", 2, shared_attr),
        ];
        let files = self.claims.as_ref().map(|claims| claims.files());
        entries.extend(files.unwrap_or_default().iter().map(|file| {
            let name = file.name.as_str();
            own(ino_of(file), name, name_cookie(name), self.claim_attr(file))
        }));
        entries.retain(|item| item.cookie > cookie);
        entries.sort_unstable_by_key(|item| item.cookie);
        Some(Ok(ReadDirResult {
            dir_attr,
            entries,
            eof: true,
        }))
    }
}

#[cfg(test)]
mod tests;
