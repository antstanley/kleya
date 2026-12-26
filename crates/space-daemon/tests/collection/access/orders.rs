//! Random orders in which members are revoked, and keys change, between any two store requests
//! of flushes, attaches, releases, deliveries of grants, collections and repairs.
//!
//! What must hold is judged here from the bucket and from the newest access record that was ever
//! stored, without the code that judges records.

use super::*;
use crate::collection::orders::{seeds, Gate, Paused, Random};
use space_core::{crypto::sign_workspace_lease, model::VcsMode};
use tokio::sync::Semaphore;

const HOSTS: usize = 3;
/// Machine that revokes, changes keys and gives grants.
const OWNER: usize = HOSTS;
/// Machine that collects and repairs.
const KEEPER: usize = HOSTS + 1;
const LANES: usize = HOSTS + 2;
/// Much longer than a daemon takes to act on the end of its access, also on a busy machine.
const SUSPENDED_WITHIN: std::time::Duration = std::time::Duration::from_secs(20);
const NAMES: [&str; 3] = ["a", "b", "c"];
/// What a host says that holds a lease with the epoch of someone else's.
const SAME_EPOCH: &str = "without epoch advance";

/// What a lane does, one store request at a time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum What {
    Flush,
    Take,
    Release,
    Poll,
    Revoke(usize),
    RevokeRogue,
    Rotate,
    Deliver(usize),
    Collect,
    Repair,
}

/// How it ended.
#[derive(Debug)]
enum Done {
    Flushed(Result<Blake3Digest>),
    Answered(SpaceIpcResponse),
    Polled,
    Published(Result<Ending>),
    Delivered(Result<SpaceIpcResponse>),
    Collected(Result<Collected>),
    Repaired(Result<WorkerResponse>),
}

struct Running {
    what: What,
    paused: Paused<(Option<Machine>, Done)>,
    /// Number of the observation at its start.
    began: usize,
    /// Whether the one who does it had saved the newest access record by then.
    knew: bool,
    /// Whether the bucket had another record than that at some moment since.
    was_hidden: bool,
    /// Whether there has been a newer access record since.
    is_behind: bool,
}

/// A lease as it was stored at some moment.
struct Seen {
    lease: WorkspaceLease,
    stored_at: u64,
    etag: String,
    /// Number of the observation that first saw it.
    first_at: usize,
    /// Number of the observation since which the rules refuse it.
    refused_since: Option<usize>,
    /// The same if a revocation is the reason.
    revoked_since: Option<usize>,
}

/// A member without a daemon. It signs what it likes, also after its access has ended.
struct Rogue {
    endpoint: IrohEndpointId,
    signer: HybridSigningKeyPair,
    grant: SpaceGrant,
    revoked: bool,
}

/// How often the events happened that the rules are for.
#[derive(Debug, Default)]
struct Tally {
    revoked: u64,
    flushed: u64,
    stopped: u64,
    refused: u64,
    repaired: u64,
    deleted: u64,
    undone: u64,
    recovered: u64,
}

/// A file whose last change has failed because the host was suspended in the middle of it.
struct Unsure {
    name: &'static str,
    /// What it may hold: the content before, nothing after it was emptied, or the new content.
    may_hold: Vec<Vec<u8>>,
    /// Whether the content before was in the last snapshot.
    was_stored: bool,
}

impl Unsure {
    fn is_in(&self, tree: &Files) -> bool {
        let found = tree.get(self.name);
        found.is_some_and(|found| self.may_hold.contains(found))
    }
}

struct World {
    seed: u64,
    lab: Arc<Lab>,
    random: Random,
    hosts: [Arc<Host>; HOSTS],
    machines: [Option<Machine>; 2],
    lanes: [Option<Running>; LANES],
    /// Gate of the lane that ended last.
    last_gate: Arc<Gate>,
    /// Grant that each host last attached the Space with.
    grants: [Option<SpaceGrant>; HOSTS],
    /// What each host has written since it attached the workspace.
    written: [Files; HOSTS],
    /// What of that was in the last snapshot that the host has confirmed.
    stored: [Files; HOSTS],
    /// Files that are not in `written` because nobody knows which content they have.
    unsure: [Vec<Unsure>; HOSTS],
    /// Whether the access record was lost everywhere.
    is_lost: bool,
    rogue: Option<Rogue>,
    rogues: u64,
    truth: Option<VerifiedAccess>,
    /// Number of the observation that first saw it.
    truth_at: usize,
    /// Every object that was `access.signed`.
    older: Vec<Vec<u8>>,
    leases: Vec<Seen>,
    /// Snapshots that a flush has reported as stored. A host keeps the edits of any other.
    confirmed: Vec<Blake3Digest>,
    /// Snapshots deleted by a machine from which the newest access record was hidden.
    collected: Vec<Blake3Digest>,
    saved: [Option<VerifiedAccess>; HOSTS],
    now: usize,
    next_content: u64,
    tally: Tally,
    log: Vec<String>,
}

/// Let `gate` hold back every request of `line`.
fn hold_back(line: &Line, gate: &Arc<Gate>) {
    let gate = Arc::clone(gate);
    line.before_each(move |_| {
        let gate = Arc::clone(&gate);
        async move { gate.pass().await }
    });
}

impl World {
    async fn new(seed: u64) -> Self {
        let lab = Lab::new(0xDA).await;
        let mut owner = Machine::new(&lab);
        let keeper = Machine::new(&lab);
        let mut hosts = Vec::new();
        let mut grants = [const { None }; HOSTS];
        for grant in &mut grants {
            let mut host = lab.idle_host().await;
            host.spawn();
            let state = owner.current().await.unwrap();
            let (given, request) = owner.attach_request(&host, &state).await;
            assert_eq!(host.ipc(request).await, SpaceIpcResponse::Ok);
            *grant = Some(given);
            hosts.push(Arc::new(host));
        }
        Self {
            seed,
            random: Random(seed),
            hosts: hosts.try_into().unwrap_or_else(|_| unreachable!()),
            machines: [Some(owner), Some(keeper)],
            lanes: [const { None }; LANES],
            last_gate: Gate::new(),
            grants,
            written: Default::default(),
            stored: Default::default(),
            unsure: Default::default(),
            is_lost: false,
            rogue: None,
            rogues: 0,
            truth: None,
            truth_at: 0,
            older: Vec::new(),
            leases: Vec::new(),
            confirmed: Vec::new(),
            collected: Vec::new(),
            saved: [const { None }; HOSTS],
            now: 0,
            next_content: 10,
            tally: Tally::default(),
            log: Vec::new(),
            lab,
        }
    }

