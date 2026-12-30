//! Which files lack a write that the server has refused.
//!
//! A program gets the answer to a write from the memory of the system. If the server refuses the
//! data later, the system says only that something was refused, once, and to whoever asks first.
//! So the server keeps the file and the reason. Files are known by their inode number here, and
//! [`crate::SpaceVfs`] knows the path that each has now.

use crate::proto::NfsStat3;
use space_core::{
    limits::{REFUSED_WRITES_MAX, REFUSED_WRITE_LOG_SECONDS},
    model::RefusedWriteReason,
};
use std::{
    collections::BTreeMap,
    sync::{Mutex, MutexGuard, PoisonError},
};

const LOG_PAUSE_NS: u64 = REFUSED_WRITE_LOG_SECONDS * 1_000_000_000;

/// What a write that ended with `stat` lacks, if its file can lack something by that.
pub(crate) const fn reason_of(stat: NfsStat3) -> Option<RefusedWriteReason> {
    match stat {
        NfsStat3::RoFs | NfsStat3::Acces => Some(RefusedWriteReason::ReadOnly),
        NfsStat3::NoSpc => Some(RefusedWriteReason::NoSpace),
        NfsStat3::FBig => Some(RefusedWriteReason::TooLarge),
        NfsStat3::Io => Some(RefusedWriteReason::Failed),
        _ => None,
    }
}

/// How many writes to a file were refused, and which of them a command has reported.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Refusals {
    pub(crate) count: u64,
    /// Number of the last one among all refusals of the Space, which begin at 1. A file that is
    /// forgotten and refused anew has a higher one, so an earlier report is not about it.
    pub(crate) last: u64,
    /// The highest such number that a command has reported.
    pub(crate) reported: u64,
}

impl Refusals {
    pub(crate) const fn is_unreported(self) -> bool {
        self.reported < self.last
    }

    const fn add(&mut self, number: u64) {
        assert!(self.last < number);
        self.count = self.count.saturating_add(1);
        self.last = number;
    }
}

/// What is kept of one file.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Entry {
    pub(crate) reason: RefusedWriteReason,
    pub(crate) refusals: Refusals,
    pub(crate) first_ns: u64,
    pub(crate) last_ns: u64,
    logged_ns: u64,
}

#[derive(Debug, Default)]
struct Files {
    entries: BTreeMap<u64, Entry>,
    /// Files for which there was no place. Only their number is said.
    counted: BTreeMap<u64, Refusals>,
    /// How many writes were refused, also those that leave nothing out.
    refused: u64,
    /// How many of them there were when the system last said that one was refused.
    explained: u64,
}

impl Files {
    /// Count a refusal. Returns its number.
    const fn count(&mut self) -> u64 {
        self.refused += 1;
        self.refused
    }
}

/// The files with an entry, and those that are only counted.
pub(crate) type Kept = (Vec<(u64, Entry)>, Vec<(u64, Refusals)>);

/// The files of one Space that lack a refused write.
#[derive(Debug, Default)]
pub struct RefusedFiles {
    files: Mutex<Files>,
}

impl RefusedFiles {
    fn lock(&self) -> MutexGuard<'_, Files> {
        self.files.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Note a refused write to the file `ino`. Returns how many there were if that is to be
    /// logged.
    pub(crate) fn note(&self, ino: u64, reason: RefusedWriteReason, now_ns: u64) -> Option<u64> {
        let mut files = self.lock();
        let number = files.count();
        let mut refusals = files.counted.remove(&ino).unwrap_or_default();
        let has_place = files.entries.len() < REFUSED_WRITES_MAX;
        if !has_place && !files.entries.contains_key(&ino) {
            refusals.add(number);
            files.counted.insert(ino, refusals);
            // Without an entry nothing says when it was logged last.
            return (refusals.count == 1).then_some(1);
        }
        let is_new = !files.entries.contains_key(&ino);
        let entry = files.entries.entry(ino).or_insert(Entry {
            reason,
            refusals,
            first_ns: now_ns,
            last_ns: now_ns,
            logged_ns: now_ns,
        });
        entry.reason = reason;
        entry.refusals.add(number);
        entry.last_ns = entry.last_ns.max(now_ns);
        let is_due = is_new || now_ns.saturating_sub(entry.logged_ns) >= LOG_PAUSE_NS;
        if is_due {
            entry.logged_ns = now_ns;
        }
        let count = entry.refusals.count;
        assert!(files.entries.len() <= REFUSED_WRITES_MAX);
        is_due.then_some(count)
    }

