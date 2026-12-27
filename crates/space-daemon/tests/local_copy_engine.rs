//! Local copies on real files: what programs change is in the store after a pass, nothing leaves
//! the store that the disk still has, and nothing leaves the disk that the store does not have.

#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#![allow(clippy::missing_panics_doc, missing_docs)]

mod disk_support;
mod local_copy_support;

#[path = "local_copy/any_order.rs"]
mod any_order;
#[path = "local_copy/bringing.rs"]
mod bringing;
#[path = "local_copy/changes.rs"]
mod changes;
#[path = "local_copy/crashes.rs"]
mod crashes;
#[path = "local_copy/ending.rs"]
mod ending;
#[path = "local_copy/git.rs"]
mod git;
#[path = "local_copy/large.rs"]
mod large;
#[path = "local_copy/losing.rs"]
mod losing;
#[path = "local_copy/placing.rs"]
mod placing;
#[path = "local_copy/recovering.rs"]
mod recovering;
#[path = "local_copy/volumes.rs"]
mod volumes;
