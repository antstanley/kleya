//! The last steps before secrets leave this machine, the same for a Space and for one program.

use super::{
    approval::{self, Use},
    invalid, io, now_unix,
    plan::{explain_not_sent, Consented, Outgoing},
    Authorized, Plan, Receiver, Result, Sources, StoredUse,
};
use crate::{
    bindings::BindingStore,
    bus::{resolve_bin_dir, KleyadBus},
    caller::Kleya,
    cap::map_core_error,
    creds::{self, utc_minutes, SecretDelivery, SecretInfo, SecretStore},
    node_session::mismatch_allowed,
    output,
    space::load_space_config,
};
use aws_lc_rs::rand::{SecureRandom as _, SystemRandom};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use kleya_core::{
    limits::{IPC_FRAME_BYTES_MAX, RUN_CREDENTIALS_BYTES_MAX},
    secrets::PresetUse,
    sources::SessionSources,
    CapabilityName, Error, ParsedConfig, SecretName,
};
use kleya_ipc::{forbid_core_dumps, CoreFrame, HostBinding, HostBindingState};
use node_core::{NodeControlReply, NodeControlRequest, RunCredentialsId};
use std::{collections::BTreeSet, path::PathBuf};
use zeroize::Zeroizing;

/// Room in a frame to a Node for what is around the payload, such as the binding.
const FRAME_ROOM_BYTES: usize = 4_096;

/// The secrets that a command line names, and where their values can come from.
pub(crate) struct Named {
    uses: Vec<PresetUse>,
    configured: SessionSources,
    provider: Option<PathBuf>,
    bin_dir: Option<PathBuf>,
    pub(crate) store: SecretStore,
}

impl Named {
    /// Read the names of `presets`. A `space` can have sources of its own.
    ///
    /// Comes before a value is read, because it keeps the memory of this process out of core
    /// dumps.
    pub(crate) fn read(
        presets: &[String],
        space: Option<&str>,
        cfg: &ParsedConfig,
    ) -> Result<Self> {
        forbid_core_dumps()?;
        let uses: Result<_> = presets.iter().map(|raw| raw.parse()).collect();
        Self::from_uses(uses?, space, cfg)
    }

    /// The secrets `names`, for the servers of a Library.
    pub(crate) fn for_servers(names: BTreeSet<SecretName>, cfg: &ParsedConfig) -> Result<Self> {
        forbid_core_dumps()?;
        let uses = names.into_iter().map(|name| PresetUse {
            name,
            variable: None,
        });
        Self::from_uses(uses.collect(), None, cfg)
    }

    fn from_uses(uses: Vec<PresetUse>, space: Option<&str>, cfg: &ParsedConfig) -> Result<Self> {
        let mut configured = cfg.credentials.clone();
        if let Some(space) = space {
            configured.extend(load_space_config(space)?.credential_sources);
        }
        Ok(Self {
            uses,
            configured,
            provider: std::env::var_os("KLEYA_SESSION_PROVIDER").map(PathBuf::from),
            bin_dir: resolve_bin_dir(cfg).ok(),
            store: SecretStore::open_default()?,
        })
    }

    /// Find the source of each secret. Nobody is asked, and no value is read.
    pub(crate) fn plan(&self) -> Result<Plan<'_>> {
        Plan::resolve(&self.uses, &self.sources())
    }

    /// [`Self::plan`] for [`Self::for_servers`].
    pub(crate) fn plan_for_servers(&self) -> Result<Plan<'_>> {
        Plan::for_servers(&self.uses, &self.sources())
    }

    fn sources(&self) -> Sources<'_> {
        Sources {
            provider: self.provider.clone(),
            bin_dir: self.bin_dir.as_deref(),
            configured: &self.configured,
            store: &self.store,
        }
    }
}

/// The binding as it is now. Refuses to send if this machine does not trust exactly this Node any
/// more.
fn still_paired(asked: &HostBinding) -> Result<HostBinding> {
    let now = BindingStore::open_default()?.read_by_id(&asked.host_id)?;
    let same = now.filter(|now| {
        now.state == HostBindingState::Paired
            && now.nonce == asked.nonce
            && now.node_endpoint == asked.node_endpoint
    });
    same.ok_or_else(|| {
        invalid(&format!(
            "node '{}' was revoked, removed or enrolled again in the meantime; nothing was sent",
            asked.host_id
        ))
    })
}

