//! What `kleya-node-aws` asks of KMS, IAM, S3 and STS for a setup, and what is there afterwards:
//! after a second run, after a failure at each step, and after two runs at once.

#![allow(missing_docs, clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod buckets;
mod fake;
mod launch;
mod races;
mod removals;
mod runs;
mod spaces;
mod world;
