//! Requests about the Library of this Node.
//!
//! They hold the lock of the home directory, which other programs of the user take too, and after
//! it the lock of the machine settings.

use super::{with_locked_store, with_machine_store, SessionContext, SessionStreams};
use crate::{
    failure, invalid,
    library_credentials::{LibraryCredentials, LibrarySecrets},
    now_unix,
    process::Settings,
    protocol,
    storage::MachineStore,
};
use kleya_core::{Blake3Digest, Result};
use library_store::{HomeLock, LibraryStore, Locking, Options};
use node_core::{
    library::{
        limits::{LIBRARY_CONTROL_LOCK_SECONDS, LIBRARY_LOCK_WAIT_SECONDS},
        machine::{managed, moved, Managed},
        Library, LibraryPacket, LibraryPayload,
    },
    NodeFrame, NodeRequest, RemoteMachine, StreamRole,
};
use std::{
    path::Path,
    time::{Duration, Instant},
};

const LOCK_WAIT: Duration = Duration::from_secs(LIBRARY_LOCK_WAIT_SECONDS);

/// Longest wait for the settings before credentials are refused. The controller gets the answer.
const CONTROL_WAIT: Duration = Duration::from_secs(LIBRARY_CONTROL_LOCK_SECONDS);

/// Refuse credentials that waited too long for another request. Nobody may hear that this failed,
/// and find the credentials here nevertheless.
fn refuse_late(waited: Duration) -> Result<()> {
    if waited > CONTROL_WAIT {
        return Err(failure("another request about this Node takes long"));
    }
    Ok(())
}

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

/// Keep `packet` for the servers of `library`, if that is attached.
///
/// # Errors
///
/// Returns [`kleya_core::Error::ConfigInvalid`] if the packet does not fit the attached Library,
/// and another error if nothing can tell. The earlier credentials stay then.
pub(crate) async fn keep_credentials(
    ctx: &SessionContext,
    library: Blake3Digest,
    packet: LibraryPacket,
) -> Result<()> {
    let begin = Instant::now();
    let kept = ctx.library_credentials.clone();
    let arrival = kept.arrival();
    with_machine_store(ctx, move |s| {
        refuse_late(begin.elapsed())?;
        let store = LibraryStore::open(s.home, s.state)?;
        if store.attached_digest()?.as_ref() != Some(&library) {
            return Err(invalid("another Library is attached, or none"));
        }
        let attached = store.attached_library()?;
        let attached = attached.ok_or_else(|| {
            invalid("the stored contents of the Library are damaged; attach it again")
        })?;
        packet.check(&attached, now_unix()?)?;
        if !kept.keep(arrival, library, packet) {
            return Err(failure(
                "the credentials were revoked before the Node had them",
            ));
        }
        Ok(())
    })
    .await
}

/// The credentials that a program gets for the servers of the attached Library.
///
/// A program starts without them if nothing can tell what is attached, because it may be what
/// repairs that.
pub(super) async fn secrets(ctx: &SessionContext) -> LibrarySecrets {
    if ctx.library_credentials.is_empty() {
        return None;
    }
    let kept = ctx.library_credentials.clone();
    let found = with_machine_store(ctx, move |s| {
        let attached = LibraryStore::open(s.home, s.state)?.attached_digest()?;
        Ok(kept.current(attached.as_ref()))
    });
    found.await.unwrap_or_else(|error| {
        tracing::warn!(%error, "a program starts without the credentials of the Library");
        None
    })
}

/// Wipe the credentials of a Library that is not attached any more, also after a failure.
fn wipe_others(store: &LibraryStore<'_>, kept: &LibraryCredentials) {
    match store.attached_digest() {
        Ok(attached) => kept.keep_only(attached.as_ref()),
        Err(error) => {
            tracing::warn!(%error, "the credentials of the Library are wiped");
            kept.wipe();
        }
    }
}

pub(super) async fn execute(
    ctx: &SessionContext,
    streams: &mut SessionStreams,
    request: NodeRequest,
    op_id: &str,
) -> Result<NodeFrame> {
    let run_dir = ctx.run_dir.clone();
    let kept = ctx.library_credentials.clone();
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
                let store = LibraryStore::open(s.home, s.state)?;
                let report = store.attach(&library, options, &machine, &path);
                wipe_others(&store, &kept);
                let mut report = report?;
                kept.add_to(&mut report, library.digest());
                Ok(report)
            })
            .await?
        }
        NodeRequest::LibraryDetach { dry_run, force } => {
            ctx.mark_begun(op_id)?;
            let options = Options { dry_run, force };
            with_locked_store(ctx, lock_home, move |s| {
                let store = LibraryStore::open(s.home, s.state)?;
                let report = store.detach(options);
                wipe_others(&store, &kept);
                report
            })
            .await?
        }
        NodeRequest::LibraryStatus => {
            with_locked_store(ctx, lock_home, move |s| {
                let path = search_path(s, &run_dir, s.recover()?)?;
                let store = LibraryStore::open(s.home, s.state)?;
                let report = store.status(&path);
                wipe_others(&store, &kept);
                let mut report = report?;
                if let Some(attached) = report.digest.clone() {
                    kept.add_to(&mut report, &attached);
                }
                Ok(report)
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