    fn history(&self) -> String {
        let leases = self.leases.iter().map(|seen| {
            let (lease, holder) = (&seen.lease, seen.lease.holder);
            let host = |host: &Arc<Host>| holder == Some(host.endpoint());
            format!(
                "{} by {:?} of {} at {} names {}{}",
                lease.epoch,
                holder.map(|_| self.hosts.iter().position(host)),
                lease.updated_at,
                seen.stored_at,
                &lease.root_snapshot.to_string()[..8],
                if seen.refused_since.is_some() {
                    " refused"
                } else {
                    ""
                }
            )
        });
        let leases: Vec<String> = leases.collect();
        let (log, leases) = (self.log.join(", "), leases.join("; "));
        format!("seed {}: {log}. Leases: {leases}", self.seed)
    }

    /// When the newest record ended `grant`, read from its entries.
    fn ended_at(&self, grant: &SpaceGrant) -> Option<u64> {
        let token = self.lab.auth.keys.endpoint_token(&grant.member);
        let entries = self.truth.iter().flat_map(|t| &t.record().revocations);
        let own = entries.filter(|entry| entry.concerns(&token));
        let unknown = own.filter(|entry| !grant.revocations.contains(&entry.key_id));
        unknown.map(|entry| entry.revoked_at).min()
    }

    fn has_access(&self, host: usize) -> bool {
        let grant = self.grants[host].as_ref();
        grant.is_some_and(|grant| self.ended_at(grant).is_none())
    }

    /// Whether the rules accept a lease that the store received at `stored_at`.
    fn counts(&self, lease: &WorkspaceLease, stored_at: u64) -> bool {
        let in_time = stored_at.abs_diff(lease.updated_at) <= RECORD_TIME_SKEW_SECONDS;
        in_time && !self.came_too_late(lease, stored_at)
    }

    /// Whether the store received a lease only after the grant in it was revoked.
    fn came_too_late(&self, lease: &WorkspaceLease, stored_at: u64) -> bool {
        let ended = lease.grant.as_ref().and_then(|grant| self.ended_at(grant));
        ended.is_some_and(|revoked_at| stored_at > revoked_at)
    }

    /// The last lease that counts.
    fn good(&self) -> Option<&Seen> {
        let is_kept = |seen: &&Seen| !self.collected.contains(&seen.lease.root_snapshot);
        let mut leases = self.leases.iter().rev().filter(is_kept);
        leases.find(|seen| seen.refused_since.is_none())
    }

    fn knows_truth(&self, copy: Option<&VerifiedAccess>) -> bool {
        copy == self.truth.as_ref()
    }

    /// Look at the bucket after a request and check what must hold at every moment.
    async fn observe(&mut self) {
        self.now += 1;
        self.observe_record().await;
        self.observe_lease().await;
        for index in 0..self.leases.len() {
            let seen = &self.leases[index];
            if seen.refused_since.is_none() && !self.counts(&seen.lease, seen.stored_at) {
                self.leases[index].refused_since = Some(self.now);
            }
            let seen = &self.leases[index];
            if seen.revoked_since.is_none() && self.came_too_late(&seen.lease, seen.stored_at) {
                self.leases[index].revoked_since = Some(self.now);
            }
        }
        if !self.truth_is_stored().await {
            let running = self.lanes.iter_mut().flatten();
            running.for_each(|running| running.was_hidden = true);
        }
        while let Some(snapshot) = self.good().map(|good| good.lease.root_snapshot) {
            let files = self.lab.files_of(&snapshot).await;
            if files.is_ok() {
                break;
            }
            // A machine that has never seen a revocation, and from which it is hidden, takes the
            // former member's lease for the current one.
            let refused = self
                .leases
                .last()
                .is_some_and(|s| s.revoked_since.is_some());
            let keeper = self.lanes[KEEPER].as_ref();
            let unaware = keeper.is_some_and(|k| k.was_hidden && (k.is_behind || !k.knew));
            assert!(refused && unaware, "{files:?} after {}", self.history());
            self.collected.push(snapshot);
        }
        self.observe_copies();
    }

    async fn observe_record(&mut self) {
        let stored = self.lab.disk.get(s3_keys::access()).await.unwrap();
        let Some(bytes) = stored.map(|stored| stored.bytes) else {
            return;
        };
        if self.older.contains(&bytes) {
            return;
        }
        let Some(record) = self.lab.access().await else {
            return;
        };
        let known = self
            .truth
            .as_ref()
            .map_or(KeyId::FIRST, VerifiedAccess::key_id);
        let is_older = known != record.key_id()
            && self
                .truth
                .as_ref()
                .is_some_and(|truth| truth.includes(&record.key_id()));
        if self.is_lost && is_older {
            // The spared host had put it aside, and the owner has replaced it since. A machine
            // without a copy finds nothing else once the newest record is removed.
            return;
        }
        assert!(
            record.includes(&known),
            "a conflict after {}",
            self.history()
        );
        let old = self.truth.iter().flat_map(|t| &t.record().revocations);
        for entry in old {
            assert!(
                record.record().revocations.contains(entry),
                "{}",
                self.history()
            );
        }
        self.older.push(bytes);
        self.truth = Some(record);
        let running = self.lanes.iter_mut().flatten();
        running.for_each(|running| running.is_behind = true);
        self.truth_at = self.now;
    }

