//! The local copy that a daemon has in use.
//!
//! One pass, or one end of a tree, runs at a time. Whoever has that turn never waits for the state
//! of the daemon, so the turn may be waited for while the state is locked by nobody else, and is
//! taken before the state. The work itself blocks, and goes on to its end if its caller gives up.

use crate::contributions::{tools::MountUse, Unrestored};

use super::{
    close::{close, discard},
    disk::Disk,
    end::{delete_all, end_tree, end_worktree},
    pass::{self, PassContext, Report, Stop},
    place::{check_room, Placing, Progress, TreePlan},
    reading::{process_clock, Clock, Paces},
    record::delete_record,
    recover::place_of,
    refs::drop_packed_own_refs,
};
use space_core::{
    limits::{COPY_ERROR_CHARS_MAX, COPY_PASS_GAP_MIN_SECONDS},
    local_copy::{
        is_settling_due, pass_gap, CopyProblem, CopyProblems, FlushGate, PassPurpose, TreeState,
    },
    model::{LocalCopyRecord, LocalCopyState, LocalCopyStatus, WorkspaceName},
    ports::Clock as WallClock,
    shared::Folding,
    Result, SpaceError,
};
use space_nfs::{measure_volume, DiskTree, SpaceVfs};
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, MutexGuard, OnceLock, PoisonError,
    },
    time::Duration,
};
use tokio::{
    runtime::Handle,
    sync::{Mutex as AsyncMutex, OwnedMutexGuard},
    time::timeout,
};
use tracing::{debug, info, warn};

use bringing::PutOff;

mod bringing;
mod left;
mod taken;

/// What passes need from one to the next. Whoever has it has the turn.
struct Engine {
    /// Trees that programs may work in, and where they are.
    trees: BTreeMap<DiskTree, String>,
    paces: Paces,
    gate: FlushGate,
    /// When files were settled last.
    settled_at: Duration,
}

/// The turn, with which no pass begins.
pub struct Turn(OwnedMutexGuard<Engine>);

/// How far the copy is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Phase {
    #[default]
    Open,
    /// Its files are from an earlier daemon or grant, and no pass reads them yet.
    Left,
    /// Copying in has failed, and nothing is on the disk.
    Failed,
    /// Its files are being deleted.
    Ending,
    /// Files are left that the store does not have.
    Kept,
    /// Nothing of it is left.
    Gone,
}

/// How much of an open copy there is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
enum Reach {
    /// If copying in fails now, the copy fails as a whole.
    #[default]
    Nothing,
    /// The same, but Git can read the repository, and passes do.
    Repository,
    /// A workspace is there as well, or was.
    Workspace,
}

/// What the status says, besides the progress.
#[derive(Default)]
struct Shown {
    phase: Phase,
    /// Workspaces to be copied in.
    waiting: BTreeSet<WorkspaceName>,
    /// Those that could not be, and why the last of them could not.
    failed: BTreeSet<WorkspaceName>,
    why_failed: Option<String>,
    /// Those of them that wait for what their last holders left with them.
    put_off: BTreeMap<WorkspaceName, PutOff>,
    /// What programs find there.
    reach: Reach,
    /// Workspaces that are there.
    placed: BTreeSet<WorkspaceName>,
    last_pass_at: Option<u64>,
    last_pass_ms: Option<u64>,
    /// What the last pass has found.
    problems: CopyProblems,
    /// What is left of trees that have ended, or that another host has.
    kept: BTreeMap<DiskTree, Vec<CopyProblem>>,
    /// The same of trees that are not noted any more, so that they can be there again.
    aside: CopyProblems,
    last_error: Option<String>,
    has_failed_pass: bool,
    /// Whether the copy is about to end: no pass runs but the last one, and nothing is copied in.
    is_held: bool,
}

/// How the next step of copying in went.
#[derive(Debug)]
pub enum Placed {
    /// The repository is there, and Git can read it. The workspaces follow.
    Repository,
    /// The workspace comes with branches and commits that have to be [taken over](Unrestored)
    /// first, which needs the repository. Nothing was done.
    Unrestored(WorkspaceName),
    /// The workspace is there.
    Yes(WorkspaceName),
    /// It is tried again later, because somebody wanted it to stop.
    Later,
    /// It is not there and will not be. So are the others that were waiting for the repository.
    No(BTreeSet<WorkspaceName>),
}