/// Refuse to send if an approval that was needed does not count any more. Returns each secret that
/// goes without a question, and until when it is approved.
///
/// A secret about which a person has just answered needs no approval.
pub(super) fn still_approved<'a>(
    store: &SecretStore,
    receiver: Receiver<'_>,
    outgoing: &Outgoing<'a>,
) -> Result<Vec<(&'a StoredUse, u64)>> {
    let approved = outgoing.stored.iter().filter(|it| it.approved);
    let approved: Vec<&StoredUse> = approved.collect();
    let infos: Vec<SecretInfo> = approved.iter().map(|it| it.info.clone()).collect();
    let what = Use {
        enrollment: receiver.enrollment(),
        servers: outgoing.servers,
        copy_hours: outgoing.copy_hours,
        copy_until: outgoing.copy_hours.map(|_| outgoing.expires),
    };
    let checked = approval::check(store, &infos, what)?;
    assert_eq!(checked.len(), infos.len());
    let pairs = infos.iter().zip(&checked);
    let ended = pairs.filter_map(|(info, checked)| Some((info, checked.as_ref().err()?)));
    let ended: Vec<_> = ended.collect();
    if !ended.is_empty() {
        let left_undone = match outgoing.copy_hours {
            Some(_) => "Nothing was sent",
            None => "No program was started",
        };
        let library = outgoing.servers.map(|it| it.library);
        explain_not_sent(&ended, receiver, library, left_undone);
        return Err(Error::UserAborted);
    }
    let until: Vec<u64> = checked.into_iter().flatten().collect();
    Ok(approved.into_iter().zip(until).collect())
}

/// Tell the operator what goes to `receiver` although nobody was asked.
fn say_sending(approved: &[(&StoredUse, u64)], receiver: Receiver<'_>) {
    for (stored, until) in approved {
        let info = &stored.info;
        output::hint(format_args!(
            "sending {} as {} ({}) to {receiver} without asking: approved until {}",
            info.name,
            stored.delivered_as,
            info.fingerprint,
            utc_minutes(*until)
        ));
    }
}

/// Refuse to send what this machine would not send any more: to a Node that it does not trust now,
/// under an approval that has ended, or after the end of the credentials. Returns each secret that
/// goes without a question, and until when it is approved.
fn look_again<'a>(
    store: &SecretStore,
    node: Option<(&str, &HostBinding)>,
    outgoing: &Outgoing<'a>,
) -> Result<Vec<(&'a StoredUse, u64)>> {
    let current = node.map(|(_, binding)| still_paired(binding)).transpose()?;
    let receiver = match (node, &current) {
        (Some((handle, _)), Some(binding)) => Receiver::node(handle, binding),
        _ => Receiver::ThisMachine,
    };
    let approved = still_approved(store, receiver, outgoing)?;
    if outgoing.expires <= now_unix()? {
        return Err(invalid(
            "the credentials ended before they could be sent; nothing was sent",
        ));
    }
    Ok(approved)
}

/// Look at the trust, the approvals and the clock again, write the list of deliveries, and tell
/// the operator what goes without a question. The caller sends right after that.
///
/// `node` is the name and the binding of the receiver, or `None` for this machine, which has its
/// stored secrets anyway. `copy_until` is when a daemon there wipes its copy, if it keeps one.
pub(crate) fn prepare_to_send(
    store: &SecretStore,
    node: Option<(&str, &HostBinding)>,
    outgoing: &Outgoing<'_>,
    copy_until: Option<u64>,
) -> Result<()> {
    let approved = look_again(store, node, outgoing)?;
    let Some((handle, binding)) = node else {
        assert!(approved.is_empty(), "no approval covers this machine");
        return Ok(());
    };
    let now = now_unix()?;
    let entry = |stored: &StoredUse| SecretDelivery {
        time: now,
        node: handle.to_owned(),
        host_id: binding.host_id.clone(),
        name: stored.info.name.clone(),
        variable: stored.delivered_as.clone(),
        fingerprint: stored.info.fingerprint.clone(),
        approved: stored.approved,
        copy_until,
    };
    let entries: Vec<_> = outgoing.stored.iter().map(entry).collect();
    creds::record(store, &entries, now)?;
    say_sending(&approved, Receiver::node(handle, binding));
    // The disk can have been slow, and a paused terminal keeps a line for as long as it likes.
    look_again(store, node, outgoing).map(drop)
}

