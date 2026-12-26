//! What `kleya-node-aws` asks of KMS, IAM and STS for a setup, and what is there afterwards:
//! after a second run, after a failure at each step, and after two runs at once.

#![allow(missing_docs, clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod fake;
mod launch;
mod races;
mod runs;
mod world;