    async fn observe_lease(&mut self) {
        let key = self.lab.lease_key(&self.lab.ws);
        let Some(meta) = self.lab.disk.list(&key).await.unwrap().pop() else {
            return;
        };
        let etag = self.lab.disk.get(&key).await.unwrap().unwrap().etag;
        if self.leases.last().is_some_and(|seen| seen.etag == etag) {
            return;
        }
        let lease = self.lab.stored_lease().await.unwrap();
        self.assert_replaces_a_good_one(&lease);
        self.leases.push(Seen {
            lease,
            stored_at: meta.stored_at_unix,
            etag,
            first_at: self.now,
            refused_since: None,
            revoked_since: None,
        });
    }

    /// Nobody who knows of a revocation builds on a lease that it refuses.
    fn assert_replaces_a_good_one(&self, new: &WorkspaceLease) {
        let Some(replaced) = self.leases.last() else {
            return;
        };
        let Some(since) = replaced.revoked_since else {
            return;
        };
        let writers = self
            .lanes
            .iter()
            .enumerate()
            .filter_map(|(lane, r)| Some((lane, r.as_ref()?)));
        let keeper = self.lanes[KEEPER].as_ref().map(|running| running.what);
        let repairs = keeper == Some(What::Repair);
        let writer = new.grant.as_ref().map(|grant| grant.member);
        let by_host = self.hosts.iter().any(|h| Some(h.endpoint()) == writer);
        for (lane, running) in writers {
            let is_writer = match running.what {
                // With a new grant, a host goes on from the last lease that it stored itself.
                What::Flush | What::Take | What::Release => {
                    let own = Some(self.hosts[lane].endpoint());
                    writer == own && replaced.lease.holder != own
                }
                What::Revoke(_) | What::RevokeRogue | What::Rotate => {
                    new.holder.is_none() && !repairs && !by_host
                }
                _ => false,
            };
            let too_late = running.knew && running.began > since;
            assert!(
                !(is_writer && too_late),
                "{:?} by {lane} replaced a refused lease after {}",
                running.what,
                self.history()
            );
        }
    }

    /// Every copy of the access record is lost, except perhaps that of one host, which nobody can
    /// reach until the owner has recovered. The owner remembers who had no access any more.
    async fn lose_and_recover(&mut self) {
        for lane in 0..LANES {
            self.finish(lane).await;
        }
        if self.truth.is_none() {
            return;
        }
        let removed = self.former_members();
        let spared = usize::try_from(self.random.below(2 * HOSTS as u64)).unwrap();
        for host in (0..HOSTS).filter(|host| *host != spared) {
            Arc::get_mut(&mut self.hosts[host])
                .unwrap()
                .lose_record()
                .await;
            (self.grants[host], self.saved[host]) = (None, None);
        }
        self.lab.lose_records().await;
        for machine in self.machines.iter_mut().flatten() {
            machine.copy = None;
        }
        (self.truth, self.older) = (None, Vec::new());
        self.is_lost = true;
        self.log.push(format!("all is lost, except on {spared}"));

        let owner = self.machines[0].as_mut().unwrap();
        let recovered = owner.recover_record(&removed).await.unwrap();
        self.tally.recovered += u64::from(recovered.is_some());
        if recovered.is_none() {
            // Nothing in the bucket shows the loss, so the owner ends their access again.
            for member in &removed {
                let revoked = Some(member.endpoint_id);
                owner.publish(revoked, true).await.unwrap();
            }
        }
        self.truth = self.lab.access().await;
        self.judge_again().await;
        if spared < HOSTS {
            self.hosts[spared].poll().await;
            if !self.hosts[spared].is_active().await {
                self.run(OWNER, What::Deliver(spared)).await;
            }
        }
        // This also joins what the spared host has put aside.
        let owner = self.machines[0].as_mut().unwrap();
        owner.publish(None, true).await.unwrap();
        self.log.push(format!("the owner recovers: {removed:?}"));
        self.observe().await;
        if spared < HOSTS {
            self.run(spared, What::Poll).await;
        }
    }

    /// Members whose last grant has ended, and when.
    fn former_members(&self) -> Vec<RemovedMember> {
        let rogue = self.rogue.as_ref().map(|rogue| &rogue.grant);
        let grants = self.grants.iter().flatten().chain(rogue);
        let ended = grants.filter_map(|grant| Some((grant.member, self.ended_at(grant)?)));
        let removed = ended.map(|(endpoint_id, revoked_at)| RemovedMember {
            endpoint_id,
            revoked_at,
        });
        removed.collect()
    }

    /// Leases of hosts that were attached again after a revocation count once it is forgotten.
    async fn judge_again(&mut self) {
        for index in 0..self.leases.len() {
            let seen = &self.leases[index];
            let (lease, at) = (&seen.lease, seen.stored_at);
            let (counts, late) = (self.counts(lease, at), self.came_too_late(lease, at));
            let snapshot = lease.root_snapshot;
            let was_refused = seen.refused_since.is_some();
            let seen = &mut self.leases[index];
            seen.refused_since = seen.refused_since.filter(|_| !counts);
            seen.revoked_since = seen.revoked_since.filter(|_| late);
            if was_refused && counts && self.lab.files_of(&snapshot).await.is_err() {
                self.collected.push(snapshot);
            }
        }
    }

    /// The copy of a host never goes back.
    fn observe_copies(&mut self) {
        let (id, root) = (self.lab.auth.config.space_id, &self.lab.auth.root);
        for host in 0..HOSTS {
            let path = self.hosts[host]
                .node
                .state_dir()
                .join("alpha/access.signed");
            let Ok(bytes) = std::fs::read(path) else {
                assert_eq!(self.saved[host], None, "{}", self.history());
                continue;
            };
            let was = self.saved[host].as_ref();
            if was.is_some_and(|was| was.encode().unwrap() == bytes) {
                continue;
            }
            let copy = VerifiedAccess::decode(&bytes, &id, root.public_key()).unwrap();
            let known = was.map_or(KeyId::FIRST, VerifiedAccess::key_id);
            assert!(
                copy.includes(&known),
                "{host} went back after {}",
                self.history()
            );
            self.saved[host] = Some(copy);
        }
    }

