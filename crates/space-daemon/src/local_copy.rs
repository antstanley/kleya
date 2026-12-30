//! A Space as ordinary files on the disk of a host that cannot mount.
//!
//! The files and the encrypted local store are kept in step. Everything else, such as flushes and
//! leases, works from the store, as under a mount. What may be taken over and what may be deleted
//! is decided in [`space_core::local_copy`]; this module reads and writes the files.
//!
//! All of it blocks, so it runs beside the tasks of the daemon.

pub mod close;
pub mod disk;
pub mod end;
pub mod keeper;
pub mod listing;
pub mod names;
pub mod objects;
pub mod pass;
pub mod place;
pub mod reading;
pub mod record;
pub mod recover;
pub mod refs;
pub mod settle;
