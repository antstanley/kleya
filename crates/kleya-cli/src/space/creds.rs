//! `kleya space creds`: give the daemon of a Space credentials for the programs in it.

use super::{
    expect_space_ok, map_space_err, owner::Owner, send_local_space_ipc, send_remote_space_ipc,
};
use crate::{
    bindings::BindingStore,
    clap_args::{SpaceCredsCommand, SpaceCredsSyncArgs},
    creds::{self, SecretInfo, SecretStore},
    interrupt::block_until_interrupt,
    output,
    session::{
        check_fits, prepare_to_send, AtTerminal, Authorized, Named, Purpose, Receiver, Terms,
    },
};
use kleya_core::{limits::SECRET_COPY_HOURS_MAX, Error, ParsedConfig, Result};
use kleya_ipc::{HostBinding, HostBindingState};
use space_core::{
    crypto::seal_credentials,
    limits::IPC_VERSION_V1,
    model::{SealedCredentials, SpaceIpcRequest, SpaceIpcResponse},
};
use tokio_util::sync::CancellationToken;

fn invalid(reason: impl Into<String>) -> Error {
    Error::ConfigInvalid {
        reason: reason.into(),
    }
}

pub(super) async fn run(
    action: SpaceCredsCommand,
    cfg: &ParsedConfig,
    cancel: &CancellationToken,
) -> Result<i32> {
    match action {
        SpaceCredsCommand::Sync(args) => run_sync(&args, cfg, cancel).await,
        SpaceCredsCommand::Revoke { name, node } => {
            let req = SpaceIpcRequest::RevokeCreds {
                ipc_version: IPC_VERSION_V1,
            };
            let node = node.as_deref();
            let binding = node.map(|it| BindingStore::open_default()?.resolve_trusted(it));
            let binding = binding.transpose()?;
            let resp = ask_daemon(cfg, &name, binding.as_ref(), &req, cancel).await?;
            expect_space_ok(&name, None, resp)?;
            output::line(format_args!("revoked credentials for space '{name}'"))?;
            Ok(0)
        }
    }
}

/// Send `request` to the daemon of a Space on a Node, or on this machine without `binding`. An
/// interrupt ends the wait for the answer.
async fn ask_daemon(
    cfg: &ParsedConfig,
    space: &str,
    binding: Option<&HostBinding>,
    request: &SpaceIpcRequest,
    cancel: &CancellationToken,
) -> Result<SpaceIpcResponse> {
    let Some(binding) = binding else {
        return tokio::select! {
            biased;
            reply = send_local_space_ipc(space, request) => reply,
            () = cancel.cancelled() => Err(Error::UserAborted),
        };
    };
    send_remote_space_ipc(cfg, binding, space, request, cancel).await
}

/// Refuse a life of the copy that is outside the range.
fn check_ttl(hours: Option<u64>) -> Result<()> {
    if hours.is_some_and(|hours| !(1..=SECRET_COPY_HOURS_MAX).contains(&hours)) {
        return Err(invalid(format!(
            "--ttl-hours takes 1 to {SECRET_COPY_HOURS_MAX} hours"
        )));
    }
    Ok(())
}

/// The Node of `handle` as this machine trusts it now. What follows keeps to this one, even if
/// another Node gets the name.
fn paired_node(handle: &str) -> Result<HostBinding> {
    let binding = BindingStore::open_default()?.resolve_trusted(handle)?;
    if binding.state != HostBindingState::Paired {
        return Err(invalid(format!("node '{handle}' is not paired yet")));
    }
    Ok(binding)
}

/// Unlock the root key. A key store can wait for its user.
fn open_owner(cfg: &ParsedConfig, space: &str) -> Result<Owner> {
    let (cfg, space) = (cfg.clone(), space.to_owned());
    block_until_interrupt(move || Owner::open(&cfg, &space))
}