    /// Whether a host is idle, that is neither at work itself nor being attached.
    fn is_idle(&self, host: usize) -> bool {
        let owner = self.lanes[OWNER].as_ref().map(|running| running.what);
        self.lanes[host].is_none() && owner != Some(What::Deliver(host))
    }

    fn start(&mut self, lane: usize, what: What) {
        assert!(self.lanes[lane].is_none());
        let gate = Gate::new();
        let knew = match lane {
            OWNER | KEEPER => {
                let machine = self.machines[lane - HOSTS].as_ref().unwrap();
                hold_back(&machine.line, &gate);
                self.knows_truth(machine.copy.as_ref())
            }
            host => self.knows_truth(self.saved[host].as_ref()),
        };
        let host = match what {
            What::Deliver(host) => host,
            _ if lane < HOSTS => lane,
            What::Revoke(host) => host,
            _ => 0,
        };
        if lane < HOSTS || matches!(what, What::Deliver(_)) {
            hold_back(&self.hosts[host].line, &gate);
        }
        let host = Arc::clone(&self.hosts[host]);
        let task = match lane {
            OWNER | KEEPER => {
                let machine = self.machines[lane - HOSTS].take().unwrap();
                let revoked = match what {
                    What::Revoke(host) => Some(self.hosts[host].endpoint()),
                    What::RevokeRogue => self.rogue.as_ref().map(|rogue| rogue.endpoint),
                    _ => None,
                };
                let host = matches!(what, What::Deliver(_)).then_some(host);
                let options = Options {
                    mark: (lane == KEEPER).then(|| self.newest_mark()).flatten(),
                    accept_loss: self.good().is_none() || self.starts_empty(),
                };
                tokio::spawn(work_on_machine(machine, host, what, revoked, options))
            }
            _ => tokio::spawn(async move { (None, work_on_host(&host, what).await) }),
        };
        self.lanes[lane] = Some(Running {
            what,
            paused: Paused { gate, task },
            began: self.now,
            knew,
            was_hidden: false,
            is_behind: false,
        });
        self.log.push(format!("{lane} starts {what:?}"));
    }

    /// Whether the last lease that counts names the empty workspace, and a repair has just found
    /// nothing that says so. The operator then has to agree to start with an empty one.
    fn starts_empty(&self) -> bool {
        let good = self.good().map(|seen| seen.lease.root_snapshot);
        let said = self
            .log
            .last()
            .is_some_and(|l| l.contains("no snapshot of workspace"));
        said && good == Some(empty_workspace_digest())
    }

    /// What the hosts print as the last lease that they know.
    fn newest_mark(&self) -> Option<LeaseMark> {
        use space_core::ports::LeaseMarkStore as _;
        let auth = &self.lab.auth;
        let (name, id) = (&auth.config.space_name, auth.config.space_id);
        let marks = self.hosts.iter().filter_map(|host| {
            let state = host.node.state_dir();
            let marks =
                space_daemon::lease_marks::LeaseMarksFile::open(&state, name, id, &auth.keys);
            marks.unwrap().mark(&self.lab.ws).unwrap()
        });
        marks.reduce(|a, b| if b.is_newer_than(&a) { b } else { a })
    }

    async fn advance(&mut self, lane: usize, count: usize) {
        for _ in 0..count {
            let Some(running) = &self.lanes[lane] else {
                return;
            };
            running.paused.advance(1).await;
            let ended = running.paused.task.is_finished();
            self.observe().await;
            if ended {
                self.end(lane).await;
            }
        }
        self.log.push(format!("{lane} does {count}"));
    }

    async fn finish(&mut self, lane: usize) {
        while self.lanes[lane].is_some() {
            self.advance(lane, 1).await;
            self.log.pop();
        }
    }

    async fn end(&mut self, lane: usize) {
        let running = self.lanes[lane].take().unwrap();
        let (what, knew, began) = (running.what, running.knew, running.began);
        self.last_gate = Arc::clone(&running.paused.gate);
        let (machine, done) = running.paused.finish().await;
        if let Some(machine) = machine {
            machine.line.clear();
            self.machines[lane - HOSTS] = Some(machine);
        }
        match what {
            What::Deliver(host) => self.hosts[host].line.clear(),
            _ if lane < HOSTS => self.hosts[lane].line.clear(),
            _ => {}
        }
        self.log
            .push(format!("{lane} ended {what:?}: {}", brief(&done)));
        // Whether a refused lease was in the way during all of it.
        let last = self.leases.last();
        let blocked = last
            .and_then(|seen| seen.revoked_since)
            .is_some_and(|at| at < began);
        let own = lane < HOSTS
            && last.is_some_and(|s| s.lease.holder == Some(self.hosts[lane].endpoint()));
        let blocked = blocked && knew && !own;
        match done {
            Done::Flushed(result) => self.end_flush(lane, result, blocked).await,
            Done::Answered(answer) => self.end_answer(lane, what, &answer, blocked).await,
            Done::Polled => {
                let knows = self.knows_truth(self.saved[lane].as_ref());
                self.assert_only_members_are_active(lane, knows).await;
            }
            Done::Published(result) => self.end_change(what, result, running.was_hidden),
            Done::Delivered(result) => self.end_delivery(what, result).await,
            Done::Collected(Ok(collected)) => {
                assert!(!blocked, "{}", self.history());
                self.tally.deleted += collected.deleted;
            }
            Done::Repaired(Ok(answer)) => {
                let repaired = matches!(answer, WorkerResponse::LeaseRecovered { .. });
                self.tally.repaired += u64::from(repaired);
            }
            Done::Repaired(Err(SpaceError::Io(err))) => {
                let said = err.to_string();
                let nothing_left = said.contains("no snapshot of workspace");
                // The former member has replaced the lease again since.
                let last = self.leases.last().filter(|seen| seen.first_at > began);
                let again = last.is_some_and(|seen| seen.revoked_since.is_some())
                    && said.contains("the stored lease fails now: revoked");
                assert!(
                    nothing_left || again || said.contains("un the command again"),
                    "{said}: {}",
                    self.history()
                );
            }
            Done::Collected(Err(err)) | Done::Repaired(Err(err)) => self.assert_may_stop(&err),
        }
    }