/// The permission to copy in, which one has at a time.
type Alone = OwnedMutexGuard<()>;

/// A copy in use.
pub struct LocalCopy {
    record: LocalCopyRecord,
    /// State directory of the Space, with the record.
    space_dir: PathBuf,
    vfs: Arc<SpaceVfs>,
    clock: Clock,
    wall_clock: Arc<dyn WallClock>,
    engine: Arc<AsyncMutex<Engine>>,
    /// Held while files are copied in. Comes before the turn.
    placing: Arc<AsyncMutex<()>>,
    /// Whether the store may have objects of Git that the disk lacks.
    lacks_objects: AtomicBool,
    /// Commands that run in the repository. They end before its files are deleted.
    in_use: Arc<MountUse>,
    /// What the file system ignores in names, once it is known.
    folding: OnceLock<Folding>,
    progress: Progress,
    shown: Mutex<Shown>,
    /// Ends what is under way.
    stop: Mutex<Arc<AtomicBool>>,
}

fn io_error(kind: io::ErrorKind, text: String) -> SpaceError {
    SpaceError::Io(io::Error::new(kind, text))
}

/// How often work is told again to end. What has just begun may not have heard it.
const INTERRUPT_AGAIN: Duration = Duration::from_secs(1);

/// Whether work ended because somebody wanted that.
fn is_interrupted(err: &SpaceError) -> bool {
    matches!(err, SpaceError::Io(err) if err.kind() == io::ErrorKind::Interrupted)
}

fn first_chars(text: &str) -> String {
    text.chars().take(COPY_ERROR_CHARS_MAX).collect()
}

impl LocalCopy {
    /// A copy whose empty directories are at the path in `record`.
    pub fn new(
        record: LocalCopyRecord,
        space_dir: PathBuf,
        vfs: Arc<SpaceVfs>,
        wall_clock: Arc<dyn WallClock>,
        in_use: Arc<MountUse>,
    ) -> Arc<Self> {
        let clock = process_clock();
        let engine = Engine {
            trees: BTreeMap::new(),
            paces: Paces::new(Arc::clone(&clock)),
            gate: FlushGate::default(),
            settled_at: clock(),
        };
        Arc::new(Self {
            record,
            space_dir,
            vfs,
            clock,
            wall_clock,
            engine: Arc::new(AsyncMutex::new(engine)),
            placing: Arc::default(),
            lacks_objects: AtomicBool::new(true),
            in_use,
            folding: OnceLock::new(),
            progress: Progress::default(),
            shown: Mutex::default(),
            stop: Mutex::default(),
        })
    }

