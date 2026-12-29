//! What the operating system's own NFS client does when replies come late, in another order, or
//! ask it to try again.
//!
//! Each check runs with few operations in every test run, and with enough of them to judge its
//! limits as an ignored test. All of them print what they measured. See `support/kernel.rs` for
//! what they need.
#![cfg(any(target_os = "linux", target_os = "macos"))]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::print_stdout,
    clippy::print_stderr
)]

mod support;

use space_core::limits::COLD_READ_TIMEOUT_SECONDS;
use space_nfs::proto::nfs_proc;
use std::{
    collections::{HashMap, HashSet},
    fs::{File, OpenOptions},
    io::Write,
    os::unix::fs::FileExt,
    path::Path,
    process::Stdio,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use support::scripted::{in_threads, percentile, Action, Scripted};
use tokio::{process::Command, sync::watch};

/// Bytes that a reader asks for at once.
const BLOCK_BYTES: usize = 64 * 1024;
/// Tells the reader's process what to do. See [`Reader`].
const READER_VARIABLE: &str = "KLEYA_TEST_READER";

/// Content of a file that no other place of any other file has.
fn block(file: usize, index: usize) -> Vec<u8> {
    let words = BLOCK_BYTES / 8;
    let start = ((file << 40) | (index * words)) as u64;
    let word = |at: usize| (start + at as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    (0..words).flat_map(|at| word(at).to_be_bytes()).collect()
}

fn content(file: usize, blocks: usize) -> Vec<u8> {
    (0..blocks).flat_map(|index| block(file, index)).collect()
}

/// A process that reads blocks of one file and checks what it gets.
///
/// No block is read twice, because the kernel would answer from its cache.
struct Reader<'a> {
    path: &'a Path,
    file: usize,
    first: usize,
    step: usize,
    count: usize,
}

impl Reader<'_> {
    /// Returns how long each `read` took.
    async fn run(self) -> Vec<Duration> {
        let task = format!(
            "{}\n{} {} {} {}",
            self.path.display(),
            self.file,
            self.first,
            self.step,
            self.count
        );
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", "reader_process", "--ignored", "--nocapture"])
            .env(READER_VARIABLE, task)
            .stdin(Stdio::null())
            .kill_on_drop(true);
        let output = tokio::time::timeout(support::kernel::STEP_LIMIT, command.output());
        let output = output.await.expect("a reader does not end").unwrap();
        let printed = support::kernel::text(&output.stdout);
        let errors = support::kernel::text(&output.stderr);
        assert!(output.status.success(), "{printed}\n{errors}");
        let times = printed
            .lines()
            .filter_map(|line| line.strip_prefix("read "));
        let times: Vec<_> = times
            .map(|micros| Duration::from_micros(micros.parse().unwrap()))
            .collect();
        assert_eq!(times.len(), self.count, "{printed}");
        times
    }
}

/// Not a test of its own: the other tests start it as a [`Reader`].
#[test]
#[ignore = "runs only as a process of the other tests"]
fn reader_process() {
    let Ok(task) = std::env::var(READER_VARIABLE) else {
        return;
    };
    let (path, numbers) = task.split_once('\n').unwrap();
    let numbers: Vec<usize> = numbers.split(' ').map(|n| n.parse().unwrap()).collect();
    let [number, first, step, count] = numbers[..] else {
        panic!("not a task: {task}");
    };
    let file = File::open(path).unwrap();
    // The first line of the output belongs to the test harness.
    println!();
    // Not in order, so that the kernel does not read ahead.
    assert_ne!(count % 5, 0);
    for index in (0..count).map(|at| first + (at * 5 + 3) % count * step) {
        let mut found = vec![0; BLOCK_BYTES];
        let started = Instant::now();
        let offset = (index * BLOCK_BYTES) as u64;
        file.read_exact_at(&mut found, offset).unwrap();
        println!("read {}", started.elapsed().as_micros());
        assert!(found == block(number, index), "wrong data in block {index}");
    }
}

/// Let `processes` read all `blocks` of a file, each those of one residue.
async fn read_together(path: &Path, file: usize, blocks: usize, processes: usize) -> Vec<Duration> {
    assert_eq!(blocks % processes, 0);
    let readers = (0..processes).map(|first| {
        let path = path.to_path_buf();
        tokio::spawn(async move {
            let reader = Reader {
                path: &path,
                file,
                first,
                step: processes,
                count: blocks / processes,
            };
            reader.run().await
        })
    });
    let mut times = Vec::new();
    for reader in readers.collect::<Vec<_>>() {
        times.extend(reader.await.unwrap());
    }
    assert_eq!(times.len(), blocks);
    times
}

fn show(what: &str, times: &mut [Duration]) -> Duration {
    let late = percentile(times, 99);
    println!(
        "{what}: {} samples, median {:?}, 99th percentile {late:?}, longest {:?}",
        times.len(),
        percentile(times, 50),
        percentile(times, 100)
    );
    late
}

