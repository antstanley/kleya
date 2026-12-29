//! Embed `KLEYA_REVISION` and `KLEYA_TARGET` for `kleya-noded revision` and `kleya/node/1` checks.
#![allow(clippy::print_stdout)] // Cargo reads what a build script prints.

#[path = "../kleya-cli/build/revision.rs"]
mod revision;

fn main() {
    revision::embed();
}
