//! Creating, changing and releasing a claim.
//!
//! Each of them is tried again until the store has decided or `CLAIM_TIMEOUT_SECONDS` have
//! passed. After an attempt whose outcome is not known, the next one reads the object first and
//! recognises by its digest what this host has sent.

use super::{
    board::{Caller, Finished, Origin, Shown, Verifier},
    intents::{self, Intent},
    Claims, Failure, Judge,
};
use space_core::{
    claims::{may_change, ClaimDraft, SignedClaim, StoredClaim},
    crypto::s3_keys,
    leases::{GitRefLockManager, HeldGitLock},
    limits::{CLAIMS_PER_WORKSPACE_MAX, CLAIM_BYTES_MAX},
    model::{Blake3Digest, ClaimName, ClaimState, WorkspaceName},
    record_time::StoreTime,
    Result, SpaceError,
};
use space_nfs::{is_out_of_space, ClaimEdit, ClaimFile, ClaimMode, ClaimRefusal, DirChange};
use std::{result::Result as StdResult, time::Duration};
use tracing::warn;

/// Workspace in `refs/git_lock.sealed` when it is taken for a claim that has none.
const NO_WORKSPACE: &str = "claims";

/// A creation, over all of its attempts.
struct Creation<'a> {
    name: &'a ClaimName,
    mode: ClaimMode,
    /// Size of the new file. It is filled with zeros.
    size: usize,
    caller: &'a Caller,
    intent: Intent,
    /// Whether the object has to be read before the next attempt.
    must_look: bool,
    /// Whether one of the attempts was to replace an object that a garbage collection may have
    /// listed for deletion.
    is_over_old: bool,
}

/// A release or a change, over all of its attempts.
#[derive(Default)]
struct Attempts {
    /// Digest of each object that was sent.
    sent: Vec<Blake3Digest>,
    must_look: bool,
    /// Whether one of the objects may have been stored without this host knowing it.
    is_unclear: bool,
}

fn is_among(digests: &[Blake3Digest], stored: &StoredClaim) -> bool {
    let digest = stored.digest.as_ref();
    digest.is_some_and(|digest| digests.contains(digest))
}

/// The content after `edit`.
fn edited(content: &[u8], edit: &ClaimEdit) -> StdResult<Vec<u8>, ClaimRefusal> {
    let mut new = content.to_vec();
    match edit {
        ClaimEdit::Write { offset, data } => {
            let start = usize::try_from(*offset).map_err(|_| ClaimRefusal::TooLarge)?;
            let end = start.checked_add(data.len());
            let end = end.filter(|end| *end <= CLAIM_BYTES_MAX);
            let end = end.ok_or(ClaimRefusal::TooLarge)?;
            if !data.is_empty() {
                new.resize(end.max(new.len()), 0);
                new[start..end].copy_from_slice(data);
            }
        }
        ClaimEdit::Resize(size) => {
            let size = usize::try_from(*size).ok();
            let size = size.filter(|size| *size <= CLAIM_BYTES_MAX);
            new.resize(size.ok_or(ClaimRefusal::TooLarge)?, 0);
        }
    }
    assert!(new.len() <= CLAIM_BYTES_MAX);
    Ok(new)
}

impl Judge {
    fn key(&self, name: &ClaimName) -> String {
        s3_keys::claim(&self.source.keys, name)
    }

    /// Store `draft` in place of `over`. `sent` is told of the object before it is sent.
    ///
    /// The errors are those of `ClaimManager::put`, and `Conflict` while another holder has the
    /// Git lock that replacing an old object needs.
    pub(super) async fn replace(
        &self,
        draft: &ClaimDraft<'_>,
        over: Option<&StoredClaim>,
        time: StoreTime,
        sent: impl FnOnce(&SignedClaim) -> StdResult<(), ClaimRefusal> + Send,
    ) -> StdResult<StoredClaim, Failure> {
        let claims = self.manager();
        let (member, grant) = (&self.source.signer, &self.source.grant);
        let Some(old) = over.filter(|over| over.needs_git_lock(time.unix())) else {
            let signed = claims.sign(member, grant, draft, time, over)?;
            sent(&signed)?;
            return Ok(claims.put(signed, over).await?);
        };
        let held = self.lock_git(draft.workspace).await?;
        let replaced = async {
            // A garbage collection that ran before may have deleted it.
            self.check_unchanged(draft.name, Some(&old.etag)).await?;
            let time = claims.time().await?;
            let signed = claims.sign(member, grant, draft, time, over)?;
            sent(&signed)?;
            let stored = claims.put(signed, over).await?;
            self.check_unchanged(draft.name, Some(&stored.etag)).await?;
            Ok(stored)
        };
        let replaced = replaced.await;
        self.unlock_git(&held).await;
        replaced
    }

