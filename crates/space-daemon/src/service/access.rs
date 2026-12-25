//! How the daemon reacts to the access record that this host follows: which keys it uses, whom
//! it admits, and when its own access has ended.
//!
//! [`crate::access`] reads the record without the daemon's state. What it finds takes effect
//! here: at the next request, before each operation that uses signed records, and once a second.

use super::state::{AttachedSpace, SpaceState};
use super::{not_attached, SpaceDaemon};
use crate::{access::Followed, limits::LAST_WRITE_BACK_PATIENCE};
use space_core::{
    crypto::SpaceDomainKeys,
    limits::{ACCESS_ATTEMPTS_MAX, ACCESS_POLL_SECONDS},
    model::{KeyId, SpaceIpcResponse},
    Result, SpaceError,
};
use std::{sync::Arc, time::Duration};
use tokio::time::Instant;
use tracing::{info, warn};

/// Counts how often an operation may start again because another access record came first.
#[derive(Debug, Default)]
pub(super) struct AccessAttempts(u32);

impl AccessAttempts {
    /// Whether to start again after `err`. The caller reads the access record before it does,
    /// which may also bring the keys of an object that could not be opened.
    pub(super) fn may_repeat(&mut self, err: &SpaceError) -> bool {
        self.0 += 1;
        assert!(self.0 <= ACCESS_ATTEMPTS_MAX);
        let may_help = matches!(
            err,
            SpaceError::AccessChanged | SpaceError::UnknownKeyId { .. }
        );
        may_help && self.0 < ACCESS_ATTEMPTS_MAX
    }
}

/// Whether `err` only says that the store cannot be used at the moment.
pub(super) const fn is_store_failure(err: &SpaceError) -> bool {
    matches!(err, SpaceError::Storage { .. })
}

impl SpaceDaemon {
    /// Read the access record if `ACCESS_POLL_SECONDS` have passed or `at_once` is set. Returns
    /// whether the store answered. What was found takes effect with
    /// [`SpaceDaemon::evict_ended_grant_if_needed`].
    pub async fn poll_access(&self, at_once: bool) -> bool {
        let polled = self.access.try_poll(at_once).await;
        // Otherwise the heartbeats tell this, which ask more often.
        if let Some(read) = polled.as_ref().filter(|_| self.leases.has_no_leases()) {
            let is_failure = read.as_ref().is_err_and(is_store_failure);
            self.note_reached(!is_failure);
        }
        matches!(polled, Some(Ok(())))
    }

    /// Wait until a peer names another key generation than the one this host holds.
    pub async fn access_read_suggested(&self) {
        self.access.current().read_suggested().await;
    }

    /// Whether [`SpaceDaemon::poll_access`] would read the record now.
    pub async fn access_poll_is_due(&self) -> bool {
        self.access.source().is_some() && self.access.is_due().await
    }

    /// Read the access record before an operation that uses signed records, and take over what
    /// it says. Fails with `GrantRevoked` if it ends this host's grant.
    pub(super) async fn refresh_access(&self, attached: &mut AttachedSpace) -> Result<()> {
        let followed = self.access.refresh(&attached.source).await?;
        self.adopt(attached, followed).await
    }

    /// Like [`SpaceDaemon::refresh_access`], but go on with the known record while the store
    /// cannot be reached.
    pub(super) async fn refresh_access_if_reachable(
        &self,
        attached: &mut AttachedSpace,
    ) -> Result<()> {
        match self.refresh_access(attached).await {
            Err(err) if is_store_failure(&err) => {
                warn!(error = %err, "going on with the known access record");
                Ok(())
            }
            other => other,
        }
    }

    /// Read the access record before something is stored. Fails also while records are in
    /// conflict and while this host lacks the current keys.
    pub(super) async fn prepare_write(&self, attached: &mut AttachedSpace) -> Result<()> {
        self.refresh_access(attached).await?;
        attached.check_writable()
    }

    /// Fail with `AccessChanged` if another record was accepted since the last one took effect.
    ///
    /// `access.signed` alone does not show that: an older object may have been put back since.
    pub(super) fn check_same_access(&self, attached: &AttachedSpace) -> Result<()> {
        let followed = self.access.followed();
        let current = followed.map(|followed| followed.state().key_id());
        if current == Some(attached.followed.state().key_id()) {
            Ok(())
        } else {
            Err(SpaceError::AccessChanged)
        }
    }