/// Replies come in another order than their calls.
async fn replies_out_of_order(space: &Scripted, files: usize) {
    const BLOCKS: usize = 512;
    const PROCESSES: usize = 16;
    const DELAY_MAX_MICROS: u64 = 4_000;
    let random = Mutex::new(1_u64);
    space.play(move |_| {
        let mut random = random.lock().unwrap();
        *random = random
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        Action::After(Duration::from_micros((*random >> 33) % DELAY_MAX_MICROS))
    });
    let before = space.counts();
    for file in 1..=files {
        let name = format!("shuffled-{file}");
        space.put(&name, &content(file, BLOCKS)).await;
        read_together(&space.workspace.join(name), file, BLOCKS, PROCESSES).await;
    }
    let after = space.counts();
    println!(
        "replies out of order: {}, most calls outstanding: {}, connections: {}",
        after.reordered - before.reordered,
        after.outstanding_max,
        after.connections
    );
    assert_eq!(after.connections, before.connections, "a reconnect");
    assert!(after.outstanding_max > 8, "{after:?}");
    assert!(after.reordered - before.reordered >= files * BLOCKS / 2);
}

/// Other reads while the reply to one `READ` is held for three seconds or longer.
async fn reads_beside_a_held_one(space: &Scripted, blocks: usize) -> Duration {
    const HELD_FILE: usize = 1_000;
    const WARM_FILE: usize = 1_001;
    const HOLD: Duration = Duration::from_secs(3);
    let held = space.put("held", &content(HELD_FILE, 1)).await;
    space.put("warm", &content(WARM_FILE, blocks)).await;
    let (release, released) = watch::channel(false);
    let (reached, mut arrived) = watch::channel(false);
    space.play(move |call| {
        if call.proc_num == nfs_proc::READ && call.ino == held {
            reached.send_replace(true);
            return Action::Hold(released.clone());
        }
        Action::After(Duration::ZERO)
    });
    let connections = space.counts().connections;
    let path = space.workspace.join("held");
    let started = Instant::now();
    let slow = tokio::spawn(async move { read_together(&path, HELD_FILE, 1, 1).await });
    arrived.wait_for(|arrived| *arrived).await.unwrap();
    let warm = space.workspace.join("warm");
    let mut times = read_together(&warm, WARM_FILE, blocks, 4).await;
    let warm_took = started.elapsed();
    assert!(!slow.is_finished(), "the held read has ended");
    tokio::time::sleep(HOLD.saturating_sub(warm_took)).await;
    release.send_replace(true);
    let held_for = started.elapsed();
    assert!(slow.await.unwrap()[0] >= Duration::from_secs(1));
    println!("one READ was held for {held_for:?}; the others took {warm_took:?} in all");
    let late = show("warm reads beside it", &mut times);
    assert_eq!(space.counts().connections, connections, "a reconnect");
    late
}

/// Replies may overtake one another on one connection, and a slow one delays no other.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_client_accepts_replies_in_any_order() {
    let Some(space) = Scripted::mounted().await else {
        return;
    };
    replies_out_of_order(&space, 2).await;
    reads_beside_a_held_one(&space, 256).await;
    space.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "reads 1.4 GB to judge the 99th percentile; run it alone"]
async fn the_client_accepts_ten_thousand_replies_in_any_order() {
    let Some(space) = Scripted::mounted().await else {
        return;
    };
    let before = space.counts().reordered;
    while space.counts().reordered - before < 10_000 {
        replies_out_of_order(&space, 8).await;
    }
    let late = reads_beside_a_held_one(&space, 2_048).await;
    assert!(late <= Duration::from_millis(10), "{late:?}");
    space.finish().await;
}

/// When a call was first put off, and every time it came.
///
/// The key is the inode that the call names: its file, or the directory of a `CREATE`.
#[derive(Default)]
struct Arrivals(Mutex<HashMap<u64, Vec<Instant>>>);

impl Arrivals {
    /// Put the call off if it came first less than `window` ago.
    fn put_off(&self, ino: u64, window: Duration) -> Action {
        let mut arrivals = self.0.lock().unwrap();
        let times = arrivals.entry(ino).or_default();
        let now = Instant::now();
        times.push(now);
        if now - times[0] < window {
            Action::Jukebox
        } else {
            Action::After(Duration::ZERO)
        }
    }

    fn of(&self, ino: u64) -> Vec<Instant> {
        let arrivals = self.0.lock().unwrap();
        arrivals.get(&ino).cloned().unwrap_or_default()
    }
}

/// `operation` on one file for each thread, whose first call is put off for `window`.
///
/// Returns the 99th percentile of the time that an operation goes on after a repetition would
/// have succeeded.
async fn put_off(
    what: &str,
    (window, is_repeated): (Duration, bool),
    inos: Vec<u64>,
    arrivals: &Arrivals,
    operation: impl Fn(usize) + Send + Sync + 'static,
) -> Duration {
    let ends = in_threads(inos.len(), move |index| {
        operation(index);
        Instant::now()
    });
    let ends = ends.await;
    let (mut after, mut intervals) = (Vec::new(), Vec::new());
    for (ino, end) in inos.into_iter().zip(ends) {
        let times = arrivals.of(ino);
        assert!(
            times.len() > usize::from(is_repeated),
            "{what} was not put off"
        );
        after.push(end.saturating_duration_since(times[0] + window));
        intervals.extend(times.windows(2).map(|pair| pair[1] - pair[0]));
    }
    let how = if is_repeated { "put off" } else { "held" };
    let what = format!("{what} {how} for {window:?}");
    if !intervals.is_empty() {
        show(&format!("{what}, between repetitions"), &mut intervals);
    }
    show(&format!("{what}, until it ends"), &mut after)
}

