//! A program that does anything in any order while passes run.

use super::local_copy_support::{dev, disk_dir, workspace, Copy, Stored};
use space_core::local_copy::PassPurpose;
use std::{
    fs,
    os::unix::fs::{symlink, PermissionsExt},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
    time::Duration,
};

/// A sequence that looks random and is the same every time.
struct Dice(u64);

impl Dice {
    fn roll(&mut self, sides: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % sides
    }

    /// One of a few paths, so that they often meet.
    fn path(&mut self) -> PathBuf {
        let tree = ["ws/dev", "ws/other"][usize::from(self.roll(4) == 0)];
        let names = ["a", "b", "c"].map(PathBuf::from);
        let mut path = PathBuf::from(tree);
        for _ in 0..=self.roll(3) {
            path.push(&names[usize::try_from(self.roll(3)).unwrap()]);
        }
        path
    }

    /// Do something. That it fails is as good as any other change.
    fn act(&mut self, root: &std::path::Path, outside: &std::path::Path, number: u64) {
        let (one, two) = (root.join(self.path()), root.join(self.path()));
        // The way out may be a link of an earlier step. Then the program itself writes there.
        let leads_out = |path: &std::path::Path| {
            let above = path.parent().unwrap();
            !above
                .canonicalize()
                .is_ok_and(|above| above.starts_with(root))
        };
        if leads_out(&one) || leads_out(&two) {
            return drop(fs::create_dir_all(&one));
        }
        let is_link = one.is_symlink();
        let _ = match self.roll(12) {
            0..=2 if !is_link => fs::write(&one, number.to_string()),
            3 | 4 => fs::create_dir_all(&one),
            5..=7 => fs::rename(&one, &two),
            8 => fs::remove_file(&one),
            9 if !is_link => fs::remove_dir_all(&one),
            10 => symlink(outside, &one),
            _ if !is_link => {
                let mode = if self.roll(2) == 0 { 0o755 } else { 0o700 };
                fs::set_permissions(&one, fs::Permissions::from_mode(mode))
            }
            _ => Ok(()),
        };
    }
}

fn passes_beside_a_program_that_does_anything(seed: u64) {
    let dir = disk_dir();
    let mut copy = Copy::with_repository(dir.path());
    let other = workspace("other");
    copy.place(&other).unwrap();
    let outside = dir.path().join("outside");
    fs::create_dir(&outside).unwrap();
    for name in ["a", "b", "c"] {
        fs::write(outside.join(name), "outside").unwrap();
    }
    let is_done = Arc::new(AtomicBool::new(false));
    let program = thread::spawn({
        let (is_done, root) = (Arc::clone(&is_done), copy.record.path.clone());
        let outside = outside.clone();
        move || {
            let (mut dice, mut number) = (Dice(seed), 0);
            while !is_done.load(Ordering::SeqCst) {
                number += 1;
                dice.act(&root, &outside, number);
                if number % 8 == 0 {
                    thread::sleep(Duration::from_micros(200));
                }
            }
        }
    });
    for pass in 0..40 {
        let purpose = [PassPurpose::Awaited, PassPurpose::Background][pass % 2];
        copy.try_pass(purpose).unwrap();
        let stored = copy.stored(&dev()).into_values();
        let mut stored = stored.chain(copy.stored(&other).into_values());
        assert!(!stored.any(|file| file == Stored::text("outside")));
    }
    is_done.store(true, Ordering::SeqCst);
    program.join().unwrap();
    copy.settled_pass();
    copy.assert_same();
    for tree in [other, dev()] {
        assert_eq!(copy.end(&tree), [""; 0], "{seed}");
    }
    for name in ["a", "b", "c"] {
        assert_eq!(fs::read(outside.join(name)).unwrap(), b"outside");
    }
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 3);
}

/// No pass fails, nothing outside of the copy is read or changed, and once the program rests, the
/// store has what the disk has.
#[test]
fn whatever_a_program_does_the_store_follows() {
    let seeds = std::env::var("KLEYA_COPY_TEST_SEEDS").map_or(4, |n| n.parse().unwrap());
    for seed in 1..=seeds {
        passes_beside_a_program_that_does_anything(seed * 0x9E37_79B9);
    }
}
