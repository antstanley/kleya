use super::*;
use space_core::{
    fakes::{FakeClock, InMemoryObjectStore},
    model::SpaceName,
};
use space_nfs::{ColdReadPolicy, EncryptedLocalStore, OfflineChunkHydrator};

const T0: u64 = 1_700_000_000;

/// A watch over leases that were all checked when it began.
struct Bench {
    _dir: tempfile::TempDir,
    vfs: Arc<SpaceVfs>,
    clock: Arc<FakeClock>,
    watch: LeaseWatch,
}

fn name(workspace: &str) -> WorkspaceName {
    WorkspaceName::new(workspace).unwrap()
}

impl Bench {
    /// `strict` and `loose` are held, in the mode that their names say.
    fn new() -> Self {
        let clock = Arc::new(FakeClock::new(T0));
        let watch = LeaseWatch::new(Arc::clone(&clock) as Arc<dyn Clock>);
        let dir = tempfile::tempdir().unwrap();
        let store = EncryptedLocalStore::open(dir.path(), [7; 32], 1 << 20).unwrap();
        let (store, policy) = (Arc::new(store), ColdReadPolicy::default());
        let space = SpaceName::new("work").unwrap();
        let vfs = SpaceVfs::new(space, store, Arc::new(OfflineChunkHydrator), policy);
        let bench = Self {
            _dir: dir,
            vfs: Arc::new(vfs.unwrap()),
            clock,
            watch,
        };
        bench.sync(bench.clock.moment(), &[]);
        bench
    }

    /// Give the watch the same list again, with leases that were last known at `checked`.
    fn sync(&self, checked: Moment, fenced: &[&str]) {
        let clock = Arc::clone(&self.clock) as Arc<dyn Clock>;
        let space = WatchedSpace {
            store: Arc::new(InMemoryObjectStore::new(clock)),
            vfs: Arc::downgrade(&self.vfs),
            mountpoint: Some("/mnt/space".into()),
        };
        let lease = |workspace: &str| WatchedLease {
            key: format!("leases/{workspace}"),
            etag: "etag".into(),
            is_strict: workspace == "strict",
            checked,
        };
        let held = ["strict", "loose"].into_iter();
        let held = held.filter(|workspace| !fenced.contains(workspace));
        let leases = held.map(|it| (name(it), lease(it))).collect();
        let fenced = fenced.iter().map(|it| name(it)).collect();
        self.watch.sync(space, leases, fenced);
    }

    fn beat_of(&self, workspace: &str) -> Option<Beat> {
        let beats = self.watch.begin_beats();
        for (begun, _) in &beats {
            self.watch.end_beat(begun);
        }
        let mut beats = beats.into_iter();
        beats.find_map(|(it, beat)| (it == name(workspace)).then_some(beat))
    }

    fn writes(&self, workspace: &str) -> Writes {
        self.watch.writes(&name(workspace))
    }

    fn holds(&self) -> bool {
        *self.watch.holds().borrow()
    }

    fn check(&self, workspace: &str) -> Moment {
        self.watch.begin_check(&name(workspace)).unwrap().2
    }

    /// Bring `strict` to a pause, as a failed last check does.
    fn pause(&self) {
        self.clock.advance(LEASE_STRICT_GRACE_SECONDS);
        assert_eq!(self.beat_of("strict"), Some(Beat::LastCheck));
        let mount = self.watch.begin_write_back(&name("strict"));
        assert_eq!(mount.unwrap().at, PathBuf::from("/mnt/space"));
        assert!(self.watch.end_write_back(&name("strict")));
    }
}