/// Have `count` operations of each kind wait for `window`: by a reply that has them repeated if
/// `is_repeated`, or else by a reply that comes only then. None may fail.
async fn operations_wait(
    space: &Scripted,
    count: usize,
    (window, is_repeated): (Duration, bool),
) -> Duration {
    let label = format!("{}-{is_repeated}", window.as_millis());
    let (mut to_read, mut to_write, mut to_create) = (Vec::new(), Vec::new(), Vec::new());
    for index in 0..count {
        let name = format!("read-{label}-{index}");
        to_read.push(space.put(&name, &content(index, 1)).await);
        let name = format!("write-{label}-{index}");
        to_write.push(space.put(&name, b"old").await);
        // Linux locks a directory while it creates a file there, so each has its own.
        to_create.push(space.put_dir(&format!("create-{label}-{index}")));
    }
    // macOS writes the attributes of each new file to a second one. Its calls would wait as well,
    // one after another, although the test is about one call for each operation.
    let is_ours: HashSet<u64> = [&to_read, &to_write, &to_create]
        .into_iter()
        .flatten()
        .copied()
        .collect();
    let arrivals = Arc::new(Arrivals::default());
    let seen = Arc::clone(&arrivals);
    let kinds = [nfs_proc::READ, nfs_proc::WRITE, nfs_proc::CREATE];
    space.play(move |call| {
        if !kinds.contains(&call.proc_num) || !is_ours.contains(&call.ino) {
            return Action::After(Duration::ZERO);
        }
        match seen.put_off(call.ino, window) {
            Action::Jukebox if !is_repeated => Action::After(window),
            action => action,
        }
    });
    let wait = (window, is_repeated);
    let path = |kind: &'static str| {
        let (dir, label) = (space.workspace.clone(), label.clone());
        move |index: usize| dir.join(format!("{kind}-{label}-{index}"))
    };
    let (source, target, parent) = (path("read"), path("write"), path("create"));
    let connections = space.counts().connections;
    let (reads, writes, creates) = tokio::join!(
        put_off("READ", wait, to_read, &arrivals, move |index| {
            let mut found = vec![0; BLOCK_BYTES];
            let file = File::open(source(index)).unwrap();
            file.read_exact_at(&mut found, 0).unwrap();
            assert!(found == block(index, 0), "wrong data in file {index}");
        }),
        put_off("WRITE", wait, to_write, &arrivals, move |index| {
            let mut file = OpenOptions::new().write(true).open(target(index)).unwrap();
            file.write_all(b"new").unwrap();
            file.sync_all().unwrap();
        }),
        put_off("CREATE", wait, to_create, &arrivals, move |index| {
            File::create_new(parent(index).join("lock")).unwrap();
        }),
    );
    assert_eq!(space.counts().connections, connections, "a reconnect");
    for index in 0..count {
        let name = format!("ws/dev/write-{label}-{index}");
        let ino = space.vfs.lookup_rel_path(&name).unwrap().unwrap();
        assert_eq!(space.vfs.read(ino, 0, 8).await.unwrap().data, b"new");
    }
    reads.max(writes).max(creates)
}

/// `NFS3ERR_JUKEBOX` delays a program and does nothing else to it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_client_repeats_what_is_put_off() {
    let Some(space) = Scripted::mounted().await else {
        return;
    };
    for seconds in [5, 15] {
        operations_wait(&space, 8, (Duration::from_secs(seconds), true)).await;
    }
    space.finish().await;
}

/// A reply may take as long as the server ever waits for a chunk.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_client_waits_for_replies_that_are_held() {
    let Some(space) = Scripted::mounted().await else {
        return;
    };
    let window = Duration::from_secs(COLD_READ_TIMEOUT_SECONDS);
    let late = operations_wait(&space, 8, (window, false)).await;
    // Far more than a reply needs, and less than any interval of repetition would add.
    assert!(late <= Duration::from_secs(10), "{late:?}");
    space.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "puts off 1,800 operations to judge the 99th percentile; run it alone"]
async fn the_client_repeats_three_hundred_operations_of_each_kind() {
    let Some(space) = Scripted::mounted().await else {
        return;
    };
    for seconds in [5, 15] {
        let late = operations_wait(&space, 300, (Duration::from_secs(seconds), true)).await;
        // Apple's client doubles its interval with each repetition, which is why the server
        // holds the replies to it instead.
        let is_prompt = late <= Duration::from_secs(10);
        assert!(is_prompt || cfg!(target_os = "macos"), "{late:?}");
    }
    space.finish().await;
}