    /// Take over `followed`: its revocations at once, and its keys if this host has a delivery.
    pub(super) async fn adopt(
        &self,
        attached: &mut AttachedSpace,
        followed: Arc<Followed>,
    ) -> Result<()> {
        let is_new = !Arc::ptr_eq(&attached.followed, &followed);
        if is_new {
            attached.has_joined = false;
            attached.known = followed.known();
            attached.followed = followed;
        }
        attached.check_not_revoked()?;
        // This is not repeated, so a failure here must not keep the mesh from the record.
        let published = if is_new {
            self.adopt_keys(attached);
            attached.publish_allowed_signers()
        } else {
            Ok(())
        };
        if !attached.has_joined {
            // Also without new keys: sessions with revoked members are closed. A flush that was
            // stopped here leaves this to the next request.
            self.join_mesh(attached).await?;
        }
        published
    }

    /// Use the keys of the current record if this host has a delivery of them.
    fn adopt_keys(&self, attached: &mut AttachedSpace) {
        let state = attached.followed.state();
        if attached.subkeys.domain_keys.key_id != state.key_id() {
            match self.collect_keys(attached) {
                Ok(keys) => {
                    info!(key_id = %keys.key_id, "received the keys of a new generation");
                    attached.subkeys.domain_keys = keys;
                }
                Err(err) => warn!(
                    error = %err,
                    "this host cannot store anything until the Space is attached again"
                ),
            }
        }
    }

    fn collect_keys(&self, attached: &AttachedSpace) -> Result<SpaceDomainKeys> {
        let state = attached.followed.state();
        let (held, member) = (&attached.subkeys.domain_keys, &attached.host_endpoint);
        let signing_key = self.member_signer.public_key();
        self.with_encapsulation_key(|kem| state.collect_keys(held, member, signing_key, kem))?
    }

    /// Take over the record that was read last, and publish this host's presence again if it
    /// still names an older generation. A failure is repeated after `ACCESS_POLL_SECONDS`.
    pub(super) async fn follow(&self, attached: &mut AttachedSpace) {
        if let Some(followed) = self.access.followed() {
            // If the grant has ended, the caller finds that out itself.
            let _ = self.adopt(attached, followed).await;
        }
        let now = self.options.clock.now_unix();
        let current = attached.subkeys.domain_keys.key_id;
        if attached.presence_key_id == current || attached.current_subkeys(now).is_err() {
            return;
        }
        let interval = Duration::from_secs(ACCESS_POLL_SECONDS);
        let tried = attached.presence_tried_at;
        if tried.is_none_or(|tried| tried.elapsed() >= interval) {
            attached.presence_tried_at = Some(Instant::now());
            self.publish_peer_presence(attached).await;
        }
    }

    /// Read the access record because the operator has stored the one with `key_id`.
    pub(super) async fn handle_refresh_access(&self, key_id: KeyId) -> Result<SpaceIpcResponse> {
        let Some(source) = self.access.source() else {
            return match &self.state.lock().await.space {
                // Its grant has ended, which is all that a new record could say.
                SpaceState::Suspended(_) => Ok(SpaceIpcResponse::Ok),
                _ => Err(not_attached(&self.options.space)),
            };
        };
        // Read before waiting for the state, which others may hold for long: a flush finds the
        // record as soon as it has been read.
        let followed = self.access.refresh(&source).await?;
        self.end_grant(Some(LAST_WRITE_BACK_PATIENCE)).await;
        // Also if that has just ended this host's own grant: the operator must learn of a record
        // that the machine with the root key has not seen.
        followed.check_no_conflict()?;
        let state = self.state.lock().await;
        let SpaceState::Attached(attached) = &state.space else {
            return Ok(SpaceIpcResponse::Ok);
        };
        if !followed.state().includes(&key_id) {
            return Err(SpaceError::AccessRecordRejected {
                reason: format!("the store shows no access record of the generation {key_id}"),
            });
        }
        attached.check_writable()?;
        Ok(SpaceIpcResponse::Ok)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_operation_starts_again_twice_and_only_for_another_record() {
        let mut attempts = AccessAttempts::default();
        let again = [(); 3].map(|()| attempts.may_repeat(&SpaceError::AccessChanged));
        assert_eq!(again, [true, true, false]);
        let revoked = SpaceError::GrantRevoked { revoked_at: 1 };
        assert!(!AccessAttempts::default().may_repeat(&revoked));
    }
}
