//! Credentials for the MCP servers of the attached Library, in memory only.
//!
//! They end with their packet, with the Library that they are for, and with this daemon. Nothing
//! here writes, logs or returns one of them, except into the environment of a program. When they
//! have ended, the time of that is kept, so that `kleya status` can say it.

use crate::now_unix;
use kleya_core::Blake3Digest;
use node_core::library::{limits::LIBRARY_CREDENTIALS_LOOK_SECONDS, LibraryPacket, LibraryReport};
use std::{
    sync::{Arc, Mutex, MutexGuard, PoisonError, Weak},
    time::Duration,
};
use tokio::time::Instant;
use tokio_util::task::AbortOnDropHandle;

const LOOK: Duration = Duration::from_secs(LIBRARY_CREDENTIALS_LOOK_SECONDS);

/// What a program gets. Wiped when the last program has started and the daemon has let go of it.
pub type LibrarySecrets = Option<Arc<LibraryPacket>>;

struct Kept {
    library: Blake3Digest,
    packet: Arc<LibraryPacket>,
    _wipe: AbortOnDropHandle<()>,
}

#[derive(Default)]
struct State {
    kept: Option<Kept>,
    /// The Library whose credentials have ended, and when. Never beside `kept`.
    ended: Option<(Blake3Digest, u64)>,
    revocations: u64,
}

impl State {
    /// Wipe credentials that have ended. They can end before their time if somebody sets the clock
    /// back, and then they have ended now.
    fn end(&mut self) {
        let Some(kept) = self.kept.take() else {
            return;
        };
        let expires = kept.packet.expires;
        let at = now_unix().map_or(expires, |now| expires.min(now));
        self.ended = Some((kept.library, at));
    }
}

/// The one packet that the Node has, or none.
#[derive(Clone, Default)]
pub struct LibraryCredentials(Arc<Mutex<State>>);

/// The revocations up to the arrival of a packet. A later one is for that packet too.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Arrival(u64);

fn lock(kept: &Mutex<State>) -> MutexGuard<'_, State> {
    kept.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether credentials that end at `expires` have ended. Without a clock they have.
fn has_ended(expires: u64) -> bool {
    now_unix().map_or(true, |now| expires <= now)
}

impl LibraryCredentials {
    /// Note that a packet has arrived, before anything waits.
    #[must_use]
    pub fn arrival(&self) -> Arrival {
        Arrival(lock(&self.0).revocations)
    }

    /// Keep a `packet` that was checked for `library`, in place of the earlier one.
    ///
    /// Returns whether it is kept. It is not if it was revoked while it waited.
    #[must_use]
    pub fn keep(&self, arrival: Arrival, library: Blake3Digest, packet: LibraryPacket) -> bool {
        debug_assert!(!packet.values.is_empty());
        let packet = Arc::new(packet);
        let mut state = lock(&self.0);
        if arrival != Arrival(state.revocations) {
            return false;
        }
        let wipe = wipe_at_end(
            Arc::downgrade(&self.0),
            Arc::downgrade(&packet),
            packet.expires,
        );
        state.kept = Some(Kept {
            library,
            packet,
            _wipe: AbortOnDropHandle::new(tokio::spawn(wipe)),
        });
        state.ended = None;
        true
    }

    /// Wipe what there is, and what has arrived and still waits.
    pub fn wipe(&self) {
        let mut state = lock(&self.0);
        state.revocations = state.revocations.wrapping_add(1);
        state.kept = None;
        state.ended = None;
    }

    /// Wipe credentials that are not for the Library `attached`.
    pub fn keep_only(&self, attached: Option<&Blake3Digest>) {
        let mut state = lock(&self.0);
        let kept = state.kept.take();
        state.kept = kept.filter(|it| Some(&it.library) == attached);
        let ended = state.ended.take();
        state.ended = ended.filter(|(library, _)| Some(library) == attached);
    }

    /// When the credentials end or have ended, in Unix seconds. `None` if there were none, or if
    /// nobody needs them any more. An end that has been is never after `now`, also if somebody has
    /// set the clock back since.
    #[must_use]
    pub fn expire_at(&self, now: Option<u64>) -> Option<u64> {
        let state = lock(&self.0);
        debug_assert!(state.kept.is_none() || state.ended.is_none());
        let kept = state.kept.as_ref().map(|it| it.packet.expires);
        kept.or_else(|| {
            state
                .ended
                .as_ref()
                .map(|(_, at)| now.map_or(*at, |now| now.min(*at)))
        })
    }

