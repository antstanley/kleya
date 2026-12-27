//! Requests about the Library of this Node, which shares the lock of the machine settings.

use super::{with_machine_store, SessionContext, SessionStreams};
use crate::{
    invalid,
    library::{LibraryStore, Options},
    process::Settings,
    protocol,
    storage::MachineStore,
};
use kleya_core::Result;
use node_core::{
    library::{Library, LibraryPayload},
    NodeFrame, NodeRequest, RemoteMachine, StreamRole,
};
use std::path::Path;

/// Complete or undo a change of the Library that was stopped, before anything else is done.
///
/// A failure does not keep other requests from working. Library requests try again and fail.
pub(super) fn recover(home: &Path, state: &Path) {
    let recovered = LibraryStore::open(home, state).and_then(|store| store.recover());
    if let Err(error) = recovered {
        tracing::warn!(%error, "a change of the Library is still pending");
    }
}

/// Replace the machine settings, unless they are in the way of the attached Library.
pub(super) fn configure(store: &MachineStore<'_>, document: &[u8]) -> Result<()> {
    let machine = RemoteMachine::parse(document)?;
    LibraryStore::open(store.home, store.state)?.check_machine(&machine)?;
    store.apply(document)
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
            with_machine_store(ctx, move |s| {
                let library = Library::unpack(bytes)?;
                debug_assert_eq!(*library.digest(), bundle.blake3);
                let machine = s.recover()?;
                let path = search_path(s, &run_dir, machine.clone())?;
                LibraryStore::open(s.home, s.state)?.attach(&library, options, &machine, &path)
            })
            .await?
        }
        NodeRequest::LibraryDetach { dry_run, force } => {
            ctx.mark_begun(op_id)?;
            let options = Options { dry_run, force };
            with_machine_store(ctx, move |s| {
                LibraryStore::open(s.home, s.state)?.detach(options)
            })
            .await?
        }
        NodeRequest::LibraryStatus => {
            with_machine_store(ctx, move |s| {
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