    /// Where it is.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.record.path
    }

    fn shown(&self) -> MutexGuard<'_, Shown> {
        self.shown.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn disk(&self) -> Result<Disk> {
        Disk::open(&self.record.path, &self.record.copy_id)
    }

    /// Whether this daemon still has files of it on the disk, or is about to.
    #[must_use]
    pub fn is_there(&self) -> bool {
        !matches!(self.shown().phase, Phase::Failed | Phase::Gone)
    }

    /// Whether passes read it, or will once it is there.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.shown().phase == Phase::Open
    }

    /// Whether copying in has failed, and nothing is on the disk. Another one can take its place.
    #[must_use]
    pub fn has_failed(&self) -> bool {
        self.shown().phase == Phase::Failed
    }

    /// Whether programs can work in it.
    #[must_use]
    pub fn is_ready(&self) -> bool {
        let shown = self.shown();
        shown.phase == Phase::Open && shown.reach == Reach::Workspace
    }

    /// Whether `workspace` is there.
    #[must_use]
    pub fn has(&self, workspace: &WorkspaceName) -> bool {
        self.shown().placed.contains(workspace)
    }

    /// Whether `workspace` is being copied in, or waits for that.
    #[must_use]
    pub fn is_copying(&self, workspace: &WorkspaceName) -> bool {
        self.shown().waiting.contains(workspace)
    }

    /// Why `workspace` could not be copied in, if that has failed.
    #[must_use]
    pub fn why_failed(&self, workspace: &WorkspaceName) -> Option<String> {
        let shown = self.shown();
        let why = shown.why_failed.clone();
        why.filter(|_| shown.failed.contains(workspace))
    }

    /// Have `workspaces` copied in, unless they are there. The store has their trees. Returns
    /// whether that is still possible: a copy that ends takes in nothing.
    #[must_use]
    pub fn add(&self, workspaces: impl IntoIterator<Item = WorkspaceName>) -> bool {
        let mut shown = self.shown();
        if shown.phase != Phase::Open {
            return false;
        }
        for workspace in workspaces {
            shown.failed.remove(&workspace);
            shown.put_off.remove(&workspace);
            if !shown.placed.contains(&workspace) {
                shown.waiting.insert(workspace);
            }
        }
        if shown.failed.is_empty() {
            shown.why_failed = None;
        }
        true
    }

    /// What the status says of it, if anything is left of it or there never was anything.
    #[must_use]
    pub fn status(&self) -> Option<LocalCopyStatus> {
        let shown = self.shown();
        let state = match shown.phase {
            Phase::Ending => LocalCopyState::Ending,
            Phase::Left => LocalCopyState::Left,
            Phase::Kept => LocalCopyState::Kept,
            Phase::Failed => LocalCopyState::Failed,
            Phase::Gone => return None,
            Phase::Open if shown.reach < Reach::Workspace => LocalCopyState::Copying,
            Phase::Open if shown.has_failed_pass => LocalCopyState::Failing,
            Phase::Open => LocalCopyState::Ready,
        };
        let mut problems = CopyProblems::default();
        let kept = shown.kept.values().flatten().chain(shown.aside.named());
        for problem in kept.chain(shown.problems.named()) {
            problems.add(problem.clone());
        }
        let unnamed = |of: &CopyProblems| of.count() - of.named().len() as u64;
        let unnamed = unnamed(&shown.problems) + unnamed(&shown.aside);
        let why = shown.why_failed.as_ref().or(shown.last_error.as_ref());
        let put_off = shown.put_off.iter();
        let put_off = put_off.filter(|(name, _)| shown.waiting.contains(*name));
        let put_off = put_off.map(|(_, put_off)| &put_off.why).next();
        let why = why.or(put_off).cloned();
        let is_copying = !shown.waiting.is_empty();
        let waits_for = is_copying.then(|| self.progress.waits_for()).flatten();
        let read = |count: &std::sync::atomic::AtomicU64| count.load(Ordering::Relaxed);
        Some(LocalCopyStatus {
            path: self.record.path.display().to_string(),
            state,
            copying: shown.waiting.clone(),
            failed: shown.failed.clone(),
            files: read(&self.progress.files),
            bytes: read(&self.progress.bytes),
            files_total: read(&self.progress.files_total),
            bytes_total: read(&self.progress.bytes_total),
            last_pass_at: shown.last_pass_at,
            last_pass_ms: shown.last_pass_ms,
            problem_count: problems.count() + unnamed,
            problems: problems.named().to_vec(),
            last_error: why.or(waits_for),
        })
    }

    fn current_stop(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.stop.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// End what is under way. What begins later is not affected.
    pub fn interrupt(&self) {
        let mut stop = self.stop.lock().unwrap_or_else(PoisonError::into_inner);
        std::mem::take(&mut *stop).store(true, Ordering::SeqCst);
    }

    /// End what is under way, and let nothing begin any more but the last passes. The grant has
    /// ended.
    pub fn suspend(&self) {
        self.hold();
        self.interrupt();
    }

    /// Do `work`, which blocks, beside the tasks of the runtime.
    async fn beside<T: Send + 'static>(
        self: &Arc<Self>,
        work: impl FnOnce(&Self) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let copy = Arc::clone(self);
        let done = tokio::task::spawn_blocking(move || work(&copy)).await;
        done.map_err(|err| SpaceError::Io(io::Error::other(err)))?
    }

    /// Wait for the turn, for as long as `limit` says. Returns it with the time of the clock at
    /// which the limit ends.
    async fn turn(&self, limit: Option<Duration>) -> Result<(Turn, Option<Duration>)> {
        let deadline = limit.map(|limit| (self.clock)().saturating_add(limit));
        let turn = Arc::clone(&self.engine).lock_owned();
        let turn = match limit {
            None => turn.await,
            Some(limit) => timeout(limit, turn).await.map_err(|_| {
                let text = "an earlier pass over the local copy has not ended in time";
                io_error(io::ErrorKind::TimedOut, text.into())
            })?,
        };
        Ok((Turn(turn), deadline))
    }

    /// Bring what programs have changed into the store, for a command that waits for it. `limit`
    /// includes the wait for the turn.
    ///
    /// Fails if the copy is about to end. Its workspaces may be flushed for the last time already,
    /// and an edit in the store would then be released as if it were in the bucket.
    pub async fn pass(self: &Arc<Self>, limit: Duration) -> Result<Report> {
        let (turn, deadline) = self.turn(Some(limit)).await?;
        if self.shown().is_held {
            return Err(SpaceError::Io(io::Error::other(
                "the local copy is about to end, and takes no more edits",
            )));
        }
        self.pass_by_turn(turn, deadline).await
    }

    /// The last pass before the copy ends. No other one runs after it, unless the copy
    /// [goes on](Self::go_on).
    pub async fn last_pass(self: &Arc<Self>, limit: Duration) -> Result<Report> {
        self.hold();
        let (turn, deadline) = self.turn(Some(limit)).await?;
        self.pass_by_turn(turn, deadline).await
    }

    async fn pass_by_turn(
        self: &Arc<Self>,
        mut turn: Turn,
        deadline: Option<Duration>,
    ) -> Result<Report> {
        self.beside(move |copy| copy.run_pass(&mut turn.0, PassPurpose::Awaited, deadline))
            .await
    }

    /// The trees that a pass reads. A workspace that this host has lost is none of them: the store
    /// shows the files of its new holder, and takes nothing for it. What programs change there
    /// stays on the disk until the end, which names it.
    fn readable(&self, engine: &Engine) -> BTreeMap<DiskTree, String> {
        let is_readable = |tree: &DiskTree| match tree {
            DiskTree::Repository => true,
            DiskTree::Workspace(workspace) => self.vfs.takes_edits(workspace),
        };
        let trees = engine.trees.iter().filter(|(tree, _)| is_readable(tree));
        trees
            .map(|(tree, place)| (tree.clone(), place.clone()))
            .collect()
    }

    fn run_pass(
        &self,
        engine: &mut Engine,
        purpose: PassPurpose,
        deadline: Option<Duration>,
    ) -> Result<Report> {
        self.check_not_left()?;
        if engine.trees.is_empty() {
            return Ok(Report {
                has_git_state: true,
                ..Report::default()
            });
        }
        let began = (self.clock)();
        let is_wanted = self.current_stop();
        let trees = self.readable(engine);
        let context = PassContext {
            vfs: &self.vfs,
            root: &self.record.path,
            copy_id: &self.record.copy_id,
            trees: &trees,
            purpose,
            stop: &Stop {
                is_wanted,
                deadline,
            },
        };
        engine.gate.begin();
        let done = pass::run(&context, &mut engine.paces);
        let took = (self.clock)().saturating_sub(began);
        let done = done.map(|(report, order)| {
            engine.gate.complete(&order);
            report
        });
        self.note_pass(&done, took);
        done
    }

    fn note_pass(&self, done: &Result<Report>, took: Duration) {
        let mut shown = self.shown();
        match done {
            Ok(report) => {
                shown.problems = report.problems.clone();
                shown.last_pass_at = Some(self.wall_clock.now_unix());
                shown.last_pass_ms = u64::try_from(took.as_millis()).ok();
                shown.has_failed_pass = false;
                shown.last_error = None;
            }
            Err(err) if is_interrupted(err) => {}
            Err(err) => {
                let text = first_chars(&err.to_string());
                if shown.last_error.as_ref() != Some(&text) {
                    warn!(error = %text, "a pass over the local copy has failed");
                }
                shown.last_error = Some(text);
                shown.has_failed_pass = true;
            }
        }
    }

    /// Begin no pass from now on but the last one, and copy nothing in.
    fn hold(&self) {
        self.shown().is_held = true;
    }

    /// The same, and wait for the one that is under way.
    pub async fn hold_still(&self) -> Result<()> {
        self.hold();
        self.turn(None).await.map(drop)
    }

    /// Go on after a [`last_pass`](Self::last_pass) that was not the last one after all.
    pub fn go_on(&self) {
        self.shown().is_held = false;
    }

    /// Run a pass that nobody waits for, and settle files if that is due. Returns how long to wait
    /// until the next one.
    pub async fn keep_up(self: &Arc<Self>) -> Duration {
        if !self.has_repository() {
            return Duration::from_secs(COPY_PASS_GAP_MIN_SECONDS);
        }
        let Ok((mut turn, _)) = self.turn(None).await else {
            return Duration::from_secs(COPY_PASS_GAP_MIN_SECONDS);
        };
        // While this has waited, the copy may have been about to end.
        if self.shown().is_held || !self.has_repository() {
            return Duration::from_secs(COPY_PASS_GAP_MIN_SECONDS);
        }
        let clock = Arc::clone(&self.clock);
        let began = clock();
        let done = self.beside(move |copy| {
            let engine = &mut turn.0;
            copy.run_pass(engine, PassPurpose::Background, None)?;
            let took = (copy.clock)().saturating_sub(began);
            if is_settling_due((copy.clock)().saturating_sub(engine.settled_at)) {
                copy.settle(engine)?;
                copy.look_after_lost(engine)?;
            }
            Ok(took)
        });
        match done.await {
            Ok(took) => pass_gap(took),
            Err(err) => {
                // The status says so already if it was the pass.
                tracing::debug!(error = %err, "the local copy is behind");
                pass_gap(clock().saturating_sub(began))
            }
        }
    }

    fn settle(&self, engine: &mut Engine) -> Result<()> {
        engine.settled_at = (self.clock)();
        let trees = self.readable(engine);
        let context = PassContext {
            vfs: &self.vfs,
            root: &self.record.path,
            copy_id: &self.record.copy_id,
            trees: &trees,
            purpose: PassPurpose::Awaited,
            stop: &Stop {
                is_wanted: self.current_stop(),
                deadline: None,
            },
        };
        pass::settle(&context, &mut engine.paces).map(drop)
    }

    /// Have the store keep still for a flush that begins to read it. Fails if the last pass was
    /// cut short, because the store can then have half of what a program has done.
    pub async fn begin_reading(&self) -> Result<Turn> {
        let (turn, _) = self.turn(None).await?;
        self.check_not_left()?;
        if turn.0.trees.is_empty() || turn.0.gate.may_flush() {
            return Ok(turn);
        }
        let why = self.shown().last_error.clone();
        let why = why.unwrap_or_else(|| "it was stopped".into());
        let text = format!("the last pass over the local copy has not ended: {why}");
        Err(SpaceError::Io(io::Error::other(text)))
    }

    /// Keep workspaces from being copied in for as long as the guard is there, and end what is
    /// under way.
    pub async fn stop_placing(&self) -> OwnedMutexGuard<()> {
        loop {
            self.interrupt();
            let placing = Arc::clone(&self.placing).lock_owned();
            if let Ok(placing) = timeout(INTERRUPT_AGAIN, placing).await {
                return placing;
            }
        }
    }

    /// Do the next step of copying in. `None` if nothing waits that can be done now.
    pub async fn place_next(self: &Arc<Self>) -> Option<Placed> {
        let alone = Arc::clone(&self.placing).lock_owned().await;
        let workspace = self.next_workspace()?;
        if !self.has_repository() {
            let placed = self.place_repository(alone).await;
            return Some(self.judge(&workspace, placed).await);
        }
        let store = self.vfs.store();
        if matches!(
            Unrestored::read(store, &workspace),
            Ok(Some(Unrestored::All))
        ) {
            return Some(Placed::Unrestored(workspace));
        }
        let (name, tasks) = (workspace.clone(), Handle::current());
        let placed = self.beside(move |copy| {
            let _alone = alone;
            copy.place(&name, &tasks)?;
            Ok(Placed::Yes(name))
        });
        let placed = placed.await;
        Some(self.judge(&workspace, placed).await)
    }

    /// The first workspace that waits and is not put off.
    fn next_workspace(&self) -> Option<WorkspaceName> {
        let (store, now) = (self.vfs.store(), (self.clock)());
        let shown = self.shown();
        if shown.phase != Phase::Open || shown.is_held {
            return None;
        }
        let is_next = |workspace: &&WorkspaceName| {
            let put_off = shown.put_off.get(*workspace);
            // Somebody else can have taken over what it waits for.
            put_off.is_none_or(|put_off| put_off.until <= now)
                || !matches!(
                    Unrestored::read(store, workspace),
                    Ok(Some(Unrestored::All))
                )
        };
        shown.waiting.iter().find(is_next).cloned()
    }

    /// See to it that a step that has failed leaves nothing.
    async fn judge(self: &Arc<Self>, workspace: &WorkspaceName, placed: Result<Placed>) -> Placed {
        match placed {
            Ok(placed) => {
                info!(?placed, path = %self.record.path.display(), "copied in");
                placed
            }
            // Another host has contributed something while the files were written.
            Err(err) if is_interrupted(&err) || matches!(err, SpaceError::Conflict { .. }) => {
                debug!(%workspace, error = %err, "copying in begins again");
                Placed::Later
            }
            Err(err) => {
                warn!(%workspace, error = %err, "a workspace was not copied in");
                let why = first_chars(&err.to_string());
                Placed::No(self.give_up(workspace, why).await)
            }
        }
    }

    /// Bring a workspace to the disk whose repository is there.
    fn place(&self, workspace: &WorkspaceName, tasks: &Handle) -> Result<()> {
        // Every worktree comes with its own workspace, also that of the first one. So it does not
        // matter after which of these steps an earlier try has ended, and for which workspace.
        let worktree = TreePlan::of_worktree(&self.vfs, workspace)?;
        let tree = DiskTree::Workspace(workspace.clone());
        let plan = TreePlan::new(&self.vfs, tree)?;
        let plans: Vec<&TreePlan> = worktree.iter().chain([&plan]).collect();
        self.place_trees(&plans, (tasks, &self.stop_of(workspace)?), |placing| {
            if let Some(worktree) = &worktree {
                // A pass must not see half of it.
                let _engine = self.engine.blocking_lock();
                placing.bring_worktree(worktree, workspace)?;
            }
            placing.place(&plan)
        })?;
        self.use_placed(workspace)
    }

    /// Do `work`, which writes `plans`, if there is room for them.
    fn place_trees(
        &self,
        plans: &[&TreePlan],
        (tasks, stop): (&Handle, &Stop),
        work: impl FnOnce(&Placing<'_>) -> Result<()>,
    ) -> Result<()> {
        check_room(plans, &measure_volume(&self.record.path)?)?;
        self.progress.begin(plans);
        let disk = self.disk()?;
        work(&Placing {
            vfs: &self.vfs,
            disk: &disk,
            tasks,
            progress: &self.progress,
            stop,
            clock: &self.clock,
        })
    }

    /// What ends the copying in of `workspace`. Fails if it is not wanted any more: whoever gave
    /// it up may have interrupted what was under way before this.
    fn stop_of(&self, workspace: &WorkspaceName) -> Result<Stop> {
        let is_wanted = self.current_stop();
        // In this order. Whoever does not want it any more says so first, and interrupts then.
        if self.is_copying(workspace) {
            return Ok(Stop {
                is_wanted,
                deadline: None,
            });
        }
        let text = format!("workspace '{workspace}' is not to be copied in any more");
        Err(io_error(io::ErrorKind::Interrupted, text))
    }

    /// Have passes read a workspace that was just copied in. Flushes wait for the first one.
    fn use_placed(&self, workspace: &WorkspaceName) -> Result<()> {
        let mut engine = self.engine.blocking_lock();
        let tree = DiskTree::Workspace(workspace.clone());
        if self.vfs.disk_trees()?.get(&tree) != Some(&TreeState::Placed) {
            // Another host has taken it since it was there, and it is somewhere else now.
            return Ok(());
        }
        let place = tree.path();
        engine.trees.insert(tree, place);
        engine.gate.begin();
        {
            let mut shown = self.shown();
            shown.waiting.remove(workspace);
            shown.placed.insert(workspace.clone());
            shown.put_off.remove(workspace);
            shown.reach = Reach::Workspace;
        }
        // The status says it if this fails.
        let _ = self.run_pass(&mut engine, PassPurpose::Background, None);
        Ok(())
    }

    /// Clean up after the copying in of `workspace` has failed. Returns the workspaces that are
    /// not copied in any more.
    async fn give_up(
        self: &Arc<Self>,
        workspace: &WorkspaceName,
        why: String,
    ) -> BTreeSet<WorkspaceName> {
        let mut given_up = BTreeSet::from([workspace.clone()]);
        let is_empty = {
            let mut shown = self.shown();
            shown.waiting.remove(workspace);
            if shown.reach < Reach::Workspace {
                given_up.append(&mut shown.waiting);
                // Nothing may be added to a copy that is about to go.
                shown.phase = Phase::Ending;
            }
            shown.failed.extend(given_up.iter().cloned());
            shown.why_failed = Some(why);
            shown.reach < Reach::Workspace
        };
        if !is_empty {
            let name = workspace.clone();
            let cleaned = self.beside(move |copy| {
                let _engine = copy.engine.blocking_lock();
                let repository = DiskTree::Repository;
                let left = end_worktree(&copy.vfs, &copy.disk()?, &repository.path(), &name)?;
                copy.note_kept(repository, left);
                Ok(())
            });
            if let Err(err) = cleaned.await {
                warn!(%workspace, error = %err, "the worktree in the local copy is not deleted");
            }
            return given_up;
        }
        match self.end_as(Phase::Failed).await {
            Ok(None) => {}
            Ok(Some(files)) => warn!(files, "files of the local copy that has failed are left"),
            Err(err) => warn!(error = %err, "the local copy that has failed is not deleted"),
        }
        given_up
    }

    /// Take a workspace out of the passes. What programs change in it from now on stays there.
    pub async fn leave_out(&self, workspace: &WorkspaceName) -> Result<()> {
        let (mut turn, _) = self.turn(None).await?;
        turn.0.trees.remove(&DiskTree::Workspace(workspace.clone()));
        Ok(())
    }

    /// Have passes read a workspace again that was left out.
    pub async fn take_back(&self, workspace: &WorkspaceName) -> Result<()> {
        let (mut turn, _) = self.turn(None).await?;
        let tree = DiskTree::Workspace(workspace.clone());
        // Another host may have taken it, and then it is somewhere else.
        if self.vfs.disk_trees()?.get(&tree) == Some(&TreeState::Placed) {
            let place = tree.path();
            turn.0.trees.insert(tree, place);
        }
        Ok(())
    }

    fn note_kept(&self, tree: DiskTree, kept: Vec<CopyProblem>) {
        let mut shown = self.shown();
        if kept.is_empty() {
            shown.kept.remove(&tree);
        } else {
            shown.kept.insert(tree, kept);
        }
    }

    /// Delete the files of a workspace that was left out, or that another host has, and that was
    /// given up. Names those that stay
    /// because the store does not have them.
    pub async fn end_workspace(
        self: &Arc<Self>,
        workspace: &WorkspaceName,
    ) -> Result<Option<String>> {
        self.check_not_left()?;
        let (turn, _) = self.turn(None).await?;
        self.vfs.store().synced().await?;
        let (name, tree) = (workspace.clone(), DiskTree::Workspace(workspace.clone()));
        self.beside(move |copy| {
            let mut turn = turn;
            turn.0.trees.remove(&tree);
            copy.shown().placed.remove(&name);
            let disk = copy.disk()?;
            // The state of the tree is what remembers that the worktree has to go too.
            let repository = DiskTree::Repository.path();
            let worktree = end_worktree(&copy.vfs, &disk, &repository, &name)?;
            let place = place_of(&disk, &tree)?;
            let mut kept = end_tree(&copy.vfs, &disk, &tree, &place)?;
            kept.extend(worktree);
            let text = lost(&kept);
            copy.note_kept(tree, kept);
            Ok(text)
        })
        .await
    }

    /// Delete the copy, except for files that the store does not have. Names those. No pass reads
    /// it any more, and this can be repeated.
    pub async fn end(self: &Arc<Self>) -> Result<Option<String>> {
        self.end_as(Phase::Gone).await
    }

    /// The same. If nothing is left, the copy is `gone_as` from then on.
    async fn end_as(self: &Arc<Self>, gone_as: Phase) -> Result<Option<String>> {
        self.in_use.close().await;
        let _alone = self.stop_placing().await;
        let (mut turn, _) = self.turn(None).await?;
        self.begin_ending();
        let ended = async {
            self.vfs.store().synced().await?;
            self.beside(move |copy| copy.end_trees(&mut turn.0)).await
        };
        let ended = ended.await;
        let mut shown = self.shown();
        shown.phase = match &ended {
            Ok(None) => gone_as,
            Ok(Some(_)) => Phase::Kept,
            Err(err) => {
                shown.last_error = Some(first_chars(&err.to_string()));
                Phase::Kept
            }
        };
        ended
    }

    fn begin_ending(&self) {
        let mut shown = self.shown();
        shown.phase = Phase::Ending;
        // Whoever follows the status would wait for them for ever.
        shown.waiting.clear();
    }

    fn end_trees(&self, engine: &mut Engine) -> Result<Option<String>> {
        engine.trees.clear();
        {
            let mut shown = self.shown();
            shown.problems = CopyProblems::default();
            shown.placed.clear();
            shown.reach = Reach::Nothing;
        }
        let disk = self.disk()?;
        // The workspaces come first, because Git needs the repository for them.
        let trees = self.vfs.disk_trees()?;
        for (tree, state) in trees.iter().rev() {
            if *state == TreeState::New {
                delete_all(&disk, ".kleya/new")?;
                self.vfs.set_disk_tree(tree, None)?;
                continue;
            }
            let kept = end_tree(&self.vfs, &disk, tree, &place_of(&disk, tree)?)?;
            self.note_kept(tree.clone(), kept);
        }
        let kept: Vec<CopyProblem> = self.shown().kept.values().flatten().cloned().collect();
        if let Some(text) = lost(&kept) {
            return Ok(Some(text));
        }
        self.shown().aside = CopyProblems::default();
        let left = close(&disk, &self.record.path)?;
        if let Some(text) = lost(&left) {
            self.note_kept(DiskTree::Repository, left);
            return Ok(Some(text));
        }
        drop_packed_own_refs(&self.vfs)?;
        delete_record(&self.space_dir)?;
        Ok(None)
    }

    /// Delete the copy with everything in it, also what is stored nowhere else.
    pub async fn discard(self: &Arc<Self>) -> Result<()> {
        self.in_use.close().await;
        let _alone = self.stop_placing().await;
        let (mut turn, _) = self.turn(None).await?;
        self.begin_ending();
        let discarded = self.beside(move |copy| {
            turn.0.trees.clear();
            copy.shown().placed.clear();
            discard(&copy.disk()?, &copy.record.path)?;
            delete_record(&copy.space_dir)
        });
        let discarded = discarded.await;
        let mut shown = self.shown();
        shown.kept.clear();
        shown.aside = CopyProblems::default();
        shown.phase = if discarded.is_ok() {
            Phase::Gone
        } else {
            Phase::Kept
        };
        discarded
    }
}

/// The first files of `kept` in one line, or `None` if there are none.
fn lost(kept: &[CopyProblem]) -> Option<String> {
    let mut problems = CopyProblems::default();
    kept.iter().cloned().for_each(|kept| problems.add(kept));
    problems.lost()
}

impl std::fmt::Debug for LocalCopy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalCopy")
            .field("path", &self.record.path)
            .finish_non_exhaustive()
    }
}
