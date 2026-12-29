//! Standalone AWS EC2 compute provider plugin (`kleya-node-aws`) speaking
//! line-delimited UTF-8 JSON-RPC (`node-provider/v1`) over stdin/stdout.
//!
//! Legacy SSH launch templates and EC2 keypair management are deliberately absent.

#![allow(clippy::module_name_repetitions)]

pub mod architecture;
pub mod backend;
pub mod bootstrap;
pub mod client;
pub mod config;
pub mod ec2;
pub mod enrollment;
pub mod error;
pub mod identity;
pub mod limits;
pub mod mapping;
mod patience;
pub mod purchase;
mod refusal;
pub mod rpc;
mod run_request;
pub mod setup;
mod spot;

pub use error::{AwsPluginError, Result};