    /// Fail unless the object `etag` is there while no garbage collection runs.
    async fn check_under_lock(
        &self,
        name: &ClaimName,
        etag: &str,
        workspace: Option<&WorkspaceName>,
    ) -> Result<()> {
        let held = self.lock_git(workspace).await?;
        let checked = self.check_unchanged(name, Some(etag)).await;
        self.unlock_git(&held).await;
        checked
    }

    /// Whether this host may change the claim that has the file `number`.
    fn check_shown(&self, shown: &Shown<'_>, number: u64) -> StdResult<(), ClaimRefusal> {
        if shown.number != number {
            return Err(ClaimRefusal::Gone);
        }
        if !may_change(&self.source.grant, shown.record.workspace.as_ref()) {
            return Err(ClaimRefusal::Denied);
        }
        Ok(())
    }

    async fn check_unchanged(&self, name: &ClaimName, etag: Option<&str>) -> Result<()> {
        let found = self.manager().read(name).await?;
        if found.as_ref().map(|found| found.etag.as_str()) == etag {
            return Ok(());
        }
        Err(SpaceError::PreconditionFailed {
            key: self.key(name),
        })
    }

    async fn lock_git(&self, workspace: Option<&WorkspaceName>) -> Result<HeldGitLock> {
        let workspace = match workspace {
            Some(workspace) => workspace.clone(),
            None => WorkspaceName::new(NO_WORKSPACE)?,
        };
        let source = &self.source;
        let locks = GitRefLockManager::new(self.authority(), source.access.store.as_ref());
        let grant = Some(source.grant.clone());
        locks
            .acquire(&source.signer, grant, source.endpoint, &workspace)
            .await
    }

    async fn unlock_git(&self, held: &HeldGitLock) {
        let source = &self.source;
        let locks = GitRefLockManager::new(self.authority(), source.access.store.as_ref());
        let grant = Some(source.grant.clone());
        if let Err(err) = locks.release(&source.signer, grant, held).await {
            // It ends by itself after `GIT_LOCK_TTL_SECONDS`.
            warn!(error = %err, "refs/git_lock.sealed not released");
        }
    }
}

impl Claims {
    /// Put what the store has for a name on the board. The caller has the lock of the name.
    pub(super) fn see(
        &self,
        judge: &Judge,
        key: &str,
        found: Option<StoredClaim>,
        origin: Origin,
    ) -> DirChange {
        let now_ns = self.now_nanos();
        let mut board = self.board();
        let before = board.changed_at();
        let replaced = board.set(key, found, origin, &judge.source.endpoint, now_ns);
        let change = board.change_since(before);
        drop(board);
        if let Some(replaced) = replaced {
            let workspace = replaced.workspace.as_ref();
            warn!(
                claim = %replaced.name,
                author = %replaced.author,
                workspace = workspace.map_or("none", WorkspaceName::as_str),
                "another host has replaced a claim of this host"
            );
        }
        change
    }

    pub(super) async fn create_claim(
        &self,
        name: &ClaimName,
        mode: ClaimMode,
        size: usize,
        caller: &Caller,
    ) -> StdResult<(ClaimFile, DirChange), ClaimRefusal> {
        let _lock = self.names.lock(name).await;
        if let Some(created) = self.created_before(name, mode, caller) {
            return Ok(created);
        }
        let mut creation = Creation {
            name,
            mode,
            size,
            caller,
            intent: Intent::default(),
            must_look: false,
            is_over_old: false,
        };
        let _place = Place { claims: self, name };
        loop {
            match self.try_create(&mut creation).await {
                Ok(created) => return Ok(created),
                Err(failure) => self.before_repeat(failure, !creation.must_look).await?,
            }
            creation.must_look = true;
        }
    }

