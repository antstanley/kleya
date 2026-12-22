//! Names the revision this binary is built from. The remote service and the
//! command announce it to each other and refuse to work across a difference.
//!
//! It is the commit, with `-dirty` when the sources differ from it, or the
//! package version where the sources are not this repository's checkout.
#![allow(clippy::print_stdout)] // Cargo reads what a build script prints.

use std::path::Path;

#[path = "build/checkout.rs"]
mod checkout;

fn main() {
    let version = format!("v{}", env!("CARGO_PKG_VERSION"));
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    for source in checkout::SOURCES {
        println!("cargo:rerun-if-changed={}", root.join(source).display());
    }
    let found = checkout::commit(&root);
    for file in found.iter().flat_map(|here| &here.watch) {
        println!("cargo:rerun-if-changed={}", file.display());
    }
    let revision = found.map_or(version, |here| here.revision);
    println!("cargo:rustc-env=KLEYA_REVISION={revision}");
    // The release artifact that replaces this binary is named for its target.
    let target = std::env::var("TARGET").unwrap_or_default();
    println!("cargo:rustc-env=KLEYA_TARGET={target}");
}
