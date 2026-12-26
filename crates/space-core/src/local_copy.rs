//! Decisions about a local copy: the files of a Space on the disk of a host that cannot mount.
//!
//! Passes compare the disk with the local store and take over what programs have changed. Nothing
//! here reads or writes anything. All of it serves one rule: a file that a program has written is
//! never lost, so the store gives up a name only when it is proven that the disk has neither the
//! name nor the file under another one.

mod compare;
mod confirm;
mod disk;
mod pace;
mod pass;
mod problems;
mod rules;
mod steady;
mod tree;

pub use compare::{compare, git_state_change, Change, Comparison, GitStateChange, PassPurpose};
pub use confirm::{confirm_dirs, confirm_removals, ConfirmedDirs, IntoFile, Removals};
pub use disk::{DiskKind, DiskState, DiskTime, Found, Listing, Noted, NotedFiles};
pub use pace::{is_settling_due, may_read_again, pass_gap};
pub use pass::{FlushGate, PassOrder, PassStep, StepEnd};
pub use problems::{CopyProblem, CopyProblemReason, CopyProblems};
pub use rules::{Part, TreeRules};
pub use steady::{after_reading, clock_has_moved, is_settled, AfterReading};
pub use tree::{check_tree, TreePlaces, TreeState, TreeStep};