/// Refuse a payload that is too large for the way to a Node, before it is in the list.
pub(crate) fn check_fits(payload: &[u8]) -> Result<()> {
    let encoded = payload.len().div_ceil(3) * 4;
    if encoded + FRAME_ROOM_BYTES > IPC_FRAME_BYTES_MAX {
        return Err(invalid(
            "the secrets are too large together for one delivery to a Node; nothing was sent. \
             Name fewer secrets",
        ));
    }
    Ok(())
}

/// Secrets for the programs of one request to a Node.
pub(crate) struct ForRun<'a> {
    store: &'a SecretStore,
    handle: String,
    binding: HostBinding,
    authorized: Authorized,
    /// Commands to name if the secrets cannot be sent and the Node goes on without them.
    go_on: Vec<String>,
}

impl<'a> ForRun<'a> {
    /// Get the values that the operator has agreed to send to `binding`, which they called
    /// `handle`.
    pub(crate) fn issue(
        consented: &Consented<'_, 'a>,
        handle: &str,
        binding: &HostBinding,
    ) -> Result<Self> {
        let authorized = consented.issue()?;
        if authorized.bytes.len() > RUN_CREDENTIALS_BYTES_MAX {
            return Err(invalid(&format!(
                "the secrets are too large together for one program, which gets at most \
                 {RUN_CREDENTIALS_BYTES_MAX} bytes; nothing was sent. Name fewer secrets"
            )));
        }
        Ok(Self {
            store: consented.store(),
            handle: handle.to_owned(),
            binding: binding.clone(),
            authorized,
            go_on: Vec::new(),
        })
    }

    /// Name `commands` if the secrets cannot be sent.
    pub(crate) fn or_else_go_on(self, commands: Vec<String>) -> Self {
        Self {
            go_on: commands,
            ..self
        }
    }

    /// Variables that the program gets.
    pub(crate) fn variables(&self) -> Vec<String> {
        self.authorized.packet.values.keys().cloned().collect()
    }

    /// Send the secrets over `bus`, and return what the request has to name within a minute.
    ///
    /// The session is open by then, so a Node of another revision has refused it before.
    pub(crate) async fn deliver(mut self, bus: &mut KleyadBus) -> Result<RunCredentialsId> {
        let go_on = std::mem::take(&mut self.go_on);
        let sent = self.send(bus).await;
        sent.inspect_err(|_| say_how_to_go_on(&go_on))
    }

    /// Say what does the rest, because there is no session in which the program could start.
    pub(crate) fn say_left_out(&self) {
        say_how_to_go_on(&self.go_on);
    }

    async fn send(self, bus: &mut KleyadBus) -> Result<RunCredentialsId> {
        check_takes_secrets(bus, &self.binding).await?;
        let mut random = [0; 32];
        let filled = SystemRandom::new().fill(&mut random);
        filled.map_err(|_| io("OS CSPRNG failed"))?;
        let id = RunCredentialsId::new(hex::encode(random))?;
        let node = Some((self.handle.as_str(), &self.binding));
        prepare_to_send(self.store, node, &self.authorized.outgoing(), None)?;
        let request = NodeControlRequest::RunCredentials {
            id: id.clone(),
            packet: self.authorized.packet,
        };
        match ask_noded(bus, &self.binding, &request, NOT_STARTED).await? {
            NodeControlReply::Ok => Ok(id),
            NodeControlReply::Invalid { reason } => Err(io(&format!(
                "the Node did not take the secrets, and no program was started: {reason}"
            ))),
            NodeControlReply::Health { .. } => Err(unreadable(NOT_STARTED)),
        }
    }
}

/// Refuse a Node whose `kleya-noded` is too old for secrets, before one is sent. Only an operator
/// who allows other revisions gets that far.
pub(crate) async fn check_takes_secrets(bus: &mut KleyadBus, binding: &HostBinding) -> Result<()> {
    if !mismatch_allowed() {
        return Ok(());
    }
    // An older one says that all is well, whatever it is sent.
    let request = NodeControlRequest::Health {};
    let answer = ask_noded_raw(bus, binding, &request, "nothing was sent").await;
    if answer.is_ok_and(|answer| is_health(&answer)) {
        return Ok(());
    }
    Err(io(&format!(
        "kleya-noded on this Node cannot take secrets; nothing was sent. Update it with {Kleya} \
         node update"
    )))
}

