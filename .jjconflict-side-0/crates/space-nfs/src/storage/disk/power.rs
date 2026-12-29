//! A disk that loses what was not synced.
//!
//! It records what a store does to its files, and builds the files that a power failure at some
//! moment can leave. What was synced is there. Of everything later, each piece of 512 bytes of a
//! file, each length and each name is there or not, as a random number says.

use crate::storage::{DATABASE_FILE, EXTENTS_DIR};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex},
    time::Duration,
};

/// What a disk writes as a whole.
const SECTOR_BYTES: usize = 512;

/// What was done to one file or directory.
pub(crate) enum Event {
    /// A file was created with this content.
    Create(Vec<u8>),
    WriteAt(u64, Vec<u8>),
    SetLen(u64),
    Remove,
    /// Everything was synced that had been done to it before this many events.
    Sync(usize),
}

type Events = Arc<Mutex<Vec<(PathBuf, Event)>>>;

static LOGS: Mutex<Vec<(PathBuf, Events)>> = Mutex::new(Vec::new());

fn log_of(path: &Path) -> Option<Events> {
    let logs = LOGS.lock().unwrap();
    let log = logs.iter().find(|(root, _)| path.starts_with(root));
    log.map(|(_, events)| Arc::clone(events))
}

pub(crate) fn note(path: &Path, event: Event) {
    if let Some(events) = log_of(path) {
        events.lock().unwrap().push((path.to_path_buf(), event));
    }
}

pub(crate) struct BegunSync {
    path: PathBuf,
    covers: usize,
}

static HELD: Mutex<Vec<(PathBuf, Arc<Hold>)>> = Mutex::new(Vec::new());

#[derive(Default)]
struct Hold {
    /// Syncs that wait, and whether they may go on.
    state: Mutex<(usize, bool)>,
    changed: Condvar,
}

/// A disk that takes its time: no sync of a file ends before this is dropped.
pub(crate) struct SlowDisk(Arc<Hold>);

impl SlowDisk {
    pub(crate) fn new(file: &Path) -> Self {
        let hold = Arc::<Hold>::default();
        HELD.lock()
            .unwrap()
            .push((file.to_path_buf(), Arc::clone(&hold)));
        Self(hold)
    }

    /// Return once a sync waits.
    pub(crate) fn wait_for_sync(&self) {
        let state = self.0.state.lock().unwrap();
        let limit = Duration::from_secs(60);
        let waiting = self
            .0
            .changed
            .wait_timeout_while(state, limit, |(waiting, _)| *waiting == 0);
        assert!(!waiting.unwrap().1.timed_out(), "nothing is synced");
    }
}

impl Drop for SlowDisk {
    fn drop(&mut self) {
        let mut held = HELD.lock().unwrap();
        held.retain(|(_, hold)| !Arc::ptr_eq(hold, &self.0));
        self.0.state.lock().unwrap().1 = true;
        self.0.changed.notify_all();
    }
}

fn wait_for_disk(path: &Path) {
    let hold = {
        let all = HELD.lock().unwrap();
        let hold = all.iter().find(|(file, _)| file == path);
        hold.map(|(_, hold)| Arc::clone(hold))
    };
    if let Some(hold) = hold {
        let mut state = hold.state.lock().unwrap();
        state.0 += 1;
        hold.changed.notify_all();
        drop(hold.changed.wait_while(state, |(_, goes_on)| !*goes_on));
    }
}

/// A sync covers what was done before it begins.
pub(crate) fn begin_sync(path: &Path) -> BegunSync {
    wait_for_disk(path);
    let covers = log_of(path).map_or(0, |events| events.lock().unwrap().len());
    BegunSync {
        path: path.to_path_buf(),
        covers,
    }
}

impl BegunSync {
    pub(crate) fn end(self) {
        note(&self.path, Event::Sync(self.covers));
    }
}

/// Small numbers that look random and are the same for the same seed.
pub(crate) struct Dice(blake3::OutputReader);

impl Dice {
    pub(crate) fn new(seed: u64) -> Self {
        let mut hasher = blake3::Hasher::new();
        Self(hasher.update(&seed.to_le_bytes()).finalize_xof())
    }

    pub(crate) fn below(&mut self, end: usize) -> usize {
        let mut bytes = [0; 8];
        self.0.fill(&mut bytes);
        usize::try_from(u64::from_le_bytes(bytes) % end as u64).unwrap()
    }
}

/// A recording of the files below a directory, which were synced when it began.
pub(crate) struct Recording {
    root: PathBuf,
    first: BTreeMap<PathBuf, Vec<u8>>,
    events: Events,
}

impl Recording {
    /// Record what happens to a store in `root`. Its files have been synced.
    pub(crate) fn of_store(root: &Path) -> Self {
        let extents = fs::read_dir(root.join(EXTENTS_DIR)).unwrap();
        let mut files: Vec<_> = extents.map(|file| file.unwrap().path()).collect();
        files.push(root.join(DATABASE_FILE));
        Self::start(root, &files)
    }

    /// Record what happens to `files` and to whatever is created below `root`.
    pub(crate) fn start(root: &Path, files: &[PathBuf]) -> Self {
        let read = |path: &PathBuf| (path.clone(), fs::read(path).unwrap());
        let first = files.iter().map(read).collect();
        let events = Events::default();
        let mut logs = LOGS.lock().unwrap();
        logs.push((root.to_path_buf(), Arc::clone(&events)));
        Self {
            root: root.to_path_buf(),
            first,
            events,
        }
    }

    /// Events so far. A failure at this moment or later keeps what was promised before it.
    pub(crate) fn moment(&self) -> usize {
        self.events.lock().unwrap().len()
    }

