//! `space-nfs`: pure-Rust (`unsafe_code = "forbid"`) `MOUNTv3` + `NFSv3` server for one local
//! mount, readable only by the user who runs it, backed by `k_local`-encrypted `redb` metadata,
//! `64 KiB` AEAD-sealed local upper extents, and an encrypted `NVMe` chunk LRU cache.
//!
//! It listens on `127.0.0.1` on Linux and on a Unix socket on macOS.

#![allow(
    clippy::missing_errors_doc,
    clippy::missing_panics_doc,
    clippy::module_name_repetitions
)]

pub mod access;
mod cache;
pub mod claims;
pub mod crash;
mod dispatch;
pub mod flights;
mod gate;
pub mod inode_locks;
pub mod limits;
mod listener;
pub mod mount;
pub mod names;
pub mod peer;
pub mod proto;
mod readahead;
mod refused;
mod reserve;
pub mod rpc;
pub mod server;
mod siblings;
mod stability;
pub mod storage;
mod tasks;
pub mod vfs;
mod volume;
pub mod xdr;

pub use cache::{CacheStats, ChunkOrigin};
pub use claims::{ClaimEdit, ClaimFile, ClaimMode, ClaimRefusal, DirChange, SharedClaims};
pub use crash::{crash_point, full_disk_point};
pub use flights::{
    Changes, ChunkFlights, ChunkHydrator, ColdReadPolicy, FetchIntent, OfflineChunkHydrator, Rider,
    Unavailable,
};
pub use gate::{LeaseGate, Writes};
pub use inode_locks::{ExclusiveInodeLock, InodeLocks, LongWait, SharedInodeLock};
pub use listener::{NfsAddress, NfsEndpoint};
pub use mount::{
    force_unmount_space, is_space_left_mounted, is_space_mounted, linux_mount_args,
    locate_mountpoint, macos_mount_args, mount_space, prepare_mountpoint, try_mounting,
    unmount_space, MountRequest, OwnMount, StuckMount,
};
pub use names::{CheckedCall, Decided, NameAt, NameCall, NamePaths, NameReply, NameStore};
pub use refused::{Answered, RefusedFiles};
pub use server::{NfsServer, NfsServerHandle};
pub use storage::{DiskTree, EncryptedLocalStore, OnDisk, Room, StoreTx, SyncStats};
pub use tasks::beside_tasks;
pub use vfs::{
    Capture, Carrier, DiskContent, DiskFile, EditTimes, FlushedFile, HeldFile, Kept, NewFile,
    NewObject, OnDiskAs, Reclaimed, RemoteFile, Returned, SharedChange, SpaceVfs, Staged,
    StoredFile, TakeOver, TakenOver, UnflushedContent, Unreported, WrittenFile, QUARANTINE_PATH,
};
pub use volume::{is_out_of_space, measure_volume, VolumeSpace};
