//! Named bounds of `kleya-node-aws`. Those that both ends of `node-provider/v1` need are in
//! `node-core`.

use node_core::NODE_DISK_GIB_MAX;

/// Root disk of a Node whose launch and configuration name no size, in GiB. It holds a Rust
/// workspace with its build output.
pub const DISK_GIB_DEFAULT: u32 = 100;
/// Smallest root disk of an EC2 Node, in GiB: the size of the Amazon Linux 2023 image.
pub const EC2_DISK_GIB_MIN: u32 = 8;
/// Largest root disk of an EC2 Node, in GiB: what a volume of every general purpose type holds,
/// also where `gp3` ends at 16 TiB.
pub const EC2_DISK_GIB_MAX: u32 = 16_384;
/// Age of an instance, in seconds, from which a spot request that EC2 does not know is gone and
/// not merely too new to be shown.
pub const SPOT_REQUEST_VISIBLE_SECONDS: i64 = 300;

const _: () = assert!(EC2_DISK_GIB_MIN < DISK_GIB_DEFAULT);
const _: () = assert!(DISK_GIB_DEFAULT < EC2_DISK_GIB_MAX);
const _: () = assert!(EC2_DISK_GIB_MAX <= NODE_DISK_GIB_MAX);