    fn assert_may_stop(&self, err: &SpaceError) {
        let may = matches!(
            err,
            SpaceError::GcStopped { .. }
                | SpaceError::GrantExpired { .. }
                | SpaceError::Conflict { .. }
                | SpaceError::AccessChanged
                | SpaceError::RecordTimeRejected { .. }
                | SpaceError::LeaseFenced { .. }
                | SpaceError::FlushIncomplete { .. }
        );
        let may = may || self.last_gate.outlasted(err);
        assert!(may, "{err:?} after {}", self.history());
    }

    /// Whether a host that has saved the end of its access is suspended. A read that a peer has
    /// caused may have saved it just now, and the watcher acts on it a moment later.
    async fn is_suspended_soon(&self, host: usize) -> bool {
        let deadline = std::time::Instant::now() + SUSPENDED_WITHIN;
        while self.hosts[host].is_active().await {
            if std::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        true
    }

    async fn assert_only_members_are_active(&self, host: usize, knew: bool) {
        if !self.has_access(host) {
            assert!(
                !knew || self.is_suspended_soon(host).await,
                "{host} is active after {}",
                self.history()
            );
        } else if self.grants[host].is_some() {
            let active = self.hosts[host].is_active().await;
            assert!(active, "{host} is suspended after {}", self.history());
        }
    }

    async fn end_flush(&mut self, host: usize, result: Result<Blake3Digest>, blocked: bool) {
        match result {
            Ok(snapshot) => {
                assert!(!blocked, "{}", self.history());
                self.tally.flushed += 1;
                self.confirmed.push(snapshot);
                let files = self.lab.files_of(&snapshot).await.unwrap();
                for (name, bytes) in &self.written[host] {
                    assert_eq!(files.get(name), Some(bytes), "{}", self.history());
                }
                self.stored[host] = self.written[host].clone();
                for file in &mut self.unsure[host] {
                    assert!(file.is_in(&files), "{}, seed {}", file.name, self.seed);
                    file.was_stored = true;
                }
            }
            Err(SpaceError::GrantRevoked { .. }) => {
                assert!(!self.has_access(host), "{}", self.history());
                self.tally.stopped += 1;
            }
            Err(SpaceError::KeysNotDelivered { .. }) => {
                assert!(self.truth.is_some(), "{}", self.history());
            }
            Err(SpaceError::LeaseFenced { .. }) => {}
            // Someone hides the record of that generation, and this host has never seen it.
            Err(SpaceError::UnknownKeyId { .. }) => {
                let knows = self.knows_truth(self.saved[host].as_ref());
                assert!(!knows, "{}", self.history());
            }
            Err(err) => self.assert_may_stop(&err),
        }
        self.assert_edits_are_kept(host).await;
    }

    /// A host can read all that it wrote in the workspace. If it had to give way, what it had not
    /// stored is in quarantine. While it has no grant, nobody can look.
    async fn assert_edits_are_kept(&mut self, host: usize) {
        let on = &self.hosts[host];
        if !on.is_active().await {
            return;
        }
        let shown = self.shown_on(host).await;
        let quarantined = on.quarantined_if_active().await;
        let holds = on.holds().await;
        let (Some(quarantined), true) = (quarantined, on.is_active().await) else {
            // It was suspended just now, and some of the content could not be read.
            return;
        };
        let (written, unsure) = (&self.written[host], &self.unsure[host]);
        let holds_all = |tree: &Files| {
            written.iter().all(|(name, b)| tree.get(name) == Some(b))
                && unsure.iter().all(|file| file.is_in(tree))
        };
        if holds && holds_all(&shown) {
            return;
        }
        let is_stored = *written == self.stored[host] && unsure.iter().all(|file| file.was_stored);
        assert!(
            is_stored || quarantined.iter().any(holds_all),
            "{host} lost {:?} (holds: {holds}): {}",
            written.keys(),
            self.history()
        );
        self.written[host].clear();
        self.stored[host].clear();
        self.unsure[host].clear();
    }

    async fn shown_on(&self, host: usize) -> Files {
        let mut files = Files::new();
        for name in NAMES {
            let read = self.hosts[host].read(&format!("agent-1/{name}")).await;
            files.extend(read.map(|bytes| (name.to_owned(), bytes)));
        }
        files
    }

    async fn end_answer(
        &mut self,
        host: usize,
        what: What,
        answer: &SpaceIpcResponse,
        blocked: bool,
    ) {
        if *answer == SpaceIpcResponse::Ok && what == What::Take {
            assert!(!blocked, "{}", self.history());
        }
        if *answer == SpaceIpcResponse::Ok && what == What::Release {
            self.stored[host] = self.written[host].clone();
        }
        self.assert_edits_are_kept(host).await;
    }

    fn end_change(&mut self, what: What, result: Result<Ending>, was_hidden: bool) {
        let ending = match result {
            Ok(ending) => ending,
            // Its write was refused, and what the store has now does not tell whether an earlier
            // attempt took effect. That needs someone who removes or replaces the newest record.
            Err(err) if was_hidden && err.to_string().contains("may have been in force") => return,
            Err(err) => return self.assert_may_stop(&err),
        };
        let Ending::InForce(record, report) = ending else {
            return;
        };
        assert_eq!(self.truth.as_ref(), Some(&record), "{}", self.history());
        match what {
            What::Revoke(_) => self.tally.revoked += 1,
            What::RevokeRogue => {
                self.tally.revoked += 1;
                self.rogue.as_mut().unwrap().revoked = true;
            }
            _ => return,
        }
        let WorkerResponse::AccessReplaced {
            unreleased,
            undelivered,
            ..
        } = *report
        else {
            panic!("{report:?} after {}", self.history());
        };
        // One that was stored after the last look cannot be in the report.
        let last = self
            .leases
            .last()
            .filter(|seen| seen.first_at <= self.truth_at);
        let last = last.map(|seen| &seen.lease);
        let left = last.and_then(|lease| lease.grant.as_ref().filter(|_| lease.holder.is_some()));
        let ended = left.is_some_and(|grant| self.ended_at(grant).is_some());
        let said = !unreleased.is_empty() || undelivered.is_none();
        assert!(!ended || said, "{}", self.history());
    }

    async fn end_delivery(&mut self, what: What, result: Result<SpaceIpcResponse>) {
        let What::Deliver(host) = what else {
            unreachable!()
        };
        match result {
            Ok(SpaceIpcResponse::Ok) => {
                let presence =
                    s3_keys::peer_presence(&self.lab.auth.keys, &self.hosts[host].endpoint());
                let stored = self.lab.disk.get(&presence).await.unwrap().unwrap().bytes;
                let opened = open_record::<PeerPresence>(
                    &self.lab.seen(),
                    &presence,
                    PEER_PRESENCE_AAD,
                    &stored,
                );
                self.grants[host] = opened.unwrap().grant;
                assert!(self.hosts[host].is_active().await, "{}", self.history());
            }
            Ok(SpaceIpcResponse::Error { .. }) => {}
            Ok(other) => panic!("{other:?} after {}", self.history()),
            // The host has a lost record that nothing else shows, and has put it aside.
            Err(SpaceError::AccessRecordRejected { .. }) if self.is_lost => {}
            Err(err) => self.assert_may_stop(&err),
        }
        self.assert_edits_are_kept(host).await;
    }

    /// Someone with access to the bucket puts an older object back, or removes the newest.
    async fn undo(&mut self) {
        let Some(older) = self.older.len().checked_sub(1) else {
            return;
        };
        match self.random.below(3) {
            0 => self.lab.delete(s3_keys::access()).await,
            1 => self.lab.put_access(b"damaged".to_vec()).await,
            _ if older == 0 => return,
            _ => {
                let index = usize::try_from(self.random.below(older as u64)).unwrap();
                self.lab.put_access(self.older[index].clone()).await;
            }
        }
        self.tally.undone += 1;
        self.log.push("the access record is undone".into());
    }

    /// The member without a daemon joins, takes the workspace, or goes on after its end.
    async fn act_as_rogue(&mut self) {
        let is_done = self.rogue.as_ref().is_none_or(|rogue| {
            rogue.revoked
                && self
                    .leases
                    .iter()
                    .filter(|s| s.lease.holder == Some(rogue.endpoint))
                    .count()
                    > 3
        });
        if is_done && self.truth_is_stored().await {
            self.join_rogue().await;
        }
        let (Some(rogue), Some(last)) = (&self.rogue, self.leases.last()) else {
            return;
        };
        let snapshot = if rogue.revoked {
            self.lab.clock.advance(1);
            let index = usize::try_from(self.random.below(self.leases.len() as u64)).unwrap();
            self.leases[index].lease.root_snapshot
        } else if last.refused_since.is_some() || self.random.below(4) > 0 {
            // It is an honest member until it is revoked.
            return;
        } else {
            last.lease.root_snapshot
        };
        let lease = sign_workspace_lease(
            &rogue.signer,
            self.lab.auth.config.space_id,
            self.lab.ws.clone(),
            Some(rogue.endpoint),
            Some(rogue.signer.public_key().clone()),
            last.lease.epoch + 1,
            LeaseMode::Optimistic,
            VcsMode::Jj,
            snapshot,
            self.lab.clock.now_unix(),
            Some(rogue.grant.clone()),
        );
        let key = self.lab.lease_key(&self.lab.ws);
        let (disk, keys) = (self.lab.disk.as_ref(), &self.lab.auth.keys);
        let any = PutCondition::Unconditional;
        put_sealed(disk, keys, &key, LEASE_AAD, &lease.unwrap(), any)
            .await
            .unwrap();
        self.tally.refused += u64::from(rogue.revoked);
        let after = if rogue.revoked {
            "after its end"
        } else {
            "as a member"
        };
        self.log
            .push(format!("the other member stores a lease {after}"));
    }

    async fn truth_is_stored(&self) -> bool {
        self.lab.access().await == self.truth
    }

    async fn join_rogue(&mut self) {
        self.rogues += 1;
        let keys = &self.lab.auth.keys;
        let state = AccessHeads::join(None, self.truth.as_ref(), &[], keys);
        let state = state.single(keys).unwrap();
        let (endpoint, signer, grant) =
            publish::put_presence_of(&self.lab, &state, 5000 + self.rogues, GrantRole::Writer)
                .await;
        self.rogue = Some(Rogue {
            endpoint,
            signer,
            grant,
            revoked: false,
        });
        self.log.push("another member joins".into());
    }

    async fn restart(&mut self, host: usize) {
        Arc::get_mut(&mut self.hosts[host]).unwrap().respawn().await;
        self.grants[host] = None;
        self.log.push(format!("{host} restarts"));
    }

    /// Write a file, unless the host is suspended by then. It may learn at any time that its
    /// access has ended: a peer that has the keys of a newer generation is enough for that.
    async fn edit(&mut self, host: usize) {
        let name = self.random.pick(&NAMES);
        let Some(vfs) = self.hosts[host].daemon().daemon().vfs().await else {
            return;
        };
        let Some(shown) = if_open(&vfs, vfs.lookup_rel_path("ws/agent-1")) else {
            return;
        };
        let Some(root) = shown else {
            panic!("{host} has no workspace: {}", self.history());
        };
        let allowed = match vfs.access(root, access3::MODIFY) {
            Err(_) if vfs.store().is_locked() => return,
            allowed => allowed.unwrap().0,
        };
        if allowed == 0 {
            // Its quarantine was interrupted. Until that is repeated, nothing can be edited.
            return;
        }
        self.next_content += 1;
        let bytes = content(self.next_content);
        match write_in(&vfs, root, name, &bytes).await {
            Ok(()) => {
                self.written[host].insert(name.to_owned(), bytes);
                self.unsure[host].retain(|file| file.name != name);
            }
            Err(status) => {
                let active = self.hosts[host].is_active().await;
                assert!(!active, "{host}: {status:?} after {}", self.history());
                self.note_unsure(host, name, bytes);
            }
        }
    }

    /// Note that a change of the file `name` to `bytes` has failed midway.
    fn note_unsure(&mut self, host: usize, name: &'static str, bytes: Vec<u8>) {
        let new = [Vec::new(), bytes];
        if let Some(file) = self.unsure[host].iter_mut().find(|file| file.name == name) {
            file.may_hold.extend(new);
            return;
        }
        let stored = self.stored[host].remove(name);
        // Without content of this host, there is none that it could lose.
        if let Some(before) = self.written[host].remove(name) {
            self.unsure[host].push(Unsure {
                name,
                was_stored: stored.as_ref() == Some(&before),
                may_hold: new.into_iter().chain([before]).collect(),
            });
        }
    }

    /// Something for an idle host.
    async fn use_host(&mut self, host: usize) {
        if self.grants[host].is_none() || !self.hosts[host].is_active().await {
            if self.lanes[OWNER].is_none() {
                self.start(OWNER, What::Deliver(host));
            }
            return;
        }
        let holds = self.hosts[host].leased().await.contains(&self.lab.ws);
        match self.random.below(10) {
            0 => self.start(host, What::Poll),
            1 if holds => self.start(host, What::Release),
            2 => self.restart(host).await,
            3 if self.lanes[OWNER].is_none() => self.start(OWNER, What::Deliver(host)),
            _ if holds => {
                self.edit(host).await;
                self.start(host, What::Flush);
            }
            _ => self.start(host, What::Take),
        }
    }

    fn use_machine(&mut self) {
        let host = usize::try_from(self.random.below(HOSTS as u64)).unwrap();
        let live = self.rogue.as_ref().is_some_and(|rogue| !rogue.revoked);
        if self.lanes[OWNER].is_none() {
            let what = match self.random.below(6) {
                0 | 1 => What::Revoke(host),
                2 | 3 if live => What::RevokeRogue,
                4 => What::Rotate,
                _ => return,
            };
            self.start(OWNER, what);
        } else if self.lanes[KEEPER].is_none() {
            let refused = self
                .leases
                .last()
                .is_some_and(|seen| seen.refused_since.is_some());
            let repair = refused && self.random.below(3) > 0;
            self.start(KEEPER, if repair { What::Repair } else { What::Collect });
        }
    }

    async fn step(&mut self) {
        let lane = usize::try_from(self.random.below(LANES as u64)).unwrap();
        match self.random.below(16) {
            0 => {
                let wait = self.random.pick(&[1, 100, 100, 400, 25 * HOUR]);
                self.lab.clock.advance(wait);
                self.log.push(format!("wait {wait} s"));
            }
            1 => self.undo().await,
            2 | 3 => self.act_as_rogue().await,
            4..=6 => self.use_machine(),
            7 | 8 => self.finish(lane).await,
            _ if lane < HOSTS && self.is_idle(lane) => self.use_host(lane).await,
            _ => {
                let count = usize::try_from(1 + self.random.below(8)).unwrap();
                self.advance(lane, count).await;
            }
        }
        self.observe().await;
    }

    async fn run(&mut self, lane: usize, what: What) {
        self.start(lane, what);
        self.finish(lane).await;
        self.lab.clock.advance(20);
        self.observe().await;
    }

    /// Take the workspace, after what a message asks for if one does.
    async fn take_at_last(&mut self, host: usize) {
        for _ in 0..4 {
            self.run(host, What::Take).await;
            let said = self.log.last().unwrap();
            if said.ends_with("Answered(Ok)") {
                return;
            }
            // Its presence came too late, or its last lease came from a member that had been
            // revoked while the record of that was hidden from this host.
            if said.contains("has not received the keys") {
                self.run(OWNER, What::Deliver(host)).await;
            } else if said.contains("does not follow the newest one") {
                self.run(KEEPER, What::Repair).await;
            } else if said.contains(SAME_EPOCH) {
                Box::pin(self.let_another_take(host)).await;
            }
        }
        panic!("{host} cannot take it after {}", self.history());
    }

    /// A repair has used the epoch of the lease that `host` holds, because it did not count that
    /// lease, or did not know of it. Once another host has taken the workspace, `host` can follow.
    async fn let_another_take(&mut self, host: usize) {
        let other = (host + 1) % HOSTS;
        if !self.has_access(other) || !self.hosts[other].is_active().await {
            self.run(OWNER, What::Deliver(other)).await;
        }
        self.take_at_last(other).await;
    }

    async fn flush_at_last(&mut self, host: usize) {
        let before = self.tally.flushed;
        self.run(host, What::Flush).await;
        let said = self.log.last().unwrap();
        if said.contains(SAME_EPOCH) {
            self.let_another_take(host).await;
            self.run(host, What::Flush).await;
            self.take_at_last(host).await;
            self.edit(host).await;
            self.run(host, What::Flush).await;
        }
        assert_eq!(self.tally.flushed, before + 1, "{}", self.history());
    }

    /// Let each host read the access record. One that has the newest stores it again if the bucket
    /// has an older one or none.
    async fn let_hosts_look(&mut self) {
        for host in 0..HOSTS {
            let looks = self.has_access(host) && self.hosts[host].is_active().await;
            let knows = self.knows_truth(self.saved[host].as_ref());
            self.run(host, What::Poll).await;
            assert!(
                !looks || !knows || self.truth_is_stored().await,
                "{}",
                self.history()
            );
        }
    }

    /// Let everything end. Then the owner and the members can go on, and nobody else.
    async fn settle(mut self) -> Tally {
        for lane in 0..LANES {
            self.finish(lane).await;
        }
        self.lab.clock.advance(20);
        if self.random.below(2) == 0 {
            self.let_hosts_look().await;
        }
        self.run(OWNER, What::Rotate).await;
        assert!(self.truth_is_stored().await, "{}", self.history());
        for host in 0..HOSTS {
            self.run(host, What::Poll).await;
            let knows = self.knows_truth(self.saved[host].as_ref());
            // A host that is not attached does not look.
            let looks = self.has_access(host) && self.hosts[host].is_active().await;
            assert!(knows || !looks, "{}", self.history());
        }
        let good = self.good().map(|seen| seen.lease.root_snapshot);
        // While the record was hidden, a host may have accepted what a former member stored. Its
        // mark then leads the operator to that, and the plan offers the newer snapshot.
        let newest = self.newest_mark();
        let refused = self
            .leases
            .iter()
            .filter(|seen| seen.refused_since.is_some());
        let misled = refused
            .map(|seen| LeaseMark::of(&seen.lease))
            .any(|m| Some(m) == newest);
        if self
            .leases
            .last()
            .is_some_and(|seen| seen.refused_since.is_some())
        {
            self.run(KEEPER, What::Collect).await;
            self.run(KEEPER, What::Repair).await;
            if self.starts_empty() {
                self.run(KEEPER, What::Repair).await;
            }
            let now = self.leases.last().unwrap();
            assert_eq!(now.refused_since, None, "{}", self.history());
            let snapshot = now.lease.root_snapshot;
            assert!(
                misled
                    || good.is_none_or(|good| good == snapshot || !self.confirmed.contains(&good)),
                "{}",
                self.history()
            );
        }
        for host in 0..HOSTS {
            if !self.has_access(host) || !self.hosts[host].is_active().await {
                assert!(self.is_suspended_soon(host).await, "{}", self.history());
                self.run(OWNER, What::Deliver(host)).await;
            }
            self.take_at_last(host).await;
            self.edit(host).await;
            self.flush_at_last(host).await;
        }
        self.run(KEEPER, What::Collect).await;
        let keeper = self.machines[1].as_mut().unwrap();
        let mut left = keeper.check().await;
        left.retain(|(key, _)| key.starts_with("leases/"));
        assert_eq!(left, [], "{}", self.history());
        for host in self.hosts {
            Arc::into_inner(host).unwrap().stop().await;
        }
        self.tally
    }
}

fn brief(done: &Done) -> String {
    match done {
        Done::Published(Ok(Ending::InForce(..))) => "in force".into(),
        Done::Published(Ok(Ending::Refused(_))) => "refused".into(),
        other => format!("{other:?}").chars().take(200).collect(),
    }
}

async fn work_on_host(host: &Host, what: What) -> Done {
    let ipc_version = IPC_VERSION_V1;
    match what {
        What::Flush => Done::Flushed(host.flush().await),
        What::Take => Done::Answered(host.attach(&host.lab.ws, true).await),
        What::Release => {
            let workspace = host.lab.ws.clone();
            let release = SpaceIpcRequest::WsRelease {
                ipc_version,
                workspace,
            };
            Done::Answered(host.ipc(release).await)
        }
        What::Poll => {
            host.poll().await;
            Done::Polled
        }
        other => panic!("{other:?} is not for a host"),
    }
}

async fn work_on_machine(
    mut machine: Machine,
    host: Option<Arc<Host>>,
    what: What,
    revoked: Option<IrohEndpointId>,
    options: Options,
) -> (Option<Machine>, Done) {
    let done = match what {
        What::Revoke(_) | What::RevokeRogue | What::Rotate => {
            Done::Published(machine.publish(revoked, true).await)
        }
        What::Deliver(_) => Done::Delivered(machine.attach(&host.unwrap()).await),
        What::Collect => Done::Collected(machine.gc().await),
        What::Repair => Done::Repaired(machine.repair(options).await),
        other => panic!("{other:?} is not for a machine"),
    };
    (Some(machine), done)
}

/// Histories to try. `KLEYA_TEST_ORDERS=<first>..<end>` tries those seeds instead.
const WORLDS: u64 = 48;
/// Later histories that need a revocation judged by the store's time, and a record that hosts
/// put back. None of the first ones fails without these. The last three, one for each part, still
/// delete snapshots if each step takes a second longer, when daemons already give up on requests
/// that are held back. On a much slower host, no history is sure to delete any.
const TELLING: [u64; 5] = [98, 197, 51, 253, 212];
/// Tests that share the histories, so that they run side by side.
const PARTS: u64 = 3;
const STEPS: usize = 80;

mod no_order_of_revocations_loses_work_or_lets_a_former_member_back_in {
    use super::run_histories;

