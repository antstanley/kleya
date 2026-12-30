//! Finds servers whose program is not on the Node.

use crate::{
    permissions::{needed, Allowed},
    user::is_for,
};
use node_core::library::{HarnessId, Library, LibraryServerName, Transport};
use rustix::fs::{access, Access};
use std::path::Path;

/// Servers whose command no harness could start with this `PATH`.
pub fn missing(library: &Library, contents: &Path, path: &str) -> Vec<LibraryServerName> {
    let servers = library.index().servers.iter();
    let missing = servers.filter(|(_, entry)| {
        let Transport::Stdio { command, .. } = &entry.server.transport else {
            return false;
        };
        let package = entry.plugin.as_ref();
        if let Some(file) = package.and_then(|label| entry.server.package_file(label)) {
            return !is_program(&contents.join(file));
        }
        if command.starts_with('/') {
            return !is_program(Path::new(command));
        }
        // A relative directory depends on where the harness runs.
        let mut directories = path
            .split(':')
            .filter(|directory| directory.starts_with('/'));
        !directories.any(|directory| is_program(&Path::new(directory).join(command)))
    });
    missing.map(|(name, _)| name.clone()).collect()
}

/// Those of `missing` that one of `harnesses` gets, and every server that `kleya` starts if that is
/// not where the entries say.
pub fn missing_here(
    missing: &[LibraryServerName],
    library: &Library,
    harnesses: &[HarnessId],
    allowed: &Allowed,
) -> Vec<LibraryServerName> {
    let left_out = needed(library, harnesses, |name| !allowed.has(name));
    let kleya = allowed.kleya.as_ref();
    let lacks_kleya = kleya.is_some_and(|kleya| !is_program(Path::new(kleya)));
    let names = library.index().servers.keys().filter(|name| {
        is_for(library, name, harnesses)
            && !left_out.iter().any(|one| one.server == **name)
            && (missing.contains(name) || lacks_kleya && allowed.has(name))
    });
    names.cloned().collect()
}

fn is_program(path: &Path) -> bool {
    path.is_file() && access(path, Access::EXEC_OK).is_ok()
}
