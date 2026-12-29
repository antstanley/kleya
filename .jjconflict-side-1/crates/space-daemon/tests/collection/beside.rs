//! Programs that change files while flushes run and flushed files lose their local extents, all
//! on threads of their own.

use super::{orders::Random, *};
use space_nfs::proto::{CreateHow3, SAttr3};
use std::{
    collections::btree_map::Entry,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

const PROGRAMS: u64 = 4;
const NAMES: u64 = 5;
/// Enough for files of several chunks.
const FILE_BYTES_MAX: usize = 400_000;
/// Least number of steps. A program goes on until there were enough flushes beside it.
const STEPS: u64 = 150;
const FLUSHES_MIN: usize = 4;
const RECLAIMED_MIN: usize = 11;

fn below(random: &mut Random, bound: usize) -> usize {
    usize::try_from(random.below(bound as u64)).unwrap()
}

/// A program with files of its own, and what they have to contain.
struct Program {
    vfs: Arc<SpaceVfs>,
    random: Random,
    number: u64,
    workspace: u64,
    scratch: u64,
    /// Content by inode, because a file can have several names.
    content: BTreeMap<u64, Vec<u8>>,
    names: BTreeMap<String, u64>,
}

impl Program {
    fn any_name(&mut self) -> String {
        format!("{}-{}", self.number, self.random.below(NAMES))
    }

    fn forget_unnamed(&mut self) {
        let names = &self.names;
        self.content
            .retain(|ino, _| names.values().any(|named| named == ino));
    }

    async fn write(&mut self, name: &str) {
        let how = CreateHow3::Unchecked(SAttr3::default());
        let file = self.vfs.create(self.workspace, name, how).await.unwrap();
        self.names.insert(name.to_owned(), file.ino);
        let content = self.content.entry(file.ino).or_default();
        let offset = below(&mut self.random, content.len() + 1);
        let len = 1 + below(&mut self.random, 100_000);
        let bytes = vec![u8::try_from(self.random.below(256)).unwrap(); len];
        let end = (offset + len).min(FILE_BYTES_MAX).max(offset);
        let bytes = &bytes[..end - offset];
        if bytes.is_empty() {
            return;
        }
        self.vfs
            .write(file.ino, offset as u64, bytes)
            .await
            .unwrap();
        content.resize(content.len().max(end), 0);
        content[offset..end].copy_from_slice(bytes);
    }

    async fn resize(&mut self, ino: u64) {
        let content = self.content.get_mut(&ino).unwrap();
        let size = below(&mut self.random, content.len() + 5_000);
        let attributes = SAttr3 {
            size: Some(size as u64),
            ..SAttr3::default()
        };
        self.vfs.setattr(ino, attributes, None).await.unwrap();
        content.resize(size, 0);
    }

    async fn check(&self, ino: u64) {
        let expected = &self.content[&ino];
        let read = self.vfs.read(ino, 0, 1 << 20).await.unwrap().data;
        assert!(read == *expected, "{ino} of program {}", self.number);
    }

    async fn step(&mut self) {
        let name = self.any_name();
        let Some(&ino) = self.names.get(&name) else {
            return self.write(&name).await;
        };
        let (vfs, workspace) = (Arc::clone(&self.vfs), self.workspace);
        match self.random.below(10) {
            0 => self.resize(ino).await,
            1 => {
                vfs.remove(workspace, &name).await.unwrap();
                self.names.remove(&name);
            }
            2 => {
                let to = self.any_name();
                vfs.rename(workspace, &name, workspace, &to).unwrap();
                if self.names.get(&to) != Some(&ino) {
                    self.names.remove(&name);
                    self.names.insert(to, ino);
                }
            }
            3 => {
                let to = self.any_name();
                if let Entry::Vacant(free) = self.names.entry(to) {
                    vfs.link(ino, workspace, free.key()).unwrap();
                    free.insert(ino);
                }
            }
            4 => {
                vfs.rename(workspace, &name, self.scratch, &name).unwrap();
                tokio::time::sleep(Duration::from_millis(self.random.below(20))).await;
                self.check(ino).await;
                vfs.rename(self.scratch, &name, workspace, &name).unwrap();
            }
            5 | 6 => self.check(ino).await,
            _ => self.write(&name).await,
        }
        self.forget_unnamed();
    }
}

/// The number that a file repeats, which is written in one step.
fn number_in(files: &Files, name: &str) -> u8 {
    let bytes = files.get(name).map_or(&[0; 1][..], Vec::as_slice);
    assert!(bytes.iter().all(|byte| *byte == bytes[0]), "{name}");
    bytes[0]
}

/// Write a number to one file and then to the other, until `ended`.
async fn count_up(vfs: Arc<SpaceVfs>, files: [u64; 2], ended: Arc<AtomicBool>) {
    while !ended.load(Ordering::SeqCst) {
        for number in 1..=u8::MAX {
            for file in files {
                vfs.write(file, 0, &[number; 600]).await.unwrap();
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }
}

fn reclaim_until(vfs: &SpaceVfs, ended: &AtomicBool, files: &AtomicUsize) {
    while !ended.load(Ordering::SeqCst) {
        let given_up = vfs.reclaim_quiet(u64::MAX, || false).unwrap();
        files.fetch_add(given_up.files, Ordering::SeqCst);
        orders::remove_files(vfs.store().cache_dir());
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// `KLEYA_TEST_ORDERS=<first>..<end>` tries those seeds instead.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn no_content_changes_when_programs_flushes_and_reclamation_meet() {
    for seed in orders::seeds(0..1) {
        Box::pin(run_side_by_side(seed)).await;
    }
}

async fn run_side_by_side(seed: u64) {
    let lab = Lab::new(0xEB).await;
    let mut host = lab.host().await;
    host.hold(false).await;
    for name in ["first", "second"] {
        host.write(&format!("agent-1/{name}"), &[1; 600]).await;
    }
    host.write("agent-1/target/any", b"scratch").await;
    let vfs = host.daemon().daemon().vfs().await.unwrap();
    let find = async |name: &str| host.find(&format!("agent-1{name}")).await.unwrap();
    let (workspace, scratch) = (find("").await, find("/target").await);
    let counted = [find("/first").await, find("/second").await];

    let ended = Arc::new(AtomicBool::new(false));
    let counting = tokio::spawn(count_up(Arc::clone(&vfs), counted, Arc::clone(&ended)));
    let (reclaimed_vfs, until) = (Arc::clone(&vfs), Arc::clone(&ended));
    let reclaimed = Arc::new(AtomicUsize::new(0));
    let files = Arc::clone(&reclaimed);
    let reclaiming =
        tokio::task::spawn_blocking(move || reclaim_until(&reclaimed_vfs, &until, &files));
    let is_enough = Arc::new(AtomicBool::new(false));
    let programs = (0..PROGRAMS).map(|number| {
        let mut program = Program {
            vfs: Arc::clone(&vfs),
            random: Random(seed * PROGRAMS + number),
            number,
            workspace,
            scratch,
            content: BTreeMap::new(),
            names: BTreeMap::new(),
        };
        let is_enough = Arc::clone(&is_enough);
        tokio::spawn(async move {
            let mut steps = 0;
            while steps < STEPS || !is_enough.load(Ordering::SeqCst) {
                program.step().await;
                steps += 1;
            }
            program
        })
    });
    let programs: Vec<_> = programs.collect();
    let mut flushes = 0;
    while !programs.iter().all(tokio::task::JoinHandle::is_finished) {
        let snapshot = host.flush().await.unwrap();
        let stored = lab.files_of(&snapshot).await.unwrap();
        // Of the moment of the snapshot, so the second file is at most one write behind.
        let [first, second] = ["first", "second"].map(|name| number_in(&stored, name));
        let is_one_moment = first == second || first == second.checked_add(1).unwrap_or(1);
        assert!(is_one_moment, "{first} {second}");
        flushes += 1;
        let has_reclaimed = reclaimed.load(Ordering::SeqCst) >= RECLAIMED_MIN;
        is_enough.store(flushes >= FLUSHES_MIN && has_reclaimed, Ordering::SeqCst);
    }
    ended.store(true, Ordering::SeqCst);
    counting.await.unwrap();
    reclaiming.await.unwrap();

    let snapshot = host.flush().await.unwrap();
    let mut expected = lab.files_of(&snapshot).await.unwrap();
    expected.retain(|name, _| !name.contains('-'));
    for program in programs {
        let program = program.await.unwrap();
        for (name, ino) in &program.names {
            program.check(*ino).await;
            expected.insert(name.clone(), program.content[ino].clone());
        }
    }
    let committed = lab.files_of(&snapshot).await.unwrap();
    let is_complete = committed == expected;
    assert!(is_complete, "the last snapshot differs");
    drop(vfs);
    host.crash().await;
    host.start().await;
    host.hold(false).await;
    for (name, bytes) in &expected {
        let read = host.read(&format!("agent-1/{name}")).await;
        assert!(read.as_ref() == Some(bytes), "{name}");
    }
    host.stop().await;
}