#[test]
fn a_check_is_due_after_each_interval() {
    let bench = Bench::new();
    bench.clock.advance(LEASE_HEARTBEAT_SECONDS - 1);
    assert_eq!(bench.beat_of("loose"), None);
    bench.clock.advance(1);
    assert_eq!(bench.beat_of("loose"), Some(Beat::Check));
    assert_eq!(bench.beat_of("strict"), Some(Beat::Check));
    // It is the attempt that counts, so an unreachable store is not asked all the time.
    bench.check("loose");
    assert_eq!(bench.beat_of("loose"), None);
    bench.clock.advance(LEASE_HEARTBEAT_SECONDS + 1);
    assert_eq!(bench.beat_of("loose"), Some(Beat::Check));
}

#[test]
fn a_workspace_has_one_beat_at_a_time() {
    let bench = Bench::new();
    bench.clock.advance(LEASE_HEARTBEAT_SECONDS);
    assert_eq!(bench.watch.begin_beats().len(), 2);
    assert_eq!(bench.watch.begin_beats(), Vec::new());
    bench.clock.advance(LEASE_STRICT_GRACE_SECONDS);
    assert_eq!(bench.watch.begin_beats(), Vec::new());
    bench.watch.end_beat(&name("strict"));
    let beats = bench.watch.begin_beats();
    assert_eq!(beats, [(name("strict"), Beat::LastCheck)]);
}

#[test]
fn a_commit_within_the_interval_counts_as_the_check() {
    let bench = Bench::new();
    bench.clock.advance(LEASE_HEARTBEAT_SECONDS - 1);
    bench.sync(bench.clock.moment(), &[]);
    bench.clock.advance(1);
    assert_eq!(bench.beat_of("strict"), None);
    bench.clock.advance(LEASE_HEARTBEAT_SECONDS - 1);
    assert_eq!(bench.beat_of("strict"), Some(Beat::Check));
}

#[test]
fn a_list_with_an_older_moment_takes_nothing_back() {
    let bench = Bench::new();
    let begun = bench.clock.moment();
    bench.clock.advance(LEASE_STRICT_GRACE_SECONDS - 1);
    let asked = bench.check("strict");
    bench.watch.note_checked(&name("strict"), asked);
    bench.sync(begun, &[]);
    bench.clock.advance(1);
    assert_eq!(bench.writes("strict"), Writes::Allowed);
}

#[test]
fn strict_holds_writes_at_its_limit_and_not_a_second_before() {
    let bench = Bench::new();
    bench.clock.advance(LEASE_STRICT_GRACE_SECONDS - 1);
    assert_eq!(bench.beat_of("strict"), Some(Beat::Check));
    assert_eq!(bench.writes("strict"), Writes::Allowed);
    assert!(!bench.holds());
    bench.clock.advance(1);
    // The write comes before the daemon has looked at the clock.
    assert_eq!(bench.writes("strict"), Writes::Held);
    assert!(bench.holds());
    assert_eq!(bench.beat_of("strict"), Some(Beat::LastCheck));
    bench.clock.advance(1);
    assert_eq!(bench.writes("strict"), Writes::Held);
}

/// On macOS, replies are kept back until this tells that the hold has ended.
#[test]
fn whoever_waits_is_told_when_a_hold_begins_and_ends() {
    let bench = Bench::new();
    let mut holds = bench.watch.holds();
    bench.clock.advance(LEASE_STRICT_GRACE_SECONDS);
    assert_eq!(bench.writes("strict"), Writes::Held);
    assert!(holds.has_changed().unwrap() && *holds.borrow_and_update());
    let asked = bench.check("strict");
    assert!(!holds.has_changed().unwrap(), "it goes on");
    bench.watch.note_checked(&name("strict"), asked);
    assert!(holds.has_changed().unwrap() && !*holds.borrow_and_update());
    bench.sync(asked, &[]);
    assert!(!holds.has_changed().unwrap(), "there is none");
}

#[test]
fn optimistic_is_never_held_or_paused() {
    let bench = Bench::new();
    for seconds in [LEASE_STRICT_GRACE_SECONDS, 1, 365 * 24 * 3_600] {
        bench.clock.advance(seconds);
        assert_eq!(bench.beat_of("loose"), Some(Beat::Check));
        assert_eq!(bench.writes("loose"), Writes::Allowed);
        let state = bench.watch.lease_state(&name("loose"));
        assert_eq!(state, WorkspaceLeaseState::Held);
    }
}