    /// The claim that a repeated request, or one that takes any file, is to get.
    ///
    /// A guarded request has nothing by which its repetition is recognised. It gets a claim only
    /// if whoever asked for that has gone without an answer.
    fn created_before(
        &self,
        name: &ClaimName,
        mode: ClaimMode,
        caller: &Caller,
    ) -> Option<(ClaimFile, DirChange)> {
        let mut board = self.board();
        let shown = board.by_name(name)?;
        let is_answer = match mode {
            ClaimMode::Exclusive(verifier) => shown.verifier == Some(verifier),
            ClaimMode::Guarded => board.untold(name) == Some(Finished::Created(shown.number)),
            ClaimMode::Unchecked => true,
        };
        if !is_answer {
            return None;
        }
        let file = self.file_of(&shown);
        // From now on, somebody knows of the claim.
        board.join_outcome(name, caller);
        Some((file, board.change_since(board.changed_at())))
    }

    async fn try_create(
        &self,
        creation: &mut Creation<'_>,
    ) -> StdResult<(ClaimFile, DirChange), Failure> {
        let judge = self.writer()?;
        let (name, key) = (creation.name, judge.key(creation.name));
        if creation.intent.digests.is_empty() {
            self.settle_intent(&judge, name).await?;
        }
        let free = self.board().free(&key);
        let over = match free {
            Ok(over) if !creation.must_look => over,
            _ => {
                let found = judge.manager().read(name).await?;
                if let Some(own) = found.as_ref().filter(|it| creation.has_sent(it)) {
                    if creation.is_over_old {
                        // It may have been stored after the lock was released.
                        let holder = own.record.as_ref().and_then(|it| it.workspace.as_ref());
                        judge.check_under_lock(name, &own.etag, holder).await?;
                    }
                    return self.finish_creation(&judge, creation, own.clone());
                }
                self.see(&judge, &key, found.clone(), Origin::Known);
                found
            }
        };
        // Only now: a host that has a newer access record may have stored what was read above.
        let time = judge.manager().time().await?;
        let revocations = judge.known.revocations();
        let holder = over
            .as_ref()
            .and_then(|it| it.live(revocations, time.unix()));
        if holder.is_some() {
            if self.board().by_key(&key).is_none() {
                // The time by which it was judged above was wrong.
                self.see(&judge, &key, over, Origin::Known);
            }
            let existing = self.existing(creation);
            return existing.ok_or_else(|| ClaimRefusal::Exists.into());
        }
        // What is written over may be newer than this host, and not damaged or free.
        judge.source.access.check_format().await?;
        let workspace = self.take_place(&judge, name)?;
        let draft = ClaimDraft {
            name,
            workspace: workspace.as_ref(),
            state: ClaimState::Held,
            content: &vec![0; creation.size],
        };
        creation.is_over_old |= over
            .as_ref()
            .is_some_and(|over| over.needs_git_lock(time.unix()));
        let etag = over.as_ref().map(|over| over.etag.clone());
        let local = &judge.source.local;
        let intent = &mut creation.intent;
        let note = |signed: &SignedClaim| {
            intent.over = etag;
            intent.digests.push(signed.digest());
            intents::note(local, name, intent).map_err(|err| not_noted(&err))
        };
        let stored = judge.replace(&draft, over.as_ref(), time, note).await?;
        self.finish_creation(&judge, creation, stored)
    }

    /// The file that is there, for a request that takes any.
    fn existing(&self, creation: &Creation<'_>) -> Option<(ClaimFile, DirChange)> {
        let takes_any = creation.mode == ClaimMode::Unchecked;
        takes_any
            .then(|| self.created_before(creation.name, creation.mode, creation.caller))
            .flatten()
    }

