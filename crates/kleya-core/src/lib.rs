//! kleya-core: domain types, ports, and command orchestration.
//!
//! This crate is free of I/O and provider SDKs. Adapters live in sibling crates.

#![allow(
    clippy::missing_errors_doc,
    clippy::missing_panics_doc,
    clippy::module_name_repetitions,
    clippy::non_std_lazy_statics
)]

pub mod bootstrap;
pub mod commands;
pub mod config;
pub mod credentials;
pub mod error;
pub mod forward;
pub mod json_envelope;
pub mod limits;
pub mod model;
pub mod parsed_config;
pub mod ports;
pub mod remote;
pub mod sources;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
pub mod util;

pub use config::{CapabilitiesCfg, Config};
pub use error::{Error, Result};
pub use json_envelope::JsonList;
pub use model::primitives::{
    AlpnName, Blake3Digest, CapabilityName, IpcVersion, IrohEndpointId, PluginName,
};
pub use parsed_config::{ParsedConfig, ParsedTemplate, Provider};
