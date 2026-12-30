//! `kleya-core`: provider-neutral domain types, shared primitives, configuration, and errors.
//!
//! This crate is free of cloud SDKs and network transports. Adapters and plugins live in sibling crates.

#![allow(
    clippy::missing_errors_doc,
    clippy::missing_panics_doc,
    clippy::module_name_repetitions,
    clippy::non_std_lazy_statics
)]

pub mod aws_login;
pub mod bootstrap;
pub mod config;
pub mod display_text;
pub mod error;
pub mod json_envelope;
pub mod limits;
pub mod model;
pub mod parsed_config;
pub mod remote;
pub mod secrets;
pub mod sources;
pub mod util;
pub mod volume;

pub use config::{CapabilitiesCfg, Config, ProviderConfigMap};
pub use error::{Error, Result};
pub use json_envelope::{JsonData, JsonList};
pub use model::primitives::{
    AlpnName, Blake3Digest, CapabilityName, IpcVersion, IrohEndpointId, LibraryName, PluginName,
    SecretName,
};
pub use parsed_config::{ParsedConfig, ProviderOverrides};