    /// Whether there is nothing to give to a program.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        lock(&self.0).kept.is_none()
    }

    /// The credentials for the Library `attached`. Wipes all others, and those that have ended.
    #[must_use]
    pub fn current(&self, attached: Option<&Blake3Digest>) -> LibrarySecrets {
        self.keep_only(attached);
        let mut state = lock(&self.0);
        let kept = state.kept.as_ref();
        if kept.is_some_and(|it| has_ended(it.packet.expires)) {
            state.end();
        }
        state.kept.as_ref().map(|it| Arc::clone(&it.packet))
    }

    /// Say in a report about `library` which credentials are here, and when they end.
    pub fn add_to(&self, report: &mut LibraryReport, library: &Blake3Digest) {
        let state = lock(&self.0);
        let Some(kept) = state.kept.as_ref().filter(|it| it.library == *library) else {
            return;
        };
        if has_ended(kept.packet.expires) {
            return;
        }
        let values = &kept.packet.values;
        report
            .credentials_needed
            .retain(|name| !values.contains_key(name));
        report.credentials_expire = Some(kept.packet.expires);
    }
}

/// Wipe `own` when it ends, by the clock or by the time that has passed.
///
/// A timer stands still while the machine sleeps, so the clock is read again and again. And a
/// clock that is set back does not make credentials last longer.
async fn wipe_at_end(all: Weak<Mutex<State>>, own: Weak<LibraryPacket>, expires: u64) {
    let begin = Instant::now();
    let lasts = Duration::from_secs(expires.saturating_sub(now_unix().unwrap_or(expires)));
    loop {
        let left = lasts.saturating_sub(begin.elapsed());
        if left.is_zero() || has_ended(expires) {
            break;
        }
        tokio::time::sleep(left.min(LOOK)).await;
    }
    if let Some(all) = all.upgrade() {
        let mut state = lock(&all);
        // Another packet can have come in between.
        let is_own = |it: &Kept| std::ptr::eq(Arc::as_ptr(&it.packet), own.as_ptr());
        if state.kept.as_ref().is_some_and(is_own) {
            state.end();
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use node_core::library::{LibraryOutcome, LibraryVariable};

    const TOKEN: &str = "KLEYA_MCP_DOCS__TOKEN";

    fn digest(digit: &str) -> Blake3Digest {
        Blake3Digest::new(digit.repeat(64)).unwrap()
    }

    fn packet(expires: u64) -> LibraryPacket {
        let name = LibraryVariable::new(TOKEN).unwrap();
        LibraryPacket {
            expires,
            values: [(name, "marker-value".to_owned())].into(),
        }
    }

    fn report() -> LibraryReport {
        LibraryReport {
            loose_files: Vec::new(),
            name: None,
            digest: Some(digest("1")),
            outcome: LibraryOutcome::Status,
            stale: false,
            items: vec![],
            items_total: 0,
            missing_commands: vec![],
            credentials_needed: vec![
                LibraryVariable::new(TOKEN).unwrap(),
                LibraryVariable::new("KLEYA_MCP_OTHER__TOKEN").unwrap(),
            ],
            credentials_expire: None,
        }
    }

    fn keep(kept: &LibraryCredentials, library: &str, packet: LibraryPacket) {
        assert!(kept.keep(kept.arrival(), digest(library), packet));
    }

    #[tokio::test]
    async fn a_revocation_is_also_for_a_packet_that_still_waits() {
        let kept = LibraryCredentials::default();
        let arrival = kept.arrival();
        kept.wipe();
        assert!(!kept.keep(arrival, digest("1"), packet(u64::MAX)));
        assert!(kept.is_empty());
        keep(&kept, "1", packet(u64::MAX));
        assert!(!kept.is_empty());
    }

    #[tokio::test]
    async fn credentials_are_for_one_library_only() {
        let kept = LibraryCredentials::default();
        assert!(kept.is_empty() && kept.current(Some(&digest("1"))).is_none());
        for other in [None, Some(digest("2"))] {
            keep(&kept, "1", packet(u64::MAX));
            // Every program gets them, not only the first one.
            for _ in 0..2 {
                assert!(kept.current(Some(&digest("1"))).is_some());
            }
            assert!(kept.current(other.as_ref()).is_none());
            assert!(kept.is_empty());
        }
        keep(&kept, "1", packet(u64::MAX));
        kept.wipe();
        assert!(kept.is_empty());
    }

    #[tokio::test]
    async fn a_report_names_what_is_missing_and_the_end() {
        let kept = LibraryCredentials::default();
        keep(&kept, "1", packet(u64::MAX));
        let other = "KLEYA_MCP_OTHER__TOKEN";
        for (library, missing, expire) in [
            ("1", &[other][..], Some(u64::MAX)),
            ("2", &[TOKEN, other], None),
        ] {
            let mut report = report();
            kept.add_to(&mut report, &digest(library));
            let needed = report.credentials_needed.iter();
            assert!(needed
                .map(LibraryVariable::as_str)
                .eq(missing.iter().copied()));
            assert_eq!(report.credentials_expire, expire);
        }
        keep(&kept, "1", packet(1));
        let mut report = report();
        kept.add_to(&mut report, &digest("1"));
        assert_eq!(report.credentials_expire, None);
    }

    #[tokio::test]
    async fn credentials_that_have_ended_are_not_used() {
        let kept = LibraryCredentials::default();
        keep(&kept, "1", packet(1));
        assert!(kept.current(Some(&digest("1"))).is_none());
        assert!(kept.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn credentials_are_wiped_at_their_end_when_nobody_asks() {
        let hours = Duration::from_hours(24);
        for (waited, is_kept) in [
            (hours.saturating_sub(Duration::from_secs(5)), true),
            (hours + Duration::from_secs(5), false),
        ] {
            let kept = LibraryCredentials::default();
            keep(&kept, "1", packet(now_unix().unwrap() + 24 * 3600));
            let begun = now_unix().unwrap();
            tokio::time::sleep(waited).await;
            assert_eq!(!kept.is_empty(), is_kept);
            let end = kept.expire_at(None).unwrap();
            if is_kept {
                assert!(end >= begun + 24 * 3600);
            } else {
                // Only the time has passed and not the clock, as if that had been set back.
                assert!((begun..begun + 60).contains(&end), "{end}");
            }
        }
    }

    #[tokio::test]
    async fn the_time_of_the_end_is_kept_until_somebody_acts() {
        type Act = fn(&LibraryCredentials);
        let acts: [(Act, Option<u64>); 6] = [
            (|_| {}, Some(1)),
            (|kept| kept.keep_only(Some(&digest("1"))), Some(1)),
            (|kept| kept.keep_only(Some(&digest("2"))), None),
            (|kept| kept.keep_only(None), None),
            (LibraryCredentials::wipe, None),
            (|kept| keep(kept, "1", packet(u64::MAX)), Some(u64::MAX)),
        ];
        assert_eq!(LibraryCredentials::default().expire_at(None), None);
        for (index, (act, expected)) in acts.into_iter().enumerate() {
            let kept = LibraryCredentials::default();
            keep(&kept, "1", packet(1));
            assert_eq!(kept.expire_at(Some(0)), Some(1), "it has not ended");
            assert!(kept.current(Some(&digest("1"))).is_none());
            assert!(kept.is_empty(), "the values are gone");
            assert_eq!(kept.expire_at(Some(0)), Some(0), "the clock was set back");
            act(&kept);
            assert_eq!(kept.expire_at(Some(5)), expected, "{index}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_end_of_an_earlier_packet_does_not_wipe_a_later_one() {
        let kept = LibraryCredentials::default();
        let now = now_unix().unwrap();
        keep(&kept, "1", packet(now + 60));
        let first = Arc::downgrade(&lock(&kept.0).kept.as_ref().unwrap().packet);
        keep(&kept, "1", packet(now + 3600));
        assert!(first.upgrade().is_none());
        wipe_at_end(Arc::downgrade(&kept.0), first, now).await;
        tokio::time::sleep(Duration::from_mins(2)).await;
        assert!(!kept.is_empty());
    }
}