    /// Write to `target` what a power failure after the first `moment` events leaves.
    pub(crate) fn fail_at(&self, moment: usize, dice: &mut Dice, target: &Path) {
        let events = self.events.lock().unwrap();
        let mut files: BTreeMap<&Path, Fate> = BTreeMap::new();
        for (path, content) in &self.first {
            let fate = Fate {
                on_disk: Some(content.clone()),
                ..Fate::default()
            };
            files.insert(path, fate);
        }
        for (at, (path, event)) in events[..moment].iter().enumerate() {
            if let Event::Sync(covers) = event {
                let names = files.iter_mut();
                for (_, fate) in names.filter(|(file, _)| file.parent() == Some(path)) {
                    fate.sync_name(*covers);
                }
                if let Some(fate) = files.get_mut(path.as_path()) {
                    fate.sync_content(*covers);
                }
            } else {
                files.entry(path).or_default().note(at, event);
            }
        }
        for (path, fate) in files {
            if let Some(content) = fate.decide(dice) {
                let path = target.join(path.strip_prefix(&self.root).unwrap());
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, content).unwrap();
            }
        }
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        let mut logs = LOGS.lock().unwrap();
        logs.retain(|(_, events)| !Arc::ptr_eq(events, &self.events));
    }
}

/// What is known of a file at the moment of the failure.
#[derive(Default)]
struct Fate<'e> {
    /// Content if its name is on the disk.
    on_disk: Option<Vec<u8>>,
    /// Content that was synced before its name was.
    synced: Option<Vec<u8>>,
    /// Whether the file was created or removed since the name was synced.
    names: Vec<(usize, bool)>,
    writes: Vec<(usize, &'e Event)>,
}

impl<'e> Fate<'e> {
    fn note(&mut self, at: usize, event: &'e Event) {
        match event {
            Event::Create(_) => {
                self.names.push((at, true));
                self.writes.push((at, event));
            }
            Event::Remove => self.names.push((at, false)),
            _ => self.writes.push((at, event)),
        }
    }

    fn content(&mut self) -> &mut Vec<u8> {
        match &mut self.on_disk {
            Some(content) => content,
            None => self.synced.get_or_insert_default(),
        }
    }

    fn sync_content(&mut self, covers: usize) {
        for (at, event) in std::mem::take(&mut self.writes) {
            if at < covers {
                apply(self.content(), event, || true);
            } else {
                self.writes.push((at, event));
            }
        }
    }

    fn sync_name(&mut self, covers: usize) {
        while self.names.first().is_some_and(|(at, _)| *at < covers) {
            let (_, exists) = self.names.remove(0);
            self.set_name(exists);
        }
    }

    fn set_name(&mut self, exists: bool) {
        if exists {
            let content = self.synced.take().unwrap_or_default();
            self.on_disk.get_or_insert(content);
        } else {
            self.on_disk = None;
        }
    }

    /// The content that is found afterwards, if there is a file.
    fn decide(mut self, dice: &mut Dice) -> Option<Vec<u8>> {
        for _ in 0..dice.below(self.names.len() + 1) {
            let (_, exists) = self.names.remove(0);
            self.set_name(exists);
        }
        let mut content = self.on_disk?;
        for (_, event) in &self.writes {
            apply(&mut content, event, || dice.below(2) == 0);
        }
        Some(content)
    }
}

/// Apply those parts of an event that `is_there` lets through.
fn apply(content: &mut Vec<u8>, event: &Event, mut is_there: impl FnMut() -> bool) {
    let (offset, data) = match event {
        Event::Create(data) => (0, data),
        Event::WriteAt(offset, data) => (usize::try_from(*offset).unwrap(), data),
        Event::SetLen(len) => {
            if is_there() {
                content.resize(usize::try_from(*len).unwrap(), 0);
            }
            return;
        }
        Event::Remove | Event::Sync(_) => return,
    };
    let mut at = offset;
    for part in data.chunks(SECTOR_BYTES) {
        if is_there() {
            content.resize(content.len().max(at + part.len()), 0);
            content[at..at + part.len()].copy_from_slice(part);
        }
        at += part.len();
    }
}

#[test]
fn only_what_was_synced_is_sure_to_be_there() {
    let dir = tempfile::tempdir().unwrap();
    let (root, target) = (dir.path().join("a"), dir.path().join("b"));
    let (old, new) = (root.join("old"), root.join("new"));
    fs::create_dir_all(&root).unwrap();
    fs::write(&old, [1; 1024]).unwrap();
    let recording = Recording::start(&root, std::slice::from_ref(&old));
    note(&old, Event::WriteAt(0, vec![2; 1024]));
    note(&new, Event::Create(vec![3; 8]));
    let written = recording.moment();
    begin_sync(&old).end();
    begin_sync(&new).end();
    let named = recording.moment();
    begin_sync(&root).end();
    let synced = recording.moment();
    note(&old, Event::Remove);
    let outcomes = |moment| {
        let mut seen = std::collections::BTreeSet::new();
        for seed in 0..200 {
            let _ = fs::remove_dir_all(&target);
            fs::create_dir_all(&target).unwrap();
            recording.fail_at(moment, &mut Dice::new(seed), &target);
            seen.insert(["old", "new"].map(|name| fs::read(target.join(name)).ok()));
        }
        seen
    };
    // Four mixtures of the old file. The new one is absent, empty or complete.
    assert_eq!(outcomes(written).len(), 4 * 3);
    let is_new = |file: &Option<Vec<u8>>| file.as_deref().is_none_or(|bytes| bytes == [3; 8]);
    let after = outcomes(named);
    assert!(after.len() == 2 && after.iter().all(|[_, new]| is_new(new)));
    assert_eq!(outcomes(synced).len(), 1);
    assert_eq!(outcomes(recording.moment()).len(), 2);
}
