//! What the build script of every binary of this workspace does, so that all of them are built
//! again by the same changes and name the same revision.
//!
//! It is the commit, with `-dirty` when the sources differ from it, or the package version where
//! the sources are not this repository's checkout.
use std::{env, path::PathBuf};

#[path = "checkout.rs"]
mod checkout;

/// Set `KLEYA_REVISION` and `KLEYA_TARGET` for the crate whose build script calls this.
pub fn embed() {
    let version = format!("v{}", env!("CARGO_PKG_VERSION"));
    // Not `env!`: Cargo may run a script that it has compiled in another copy of the sources.
    let package = env::var_os("CARGO_MANIFEST_DIR").unwrap_or_default();
    let root = PathBuf::from(package).join("../..");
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
    let target = env::var("TARGET").unwrap_or_default();
    println!("cargo:rustc-env=KLEYA_TARGET={target}");
}
