//! Names the revision this binary is built from. The remote service and the
//! command announce it to each other and refuse to work across a difference.
#![allow(clippy::print_stdout)] // Cargo reads what a build script prints.

#[path = "build/revision.rs"]
mod revision;

fn main() {
    revision::embed();
}
