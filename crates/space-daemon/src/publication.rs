//! Publishes what all hosts share to the roots of the shared slices, and applies what others have
//! published there.
//!
//! Hosts write at the same time. Each one merges its own changes into what is stored and replaces
//! a root only if nobody else was faster. What it knows about the last common state is in the
//! local store, changed in the same transactions as the files, so that a pass can stop anywhere
//! and the next one continues.
//!
//! Nothing here locks the state of the daemon, and no lock of the local store is held while the
//! bucket, Git or `jj` is asked: they may need answers of the mount that this daemon serves.

mod bases;
mod coord;
mod heads;
mod listed;
mod local;
mod names;
mod pass;
mod paths;
mod slice;
mod union;

pub use bases::{
    has_shared_config, put_scope, scope, CoordBases, CoordRefs, SharedNames, UnionBases,
};
pub use coord::CoordOutcome;
pub use local::LocalShared;
pub use names::{NameChange, NameStep};
pub use pass::{Memory, PassReport};
pub use slice::{
    forget_adopted, is_conflict, CoordTurn, Place, Progress, SliceCache, SliceJob, StoredSlice,
};
pub use union::UnionOutcome;
