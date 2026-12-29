//! A model of the page cache: a program writes to a file, also through a mapping, while the daemon
//! settles it. After that every write has to show in the attributes.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#![allow(dead_code)] // The support module serves other tests too.

mod shared_support;

use shared_support::{for_seeds, Random};
use space_core::local_copy::{clock_has_moved, is_settled, DiskKind, DiskState, DiskTime};
use std::cell::Cell;

/// A file of two pages, so that a reading can mix two moments.
struct File {
    pages: [u64; 2],
    /// Whether a mapping can write to the page without a fault, which would change the times.
    is_open: [bool; 2],
    ctime: i64,
    /// The clock of the file system moves in ticks. All writes of one tick get the same time.
    clock: i64,
    writes: u64,
}

const fn time(seconds: i64) -> DiskTime {
    DiskTime { seconds, nanos: 0 }
}

impl File {
    const fn new() -> Self {
        Self {
            pages: [0; 2],
            is_open: [false; 2],
            ctime: 0,
            clock: 0,
            writes: 0,
        }
    }

    const fn state(&self) -> DiskState {
        DiskState {
            ino: 1,
            kind: DiskKind::File,
            mode: 0o644,
            size: 8_192,
            mtime: time(self.ctime),
            ctime: time(self.ctime),
        }
    }

    /// The kernel writes the pages to the disk and makes them read-only.
    fn write_back(&mut self) {
        self.is_open = [false; 2];
    }

    /// Whatever happens between two steps of the daemon.
    fn go_on(&mut self, random: &mut Random) {
        for _ in 0..random.below(3) {
            let page = random.below(2);
            match random.below(8) {
                0 | 1 => self.clock += 1,
                2 => self.write_back(),
                3 => {
                    self.ctime = self.clock;
                    self.write(page);
                }
                _ => {
                    if !self.is_open[page] {
                        (self.is_open[page], self.ctime) = (true, self.clock);
                    }
                    self.write(page);
                }
            }
        }
    }

    fn write(&mut self, page: usize) {
        self.writes += 1;
        self.pages[page] = self.writes;
    }
}

/// Which step of settling is left out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Without {
    Nothing,
    NotedTime,
    Clock,
    WriteBack,
}

/// Settle a file in the documented order. Returns its attributes and its content if it is settled.
fn settle(file: &mut File, random: &mut Random, without: Without) -> Option<(DiskState, [u64; 2])> {
    let noted = file.state().ctime;
    file.go_on(random);
    while without != Without::Clock && !clock_has_moved(time(file.clock), [noted]) {
        file.clock += 1;
        file.go_on(random);
    }
    if without != Without::WriteBack {
        file.write_back();
    }
    file.go_on(random);
    let before = file.state();
    file.go_on(random);
    let first = file.pages[0];
    file.go_on(random);
    let content = [first, file.pages[1]];
    file.go_on(random);
    let noted = if without == Without::NotedTime {
        before.ctime
    } else {
        noted
    };
    is_settled(noted, &before, &file.state()).then_some((before, content))
}

/// How many files were settled, and how many had another content later with the same attributes.
fn settled_and_missed(without: Without) -> (u32, u32) {
    let (settled, missed) = (Cell::new(0), Cell::new(0));
    for_seeds(20_000, |seed| {
        let (mut random, mut file) = (Random(seed), File::new());
        for _ in 0..4 {
            file.go_on(&mut random);
        }
        let Some((state, content)) = settle(&mut file, &mut random, without) else {
            return;
        };
        settled.set(settled.get() + 1);
        for _ in 0..8 {
            if file.state() == state && file.pages != content {
                missed.set(missed.get() + 1);
                return;
            }
            file.go_on(&mut random);
        }
    });
    (settled.get(), missed.get())
}

#[test]
fn no_write_to_a_settled_file_is_missed() {
    let (settled, missed) = settled_and_missed(Without::Nothing);
    assert!(settled > 500, "{settled}");
    assert_eq!(missed, 0);
}

/// Without any one of its steps the model finds writes that nobody would see.
#[test]
fn every_step_of_settling_is_needed() {
    for without in [Without::NotedTime, Without::Clock, Without::WriteBack] {
        let (settled, missed) = settled_and_missed(without);
        assert!(missed > 10, "{without:?}: {missed} of {settled}");
    }
}
