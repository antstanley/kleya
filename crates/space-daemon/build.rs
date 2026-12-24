//! Embed `KLEYA_REVISION` and `KLEYA_TARGET` for `kleya-spaced revision` and supervision checks.
#![allow(clippy::print_stdout)] // Cargo reads what a build script prints.

#[path = "../kleya-cli/build/revision.rs"]
mod revision;

fn main() {
    revision::embed();
}