    /// Count the new claim before it is stored, and return the workspace that it is for.
    fn take_place(
        &self,
        judge: &Judge,
        name: &ClaimName,
    ) -> StdResult<Option<WorkspaceName>, ClaimRefusal> {
        let grant = &judge.source.grant;
        let workspace = self.claimant(grant);
        if !may_change(grant, workspace.as_ref()) {
            return Err(ClaimRefusal::Denied);
        }
        let mut board = self.board();
        let own = &judge.source.endpoint;
        if board.held_for(own, workspace.as_ref(), name) >= CLAIMS_PER_WORKSPACE_MAX {
            return Err(ClaimRefusal::TooMany);
        }
        board.begin_creation(name, workspace.clone());
        Ok(workspace)
    }

    /// The store has the claim. It is the program's only once the local store no longer holds it
    /// for one that has failed.
    fn finish_creation(
        &self,
        judge: &Judge,
        creation: &Creation<'_>,
        stored: StoredClaim,
    ) -> StdResult<(ClaimFile, DirChange), Failure> {
        assert!(creation.has_sent(&stored));
        let name = creation.name;
        intents::forget(&judge.source.local, name).map_err(|err| not_noted(&err))?;
        let verifier: Option<Verifier> = match creation.mode {
            ClaimMode::Exclusive(verifier) => Some(verifier),
            ClaimMode::Guarded | ClaimMode::Unchecked => None,
        };
        let key = judge.key(name);
        let change = self.see(judge, &key, Some(stored), Origin::Created(verifier));
        let mut board = self.board();
        let file = board.by_key(&key).map(|shown| self.file_of(&shown));
        // The grant may have ended in this moment, and the claim with it.
        let file = file.ok_or(ClaimRefusal::Undecided)?;
        let created = Finished::Created(file.number);
        board.note_outcome(name, created, self.clock.moment(), creation.caller);
        Ok((file, change))
    }

    pub(super) async fn release_claim(
        &self,
        name: &ClaimName,
        caller: &Caller,
    ) -> StdResult<DirChange, ClaimRefusal> {
        let _lock = self.names.lock(name).await;
        let number = {
            let mut board = self.board();
            // This comes first, because another host may have claimed the name since.
            if board.untold(name) == Some(Finished::Released) {
                board.join_outcome(name, caller);
                return Ok(board.change_since(board.changed_at()));
            }
            let number = board.by_name(name).map(|shown| shown.number);
            number.ok_or(ClaimRefusal::NotFound)?
        };
        self.release_file(name, number, caller).await
    }

    /// Release the claim `name` if its creator has not been told of it and has not asked for it
    /// again for `limit`.
    pub(super) async fn give_up(
        &self,
        name: &ClaimName,
        limit: Duration,
    ) -> StdResult<(), ClaimRefusal> {
        let _lock = self.names.lock(name).await;
        let number = {
            let board = self.board();
            if !board.is_abandoned(name, limit, self.clock.moment()) {
                return Ok(());
            }
            let shown = board.by_name(name).map(|shown| shown.number);
            shown.filter(|number| board.untold(name) == Some(Finished::Created(*number)))
        };
        if let Some(number) = number {
            self.release_file(name, number, &Caller::new()).await?;
            warn!(claim = %name, "released a claim that nobody waited for");
        }
        lock_board(self, |board| board.forget_outcome(name));
        Ok(())
    }

    /// Release the claim `name`, which has the file `number`. The caller has the lock of the name.
    async fn release_file(
        &self,
        name: &ClaimName,
        number: u64,
        caller: &Caller,
    ) -> StdResult<DirChange, ClaimRefusal> {
        let mut attempts = Attempts::default();
        let change = loop {
            match self.try_release(name, number, &mut attempts).await {
                Ok(change) => break change,
                // Another host has the name, or has changed the claim. With `NFS3ERR_STALE`, the
                // client would look again and remove what it finds.
                Err(Failure::Refused(ClaimRefusal::Gone)) => {
                    return Err(if attempts.is_unclear {
                        ClaimRefusal::NotFound
                    } else {
                        ClaimRefusal::Undecided
                    });
                }
                Err(failure) => {
                    let is_lost = matches!(failure, Failure::Error(SpaceError::Storage { .. }));
                    attempts.is_unclear |= is_lost && !attempts.sent.is_empty();
                    self.before_repeat(failure, !attempts.must_look).await?;
                }
            }
            attempts.must_look = true;
        };
        let now = self.clock.moment();
        lock_board(self, |board| {
            board.note_outcome(name, Finished::Released, now, caller);
        });
        Ok(change)
    }

