//! `kleya-cli`: unified human and agent CLI library and entry point.

#![allow(
    missing_docs,
    clippy::missing_errors_doc,
    clippy::missing_panics_doc,
    clippy::module_name_repetitions
)]

mod backend;
pub mod bindings;
pub mod bus;
mod caller;
pub mod cap;
pub mod clap_args;
pub mod config_loader;
pub mod creds;
mod daemon_env;
pub mod dispatch;
pub mod envelope;
pub mod exit_code;
mod gone;
pub mod interrupt;
mod launch_rest;
mod launch_wait;
pub mod library;
pub mod logging;
mod lost_node;
pub mod memory;
mod missing_nodes;
pub mod node;
mod node_control;
mod node_names;
pub mod node_revoke;
mod node_secrets;
mod node_session;
pub mod node_update;
pub mod output;
pub mod plugin;
pub mod session;
pub mod setup;
pub mod space;
mod status;
pub mod terminate;
pub mod update;