#[test]
fn time_asleep_counts() {
    let bench = Bench::new();
    bench.clock.advance(LEASE_HEARTBEAT_SECONDS - 1);
    bench
        .clock
        .sleep(LEASE_STRICT_GRACE_SECONDS - LEASE_HEARTBEAT_SECONDS);
    assert_eq!(bench.writes("strict"), Writes::Allowed);
    bench.clock.sleep(1);
    assert_eq!(bench.writes("strict"), Writes::Held);
    assert_eq!(bench.beat_of("strict"), Some(Beat::LastCheck));
}

#[test]
fn setting_the_wall_clock_back_gains_no_time() {
    let bench = Bench::new();
    bench.clock.set(T0 - 24 * 3_600);
    bench.clock.advance(LEASE_STRICT_GRACE_SECONDS - 1);
    assert_eq!(bench.writes("strict"), Writes::Allowed);
    bench.clock.advance(1);
    assert_eq!(bench.writes("strict"), Writes::Held);
}

/// The write waits for a check, and nothing else may be due for a while.
#[test]
fn a_hold_is_checked_also_if_the_wall_clock_was_set_forward_and_back() {
    let bench = Bench::new();
    bench.clock.advance(LEASE_HEARTBEAT_SECONDS);
    bench.check("strict");
    bench.clock.set(T0 + LEASE_STRICT_GRACE_SECONDS);
    assert_eq!(bench.writes("strict"), Writes::Held);
    bench.clock.set(T0 + LEASE_HEARTBEAT_SECONDS);
    assert_eq!(bench.writes("strict"), Writes::Held);
    assert_eq!(bench.beat_of("strict"), Some(Beat::LastCheck));
    let asked = bench.check("strict");
    bench.watch.note_checked(&name("strict"), asked);
    assert_eq!(bench.writes("strict"), Writes::Allowed);
}

#[test]
fn a_lease_that_this_run_has_not_checked_is_checked_before_the_first_write() {
    let bench = Bench::new();
    bench.watch.clear();
    bench.sync(Moment::LONG_AGO, &[]);
    assert_eq!(bench.writes("loose"), Writes::Allowed);
    assert_eq!(bench.writes("strict"), Writes::Held);
    assert_eq!(bench.beat_of("strict"), Some(Beat::LastCheck));
}

/// Nobody waits for the next look at the clock when an ordinary check was under way.
#[tokio::test(start_paused = true)]
async fn the_last_check_follows_a_check_that_was_under_way_at_once() {
    let bench = Bench::new();
    bench.clock.advance(LEASE_STRICT_GRACE_SECONDS - 1);
    assert_eq!(bench.watch.begin_beats().len(), 2);
    bench.clock.advance(1);
    assert_eq!(bench.writes("strict"), Writes::Held);
    bench.watch.limit_met().await;
    // The daemon looks, and finds the other check still running.
    assert_eq!(bench.watch.begin_beats(), Vec::new());
    bench.check("loose");
    bench.watch.end_beat(&name("loose"));
    let soon = Duration::from_millis(1);
    let told = tokio::time::timeout(soon, bench.watch.limit_met()).await;
    assert!(told.is_err(), "nothing waits for that one");
    bench.watch.end_beat(&name("strict"));
    let told = tokio::time::timeout(soon, bench.watch.limit_met()).await;
    assert!(told.is_ok());
    let beats = bench.watch.begin_beats();
    assert_eq!(beats, [(name("strict"), Beat::LastCheck)]);
}

