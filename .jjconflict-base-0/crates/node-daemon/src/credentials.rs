//! Secrets of runs that wait in memory for the one request that names them.

use crate::{failure, invalid};
use kleya_core::{
    limits::{RUN_CREDENTIALS_MAX, RUN_CREDENTIALS_SECONDS},
    secrets::SessionPacket,
    Result,
};
use node_core::{NodeRequest, RunCredentialsId};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio_util::task::AbortOnDropHandle;

const WAIT_LIMIT: Duration = Duration::from_secs(RUN_CREDENTIALS_SECONDS);
/// Told to a controller whose secrets were used, wiped or never sent.
const GONE: &str = "credentials of this run are gone";

/// The secrets that the programs of one request get. Wiped when the last program has started.
pub type Secrets = Option<Arc<SessionPacket>>;

struct Waiting {
    packet: SessionPacket,
    _wipe: AbortOnDropHandle<()>,
}

type Entries = BTreeMap<RunCredentialsId, Waiting>;

/// Packets that were delivered and not used yet. Nothing of them is written to a file.
#[derive(Default)]
pub struct RunCredentials(Arc<Mutex<Entries>>);

fn lock(entries: &Mutex<Entries>) -> MutexGuard<'_, Entries> {
    entries.lock().unwrap_or_else(PoisonError::into_inner)
}

fn now_unix() -> Result<u64> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    Ok(now.map_err(|_| failure("the clock is not set"))?.as_secs())
}

impl RunCredentials {
    /// Keep `packet` for the request that will name `id`, for at most a minute.
    ///
    /// # Errors
    ///
    /// Returns [`kleya_core::Error::ConfigInvalid`] if the packet is not valid as a whole, the
    /// `id` is in use, or too many packets wait. The reason has no word of the packet.
    pub fn keep(&self, id: RunCredentialsId, packet: SessionPacket) -> Result<()> {
        packet.check_for_run(now_unix()?)?;
        let mut entries = lock(&self.0);
        if entries.contains_key(&id) {
            return Err(invalid("the ID of these secrets is in use"));
        }
        if entries.len() >= RUN_CREDENTIALS_MAX {
            return Err(invalid("too many runs wait for their secrets"));
        }
        let (all, own) = (Arc::downgrade(&self.0), id.clone());
        let wipe = tokio::spawn(async move {
            tokio::time::sleep(WAIT_LIMIT).await;
            if let Some(entries) = all.upgrade() {
                lock(&entries).remove(&own);
            }
        });
        let waiting = Waiting {
            packet,
            _wipe: AbortOnDropHandle::new(wipe),
        };
        entries.insert(id, waiting);
        debug_assert!(entries.len() <= RUN_CREDENTIALS_MAX);
        Ok(())
    }

    /// Take the secrets that `request` names. A second request does not find them.
    ///
    /// # Errors
    ///
    /// Returns an error if they are gone, so that nothing starts without them.
    pub fn claim(&self, request: &NodeRequest) -> Result<Secrets> {
        let Some(id) = request.credentials() else {
            return Ok(None);
        };
        let found = lock(&self.0).remove(id).map(|waiting| waiting.packet);
        let now = now_unix()?;
        let valid = found.filter(|packet| packet.expires > now);
        valid
            .map(|packet| Some(Arc::new(packet)))
            .ok_or_else(|| failure(GONE))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use node_core::RemoteArgv;

    fn id(number: usize) -> RunCredentialsId {
        RunCredentialsId::new(format!("{number:064x}")).unwrap()
    }

    fn packet(expires: u64) -> SessionPacket {
        SessionPacket {
            generation: 1,
            expires,
            values: BTreeMap::from([("NPM_TOKEN".to_owned(), "marker-value".to_owned())]),
        }
    }

    fn request(number: usize) -> NodeRequest {
        NodeRequest::Terminal {
            argv: RemoteArgv::new(vec!["x".into()]).unwrap(),
            credentials: Some(id(number)),
        }
    }

    #[tokio::test]
    async fn secrets_are_used_once_and_only_by_the_request_that_names_them() {
        let kept = RunCredentials::default();
        kept.keep(id(1), packet(u64::MAX)).unwrap();
        let other = kept.claim(&request(2)).unwrap_err();
        assert!(other.to_string().ends_with(GONE), "{other}");
        let secrets = kept.claim(&request(1)).unwrap().unwrap();
        assert_eq!(secrets.values["NPM_TOKEN"], "marker-value");
        assert!(kept.claim(&request(1)).is_err());
        let without = NodeRequest::Terminal {
            argv: RemoteArgv::new(vec!["x".into()]).unwrap(),
            credentials: None,
        };
        assert!(kept.claim(&without).unwrap().is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn secrets_that_nobody_uses_are_wiped() {
        let kept = RunCredentials::default();
        for (waited, is_kept) in [
            (Duration::from_millis(59_999), true),
            (Duration::from_millis(60_001), false),
        ] {
            kept.keep(id(1), packet(u64::MAX)).unwrap();
            tokio::time::sleep(waited).await;
            assert_eq!(lock(&kept.0).len(), usize::from(is_kept));
            assert_eq!(kept.claim(&request(1)).is_ok(), is_kept);
        }
    }

    #[tokio::test]
    async fn only_so_many_runs_wait() {
        let kept = RunCredentials::default();
        for number in 0..RUN_CREDENTIALS_MAX {
            kept.keep(id(number), packet(u64::MAX)).unwrap();
        }
        let refused = kept.keep(id(99), packet(u64::MAX)).unwrap_err();
        assert!(refused.to_string().contains("too many runs"), "{refused}");
        kept.claim(&request(0)).unwrap();
        kept.keep(id(99), packet(u64::MAX)).unwrap();
    }

    #[tokio::test]
    async fn an_id_in_use_keeps_its_first_packet() {
        let kept = RunCredentials::default();
        kept.keep(id(1), packet(u64::MAX - 1)).unwrap();
        let refused = kept.keep(id(1), packet(u64::MAX)).unwrap_err();
        assert!(refused.to_string().contains("in use"), "{refused}");
        let first = kept.claim(&request(1)).unwrap().unwrap();
        assert_eq!(first.expires, u64::MAX - 1);
    }

    #[tokio::test]
    async fn secrets_that_have_ended_are_neither_kept_nor_used() {
        let kept = RunCredentials::default();
        assert!(kept.keep(id(1), packet(1)).is_err());
        let ended = Waiting {
            packet: packet(1),
            _wipe: AbortOnDropHandle::new(tokio::spawn(async {})),
        };
        lock(&kept.0).insert(id(1), ended);
        assert!(kept.claim(&request(1)).is_err());
    }
}