    /// Note a write that failed although nothing is missing in a file that anybody can read.
    pub(crate) fn note_harmless(&self) {
        self.lock().count();
    }

    /// Forget these files: they are gone, or were emptied, so nothing is missing in them any more.
    pub(crate) fn forget(&self, files: impl IntoIterator<Item = u64>) {
        let mut kept = self.lock();
        for ino in files {
            kept.entries.remove(&ino);
            kept.counted.remove(&ino);
        }
    }

    /// How many refusals the system has spoken of. Whoever has it write back asks for this first,
    /// and passes it to [`Self::explains`].
    #[must_use]
    pub fn explained(&self) -> u64 {
        self.lock().explained
    }

    /// The system has said that something was refused. Returns whether the server has refused a
    /// write of which the system had not spoken `before` that question. Linux tells everybody who
    /// had begun to ask by then, so one refusal can explain several answers.
    #[must_use]
    pub fn explains(&self, before: u64) -> bool {
        let mut files = self.lock();
        assert!(before <= files.explained && files.explained <= files.refused);
        files.explained = files.refused;
        files.refused > before
    }

    /// Note that a command has reported the refused writes of each of these files up to the one
    /// with that number.
    pub(crate) fn mark_reported(&self, reported: &[(u64, u64)]) {
        let mut files = self.lock();
        for (ino, last) in reported {
            let entry = files.entries.get_mut(ino).map(|entry| &mut entry.refusals);
            let refusals = match entry {
                Some(refusals) => Some(refusals),
                None => files.counted.get_mut(ino),
            };
            if let Some(refusals) = refusals {
                refusals.reported = refusals.reported.max(*last);
            }
        }
    }