    async fn try_release(
        &self,
        name: &ClaimName,
        number: u64,
        attempts: &mut Attempts,
    ) -> StdResult<DirChange, Failure> {
        let judge = self.writer()?;
        let key = judge.key(name);
        if attempts.must_look {
            let found = judge.manager().read(name).await?;
            let is_own = found
                .as_ref()
                .is_some_and(|it| is_among(&attempts.sent, it));
            let change = self.see(&judge, &key, found, Origin::Known);
            if is_own {
                return Ok(change);
            }
        }
        let (stored, content, workspace) = {
            let board = self.board();
            let shown = board.by_key(&key).ok_or(ClaimRefusal::NotFound)?;
            // Whoever has the name now is not who had it when this was asked for.
            judge.check_shown(&shown, number)?;
            let workspace = shown.record.workspace.clone();
            (shown.stored.clone(), shown.content.to_vec(), workspace)
        };
        let draft = ClaimDraft {
            name,
            workspace: workspace.as_ref(),
            state: ClaimState::Released,
            content: &content,
        };
        let time = judge.manager().time().await?;
        let sent = |signed: &SignedClaim| {
            attempts.sent.push(signed.digest());
            Ok(())
        };
        let released = judge.replace(&draft, Some(&stored), time, sent).await?;
        Ok(self.see(&judge, &key, Some(released), Origin::Known))
    }

    pub(super) async fn change_claim(
        &self,
        number: u64,
        edit: &ClaimEdit,
    ) -> StdResult<[ClaimFile; 2], ClaimRefusal> {
        let name = {
            let board = self.board();
            let shown = board.by_number(number).ok_or(ClaimRefusal::Gone)?;
            shown.record.name.clone()
        };
        let _lock = self.names.lock(&name).await;
        let mut must_look = false;
        loop {
            match self.try_change(&name, number, edit, must_look).await {
                Ok(files) => return Ok(files),
                Err(failure) => self.before_repeat(failure, !must_look).await?,
            }
            must_look = true;
        }
    }

    async fn try_change(
        &self,
        name: &ClaimName,
        number: u64,
        edit: &ClaimEdit,
        must_look: bool,
    ) -> StdResult<[ClaimFile; 2], Failure> {
        if must_look {
            let judge = self.writer()?;
            let found = judge.manager().read(name).await?;
            self.see(&judge, &judge.key(name), found, Origin::Known);
        }
        let judge = self.judge().ok_or(ClaimRefusal::Undecided)?;
        let (stored, before, workspace) = {
            let board = self.board();
            let shown = board.by_number(number).ok_or(ClaimRefusal::Gone)?;
            judge.check_shown(&shown, number)?;
            let workspace = shown.record.workspace.clone();
            (shown.stored.clone(), self.file_of(&shown), workspace)
        };
        let content = edited(&before.content, edit)?;
        // Also what a client sends again after it has missed the answer.
        if content[..] == before.content[..] {
            return Ok([before.clone(), before]);
        }
        let judge = self.writer()?;
        let draft = ClaimDraft {
            name,
            workspace: workspace.as_ref(),
            state: ClaimState::Held,
            content: &content,
        };
        let time = judge.manager().time().await?;
        let revocations = judge.known.revocations();
        if stored.live(revocations, time.unix()).is_none() {
            return Err(ClaimRefusal::Gone.into());
        }
        let changed = judge.replace(&draft, Some(&stored), time, |_| Ok(()));
        let changed = changed.await?;
        self.see(&judge, &judge.key(name), Some(changed), Origin::Changed);
        let after = self
            .board()
            .by_number(number)
            .map(|shown| self.file_of(&shown));
        Ok([before, after.ok_or(ClaimRefusal::Gone)?])
    }