    #[tokio::test(flavor = "multi_thread")]
    async fn part_1() {
        run_histories(0).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn part_2() {
        run_histories(1).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn part_3() {
        run_histories(2).await;
    }
}

/// Run every history whose seed leaves `part` when it is divided by `PARTS`.
async fn run_histories(part: u64) {
    let mut running = Vec::new();
    let at_once = Arc::new(Semaphore::new(24));
    let given = seeds(0..WORLDS);
    let telling = TELLING.into_iter().filter(|_| given == (0..WORLDS));
    let seeds = given.clone().chain(telling);
    for seed in seeds.filter(|seed| seed % PARTS == part) {
        let turn = Arc::clone(&at_once).acquire_owned().await.unwrap();
        running.push(tokio::spawn(async move {
            let _turn = turn;
            let mut world = Box::pin(World::new(seed)).await;
            for step in 0..STEPS {
                if step == STEPS / 2 && seed % 4 == 3 {
                    Box::pin(world.lose_and_recover()).await;
                }
                Box::pin(world.step()).await;
            }
            Box::pin(world.settle()).await
        }));
    }
    let worlds = running.len() as u64;
    let mut total = Tally::default();
    let mut failed = 0;
    for world in running {
        let Ok(tally) = world.await else {
            failed += 1;
            continue;
        };
        total.revoked += tally.revoked;
        total.flushed += tally.flushed;
        total.stopped += tally.stopped;
        total.refused += tally.refused;
        total.repaired += tally.repaired;
        total.deleted += tally.deleted;
        total.undone += tally.undone;
        total.recovered += tally.recovered;
    }
    assert_eq!(failed, 0, "histories failed");
    if worlds >= WORLDS / PARTS {
        let least = [
            total.revoked,
            total.flushed,
            total.stopped,
            total.refused,
            total.repaired,
            total.deleted,
            total.undone,
            total.recovered,
        ];
        assert!(least.iter().all(|count| *count > 0), "{total:?}");
    }
}
