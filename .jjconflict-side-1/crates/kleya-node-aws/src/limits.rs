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
/// Wait for a new role or instance profile to be visible to the rest of AWS, in seconds.
pub const IAM_PROPAGATION_SECONDS_MAX: u64 = 60;
/// Wait for a new security group to be shown, in seconds.
pub const SECURITY_GROUP_VISIBLE_SECONDS_MAX: u64 = 30;
/// Days until KMS deletes a key that kleya gives up. It can be saved until then.
pub const KMS_DELETION_WINDOW_DAYS: i32 = 30;
/// Most customer keys that KMS allows in one account and region.
pub const KMS_KEYS_MAX: usize = 100_000;
/// Days until S3 deletes the parts of an upload that nobody finished.
pub const MULTIPART_ABORT_DAYS: i32 = 7;
/// Days for which an object of a Space can be restored after something replaced or deleted it.
pub const SPACE_VERSION_DAYS: i32 = 14;
/// Minutes that S3 can take to turn versioning on everywhere. Until then it can answer `404` for
/// an object that was just written.
pub const VERSIONING_PROPAGATION_MINUTES: u32 = 15;
/// Most characters without white space that IAM allows in all inline policies of a role.
pub const ROLE_INLINE_POLICY_CHARS_MAX: usize = 10_240;
/// Entries that one page of a list of EC2 has at most, which is what EC2 allows.
pub const EC2_PAGE_ITEMS_MAX: i32 = 1_000;
/// Most Nodes that a refused teardown names. The rest is counted.
pub const NODES_NAMED_MAX: usize = 8;

const _: () = assert!(SECURITY_GROUP_VISIBLE_SECONDS_MAX <= IAM_PROPAGATION_SECONDS_MAX);
// What KMS accepts.
const _: () = assert!(KMS_DELETION_WINDOW_DAYS >= 7 && KMS_DELETION_WINDOW_DAYS <= 30);