async fn run_sync(
    args: &SpaceCredsSyncArgs,
    cfg: &ParsedConfig,
    cancel: &CancellationToken,
) -> Result<i32> {
    let name = args.name.as_str();
    check_ttl(args.ttl_hours)?;
    let named = Named::read(&args.presets, Some(name), cfg)?;
    let plan = named.plan()?;
    if args.persist_s3 {
        refuse_to_persist(&plan.stored())?;
    }
    let node = args.node.as_deref();
    let binding = node.map(paired_node).transpose()?;
    let receiver = match (node, &binding) {
        (Some(handle), Some(binding)) => Receiver::Node {
            handle,
            host_id: &binding.host_id,
        },
        _ => Receiver::ThisMachine,
    };
    let mut owner = open_owner(cfg, name)?;
    let terms = Terms {
        receiver,
        purpose: Purpose::Space {
            name,
            ttl_hours: args.ttl_hours,
        },
    };
    let authorized = plan.authorize(&terms, &mut AtTerminal { cancel }).await?;
    // Last, because consent and the login of a source can take long.
    let sealed = seal(&mut owner, &authorized, cancel).await?;
    drop(owner);
    let expires = authorized.packet.expires;
    let delivery = Delivery {
        cfg,
        space: name,
        store: &named.store,
        receiver,
        binding: binding.as_ref(),
    };
    let request = SpaceIpcRequest::InstallCreds {
        ipc_version: IPC_VERSION_V1,
        sealed,
        persist_s3: args.persist_s3,
    };
    delivery.send(&request, &authorized, cancel).await?;
    output::line(format_args!("installed credentials for space '{name}'"))?;
    output::hint(format_args!(
        "programs in space '{name}' get them until {}",
        creds::utc_minutes(expires)
    ));
    Ok(0)
}

/// Every member of a Space can read what is in the bucket, and a stored secret does not end.
fn refuse_to_persist(stored: &[SecretInfo]) -> Result<()> {
    if stored.is_empty() {
        return Ok(());
    }
    let names: Vec<&str> = stored.iter().map(|info| info.name.as_str()).collect();
    Err(invalid(format!(
        "a stored secret never goes to the bucket, where every member of the Space could read it; \
         nothing was sent. Repeat the command without --persist-s3 for {}",
        names.join(", ")
    )))
}

/// Seal the packet under the keys that are in force now.
async fn seal(
    owner: &mut Owner,
    authorized: &Authorized,
    cancel: &CancellationToken,
) -> Result<SealedCredentials> {
    let current = owner.current(cancel).await?;
    seal_credentials(
        &current.subkeys.domain_keys,
        &owner.root.signer,
        owner.config.space_id,
        authorized.packet.generation,
        authorized.packet.expires,
        &authorized.bytes,
    )
    .map_err(map_space_err)
}

/// One packet on its way to the daemon of a Space.
struct Delivery<'a> {
    cfg: &'a ParsedConfig,
    space: &'a str,
    store: &'a SecretStore,
    receiver: Receiver<'a>,
    binding: Option<&'a HostBinding>,
}

impl Delivery<'_> {
    /// Look at the trust and the clock again, write the list, and send.
    async fn send(
        &self,
        request: &SpaceIpcRequest,
        authorized: &Authorized,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let node = match (self.receiver, self.binding) {
            (Receiver::Node { handle, .. }, Some(binding)) => Some((handle, binding)),
            _ => None,
        };
        assert_eq!(self.binding.is_some(), node.is_some());
        if node.is_some() {
            check_fits(&serde_json::to_vec(request).map_err(std::io::Error::other)?)?;
        }
        if cancel.is_cancelled() {
            return Err(Error::UserAborted);
        }
        let until = authorized.packet.expires;
        prepare_to_send(self.store, node, authorized, Some(until))?;
        let reply = ask_daemon(self.cfg, self.space, self.binding, request, cancel).await;
        if matches!(reply, Err(Error::UserAborted)) {
            output::hint(format_args!(
                "interrupted; {} can have got the credentials. To wipe them there: kleya space \
                 creds revoke {}{}",
                self.receiver,
                self.space,
                self.node_flag()
            ));
        }
        expect_space_ok(self.space, None, reply?)
    }

    /// What names the receiver in another command.
    fn node_flag(&self) -> String {
        match self.receiver {
            Receiver::ThisMachine | Receiver::NewNode { .. } => String::new(),
            Receiver::Node { handle, .. } => format!(" --node {handle}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_copy_lives_for_1_to_168_hours() {
        for (hours, is_allowed) in [
            (Some(0), false),
            (Some(1), true),
            (Some(167), true),
            (Some(168), true),
            (Some(169), false),
            (Some(u64::MAX), false),
            (None, true),
        ] {
            assert_eq!(check_ttl(hours).is_ok(), is_allowed, "{hours:?}");
        }
    }
}
