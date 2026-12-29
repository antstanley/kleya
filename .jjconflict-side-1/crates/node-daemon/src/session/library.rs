//! Requests about the Library of this Node.
//!
//! They hold the lock of the home directory, which other programs of the user take too, and after
//! it the lock of the machine settings.

use super::{with_locked_store, SessionContext, SessionStreams};
use crate::{failure, invalid, process::Settings, protocol, storage::MachineStore};
use kleya_core::Result;
use library_store::{HomeLock, LibraryStore, Locking, Options};
use node_core::{
    library::{
        limits::LIBRARY_LOCK_WAIT_SECONDS,
        machine::{managed, moved, Managed},
        Library, LibraryPayload,
    },
    NodeFrame, NodeRequest, RemoteMachine, StreamRole,
};
use std::{path::Path, time::Duration};

const LOCK_WAIT: Duration = Duration::from_secs(LIBRARY_LOCK_WAIT_SECONDS);

/// Whether a request may change the files of a Library in the home directory.
pub(super) enum HomeAccess {
    /// It may until this value is dropped. There is no lock on a file system that has none.
    Locked { _lock: Option<HomeLock> },
    /// Only after it has locked the home directory.
    Unlocked,
}

/// Lock the home directory for a request about the Library, and wait for others.
fn lock_home(home: &Path) -> Result<HomeAccess> {
    let lock = match HomeLock::wait(home, LOCK_WAIT)? {
        Locking::Held(lock) => Some(lock),
        Locking::Unsupported => None,
        Locking::Taken => {
            return Err(failure(
                "another program is changing a Library in this home directory; try again",
            ))
        }
    };
    Ok(HomeAccess::Locked { _lock: lock })
}

/// Complete or undo a change of the Library that was stopped, before anything else is done.
///
/// A failure does not keep other requests from working. Library requests try again and fail.
/// Without access to the home directory, nothing waits for it either.
pub(super) fn recover(home: &Path, state: &Path, access: &HomeAccess) {
    if let Err(error) = try_recover(home, state, access) {
        tracing::warn!(%error, "a change of the Library is still pending");
    }
}

fn try_recover(home: &Path, state: &Path, access: &HomeAccess) -> Result<()> {
    let store = LibraryStore::open(home, state)?;
    if !store.is_interrupted()? {
        return Ok(());
    }
    // Until the change is complete.
    let _lock = match access {
        HomeAccess::Locked { .. } => None,
        HomeAccess::Unlocked => match HomeLock::attempt(home)? {
            Locking::Held(lock) => Some(lock),
            Locking::Unsupported => None,
            Locking::Taken => return Err(failure("another program has locked the home directory")),
        },
    };
    store.recover()
}

/// Replace the machine settings, unless they are in the way of the attached Library.
pub(super) fn configure(store: &MachineStore<'_>, document: &[u8]) -> Result<()> {
    let machine = RemoteMachine::parse(document)?;
    check_machine(
        &LibraryStore::open(store.home, store.state)?,
        &Managed::from(&machine),
    )?;
    store.apply(document)
}

/// Refuse machine settings that manage a file of the Library or move the directory of one of its
/// harnesses. What a stopped change was going to write counts too.
fn check_machine(store: &LibraryStore<'_>, machine: &Managed) -> Result<()> {
    for attached in store.attached_or_pending()? {
        // The Node does not know the name that the operator has for it, so no command is named.
        let refused = |what: &str| {
            let name = attached.name();
            Err(invalid(&format!(
                "{what} the attached Library '{name}'; detach it first"
            )))
        };
        if let Some(file) = managed(attached.paths(), machine).first() {
            return refused(&format!("'{file}' has servers of"));
        }
        let harnesses = attached.harnesses()?;
        let first = moved(&harnesses, machine).next();
        if let Some(name) = first {
            return refused(&format!("{name} moves files of"));
        }
    }
    Ok(())
}

pub(super) async fn execute(
    ctx: &SessionContext,
    streams: &mut SessionStreams,
    request: NodeRequest,
    op_id: &str,
) -> Result<NodeFrame> {
    let run_dir = ctx.run_dir.clone();
    let report = match request {
        NodeRequest::LibraryAttach {
            bundle,
            dry_run,
            force,
        } => {
            let bytes = receive(streams, &bundle).await?;
            ctx.mark_begun(op_id)?;
            let options = Options { dry_run, force };
            with_locked_store(ctx, lock_home, move |s| {
                let library = Library::unpack(bytes)?;
                debug_assert_eq!(*library.digest(), bundle.blake3);
                let machine = s.recover()?;
                let path = search_path(s, &run_dir, machine.clone())?;
                let machine = Managed::from(&machine);
                LibraryStore::open(s.home, s.state)?.attach(&library, options, &machine, &path)
            })
            .await?
        }
        NodeRequest::LibraryDetach { dry_run, force } => {
            ctx.mark_begun(op_id)?;
            let options = Options { dry_run, force };
            with_locked_store(ctx, lock_home, move |s| {
                LibraryStore::open(s.home, s.state)?.detach(options)
            })
            .await?
        }
        NodeRequest::LibraryStatus => {
            with_locked_store(ctx, lock_home, move |s| {
                let path = search_path(s, &run_dir, s.recover()?)?;
                LibraryStore::open(s.home, s.state)?.status(&path)
            })
            .await?
        }
        _ => return Err(protocol()),
    };
    Ok(NodeFrame::Library { report })
}

async fn receive(streams: &mut SessionStreams, bundle: &LibraryPayload) -> Result<Vec<u8>> {
    bundle.validate()?;
    let digest = bundle.blake3.to_string();
    streams
        .receive_exact(StreamRole::Library, bundle.size, &digest)
        .await?
        .ok_or_else(|| invalid("the bundle does not have the size and digest that were named"))
}

/// Where a harness on this Node looks for programs.
fn search_path(store: &MachineStore<'_>, run_dir: &Path, machine: RemoteMachine) -> Result<String> {
    // The search does not depend on the working directory, which may be gone.
    let machine = RemoteMachine {
        cwd: None,
        ..machine
    };
    let mut settings = Settings::resolve(store.home, run_dir, &machine, None)?;
    Ok(settings.env.remove("PATH").unwrap_or_default())
}

#[cfg(test)]
mod tests;