#[test]
fn an_answer_from_before_the_sleep_does_not_count() {
    let bench = Bench::new();
    bench.clock.advance(LEASE_HEARTBEAT_SECONDS);
    let asked = bench.check("strict");
    bench.clock.sleep(LEASE_STRICT_GRACE_SECONDS);
    assert!(bench.watch.has_expired(&name("strict"), asked));
    assert!(!bench.watch.note_checked(&name("strict"), asked));
    assert_eq!(bench.writes("strict"), Writes::Held);
    let asked = bench.check("strict");
    bench.watch.note_checked(&name("strict"), asked);
    assert_eq!(bench.writes("strict"), Writes::Allowed);
    assert!(!bench.holds());
}

#[test]
fn a_check_is_given_up_after_an_interval() {
    let bench = Bench::new();
    bench.clock.advance(LEASE_HEARTBEAT_SECONDS);
    let asked = bench.check("loose");
    bench.clock.advance(LEASE_HEARTBEAT_SECONDS - 1);
    assert!(!bench.watch.has_expired(&name("loose"), asked));
    bench.clock.advance(1);
    assert!(bench.watch.has_expired(&name("loose"), asked));
    assert!(bench.watch.has_expired(&name("gone"), asked));
}

#[test]
fn the_kernel_writes_back_before_the_pause() {
    let bench = Bench::new();
    bench.clock.advance(LEASE_STRICT_GRACE_SECONDS);
    assert_eq!(bench.beat_of("strict"), Some(Beat::LastCheck));
    bench.watch.begin_write_back(&name("strict"));
    assert_eq!(bench.writes("strict"), Writes::Allowed);
    assert!(!bench.holds());
    assert!(!bench.watch.is_paused(&name("strict")));
    assert!(bench.watch.end_write_back(&name("strict")));
    assert_eq!(bench.writes("strict"), Writes::Refused);
    assert!(bench.watch.is_paused(&name("strict")));
    let state = bench.watch.lease_state(&name("strict"));
    assert_eq!(state, WorkspaceLeaseState::Paused);
}

/// The kernel would wait for the end of a hold that only the end of its own write-back brings.
#[test]
fn the_limit_does_not_stop_the_write_back_after_a_takeover() {
    let bench = Bench::new();
    bench.clock.advance(LEASE_STRICT_GRACE_SECONDS - 1);
    bench.watch.let_write_back(&name("strict"));
    bench.clock.advance(1);
    assert_eq!(bench.writes("strict"), Writes::Allowed);
    assert!(!bench.holds());
    // If that fails, the limit applies again.
    assert_eq!(bench.beat_of("strict"), Some(Beat::LastCheck));
    assert_eq!(bench.writes("strict"), Writes::Held);

    // What is paused already accepts nothing.
    bench.watch.begin_write_back(&name("strict"));
    assert!(bench.watch.end_write_back(&name("strict")));
    bench.watch.let_write_back(&name("strict"));
    assert_eq!(bench.writes("strict"), Writes::Refused);
}

#[test]
fn a_flush_that_commits_during_the_write_back_prevents_the_pause() {
    let bench = Bench::new();
    bench.clock.advance(LEASE_STRICT_GRACE_SECONDS);
    assert_eq!(bench.beat_of("strict"), Some(Beat::LastCheck));
    bench.watch.begin_write_back(&name("strict"));
    bench.sync(bench.clock.moment(), &[]);
    assert!(!bench.watch.end_write_back(&name("strict")));
    assert_eq!(bench.writes("strict"), Writes::Allowed);
}

#[test]
fn a_paused_workspace_is_checked_on_and_resumes() {
    let bench = Bench::new();
    bench.pause();
    assert_eq!(bench.beat_of("strict"), Some(Beat::Check));
    bench.check("strict");
    assert_eq!(bench.beat_of("strict"), None);
    bench.clock.advance(LEASE_HEARTBEAT_SECONDS);
    assert_eq!(bench.beat_of("strict"), Some(Beat::Check));
    let asked = bench.check("strict");
    assert!(!bench.watch.has_expired(&name("strict"), asked));
    assert!(bench.watch.note_checked(&name("strict"), asked));
    assert_eq!(bench.writes("strict"), Writes::Allowed);
    assert!(!bench.watch.note_checked(&name("strict"), asked));
}