/// Whether `answer` is one to `health` of any build that can take secrets. What it says of the Node
/// differs between builds, and nobody needs that here.
fn is_health(answer: &[u8]) -> bool {
    #[derive(serde::Deserialize)]
    struct Answer {
        kind: String,
    }
    serde_json::from_slice(answer).is_ok_and(|it: Answer| it.kind == "health")
}

/// What follows for a command that starts a program.
const NOT_STARTED: &str = "no program was started";
/// What follows if a change was asked for.
pub(crate) const NOT_KNOWN: &str = "what it did is not known";

pub(crate) fn unreadable(what_follows: &str) -> Error {
    io(&format!(
        "kleya-noded gave an answer that this kleya cannot read; {what_follows}"
    ))
}

/// Ask the `kleya-noded` of a Node on its control socket. `what_follows` is for the error about an
/// answer that nobody can read.
pub(crate) async fn ask_noded(
    bus: &mut KleyadBus,
    binding: &HostBinding,
    request: &NodeControlRequest,
    what_follows: &str,
) -> Result<NodeControlReply> {
    let reply = ask_noded_raw(bus, binding, request, what_follows).await?;
    serde_json::from_slice(&reply).map_err(|_| unreadable(what_follows))
}

async fn ask_noded_raw(
    bus: &mut KleyadBus,
    binding: &HostBinding,
    request: &NodeControlRequest,
    what_follows: &str,
) -> Result<Vec<u8>> {
    // With all its room at the start, because growing leaves copies behind.
    let mut payload = Zeroizing::new(Vec::with_capacity(IPC_FRAME_BYTES_MAX));
    serde_json::to_writer(&mut *payload, request).map_err(|_| io("cannot encode the secrets"))?;
    check_fits(&payload)?;
    let frame = CoreFrame::CapabilityControl {
        capability: CapabilityName::new("nodes")?,
        instance: "default".to_owned(),
        payload_b64: B64.encode(&payload),
    };
    match bus.remote_core(binding.clone(), frame).await? {
        CoreFrame::CapabilityControlReply { payload_b64 } => {
            let reply = B64.decode(payload_b64);
            reply.map_err(|_| unreadable(what_follows))
        }
        CoreFrame::Error { code, reason } => Err(map_core_error(code, &reason)),
        _ => Err(unreadable(what_follows)),
    }
}

/// Say that a new Node goes on although a part of the launch was left out, and what does the rest.
/// Nothing without `commands`, which only a launch has.
pub(crate) fn say_how_to_go_on(commands: &[String]) {
    if commands.is_empty() {
        return;
    }
    output::hint("the Node keeps running, and what needed the secrets was left out. To go on:");
    for command in commands {
        output::hint(format_args!("  {command}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_node_of_another_build_can_take_secrets_whatever_it_says_of_itself() {
        for (answer, expected) in [
            // The last build whose answer does not say how the Node is.
            (
                r#"{"kind":"health","capability":"nodes","instance":"default","revision":"r","status":"ok"}"#,
                true,
            ),
            (r#"{"kind":"health","something":{"new":1}}"#, true),
            // The first ones, which said that all is well whatever they were sent.
            (r#"{"capability":"nodes","status":"ok"}"#, false),
            (r#"{"kind":"ok"}"#, false),
            ("ok", false),
        ] {
            assert_eq!(is_health(answer.as_bytes()), expected, "{answer}");
        }
    }

    #[test]
    fn a_payload_leaves_room_for_what_is_around_it() {
        // Three bytes become four.
        let most = (IPC_FRAME_BYTES_MAX - FRAME_ROOM_BYTES) / 4 * 3;
        for (bytes, fits) in [(most - 1, true), (most, true), (most + 1, false)] {
            assert_eq!(check_fits(&vec![0; bytes]).is_ok(), fits, "{bytes}");
        }
        assert!(check_fits(&vec![0; RUN_CREDENTIALS_BYTES_MAX + 200]).is_ok());
    }
}
