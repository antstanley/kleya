//! `space-nfs`: pure-Rust (`unsafe_code = "forbid"`) single-port `MOUNTv3` + `NFSv3`
//! loopback server over `127.0.0.1`, backed by `k_local`-encrypted `redb` metadata,
//! `64 KiB` AEAD-sealed local upper extents, and an encrypted `NVMe` chunk LRU cache.

#![allow(
    clippy::missing_errors_doc,
    clippy::missing_panics_doc,
    clippy::module_name_repetitions
)]

pub mod mount;
pub mod proto;
pub mod rpc;
pub mod server;
pub mod storage;
pub mod vfs;
pub mod xdr;

pub use mount::{linux_mount_args, macos_mount_args, mount_space, unmount_space};
pub use server::{NfsServer, NfsServerHandle};
pub use storage::EncryptedLocalStore;
pub use vfs::{ChunkHydrator, ColdReadPolicy, OfflineChunkHydrator, SpaceVfs};