    /// The files with an entry, the one that was refused last first, and those that are only
    /// counted.
    pub(crate) fn all(&self) -> Kept {
        let files = self.lock();
        let mut entries: Vec<_> = files.entries.iter().map(|(i, e)| (*i, *e)).collect();
        let counted = files.counted.iter().map(|(i, r)| (*i, *r)).collect();
        entries.sort_unstable_by_key(|(ino, entry)| std::cmp::Reverse((entry.last_ns, *ino)));
        (entries, counted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REASON: RefusedWriteReason = RefusedWriteReason::NoSpace;

    #[test]
    fn only_some_refusals_leave_something_out() {
        for (stat, reason) in [
            (NfsStat3::RoFs, Some(RefusedWriteReason::ReadOnly)),
            (NfsStat3::Acces, Some(RefusedWriteReason::ReadOnly)),
            (NfsStat3::NoSpc, Some(RefusedWriteReason::NoSpace)),
            (NfsStat3::FBig, Some(RefusedWriteReason::TooLarge)),
            (NfsStat3::Io, Some(RefusedWriteReason::Failed)),
            // The file is gone, or the system repeats the write.
            (NfsStat3::Stale, None),
            (NfsStat3::Jukebox, None),
        ] {
            assert_eq!(reason_of(stat), reason, "{stat:?}");
        }
    }

    #[test]
    fn a_file_is_logged_at_first_and_then_once_in_a_while() {
        let files = RefusedFiles::default();
        let start = 5_000_000_000;
        let pause = std::time::Duration::from_secs(REFUSED_WRITE_LOG_SECONDS);
        assert_eq!(u128::from(LOG_PAUSE_NS), pause.as_nanos());
        assert_eq!(files.note(7, REASON, start), Some(1));
        assert_eq!(files.note(7, REASON, start + LOG_PAUSE_NS - 1), None);
        assert_eq!(files.note(8, REASON, start + 1), Some(1), "another file");
        assert_eq!(files.note(7, REASON, start + LOG_PAUSE_NS), Some(3));
        assert_eq!(files.note(7, REASON, start + LOG_PAUSE_NS + 1), None);
        let (entries, _) = files.all();
        assert_eq!(entries[0].0, 7, "the latest comes first");
        assert_eq!(entries[0].1.first_ns, start);
        assert_eq!(entries[0].1.last_ns, start + LOG_PAUSE_NS + 1);
    }

    #[test]
    fn files_beyond_the_limit_are_counted_until_there_is_a_place() {
        let files = RefusedFiles::default();
        let max = REFUSED_WRITES_MAX as u64;
        for ino in 0..max - 1 {
            files.note(ino, REASON, ino);
        }
        assert_eq!(
            (files.all().0.len() as u64, files.all().1.len()),
            (max - 1, 0)
        );
        files.note(max - 1, REASON, max);
        assert_eq!((files.all().0.len() as u64, files.all().1.len()), (max, 0));
        assert_eq!(files.note(max, REASON, max + 1), Some(1));
        assert_eq!(files.note(max, REASON, max + 2), None, "counted once");
        let (entries, counted) = files.all();
        assert_eq!(entries.len() as u64, max);
        let expected = Refusals {
            count: 2,
            last: max + 2,
            reported: 0,
        };
        assert_eq!(counted, [(max, expected)]);
        files.mark_reported(&[(max, max + 2)]);

        // One that has an entry already keeps it.
        files.note(0, REASON, max + 3);
        assert_eq!(files.all().1.len(), 1);
        files.forget([0]);
        files.note(max, REASON, max + 4);
        let (entries, counted) = files.all();
        assert_eq!(counted.len(), 0);
        let refusals = entries
            .iter()
            .find(|(ino, _)| *ino == max)
            .unwrap()
            .1
            .refusals;
        assert_eq!((refusals.count, refusals.reported), (3, max + 2));
        assert!(refusals.is_unreported());
        files.forget(0..=max);
        assert_eq!(files.all().0.len(), 0);
    }

    #[test]
    fn a_report_does_not_cover_what_is_refused_later() {
        let files = RefusedFiles::default();
        files.note(7, REASON, 1);
        let seen = files.all().0[0].1.refusals.last;
        files.note(7, RefusedWriteReason::ReadOnly, 2);
        files.mark_reported(&[(7, seen), (9, 1)]);
        let entry = files.all().0[0].1;
        assert!(entry.refusals.is_unreported());
        assert_eq!(
            entry.reason,
            RefusedWriteReason::ReadOnly,
            "of the last one"
        );
        files.mark_reported(&[(7, 2)]);
        // An older report that comes late takes nothing back.
        files.mark_reported(&[(7, 1)]);
        assert!(!files.all().0[0].1.refusals.is_unreported());
    }

    #[test]
    fn what_was_refused_explains_one_answer_of_the_system() {
        let files = RefusedFiles::default();
        let asked = || files.explains(files.explained());
        assert!(!asked());
        files.note_harmless();
        assert!(asked());
        files.note(7, REASON, 1);
        files.forget([7]);
        assert!(asked());
        assert!(!asked());
    }

    #[test]
    fn everybody_who_asked_before_the_first_answer_has_it_explained() {
        let files = RefusedFiles::default();
        let (first, second) = (files.explained(), files.explained());
        files.note(7, REASON, 1);
        assert!(files.explains(first));
        let third = files.explained();
        assert!(files.explains(second));
        assert!(!files.explains(third));
    }

    /// A file is forgotten and refused anew while a command writes its message.
    #[test]
    fn a_late_report_is_not_about_a_file_that_was_repaired_and_refused_again() {
        let files = RefusedFiles::default();
        for now in 1..=5 {
            files.note(7, REASON, now);
        }
        let seen = files.all().0[0].1.refusals.last;
        files.forget([7]);
        files.note(7, REASON, 6);
        files.mark_reported(&[(7, seen)]);
        assert!(files.all().0[0].1.refusals.is_unreported());
    }
}