    /// Make sure that an earlier creation of `name` that has failed does not take effect.
    pub(super) async fn settle_intent(
        &self,
        judge: &Judge,
        name: &ClaimName,
    ) -> StdResult<(), Failure> {
        let local = &judge.source.local;
        let Some(intent) = intents::all(local)
            .map_err(|err| not_noted(&err))?
            .remove(name)
        else {
            return Ok(());
        };
        let claims = judge.manager();
        let found = claims.read(name).await?;
        let time = claims.time().await?;
        let is_own = found
            .as_ref()
            .is_some_and(|it| is_among(&intent.digests, it));
        // Then the object that was sent may still arrive.
        let is_open = found.as_ref().map(|it| &it.etag) == intent.over.as_ref();
        let key = judge.key(name);
        if !is_own && !is_open {
            self.see(judge, &key, found, Origin::Known);
            return Ok(intents::forget(local, name).map_err(|err| not_noted(&err))?);
        }
        let record = found.as_ref().and_then(|it| it.record.as_ref());
        let grant = &judge.source.grant;
        let workspace = match record.filter(|_| is_own) {
            Some(record) => record.workspace.clone(),
            None => self.claimant(grant),
        };
        if may_change(grant, workspace.as_ref()) {
            let draft = ClaimDraft {
                name,
                workspace: workspace.as_ref(),
                state: ClaimState::Released,
                content: &[],
            };
            let released = judge.replace(&draft, found.as_ref(), time, |_| Ok(()));
            let released = released.await?;
            self.see(judge, &key, Some(released), Origin::Known);
            warn!(claim = %name, "a creation in shared/claims that had failed was undone");
        } else {
            warn!(claim = %name, "a claim that failed stays until its former grant expires");
        }
        Ok(intents::forget(local, name).map_err(|err| not_noted(&err))?)
    }
}

impl Creation<'_> {
    fn has_sent(&self, stored: &StoredClaim) -> bool {
        is_among(&self.intent.digests, stored)
    }
}

/// The place of a claim that is being created among those that its workspace may have.
struct Place<'a> {
    claims: &'a Claims,
    name: &'a ClaimName,
}

impl Drop for Place<'_> {
    fn drop(&mut self) {
        lock_board(self.claims, |board| board.end_creation(self.name));
    }
}

fn lock_board(claims: &Claims, change: impl FnOnce(&mut super::Board)) {
    change(&mut super::lock(&claims.board));
}

/// The local store has not taken a note.
fn not_noted(err: &SpaceError) -> ClaimRefusal {
    warn!(error = %err, "the local store has not taken the note of a claim");
    if is_out_of_space(err) {
        ClaimRefusal::NoSpace
    } else {
        ClaimRefusal::Undecided
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(offset: u64, data: &[u8]) -> ClaimEdit {
        ClaimEdit::Write {
            offset,
            data: data.to_vec(),
        }
    }

    #[test]
    fn a_write_or_a_new_size_changes_only_what_it_names() {
        assert_eq!(edited(b"abcd", &write(1, b"XY")).unwrap(), b"aXYd");
        assert_eq!(edited(b"ab", &write(3, b"z")).unwrap(), b"ab\0z");
        assert_eq!(edited(b"ab", &write(9, b"")).unwrap(), b"ab");
        assert_eq!(edited(b"abcd", &ClaimEdit::Resize(1)).unwrap(), b"a");
        assert_eq!(edited(b"a", &ClaimEdit::Resize(3)).unwrap(), b"a\0\0");
    }

    #[test]
    fn no_edit_makes_a_claim_larger_than_its_limit() {
        let max = CLAIM_BYTES_MAX as u64;
        for size in [max - 1, max] {
            let sized = edited(b"", &ClaimEdit::Resize(size)).unwrap();
            assert_eq!(sized.len() as u64, size);
            assert_eq!(
                edited(b"", &write(size - 1, b"x")).unwrap().len() as u64,
                size
            );
        }
        for edit in [
            ClaimEdit::Resize(max + 1),
            ClaimEdit::Resize(u64::MAX),
            write(max, b"x"),
            write(u64::MAX, b"xy"),
        ] {
            assert_eq!(edited(b"", &edit), Err(ClaimRefusal::TooLarge));
        }
    }
}
