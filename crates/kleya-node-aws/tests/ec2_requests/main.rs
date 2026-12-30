//! What `kleya-node-aws` asks of EC2 for a launch and a termination, and what each failure
//! between two calls leaves behind.

#![allow(missing_docs, clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod absent;
mod architecture;
mod fake;
mod launch;
mod list;
mod terminate;
mod wait;
