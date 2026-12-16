//! Controller and Linux service adapters.
pub mod storage;

use kleya_core::Error;

fn invalid(reason: &str) -> Error {
    Error::ConfigInvalid {
        reason: reason.into(),
    }
}
fn failure(reason: &'static str) -> Error {
    Error::Io(std::io::Error::other(reason))
}
fn digest(bytes: &[u8]) -> String {
    hex::encode(ring::digest::digest(&ring::digest::SHA256, bytes))
}
pub mod broker;
pub mod codec;
pub mod controller;
pub mod copy;
pub mod daemon;
pub mod operator;
pub mod pairing;
pub mod process;
pub mod push;
pub mod registry;
pub mod revision;
pub mod terminal;
pub mod trust;
pub mod update;
pub mod wire;
