//! Attach a Library to a home directory of this machine, or remove it, as `kleya-noded` does.
//!
//! `tools/library-harness-check/check.py` runs it. Usage: `attach_library <HOME> <STATE_DIR>
//! [<LIBRARY>]`. Without a Library, the attached one is removed.

use kleya_core::{Error, Result};
use library_store::{HomeLock, LibraryStore, Locking, Options};
use node_core::library::{limits::LIBRARY_LOCK_WAIT_SECONDS, machine::Managed, LibraryOutcome};
use std::{io, path::Path, time::Duration};

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (home, state, library) = match args.as_slice() {
        [home, state] => (home, state, None),
        [home, state, library] => (home, state, Some(library)),
        _ => {
            return Err(Error::ConfigInvalid {
                reason: "usage: attach_library <HOME> <STATE_DIR> [<LIBRARY>]".into(),
            })
        }
    };
    let home = Path::new(home);
    let wait = Duration::from_secs(LIBRARY_LOCK_WAIT_SECONDS);
    let locking = HomeLock::wait(home, wait)?;
    if matches!(locking, Locking::Taken) {
        return Err(Error::Io(io::Error::other("the home directory is locked")));
    }
    let store = LibraryStore::open(home, Path::new(state))?;
    let report = if let Some(library) = library {
        let (library, _) = kleya_cli::library::load(library)?;
        store.attach(
            &library,
            Options::default(),
            &Managed::default(),
            "/usr/bin:/bin",
        )?
    } else {
        store.detach(Options::default())?
    };
    if report.outcome != LibraryOutcome::Changed {
        let reason = format!("nothing was changed: {:?}", report.items);
        return Err(Error::Io(io::Error::other(reason)));
    }
    Ok(())
}