#[test]
fn a_takeover_is_told_before_the_workspace_is_fenced() {
    let bench = Bench::new();
    let (strict, gone) = (name("strict"), name("gone"));
    assert_eq!(bench.watch.lease_state(&gone), WorkspaceLeaseState::Absent);
    bench.pause();
    bench.watch.note_taken(&strict);
    let state = bench.watch.lease_state(&strict);
    assert_eq!(state, WorkspaceLeaseState::Fenced);
    bench.sync(bench.clock.moment(), &["strict"]);
    let state = bench.watch.lease_state(&strict);
    assert_eq!(state, WorkspaceLeaseState::Fenced);
    assert_eq!(bench.beat_of("strict"), None);
    // Attached again, it is held as if nothing had been.
    bench.sync(bench.clock.moment(), &[]);
    let state = bench.watch.lease_state(&strict);
    assert_eq!(state, WorkspaceLeaseState::Held);
}

#[test]
fn a_daemon_that_ends_holds_nothing_up() {
    let bench = Bench::new();
    bench.clock.advance(LEASE_STRICT_GRACE_SECONDS);
    assert_eq!(bench.writes("strict"), Writes::Held);
    bench.watch.stop();
    assert!(!bench.holds());
    assert_eq!(bench.writes("strict"), Writes::Allowed);
    assert_eq!(bench.watch.begin_beats(), Vec::new());
}

#[test]
fn a_detached_space_is_forgotten() {
    let bench = Bench::new();
    bench.clock.advance(LEASE_STRICT_GRACE_SECONDS);
    assert_eq!(bench.writes("strict"), Writes::Held);
    assert!(!bench.watch.has_no_leases());
    bench.watch.clear();
    assert!(!bench.holds() && !bench.watch.has_no_leases());
    assert!(bench.watch.begin_check(&name("strict")).is_none());
    assert!(!bench.watch.set_online(false));
}

/// The server takes what programs have written before the end of a grant, for a while.
#[test]
fn a_pause_outlasts_the_grant() {
    let bench = Bench::new();
    bench.pause();
    assert_eq!(bench.writes("strict"), Writes::Refused);
    for _ in 0..2 {
        bench.watch.clear();
        assert_eq!(bench.writes("strict"), Writes::Refused);
        assert_eq!(bench.writes("other"), Writes::Allowed);
    }
    // Another grant begins anew.
    bench.sync(bench.clock.moment(), &[]);
    assert_eq!(bench.writes("strict"), Writes::Allowed);
}

#[test]
fn the_status_tells_what_the_checks_found() {
    let bench = Bench::new();
    let status = |state| WorkspaceDurability {
        workspace: name("strict"),
        state,
        unflushed_files: 0,
        unflushed_bytes: 0,
        last_flush_at: None,
        last_error: None,
    };
    let complete = |state| {
        let mut status = status(state);
        bench.watch.complete_status(&mut status);
        (status.state, status.last_error)
    };
    let (clean, pending) = (WorkspaceFlushState::Clean, WorkspaceFlushState::Pending);
    assert_eq!(complete(pending), (pending, None));
    bench.watch.note_refused(&name("strict"), "no lease".into());
    let error = Some("no lease".to_owned());
    assert_eq!(complete(clean), (clean, error.clone()));
    let failing = WorkspaceFlushState::Failing;
    assert_eq!(complete(pending), (failing, error.clone()));
    bench.pause();
    assert_eq!(complete(clean), (WorkspaceFlushState::Paused, error));
    let asked = bench.check("strict");
    assert!(bench.watch.note_checked(&name("strict"), asked));
    assert_eq!(complete(clean), (clean, None));
}
