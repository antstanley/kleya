//! Spaces capability CLI (`kleya space ...`) over local `caps/spaces/<space>.sock`,
//! remote `CoreFrame::CapabilityControl`, and one-shot `kleya-spaced worker` stdio JSON.
//!
//! `kleya-cli` links zero `aws-sdk-s3`, zero `redb`, and zero `space-nfs` crates.

#[cfg(target_os = "macos")]
use crate::interrupt::in_thread;
use crate::{
    bindings::{read_bounded_file, read_private_secret_file},
    bus::{
        ask_space, invalid_reply, is_invalid_reply, resolve_bin_dir, resolve_runtime_paths,
        KleyadBus, NODE_SPACED, SPACE_REPLY,
    },
    caller::Kleya,
    cap::{map_core_error, REMOTE_FAILURE, REMOTE_KLEYAD},
    clap_args::{
        KeyStoreArg, LeaseModeArg, SpaceCommand, SpaceDaemonCommand, SpaceScratchCommand,
        SpaceStoreCommand, SpaceWsCommand,
    },
    envelope::{print_json_data, print_json_list},
    interrupt::told_apart,
    output,
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use kleya_core::{
    remote::FRAME_MAX, util::shell_word, CapabilityName, Error, ParsedConfig, Result,
};
use kleya_ipc::{
    capability_socket_path, ensure_private_dir, verify_trusted_bin_dir, verify_trusted_executable,
    BusErrorCode, CoreErrorCode, CoreFrame, HostBinding, HostBindingState, RemoteCoreOptions,
};
use space_core::{
    access::AccessState,
    crypto::{
        random_bytes, seal_attach_subkeys, sign_space_grant, sign_space_grant_at,
        DecodedKeyEnvelope, HybridSigningKeyPair,
    },
    limits::{ACCESS_ATTEMPTS_MAX, GC_GRANT_TTL_SECONDS, IPC_VERSION_V1, RECOVER_LOST_BYTES_MAX},
    model::{
        worker::{WorkerLockAuthority, WorkerRequest, WorkerResponse},
        AuthorIdentity, Blake3Digest, GrantRole, IrohEndpointId as SpaceEndpointId, KeyEnvelope,
        KeyStoreKind, LeaseMode, MountSupport, RefusedWrites, SiteLabel, SpaceConfig, SpaceGrant,
        SpaceIpcErrorCode, SpaceIpcRequest, SpaceIpcResponse, SpaceName, WorkspaceName,
    },
};
use std::{
    fs,
    future::Future,
    io::{self, IsTerminal as _},
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use time::OffsetDateTime;
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    process::Command,
};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

mod access;
mod artifact;
mod author;
mod builds;
mod checkout;
mod creds;
pub(crate) mod enter;
mod exec;
mod formats;
mod grants;
mod host_env;
mod host_files;
mod init;
mod jj_config;
mod local_copy;
mod lost_record;
mod mount;
mod node_access;
mod owner;
mod place;
mod quarantine;
mod recover;
mod refused;
mod sign_commit;
mod silence;
mod start;
mod status;
mod store;
mod unmount;

pub(crate) use access::Change;
use access::INTERRUPTED;
pub(crate) use builds::Program;
use checkout::Checkouts;
pub(crate) use exec::Terminal;
pub(crate) use grants::{attach_new_node, enter_on_node, Scope, DEFAULT_WORKSPACE};
pub(crate) use local_copy::left_copy;
use local_copy::{Asked, Followed};
pub(crate) use node_access::{find_node, NodeAccess, NodeMember};
use owner::{overtaken, CurrentAccess, Owner};
pub(crate) use place::size;
pub(crate) use quarantine::has_unrestored;
pub use sign_commit::with_shim_command;
use start::{ask_or_start, is_absent, Unmounting};
pub(crate) use status::retained_store;
pub(crate) use unmount::unmount_at;

/// Instance by which a Node knows a capability that has no instances of its own.
const CAPABILITY_INSTANCE: &str = "default";
/// Lifetime of a grant for which the operator has not chosen one.
const GRANT_TTL_HOURS: u64 = 24;
/// Longest `kleya-spaced worker` response in bytes (16 MiB). A plan of `recover --ws` can list
/// `RECOVER_LOST_BYTES_MAX` of paths.
const WORKER_STDOUT_MAX: u64 = 16 * 1024 * 1024;
/// Time in which this process learns of a Ctrl-C that has already ended its worker.
const INTERRUPT_NOTICE_TIMEOUT: Duration = Duration::from_secs(1);
const _: () = assert!(WORKER_STDOUT_MAX >= 2 * RECOVER_LOST_BYTES_MAX as u64);

/// Dispatch `kleya space <subcommand>`. If it fails because the store cannot be used, say since
/// when.
pub async fn run_space(
    action: SpaceCommand,
    cfg: &ParsedConfig,
    cancel: &CancellationToken,
) -> Result<i32> {
    let space = action.space().and_then(|name| SpaceName::new(name).ok());
    // These document `10` for an interrupt, as for a question that was declined.
    let is_declined = matches!(
        action,
        SpaceCommand::Creds { .. } | SpaceCommand::Attach { .. }
    );
    // What a Node has not understood is explained where the Node is asked.
    let asks_here = !action.is_for_node();
    let mut ran = Box::pin(run_command(action, cfg, cancel)).await;
    if !is_declined {
        let what = space.as_ref().map_or_else(
            || "kleya space".to_owned(),
            |space| format!("space '{space}'"),
        );
        ran = ran.map_err(|err| told_apart(err, &what, cancel));
    }
    match (ran, space) {
        (Err(err), Some(space)) => {
            silence::hint_after(&space, &err, cancel).await;
            Err(if asks_here {
                builds::explained(&space, err, cancel).await
            } else {
                err
            })
        }
        (ran, _) => ran,
    }
}

#[allow(clippy::too_many_lines)]
async fn run_command(
    action: SpaceCommand,
    cfg: &ParsedConfig,
    cancel: &CancellationToken,
) -> Result<i32> {
    match action {
        SpaceCommand::Init(args) => init::run_init(args, cfg, cancel).await,
        SpaceCommand::Mount {
            name,
            mountpoint,
            ws,
            copy,
            lease_mode,
            site,
        } => {
            let options = mount::Options {
                mountpoint,
                workspace: ws.as_deref().map(parse_ws_name).transpose()?,
                copy,
                lease_mode: lease_mode.map(map_lease_mode),
                site,
            };
            mount::run(cfg, &name, options, cancel).await
        }
        SpaceCommand::Unmount {
            name,
            force,
            offline,
            discard,
            yes,
        } => {
            let space = parse_space_name(&name)?;
            let options = unmount::Options { force, offline };
            if discard {
                unmount::run_discard(cfg, &space, options, yes, cancel).await
            } else {
                unmount::run_unmount(&space, options, cancel).await
            }
        }
        SpaceCommand::Status { name, json } => {
            status::run_status(cfg, &parse_space_name(&name)?, json, cancel).await
        }
        SpaceCommand::Store {
            action: SpaceStoreCommand::Move { name, json },
        } => store::run_move(cfg, &parse_space_name(&name)?, json, cancel).await,
        SpaceCommand::Ws { action } => run_space_ws(cfg, action, cancel).await,
        SpaceCommand::Attach {
            name,
            node,
            ws,
            shared_write,
            mountpoint,
            no_mount,
            copy,
            lease_mode,
            grant_ttl_hours,
            site,
        } => {
            let options = |scope| AttachOptions {
                mountpoint,
                headless: no_mount,
                copy,
                scope,
                lease_mode: Some(map_lease_mode(lease_mode)),
                grant_ttl_hours,
                site,
            };
            grants::run_attach(cfg, &name, &node, (&ws, shared_write), options, cancel).await
        }
        SpaceCommand::Scratch { action } => run_space_scratch(action, cfg, cancel).await,
        SpaceCommand::Artifact { action } => artifact::run(action, cancel).await,
        SpaceCommand::Quarantine { action } => quarantine::run(action, cancel).await,
        SpaceCommand::Creds { action } => creds::run(action, cfg, cancel).await,
        SpaceCommand::VerifyCommit { name, rev, json } => {
            run_verify_commit(cfg, &name, &rev, json, cancel).await
        }
        SpaceCommand::SignCommit(args) => sign_commit::run(&args, cancel).await,
        SpaceCommand::Exec {
            name,
            ws,
            no_watch,
            own_variables,
            no_host_files,
            argv,
        } => {
            let target = (name.as_str(), ws.as_str());
            let checks = (!no_watch, !no_host_files);
            exec::run_space_exec(target, &own_variables, &argv, checks, cancel).await
        }
        SpaceCommand::Gc { name, dry_run } => {
            place::check_marks(cfg, &parse_space_name(&name)?, &format!("gc {name}"))?;
            run_space_gc(cfg, &name, dry_run, cancel).await
        }
        SpaceCommand::Recover {
            name,
            copied,
            ws,
            shared,
            mark,
            accept_loss,
            lost_record,
            dry_run,
            revoked,
            keep,
        } => {
            place::check_marks(cfg, &parse_space_name(&name)?, &format!("recover {name}"))?;
            match ws {
                Some(ws) => {
                    let mark = recover::lease_mark(&mark)?;
                    let options = recover::LeaseOptions { mark, accept_loss };
                    recover::run_recover_lease(cfg, &name, &ws, options, cancel).await
                }
                None if shared => {
                    let marks = recover::root_marks(&mark)?;
                    let options = recover::shared::RootOptions::new(&marks, accept_loss)?;
                    recover::shared::run_recover_shared(cfg, &name, options, cancel).await
                }
                None if copied => recover::run_recover_copied(cfg, &name, cancel).await,
                None if lost_record => {
                    let options = lost_record::Options {
                        dry_run,
                        removed: revoked,
                        keep,
                    };
                    lost_record::run_lost_record(cfg, &name, options, cancel).await
                }
                None => recover::run_recover_check(cfg, &name, cancel).await,
            }
        }
        SpaceCommand::Members { name, json } => access::run_members(cfg, &name, json, cancel).await,
        SpaceCommand::Revoke {
            name,
            node,
            member,
            publish,
        } => {
            let target = match (&node, &member) {
                (Some(node), _) => access::Target::Node(node),
                (None, member) => access::Target::Member(member.as_deref().unwrap_or_default()),
            };
            access::run_revoke(cfg, &name, target, publish.into(), cancel).await
        }
        SpaceCommand::RotateKeys { name, publish } => {
            access::run_rotate_keys(cfg, &name, publish.into(), cancel).await
        }
        SpaceCommand::Daemon { action } => match action {
            SpaceDaemonCommand::Status { name } => {
                let space_name = parse_space_name(&name)?;
                let status = SpaceIpcRequest::Status {
                    ipc_version: IPC_VERSION_V1,
                };
                match ask_local_space(&space_name, &status, cancel).await {
                    Ok(SpaceIpcResponse::Status { mounted, .. }) => {
                        output::line(format_args!("running mounted={mounted}"))?;
                    }
                    Err(e) if is_invalid_reply(&e) || matches!(e, Error::UserAborted) => {
                        return Err(e);
                    }
                    _ => output::line("stopped")?,
                }
                Ok(0)
            }
            SpaceDaemonCommand::Stop { name, force } => {
                let space_name = parse_space_name(&name)?;
                let offline = false;
                let options = unmount::Options { force, offline };
                unmount::unmount(&space_name, options, cancel).await?;
                output::line(format_args!("stopped kleya-spaced for '{space_name}'"))?;
                Ok(0)
            }
        },
    }
}

async fn run_verify_commit(
    cfg: &ParsedConfig,
    name: &str,
    rev: &str,
    json: bool,
    cancel: &CancellationToken,
) -> Result<i32> {
    let space_name = parse_space_name(name)?;
    let req = SpaceIpcRequest::VerifyCommit {
        ipc_version: IPC_VERSION_V1,
        rev: rev.to_owned(),
    };
    let checked = match ask_local_space(&space_name, &req, cancel).await {
        Ok(SpaceIpcResponse::CommitVerified {
            verified,
            cert_id,
            author,
        }) => CheckedCommit::signed_by(verified, cert_id, author),
        Ok(SpaceIpcResponse::CommitNotVerified { reason }) => CheckedCommit::refused(reason),
        Ok(SpaceIpcResponse::Error { code, reason }) => {
            return Err(map_space_ipc_error(code, space_name.as_str(), None, reason));
        }
        Ok(_) => {
            return Err(Error::Io(io::Error::other(
                "unexpected SpaceIpcResponse to VerifyCommit",
            )));
        }
        Err(e) if is_invalid_reply(&e) || matches!(e, Error::UserAborted) => return Err(e),
        Err(_) => verify_commit_unmounted(cfg, name, rev, cancel).await?,
    };
    checked.print(json)?;
    Ok(i32::from(!checked.verified))
}

/// Have a worker check a commit of the repository in the current directory.
async fn verify_commit_unmounted(
    cfg: &ParsedConfig,
    name: &str,
    rev: &str,
    cancel: &CancellationToken,
) -> Result<CheckedCommit> {
    let repo_path = std::env::current_dir()?.display().to_string();
    let request = |owner: &Owner, current: CurrentAccess| {
        Ok(WorkerRequest::VerifyCommit {
            config: Box::new(owner.config.clone()),
            subkeys: Box::new(current.subkeys),
            repo_path: repo_path.clone(),
            rev: rev.to_owned(),
        })
    };
    let mut owner = Owner::open(cfg, name, cancel).await?;
    match owner.ask(request, cancel).await? {
        WorkerResponse::CommitVerified {
            verified,
            cert_id,
            author,
        } => Ok(CheckedCommit::signed_by(verified, cert_id, author)),
        WorkerResponse::CommitNotVerified { reason } => Ok(CheckedCommit::refused(reason)),
        _ => Err(Error::Io(io::Error::other(
            "unexpected worker response to verify-commit",
        ))),
    }
}

/// What `kleya space verify-commit` prints.
#[derive(serde::Serialize)]
struct CheckedCommit {
    verified: bool,
    /// `null` if the commit is not verified, like `author`.
    cert_id: Option<Blake3Digest>,
    author: Option<AuthorIdentity>,
    /// Why it is not verified.
    reason: Option<String>,
}

impl CheckedCommit {
    fn signed_by(verified: bool, cert_id: Blake3Digest, author: AuthorIdentity) -> Self {
        Self {
            verified,
            cert_id: Some(cert_id),
            author: Some(author),
            reason: None,
        }
    }

    fn refused(reason: String) -> Self {
        Self {
            verified: false,
            cert_id: None,
            author: None,
            reason: Some(reason),
        }
    }

    fn print(&self, json: bool) -> Result<()> {
        if json {
            return print_json_data(self);
        }
        let verified = self.verified;
        if let Some(reason) = &self.reason {
            return output::line(format_args!("verified={verified} reason={reason}"));
        }
        let (Some(cert_id), Some(author)) = (&self.cert_id, &self.author) else {
            return output::line(format_args!("verified={verified}"));
        };
        output::line(format_args!(
            "verified={verified} cert_id={cert_id} author={} <{}>",
            author.author_name, author.author_email
        ))
    }
}

async fn run_space_gc(
    cfg: &ParsedConfig,
    name: &str,
    dry_run: bool,
    cancel: &CancellationToken,
) -> Result<i32> {
    let request = |owner: &Owner, current: CurrentAccess| {
        let mint = || {
            let workspace = parse_ws_name("gc")?;
            mint_worker_authority(&owner.root.signer, &current.state, workspace, Vec::new())
        };
        let lock = if dry_run { None } else { Some(mint()?) };
        Ok(WorkerRequest::Gc {
            config: Box::new(owner.config.clone()),
            subkeys: Box::new(current.subkeys),
            dry_run,
            lock: lock.map(Box::new),
        })
    };
    match Owner::open(cfg, name, cancel)
        .await?
        .ask(request, cancel)
        .await?
    {
        WorkerResponse::GcReport {
            dry_run,
            unreferenced_snapshots,
            unreferenced_packlets,
            retained_recent,
            expired_claims,
            deleted,
        } => {
            output::line(format_args!(
                "gc dry_run={dry_run} unreferenced_snapshots={} unreferenced_packlets={} \
                 retained_recent={retained_recent} expired_claims={expired_claims} \
                 deleted={deleted}",
                unreferenced_snapshots.len(),
                unreferenced_packlets.len()
            ))?;
            Ok(0)
        }
        _ => Err(Error::Io(io::Error::other(
            "unexpected worker response to gc",
        ))),
    }
}

/// Mint a fresh member key with a short writer grant for one worker request.
///
/// The worker gets the member's seeds, never those of the root key. An empty `workspaces` does
/// not limit the grant.
fn mint_worker_authority(
    root: &HybridSigningKeyPair,
    access: &AccessState,
    workspace: WorkspaceName,
    workspaces: Vec<WorkspaceName>,
) -> Result<WorkerLockAuthority> {
    let now = now_unix()?;
    let mldsa_seed = Zeroizing::new(random_bytes::<32>().map_err(map_space_err)?);
    let ed_seed = Zeroizing::new(random_bytes::<32>().map_err(map_space_err)?);
    let member_kp =
        HybridSigningKeyPair::from_seeds(*mldsa_seed, *ed_seed).map_err(map_space_err)?;
    let member = SpaceEndpointId::of_command(random_bytes::<16>().map_err(map_space_err)?);
    let grant = sign_space_grant(
        root,
        access,
        member,
        member_kp.public_key().clone(),
        GrantRole::Writer,
        workspaces,
        now,
        now.saturating_add(GC_GRANT_TTL_SECONDS),
    )
    .map_err(map_space_err)?;
    let authority = WorkerLockAuthority {
        member,
        workspace,
        mldsa65_seed_b64: B64.encode(mldsa_seed.as_slice()),
        ed25519_seed_b64: B64.encode(ed_seed.as_slice()),
        grant,
    };
    authority.validate().map_err(map_space_err)?;
    Ok(authority)
}

async fn run_space_ws(
    cfg: &ParsedConfig,
    action: SpaceWsCommand,
    cancel: &CancellationToken,
) -> Result<i32> {
    match action {
        SpaceWsCommand::Attach {
            name,
            ws,
            lease_mode,
            takeover,
            from,
        } => {
            let space_name = parse_space_name(&name)?;
            let ws_name = parse_ws_name(&ws)?;
            let from = match &from {
                Some(revision) => {
                    let place = (&space_name, &ws_name);
                    Some(checkout::From::new(place, revision, cancel).await?)
                }
                None => None,
            };
            let request = SpaceIpcRequest::WsAttach {
                ipc_version: IPC_VERSION_V1,
                workspace: ws_name.clone(),
                mode: lease_mode.map(map_lease_mode),
                takeover,
            };
            let answer = send_local_space_ipc(space_name.as_str(), &request);
            let goes_on =
                format!("workspace '{ws_name}' of space '{space_name}' is still being attached");
            let resp = unless_interrupted(answer, goes_on, cancel).await?;
            expect_space_ok(space_name.as_str(), Some(ws_name.as_str()), resp)?;
            let asked = Asked {
                cfg,
                host: AttachHost::HERE,
                space: &space_name,
                cancel,
            };
            if asked.follow_if_copied(&ws_name).await? == Followed::Interrupted {
                return Ok(INTERRUPTED);
            }
            output::line(format_args!(
                "attached workspace '{ws_name}' in space '{space_name}'"
            ))?;
            status::after_attach(&space_name, cancel).await;
            if let Some(from) = from {
                from.check_out().await?;
            } else if let Some(found) = Checkouts::here(&space_name, cancel).await {
                found.hint_begin(checkout::Host::Here, &space_name, &ws_name);
            }
            Ok(0)
        }
        SpaceWsCommand::Flush { name, ws } => {
            flush_workspace(&parse_space_name(&name)?, &parse_ws_name(&ws)?, cancel).await
        }
        SpaceWsCommand::Release { name, ws } => {
            release_workspace(&parse_space_name(&name)?, &parse_ws_name(&ws)?, cancel).await
        }
        SpaceWsCommand::List { name, json } => {
            list_workspaces(&parse_space_name(&name)?, json, cancel).await
        }
    }
}

async fn release_workspace(
    space_name: &SpaceName,
    ws_name: &WorkspaceName,
    cancel: &CancellationToken,
) -> Result<i32> {
    let request = SpaceIpcRequest::WsRelease {
        ipc_version: IPC_VERSION_V1,
        workspace: ws_name.clone(),
    };
    let answer = send_local_space_ipc(space_name.as_str(), &request);
    let goes_on = format!("workspace '{ws_name}' of space '{space_name}' is still being released");
    let resp = unless_interrupted(answer, goes_on, cancel).await?;
    expect_space_ok(space_name.as_str(), Some(ws_name.as_str()), resp)?;
    output::line(format_args!(
        "released workspace '{ws_name}' in space '{space_name}'"
    ))?;
    if let Some(status) = status::after_command(space_name, cancel).await {
        status::warn_of_local_commits(space_name, ws_name, &status);
        refused::hint_others(space_name, ws_name, &status);
    }
    Ok(0)
}

async fn list_workspaces(
    space_name: &SpaceName,
    json: bool,
    cancel: &CancellationToken,
) -> Result<i32> {
    let status = SpaceIpcRequest::Status {
        ipc_version: IPC_VERSION_V1,
    };
    let resp = ask_local_space(space_name, &status, cancel).await?;
    match resp {
        SpaceIpcResponse::Status {
            leased_workspaces, ..
        } => {
            if json {
                let items: Vec<serde_json::Value> = leased_workspaces
                    .iter()
                    .map(|w| serde_json::json!({ "workspace": w }))
                    .collect();
                print_json_list(&items)?;
            } else {
                for ws in leased_workspaces {
                    output::line(&ws)?;
                }
            }
            Ok(0)
        }
        SpaceIpcResponse::Error { code, reason } => {
            Err(map_space_ipc_error(code, space_name.as_str(), None, reason))
        }
        _ => Err(Error::Io(io::Error::other("unexpected status response"))),
    }
}

async fn run_space_scratch(
    action: SpaceScratchCommand,
    cfg: &ParsedConfig,
    cancel: &CancellationToken,
) -> Result<i32> {
    let (name, clean) = match action {
        SpaceScratchCommand::Path { name } => (name, false),
        SpaceScratchCommand::Clean {
            name,
            host_files: true,
        } => {
            let space = parse_space_name(&name)?;
            return host_files::run_clean(cfg, &space, cancel).await;
        }
        SpaceScratchCommand::Clean { name, .. } => (name, true),
    };
    let mp = mounted_space_root(&name, cancel).await?;
    let scratch = mp.join("scratch");
    if clean {
        if scratch.exists() {
            for entry in fs::read_dir(&scratch)? {
                let entry = entry?;
                let path = entry.path();
                if path.is_dir() {
                    fs::remove_dir_all(&path)?;
                } else {
                    fs::remove_file(&path)?;
                }
            }
        }
        output::line(format_args!("cleaned {}", scratch.display()))?;
    } else {
        output::line(scratch.display())?;
    }
    Ok(0)
}

/// Where a Space is attached.
#[derive(Clone, Copy)]
enum AttachHost<'a> {
    Local {
        /// The Space is mounted, and must not be opened anew if it is not any more.
        only_renews: bool,
    },
    Node(&'a HostBinding),
}

impl AttachHost<'_> {
    /// This host, for a Space that may have to be opened.
    const HERE: Self = Self::Local { only_renews: false };
}

impl<'a> AttachHost<'a> {
    /// The Node, or `None` for this host.
    const fn binding(self) -> Option<&'a HostBinding> {
        match self {
            Self::Local { .. } => None,
            Self::Node(binding) => Some(binding),
        }
    }
}

/// What the operator wants to be attached there.
pub(crate) struct AttachOptions {
    /// `None` leaves the choice to the daemon.
    pub(crate) mountpoint: Option<String>,
    /// Attach without a mount.
    pub(crate) headless: bool,
    /// Copy workspaces to the host instead of mounting the Space.
    pub(crate) copy: bool,
    /// What the grant allows, and the workspace to attach.
    pub(crate) scope: Scope,
    /// `None` leaves a held workspace in its mode, and attaches another as `strict`.
    pub(crate) lease_mode: Option<LeaseMode>,
    pub(crate) grant_ttl_hours: u64,
    /// Label for the grant.
    pub(crate) site: Option<SiteLabel>,
}

impl AttachOptions {
    /// To enter a Space on a Node. A workspace that it holds keeps its mode.
    pub(crate) const fn to_enter(scope: Scope, site: Option<SiteLabel>) -> Self {
        Self {
            mountpoint: None,
            headless: false,
            copy: false,
            scope,
            lease_mode: None,
            grant_ttl_hours: GRANT_TTL_HOURS,
            site,
        }
    }
}

/// Label for the grant of this host: the flag, or what the configuration of the Space says.
fn local_site(flag: Option<SiteLabel>, config: &SpaceConfig) -> Option<SiteLabel> {
    let configured = || config.hydration.as_ref()?.local_site.clone();
    flag.or_else(configured)
}

/// Read the access record, sign a grant that takes account of it, and send grant and keys.
///
/// The daemon refuses them if the access record has changed since. They are then made again,
/// unless the new record ends the grant: someone has just revoked this member.
///
/// Returns the grant, and what the access record says by which it was made.
async fn attach_space(
    cfg: &ParsedConfig,
    owner: &mut Owner,
    host: AttachHost<'_>,
    options: &AttachOptions,
    cancel: &CancellationToken,
) -> Result<(SpaceGrant, AccessState)> {
    let name = owner.config.space_name.clone();
    let workspace = options.scope.attached().map(WorkspaceName::as_str);
    let mut current = owner.current(cancel).await?;
    if let AttachHost::Node(binding) = host {
        check_can_run_on_node(name.as_str())?;
        start_remote_space(cfg, binding, &name, cancel).await?;
    }
    let mut has_warned = false;
    let mut unmounting = Unmounting::new(name.as_str());
    let mut attempts = 0;
    while attempts < ACCESS_ATTEMPTS_MAX {
        let enrolled = enroll(cfg, host, &name, options.copy, cancel).await;
        if let (AttachHost::Node(binding), true) = (host, has_ended(&enrolled)) {
            unmounting.pause_unless(cancel).await?;
            start_remote_space(cfg, binding, &name, cancel).await?;
            continue;
        }
        let enrolled = enrolled?;
        let asked = formats::prepare_grant(owner, &enrolled, host.binding(), cancel);
        let raised_later = asked.await?;
        let (grant, request) = build_attach_grant_request(owner, &current, enrolled, options)?;
        if current.state.revocations().names(&grant.member) && !has_warned {
            let member = &grant.member;
            output::hint(format_args!(
                "{member} was revoked from Space '{name}'; this gives it access again"
            ));
            has_warned = true;
        }
        let reply = deliver(cfg, host, &name, &request, cancel).await;
        if has_ended(&reply) {
            // The next daemon has other keys, so the grant is made again for it. The record may
            // be the same, and this was no attempt.
            unmounting.pause_unless(cancel).await?;
            if let AttachHost::Node(binding) = host {
                start_remote_space(cfg, binding, &name, cancel).await?;
            }
            continue;
        }
        attempts += 1;
        let reply = reply?;
        let refused = matches!(
            reply,
            SpaceIpcResponse::Error {
                code: SpaceIpcErrorCode::Unauthorized,
                ..
            }
        );
        if !refused {
            expect_space_ok(name.as_str(), workspace, reply)?;
            if raised_later.is_some() {
                owner.raise_format(raised_later, cancel).await?;
            }
            return Ok((grant, current.state));
        }
        let now = owner.current(cancel).await?;
        let is_same = now.state.key_id() == current.state.key_id();
        if is_same || now.state.revocations().ended_at(&grant).is_some() {
            return expect_space_ok(name.as_str(), workspace, reply).and(Err(overtaken()));
        }
        current = now;
    }
    Err(overtaken())
}

/// Whether a daemon that ran a moment ago has begun to end since, or has ended. It has not carried
/// out the request then.
fn has_ended(reply: &Result<SpaceIpcResponse>) -> bool {
    match reply {
        Ok(reply) => reply.is_stopping(),
        Err(Error::Io(err)) => is_absent(err) || has_ended_on_node(&err.to_string()),
        Err(Error::InstanceNotFound { region, .. }) => region == REMOTE_KLEYAD,
        Err(_) => false,
    }
}

/// Whether the `kleyad` of a Node says in `error` that it did not reach the daemon. For some
/// milliseconds after an unmount, it still lists a daemon whose socket is gone.
fn has_ended_on_node(error: &str) -> bool {
    use io::ErrorKind::{ConnectionRefused, NotFound};
    let Some(reason) = error.strip_prefix(REMOTE_FAILURE) else {
        return false;
    };
    let is_unlisted = reason.starts_with("the daemon of space ") && reason.contains("not running");
    is_unlisted
        || [NotFound, ConnectionRefused]
            .map(|it| it.to_string())
            .contains(&reason.into())
}

/// Ask the daemon of a Space on `host` for its keys, and check that it can be given a grant.
async fn enroll(
    cfg: &ParsedConfig,
    host: AttachHost<'_>,
    space: &SpaceName,
    is_copy: bool,
    cancel: &CancellationToken,
) -> Result<SpaceIpcResponse> {
    let AttachHost::Node(binding) = host else {
        let enrolled = enroll_local_space(cfg, space.as_str(), cancel).await?;
        check_enrolled(None, &enrolled)?;
        if is_copy {
            check_can_copy(space, host, &enrolled)?;
        } else {
            check_can_mount_here(space, &enrolled)?;
        }
        return Ok(enrolled);
    };
    let request = SpaceIpcRequest::EnrollInfo {
        ipc_version: IPC_VERSION_V1,
    };
    let enrolled = send_remote_space_ipc(cfg, binding, space.as_str(), &request, cancel).await?;
    let paired = binding.node_endpoint.as_ref();
    check_enrolled(paired.map(kleya_core::IrohEndpointId::as_str), &enrolled)?;
    if is_copy {
        check_can_copy(space, host, &enrolled)?;
    }
    Ok(enrolled)
}

/// Send an `attach-grant` to the daemon that was just enrolled.
async fn deliver(
    cfg: &ParsedConfig,
    host: AttachHost<'_>,
    space: &SpaceName,
    request: &SpaceIpcRequest,
    cancel: &CancellationToken,
) -> Result<SpaceIpcResponse> {
    match host {
        AttachHost::Local { only_renews } => {
            if only_renews {
                // After the enrollment: a daemon replaces its key when its grant ends, so it
                // refuses this request if the Space is unmounted or suspended from here on.
                place::check_still_mounted(space, cancel).await?;
            }
            let answer = send_local_space_ipc(space.as_str(), request);
            let goes_on = format!("space '{space}' is still being attached");
            unless_interrupted(answer, goes_on, cancel).await
        }
        AttachHost::Node(binding) => {
            send_remote_space_ipc(cfg, binding, space.as_str(), request, cancel).await
        }
    }
}

/// Send one frame to the `kleyad` of a Node, and return its answer.
async fn ask_node(
    cfg: &ParsedConfig,
    binding: &HostBinding,
    frame: CoreFrame,
    cancel: &CancellationToken,
) -> Result<CoreFrame> {
    let ask = async {
        let mut bus = KleyadBus::connect_or_start(cfg, &resolve_runtime_paths()?).await?;
        bus.remote_core(binding.clone(), frame).await
    };
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(Error::UserAborted),
        reply = ask => reply,
    }
}

/// Refuse a Space whose name stands for something else when a Node is asked to start it.
pub(crate) fn check_can_run_on_node(space: &str) -> Result<()> {
    if space == CAPABILITY_INSTANCE {
        return Err(Error::ConfigInvalid {
            reason: format!(
                "a Space named '{space}' cannot run on a Node, because that name stands for the \
                 capability itself there; it can only be mounted on this machine"
            ),
        });
    }
    Ok(())
}

/// Have a Node start the daemon of a Space, unless it runs.
async fn start_remote_space(
    cfg: &ParsedConfig,
    binding: &HostBinding,
    space: &SpaceName,
    cancel: &CancellationToken,
) -> Result<()> {
    let frame = CoreFrame::EnableCapability {
        capability: CapabilityName::new("spaces")?,
        instance: space.to_string(),
    };
    match ask_node(cfg, binding, frame, cancel).await? {
        CoreFrame::Ok => Ok(()),
        CoreFrame::Error { code, reason } => Err(map_core_error(code, &reason)),
        _ => Err(Error::Io(io::Error::other(
            "unexpected CoreFrame reply to EnableCapability",
        ))),
    }
}

/// Refuse a host that names another endpoint than the one it was `paired` with. Its grant would
/// be shown as that of someone else, and `kleya space revoke --node` would not end it.
fn check_enrolled(paired: Option<&str>, enrolled: &SpaceIpcResponse) -> Result<()> {
    let SpaceIpcResponse::EnrollInfo { endpoint_id, .. } = enrolled else {
        return Ok(());
    };
    let is_other = paired.is_some_and(|paired| paired != endpoint_id.to_hex());
    if is_other || endpoint_id.is_command() {
        return Err(Error::Io(io::Error::other(format!(
            "the host calls itself {endpoint_id}, which is not its endpoint; it was not attached"
        ))));
    }
    Ok(())
}

/// Refuse to sign a grant for a mount that this machine can never make.
///
/// If the daemon could not find out, the mount itself says what is wrong. A daemon keeps its answer
/// and goes on running, so the message says how to have the machine tried again.
fn check_can_mount_here(space: &SpaceName, enrolled: &SpaceIpcResponse) -> Result<()> {
    let SpaceIpcResponse::EnrollInfo {
        mount_support: Some(MountSupport::Impossible { reason }),
        ..
    } = enrolled
    else {
        return Ok(());
    };
    Err(Error::ConfigInvalid {
        reason: format!(
            "this machine cannot mount a Space: {reason}; if that has changed since, run `kleya \
             space daemon stop {space}` and repeat the command"
        ),
    })
}

/// Refuse to sign a grant for a local copy that the daemon of `host` does not know how to make. It
/// says whether it can mount since the version that can.
fn check_can_copy(
    space: &SpaceName,
    host: AttachHost<'_>,
    enrolled: &SpaceIpcResponse,
) -> Result<()> {
    let is_old = matches!(
        enrolled,
        SpaceIpcResponse::EnrollInfo {
            mount_support: None,
            ..
        }
    );
    if !is_old {
        return Ok(());
    }
    let update = match host {
        AttachHost::Local { .. } => {
            format!("`{Kleya} update` and `{Kleya} space unmount {space}`")
        }
        AttachHost::Node(binding) => builds::replacement_on_node(space, binding),
    };
    Err(Error::ConfigInvalid {
        reason: format!(
            "the kleya-spaced that serves space '{space}' is older than this kleya and makes no \
             local copies; run {update}, and repeat the command"
        ),
    })
}

/// Ask the local daemon of a Space for its keys, and start it if it does not answer.
async fn enroll_local_space(
    cfg: &ParsedConfig,
    name: &str,
    cancel: &CancellationToken,
) -> Result<SpaceIpcResponse> {
    let request = SpaceIpcRequest::EnrollInfo {
        ipc_version: IPC_VERSION_V1,
    };
    ask_or_start(cfg, name, &request, cancel).await
}

/// Mint a signed `SpaceGrant` and wrap the current keys under the daemon's `ML-KEM-768`
/// encapsulation key bound to it.
fn build_attach_grant_request(
    owner: &Owner,
    current: &CurrentAccess,
    enrolled: SpaceIpcResponse,
    options: &AttachOptions,
) -> Result<(SpaceGrant, SpaceIpcRequest)> {
    let (endpoint_id, member_public_key, mlkem768_encaps_key_b64) = match enrolled {
        SpaceIpcResponse::EnrollInfo {
            endpoint_id,
            member_public_key,
            mlkem768_encaps_key_b64,
            ..
        } => (endpoint_id, member_public_key, mlkem768_encaps_key_b64),
        SpaceIpcResponse::Error { code, reason } => {
            let space = owner.config.space_name.as_str();
            return Err(map_space_ipc_error(code, space, None, reason));
        }
        _ => {
            return Err(Error::Io(io::Error::other(
                "expected EnrollInfo response from kleya-spaced",
            )))
        }
    };
    let now = now_unix()?;
    let ttl_secs = options
        .grant_ttl_hours
        .clamp(1, 24 * 30)
        .saturating_mul(3600);
    let grant = sign_space_grant_at(
        options.site.clone(),
        &owner.root.signer,
        &current.state,
        endpoint_id,
        member_public_key,
        GrantRole::Writer,
        options.scope.signed(),
        now,
        now.saturating_add(ttl_secs),
    )
    .map_err(map_space_err)?;
    let wrapped = seal_attach_subkeys(&mlkem768_encaps_key_b64, &grant, &current.subkeys)
        .map_err(map_space_err)?;
    let request = SpaceIpcRequest::AttachGrant {
        ipc_version: IPC_VERSION_V1,
        config: Box::new(owner.config.clone()),
        grant: Box::new(grant.clone()),
        mlkem768_ciphertext_b64: wrapped.mlkem768_ciphertext_b64,
        sealed_subkeys_b64: wrapped.sealed_subkeys_b64,
        mountpoint: options.mountpoint.clone(),
        headless: options.headless,
        copy: options.copy,
        workspace: options.scope.attached().cloned(),
        lease_mode: options.lease_mode,
    };
    request.validate().map_err(map_space_err)?;
    Ok((grant, request))
}

/// What is known of a Space on a Node after it was asked to unmount there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RemoteUnmount {
    /// Its edits are stored. What else is lost with the Node, if anything.
    Confirmed { left: Option<String> },
    /// The Node does not run this Space.
    NotAttached,
    /// Its edits may not be stored.
    Unconfirmed {
        reason: String,
        /// Whether the Node answers at all.
        reachable: bool,
    },
}

/// Names of the Spaces that are configured on this host, in order.
pub(crate) fn configured_spaces() -> Result<Vec<SpaceName>> {
    configured_in(&spaces_config_dir()?)
}

/// [`configured_spaces`] for a command that creates nothing, also not their directory.
pub(crate) fn configured_spaces_here() -> Result<Vec<SpaceName>> {
    let dir = spaces_config_path()?;
    if dir.try_exists()? {
        return configured_in(&dir);
    }
    Ok(Vec::new())
}

fn configured_in(dir: &Path) -> Result<Vec<SpaceName>> {
    let mut names = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.extension().is_none_or(|kind| kind != "json") {
            continue;
        }
        let stem = path.file_stem().and_then(|stem| stem.to_str());
        // Only a file with the name of a Space can belong to one.
        names.extend(stem.and_then(|stem| SpaceName::new(stem).ok()));
    }
    names.sort();
    Ok(names)
}

/// Ask a Space on a Node to unmount, and wait for `limit`. Returns nothing if the command is
/// cancelled.
pub(crate) async fn unmount_remote_space(
    cfg: &ParsedConfig,
    binding: &HostBinding,
    space: &SpaceName,
    force: bool,
    limit: Duration,
    cancel: &CancellationToken,
) -> Option<RemoteUnmount> {
    assert_eq!(binding.state, HostBindingState::Paired);
    let request = SpaceIpcRequest::Unmount {
        ipc_version: IPC_VERSION_V1,
        force,
        offline: false,
        discard: false,
    };
    let answer = tokio::select! {
        biased;
        () = cancel.cancelled() => return None,
        answer = tokio::time::timeout(limit, ask_space_on_node(cfg, binding, space, &request)) => {
            answer
        }
    };
    let unconfirmed = |reason: String, reachable| RemoteUnmount::Unconfirmed { reason, reachable };
    Some(match answer {
        Ok(Ok(answer)) => read_unmount_answer(space, answer),
        // An answer that breaks the protocol is one. The next request may be understood.
        Ok(Err(err)) => unconfirmed(err.to_string(), is_invalid_reply(&err)),
        Err(_) => unconfirmed(format!("no answer within {} s", limit.as_secs()), true),
    })
}

/// What is said of an answer that breaks the protocol.
const UNREADABLE: &str = "the answer cannot be read";

/// What a Node said to a request for one of its Spaces.
#[derive(Debug, Clone, PartialEq)]
enum NodeAnswer {
    /// The Space itself answered.
    Space(Box<SpaceIpcResponse>),
    /// The Space has answered with something that this `kleya` does not know.
    Unreadable,
    /// The Node does not run this Space.
    NotAttached,
    Failed {
        reason: String,
        /// Whether the Node answers at all.
        reachable: bool,
    },
}

/// Send one request to a Space on a Node. Fails if the local `kleyad` cannot be used.
async fn ask_space_on_node(
    cfg: &ParsedConfig,
    binding: &HostBinding,
    space: &SpaceName,
    request: &SpaceIpcRequest,
) -> Result<NodeAnswer> {
    let payload = serde_json::to_vec(request).map_err(|e| Error::Io(io::Error::other(e)))?;
    let frame = CoreFrame::CapabilityControl {
        capability: CapabilityName::new("spaces")?,
        instance: space.to_string(),
        payload_b64: B64.encode(payload),
    };
    let mut bus = KleyadBus::connect_or_start(cfg, &resolve_runtime_paths()?).await?;
    let options = RemoteCoreOptions::default();
    let answer = bus.try_remote_core(binding.clone(), frame, options).await?;
    Ok(match answer {
        Ok(answer) => match read_node_answer(answer.frame) {
            NodeAnswer::Space(answer) => {
                NodeAnswer::Space(Box::new(builds::answer_of(space, Some(binding), *answer)))
            }
            answer => answer,
        },
        Err(failure) => NodeAnswer::Failed {
            // The Node had the request, or another command is in the way. The next one may pass.
            reachable: matches!(failure.code, BusErrorCode::Stale | BusErrorCode::Busy),
            reason: failure.reason,
        },
    })
}

/// That a Space is not attached is said by the Node's `kleyad`: `not-found` from the Space itself
/// is about something else that is missing.
fn read_node_answer(frame: CoreFrame) -> NodeAnswer {
    let reason = match frame {
        CoreFrame::CapabilityControlReply { payload_b64 } => match read_space_reply(&payload_b64) {
            Ok(answer) => return NodeAnswer::Space(Box::new(answer)),
            Err(_) => return NodeAnswer::Unreadable,
        },
        CoreFrame::Error {
            code: CoreErrorCode::NotFound,
            ..
        } => return NodeAnswer::NotAttached,
        CoreFrame::Error { reason, .. } => reason,
        _ => UNREADABLE.to_owned(),
    };
    NodeAnswer::Failed {
        reason,
        reachable: true,
    }
}

/// Only `unmounted` from the Space, without unflushed edits, confirms anything.
fn read_unmount_answer(space: &SpaceName, answer: NodeAnswer) -> RemoteUnmount {
    let reason = match answer {
        NodeAnswer::Space(answer) => match *answer {
            SpaceIpcResponse::Unmounted {
                store_retained,
                durability,
                stuck_mount: _,
                lost_writes,
                refused_writes,
                refused_writes_left_out,
                host_files_left,
            } => {
                let refused = RefusedWrites {
                    writes: refused_writes,
                    left_out: refused_writes_left_out,
                };
                unmount::hint_each([
                    lost_writes,
                    refused::note(space.as_str(), &refused),
                    host_files::left_note(host_files_left),
                ]);
                match unmount::Kept::new(store_retained, durability) {
                    None => return RemoteUnmount::Confirmed { left: None },
                    Some(kept) if kept.has_every_edit_stored() => {
                        let left = Some(kept.to_string());
                        return RemoteUnmount::Confirmed { left };
                    }
                    Some(kept) => kept.to_string(),
                }
            }
            SpaceIpcResponse::Error { reason, .. } => reason,
            _ => UNREADABLE.to_owned(),
        },
        NodeAnswer::Unreadable => UNREADABLE.to_owned(),
        NodeAnswer::NotAttached => return RemoteUnmount::NotAttached,
        NodeAnswer::Failed { reason, reachable } => {
            return RemoteUnmount::Unconfirmed { reason, reachable };
        }
    };
    RemoteUnmount::Unconfirmed {
        reason,
        reachable: true,
    }
}

/// Decode and validate the reply of a Space on a Node.
pub(crate) fn read_space_reply(payload_b64: &str) -> Result<SpaceIpcResponse> {
    let invalid = || invalid_reply(NODE_SPACED, SPACE_REPLY);
    let raw = B64.decode(payload_b64).map_err(|_| invalid())?;
    let reply: SpaceIpcResponse = serde_json::from_slice(&raw).map_err(|_| invalid())?;
    reply.validate().map_err(|_| invalid())?;
    Ok(reply)
}

/// Whether SIGINT ended a process.
fn was_interrupted(status: std::process::ExitStatus) -> bool {
    use std::os::unix::process::ExitStatusExt as _;
    status.signal() == Some(nix::sys::signal::Signal::SIGINT as i32)
}

/// The error for a worker at `spaced` that `signal` has ended. macOS ends a program with SIGKILL
/// whose file was overwritten, because its signature does not fit any more. Other things do that
/// too, so this only says that it can be the reason.
fn ended_by(signal: i32, spaced: &Path, is_macos: bool) -> Error {
    let name = nix::sys::signal::Signal::try_from(signal);
    let name = name.map_or_else(|_| format!("signal {signal}"), |it| it.as_str().to_owned());
    let mut message = format!("the kleya-spaced worker was ended by {name} before it answered");
    if is_macos && signal == nix::sys::signal::Signal::SIGKILL as i32 {
        let file = shell_word(&spaced.display().to_string());
        message = format!(
            "{message}. macOS does this to a program that was copied over an older one. If that \
             is the case, run: cp {file} {file}.new && mv {file}.new {file}"
        );
    }
    Error::Io(io::Error::other(message))
}

/// Run the worker for one request.
///
/// Without `cancel` nothing interrupts it: it gets its own process group, so that SIGINT from the
/// terminal does not reach it, and it goes on if this process ends.
async fn invoke_spaced_worker(
    spaced: &Path,
    req: &WorkerRequest,
    cancel: Option<&CancellationToken>,
) -> Result<WorkerResponse> {
    req.validate().map_err(map_space_err)?;
    let encoded =
        Zeroizing::new(serde_json::to_vec(req).map_err(|e| Error::Io(io::Error::other(e)))?);
    let mut command = Command::new(spaced);
    command
        .arg("worker")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(cancel.is_some());
    if cancel.is_none() {
        command.process_group(0);
    }
    let mut child = command.spawn()?;
    let mut stdin = child.stdin.take();
    let sent = async {
        let Some(stdin) = stdin.as_mut() else {
            return Ok(());
        };
        stdin.write_all(&encoded).await?;
        stdin.shutdown().await
    };
    // Looked at when the worker has ended, which can be the reason for a failure.
    let sent = sent.await;
    drop(stdin);
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| Error::Io(io::Error::other("kleya-spaced worker stdout unavailable")))?
        .take(WORKER_STDOUT_MAX + 1);
    let mut out_bytes = Vec::new();
    let cancelled = async {
        match cancel {
            Some(cancel) => cancel.cancelled().await,
            None => std::future::pending().await,
        }
    };
    tokio::select! {
        biased;
        () = cancelled => {
            let _ = child.kill().await;
            return Err(Error::UserAborted);
        }
        res = stdout.read_to_end(&mut out_bytes) => {
            res?;
        }
    }
    let status = child.wait().await?;
    if let Some(cancel) = cancel.filter(|_| was_interrupted(status)) {
        // Ctrl-C reaches the worker too, and can end it before this process sees its own signal.
        if tokio::time::timeout(INTERRUPT_NOTICE_TIMEOUT, cancel.cancelled())
            .await
            .is_ok()
        {
            return Err(Error::UserAborted);
        }
    }
    let ended_by_signal = std::os::unix::process::ExitStatusExt::signal(&status);
    if let Some(signal) = ended_by_signal {
        return Err(ended_by(signal, spaced, cfg!(target_os = "macos")));
    }
    sent?;
    if out_bytes.len() as u64 > WORKER_STDOUT_MAX {
        return Err(Error::Io(io::Error::other(
            "kleya-spaced worker response exceeded 16 MiB",
        )));
    }
    serde_json::from_slice(&out_bytes)
        .map_err(|_| invalid_reply("kleya-spaced worker", "WorkerResponse"))
}

/// Wait for `answer` of a daemon. An interrupt ends only the wait, because the daemon carries out
/// what it was asked for. `goes_on` says what that is.
async fn unless_interrupted<T>(
    answer: impl Future<Output = Result<T>>,
    goes_on: String,
    cancel: &CancellationToken,
) -> Result<T> {
    tokio::select! {
        biased;
        answer = answer => answer,
        () = cancel.cancelled() => Err(Error::NodeWaitCancelled { node: goes_on }),
    }
}

/// Have the daemon store every edit of a workspace. An interrupt ends only the wait for that.
async fn flush_workspace(
    space: &SpaceName,
    workspace: &WorkspaceName,
    cancel: &CancellationToken,
) -> Result<i32> {
    let request = SpaceIpcRequest::WsFlush {
        ipc_version: IPC_VERSION_V1,
        workspace: workspace.clone(),
    };
    let answer = tokio::select! {
        biased;
        answer = send_local_space_ipc(space.as_str(), &request) => answer?,
        () = cancel.cancelled() => {
            output::hint("interrupted; the workspace is still being flushed");
            return Ok(INTERRUPTED);
        }
    };
    expect_space_ok(space.as_str(), Some(workspace.as_str()), answer)?;
    if let Some(status) = status::after_command(space, cancel).await {
        local_copy::warn_of_left_out(workspace, &status);
        refused::hint_others(space, workspace, &status);
    }
    output::line(format_args!(
        "flushed workspace '{workspace}' in space '{space}'"
    ))?;
    Ok(0)
}

/// [`send_local_space_ipc`] until the user interrupts, which is [`Error::UserAborted`].
async fn ask_local_space(
    space: &SpaceName,
    request: &SpaceIpcRequest,
    cancel: &CancellationToken,
) -> Result<SpaceIpcResponse> {
    tokio::select! {
        biased;
        answer = send_local_space_ipc(space.as_str(), request) => answer,
        () = cancel.cancelled() => Err(Error::UserAborted),
    }
}

pub(crate) async fn send_local_space_ipc(
    space_name: &str,
    req: &SpaceIpcRequest,
) -> Result<SpaceIpcResponse> {
    req.validate().map_err(map_space_err)?;
    let paths = resolve_runtime_paths()?;
    let cap = CapabilityName::new("spaces")?;
    let socket = capability_socket_path(&paths.runtime_dir, &cap, space_name)?;
    match ask_space(&socket, req).await {
        // The kind stays, because callers go by it.
        Err(Error::Io(err)) if is_absent(&err) => {
            let space = parse_space_name(space_name)?;
            let text = enter::not_served(&space);
            Err(Error::Io(io::Error::new(err.kind(), text)))
        }
        Ok(answer) => Ok(builds::answer_of(
            &parse_space_name(space_name)?,
            None,
            answer,
        )),
        Err(err) => Err(err),
    }
}

async fn send_remote_space_ipc(
    cfg: &ParsedConfig,
    binding: &HostBinding,
    space_name: &str,
    req: &SpaceIpcRequest,
    cancel: &CancellationToken,
) -> Result<SpaceIpcResponse> {
    req.validate().map_err(map_space_err)?;
    let payload = serde_json::to_vec(req).map_err(|e| Error::Io(io::Error::other(e)))?;
    let frame = CoreFrame::CapabilityControl {
        capability: CapabilityName::new("spaces")?,
        instance: space_name.to_owned(),
        payload_b64: B64.encode(payload),
    };
    match ask_node(cfg, binding, frame, cancel).await? {
        CoreFrame::CapabilityControlReply { payload_b64 } => {
            let (space, answer) = (
                parse_space_name(space_name)?,
                read_space_reply(&payload_b64),
            );
            let answer = answer.map(|it| builds::answer_of(&space, Some(binding), it));
            builds::explained_answer(&space, Some(binding), answer, cancel).await
        }
        CoreFrame::Error { code, reason } => Err(map_core_error(code, &reason)),
        _ => Err(Error::Io(io::Error::other(
            "unexpected CoreFrame reply to CapabilityControl",
        ))),
    }
}

async fn mounted_space_root(name: &str, cancel: &CancellationToken) -> Result<PathBuf> {
    let space_name = parse_space_name(name)?;
    let status = SpaceIpcRequest::Status {
        ipc_version: IPC_VERSION_V1,
    };
    let resp = ask_local_space(&space_name, &status, cancel).await?;
    match resp {
        SpaceIpcResponse::Status {
            mounted: true,
            mountpoint: Some(mp),
            ..
        } => Ok(PathBuf::from(mp)),
        SpaceIpcResponse::Status {
            copy: Some(copy), ..
        } if copy.state.is_in_use() => Err(Error::ConfigInvalid {
            reason: format!(
                "this command needs a host that mounts space '{space_name}', and this one has a \
                 local copy of it"
            ),
        }),
        SpaceIpcResponse::Status { .. } => Err(Error::ConfigInvalid {
            reason: format!(
                "space '{space_name}' is not mounted; run: {Kleya} space mount {space_name}"
            ),
        }),
        SpaceIpcResponse::Error { code, reason } => {
            Err(map_space_ipc_error(code, space_name.as_str(), None, reason))
        }
        _ => Err(Error::Io(io::Error::other("unexpected status reply"))),
    }
}

/// Fail unless this host mounts the Space or has a local copy of it.
async fn check_has_files(name: &str, cancel: &CancellationToken) -> Result<()> {
    let space = parse_space_name(name)?;
    let request = SpaceIpcRequest::Status {
        ipc_version: IPC_VERSION_V1,
    };
    let answer = ask_local_space(&space, &request, cancel).await;
    if let Ok(SpaceIpcResponse::Status {
        copy: Some(copy), ..
    }) = answer
    {
        if copy.state.is_in_use() {
            return Ok(());
        }
    }
    mounted_space_root(name, cancel).await.map(drop)
}

fn find_trusted_spaced(cfg: &ParsedConfig) -> Result<PathBuf> {
    let bin_dir = resolve_bin_dir(cfg)?;
    verify_trusted_bin_dir(&bin_dir)?;
    let candidate = bin_dir.join("kleya-spaced");
    if !candidate.exists() {
        return Err(Error::ConfigInvalid {
            reason: format!(
                "kleya-spaced is not installed in {}; run: {Kleya} cap enable spaces",
                bin_dir.display()
            ),
        });
    }
    verify_trusted_executable(&bin_dir, "kleya-spaced")
}

fn spaces_config_dir() -> Result<PathBuf> {
    let dir = spaces_config_path()?;
    ensure_private_dir(&dir)?;
    Ok(dir)
}

fn spaces_config_path() -> Result<PathBuf> {
    let dir = if let Some(override_dir) =
        std::env::var_os("KLEYA_SPACES_DIR").filter(|v| !v.is_empty())
    {
        PathBuf::from(override_dir)
    } else {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .ok_or_else(|| Error::ConfigInvalid {
                reason: "HOME must be set to an absolute path".into(),
            })?;
        home.join(".config/kleya/spaces")
    };
    Ok(dir)
}

/// Whether this user has configured a Space, as far as the directory can be read.
pub(crate) fn any_space_configured() -> bool {
    let entries = spaces_config_dir().and_then(|dir| Ok(fs::read_dir(dir)?));
    entries.is_ok_and(|mut entries| {
        entries.any(|entry| {
            entry.is_ok_and(|e| e.path().extension().is_some_and(|kind| kind == "json"))
        })
    })
}

/// Where a Space is mounted on this host if nothing else is said.
pub(crate) fn usual_mountpoint(name: &SpaceName) -> Option<PathBuf> {
    default_mountpoint(name).ok()
}

fn default_mountpoint(name: &SpaceName) -> Result<PathBuf> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .ok_or_else(|| Error::ConfigInvalid {
            reason: "HOME must be set to an absolute path".into(),
        })?;
    Ok(home.join("space").join(name.as_str()))
}

pub(crate) fn now_unix() -> Result<u64> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| Error::Io(io::Error::other("system clock unavailable")))?
        .as_secs())
}

/// Load a validated [`SpaceConfig`] from `~/.config/kleya/spaces/<name>.json`.
pub fn load_space_config(name: &str) -> Result<SpaceConfig> {
    let dir = spaces_config_dir()?;
    load_space_config_in(&dir, name)
}

fn load_space_config_in(dir: &Path, name: &str) -> Result<SpaceConfig> {
    let space_name = parse_space_name(name)?;
    let path = dir.join(format!("{space_name}.json"));
    if !path.exists() {
        return Err(Error::ConfigInvalid {
            reason: format!(
                "space '{space_name}' is not configured; run: {Kleya} space init {space_name} --bucket <BUCKET>"
            ),
        });
    }
    let bytes = read_bounded_file(&path, FRAME_MAX)?;
    let cfg: SpaceConfig = serde_json::from_slice(&bytes).map_err(|e| Error::ConfigInvalid {
        reason: format!("invalid space config '{}': {e}", path.display()),
    })?;
    cfg.validate().map_err(map_space_err)?;
    // The key and the access record are found by the name inside. A copy of the file under
    // another name would let a command change a Space that nobody has named.
    if cfg.space_name != space_name {
        return Err(Error::ConfigInvalid {
            reason: format!(
                "space config '{}' is that of Space '{}'",
                path.display(),
                cfg.space_name
            ),
        });
    }
    Ok(cfg)
}

/// Read the root key of a Space from its key store.
///
/// An interrupt ends the wait for the user of a key store with [`Error::UserAborted`].
async fn unlock_key_envelope_in(
    dir: &Path,
    cfg: &SpaceConfig,
    cancel: &CancellationToken,
) -> Result<DecodedKeyEnvelope> {
    let raw: Zeroizing<Vec<u8>> = match cfg.key_store {
        KeyStoreKind::File => {
            let path = dir.join(format!("{}.key", cfg.space_name));
            read_private_secret_file(&path, FRAME_MAX)?
        }
        #[cfg(target_os = "macos")]
        KeyStoreKind::MacosKeychain => {
            let service = init::keychain_service(&cfg.space_name);
            let account = cfg.space_id.to_hex();
            // The system can ask its user, and returns only after the answer.
            let read = in_thread(move || {
                let data = security_framework::passwords::get_generic_password(&service, &account);
                data.map(Zeroizing::new).map_err(|e| {
                    Error::Io(io::Error::other(format!(
                        "macOS keychain unlock failed: {e}"
                    )))
                })
            });
            tokio::select! {
                biased;
                read = read => read?,
                () = cancel.cancelled() => return Err(Error::UserAborted),
            }
        }
        #[cfg(not(target_os = "macos"))]
        KeyStoreKind::MacosKeychain => {
            return Err(Error::ConfigInvalid {
                reason: "macos-keychain key store is only supported on macOS".into(),
            });
        }
        KeyStoreKind::Op => {
            let selector = cfg
                .key_selector
                .as_deref()
                .ok_or_else(|| Error::ConfigInvalid {
                    reason: "op key_store requires key_selector".into(),
                })?;
            read_from_op(selector, cancel).await?
        }
        KeyStoreKind::WindowsCredentialManager => {
            return Err(Error::ConfigInvalid {
                reason: "windows-credential-manager unlock is only supported under WSL/Windows"
                    .into(),
            });
        }
    };
    let env: KeyEnvelope = serde_json::from_slice(&raw).map_err(|_| Error::ConfigInvalid {
        reason: "corrupt KeyEnvelope in key store".into(),
    })?;
    HybridSigningKeyPair::from_key_envelope(&env).map_err(map_space_err)
}

/// Have `op` print the item `selector`. If the user interrupts, `op` ends before this returns, and
/// the terminal is as it was.
async fn read_from_op(selector: &str, cancel: &CancellationToken) -> Result<Zeroizing<Vec<u8>>> {
    let terminal = Terminal::read();
    let mut child = Command::new("op")
        .args(["read", selector])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let mut stdout = child.stdout.take();
    let mut item = Zeroizing::new(Vec::new());
    let read = async {
        if let Some(stdout) = stdout.as_mut() {
            stdout.read_to_end(&mut item).await?;
        }
        child.wait().await
    };
    let ended = tokio::select! {
        biased;
        ended = read => Some(ended?),
        () = cancel.cancelled() => None,
    };
    let Some(status) = ended else {
        let _ = child.kill().await;
        if let Some(terminal) = terminal {
            terminal.restore();
        }
        return Err(Error::UserAborted);
    };
    if status.success() {
        return Ok(item);
    }
    // Ctrl-C ends `op` too, and this process can see that before it sees its own signal.
    let noticed = tokio::time::timeout(INTERRUPT_NOTICE_TIMEOUT, cancel.cancelled());
    if noticed.await.is_ok() {
        return Err(Error::UserAborted);
    }
    Err(Error::ConfigInvalid {
        reason: "1Password unlock failed for Space KeyEnvelope".into(),
    })
}

fn parse_space_name(raw: &str) -> Result<SpaceName> {
    SpaceName::new(raw).map_err(map_space_err)
}

fn parse_ws_name(raw: &str) -> Result<WorkspaceName> {
    WorkspaceName::new(raw).map_err(map_space_err)
}

fn map_lease_mode(arg: LeaseModeArg) -> LeaseMode {
    match arg {
        LeaseModeArg::Strict => LeaseMode::Strict,
        LeaseModeArg::Optimistic => LeaseMode::Optimistic,
    }
}

fn map_key_store_arg(arg: KeyStoreArg) -> KeyStoreKind {
    match arg {
        KeyStoreArg::MacosKeychain => KeyStoreKind::MacosKeychain,
        KeyStoreArg::WindowsCredentialManager => KeyStoreKind::WindowsCredentialManager,
        KeyStoreArg::Op => KeyStoreKind::Op,
        KeyStoreArg::File => KeyStoreKind::File,
    }
}

fn map_space_err(err: space_core::SpaceError) -> Error {
    match err {
        space_core::SpaceError::LeaseFenced {
            workspace,
            local_epoch,
            remote_epoch,
        } => Error::LeaseFenced {
            space: String::new(),
            workspace,
            reason: format!("epoch {local_epoch} superseded by {remote_epoch}"),
        },
        other => Error::ConfigInvalid {
            reason: other.to_string(),
        },
    }
}

fn map_space_ipc_error(
    code: SpaceIpcErrorCode,
    space: &str,
    workspace: Option<&str>,
    reason: String,
) -> Error {
    match code {
        SpaceIpcErrorCode::Fenced => Error::LeaseFenced {
            space: space.to_owned(),
            workspace: workspace.unwrap_or("unknown").to_owned(),
            reason,
        },
        SpaceIpcErrorCode::Invalid | SpaceIpcErrorCode::Unauthorized => {
            Error::ConfigInvalid { reason }
        }
        SpaceIpcErrorCode::NotFound => Error::InstanceNotFound {
            name: reason,
            region: format!("space:{space}"),
        },
        SpaceIpcErrorCode::Io => Error::Io(io::Error::other(reason)),
    }
}

pub(crate) fn expect_space_ok(
    space: &str,
    workspace: Option<&str>,
    resp: SpaceIpcResponse,
) -> Result<()> {
    match resp {
        SpaceIpcResponse::Ok => Ok(()),
        SpaceIpcResponse::Error { code, reason } => {
            Err(map_space_ipc_error(code, space, workspace, reason))
        }
        _ => Err(Error::Io(io::Error::other(
            "unexpected SpaceIpcResponse (expected ok)",
        ))),
    }
}

/// Ask for consent on stderr. Without a terminal the answer is no.
async fn confirm_on_terminal(question: String, cancel: &CancellationToken) -> Result<()> {
    let asks = io::stdin().is_terminal();
    if asks && crate::dispatch::confirm_or_cancel(question, cancel).await? {
        return Ok(());
    }
    Err(Error::UserAborted)
}

pub(crate) fn utc(unix: u64) -> String {
    let time = i64::try_from(unix)
        .ok()
        .and_then(|seconds| OffsetDateTime::from_unix_timestamp(seconds).ok());
    time.map_or_else(
        || unix.to_string(),
        |t| {
            let (year, month, day) = (t.year(), u8::from(t.month()), t.day());
            let (hour, minute, second) = (t.hour(), t.minute(), t.second());
            format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
        },
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use space_core::model::{
        DurabilityStatus, UnpublishedArea, WorkspaceDurability, WorkspaceFlushState,
    };

    fn demo() -> SpaceName {
        SpaceName::new("demo").unwrap()
    }

    #[tokio::test]
    async fn a_worker_that_a_signal_ends_is_reported_with_the_signal() {
        let dir = tempfile::tempdir().unwrap();
        let root = HybridSigningKeyPair::generate().unwrap();
        let config = serde_json::json!({
            "space_name": "work",
            "space_id": root.space_id(),
            "bucket": "b",
            "prefix": "",
            "key_store": "file",
        });
        let request = WorkerRequest::InitCheck {
            config: serde_json::from_value(config).unwrap(),
            subkeys: Box::new(AttachSubkeys {
                domain_keys: SpaceDomainKeys::derive_from_master(&[7; 32], KeyId::FIRST),
                root_public_key: root.public_key().clone(),
                s3_credentials: None,
            }),
            is_repeat: false,
        };
        for (script, expected) in [
            ("cat >/dev/null; kill -KILL $$", "ended by SIGKILL"),
            // Before it has read the request.
            ("kill -SEGV $$", "ended by SIGSEGV"),
            (
                "cat >/dev/null; printf '{'; kill -TERM $$",
                "ended by SIGTERM",
            ),
            ("cat >/dev/null; exit 1", "sent an invalid WorkerResponse"),
        ] {
            let spaced = dir.path().join("kleya-spaced");
            let new = dir.path().join("new");
            fs::write(&new, format!("#!/bin/sh\n{script}\n")).unwrap();
            fs::set_permissions(&new, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
            fs::rename(&new, &spaced).unwrap();
            let failed = invoke_spaced_worker(&spaced, &request, None).await;
            let failed = failed.unwrap_err();
            assert!(failed.to_string().contains(expected), "{failed}");
            assert_eq!(crate::exit_code::code_for(&failed), 74);
        }
    }

    #[test]
    fn only_a_mac_that_kills_a_worker_gets_the_advice_on_its_file() {
        let (killed, crashed) = (9, 11);
        let said = |signal, is_macos| {
            ended_by(signal, Path::new("/a b/kleya-spaced"), is_macos).to_string()
        };
        let advice = "cp '/a b/kleya-spaced' '/a b/kleya-spaced'.new && \
                      mv '/a b/kleya-spaced'.new '/a b/kleya-spaced'";
        assert!(
            said(killed, true).ends_with(advice),
            "{}",
            said(killed, true)
        );
        for text in [said(killed, false), said(crashed, true)] {
            assert!(text.ends_with("before it answered"), "{text}");
        }
        assert!(said(200, true).contains("ended by signal 200"));
    }

    fn unmounted(store_retained: bool, status: Option<DurabilityStatus>) -> SpaceIpcResponse {
        SpaceIpcResponse::Unmounted {
            store_retained,
            durability: status,
            stuck_mount: None,
            lost_writes: None,
            refused_writes: Vec::new(),
            refused_writes_left_out: 0,
            host_files_left: None,
        }
    }

    fn with_edits(state: WorkspaceFlushState) -> DurabilityStatus {
        let workspace = WorkspaceDurability {
            workspace: WorkspaceName::new("main").unwrap(),
            state,
            unflushed_files: 1,
            unflushed_bytes: 5,
            last_flush_at: None,
            last_error: None,
        };
        DurabilityStatus {
            workspaces: vec![workspace],
            unpublished_areas: vec![UnpublishedArea::Repo],
            shared: space_core::model::SharedPublicationStatus::default(),
        }
    }

    #[test]
    fn an_unmount_is_confirmed_only_if_every_edit_is_stored() {
        let read = |answer| read_unmount_answer(&demo(), NodeAnswer::Space(Box::new(answer)));
        let all = read(unmounted(false, Some(DurabilityStatus::default())));
        assert_eq!(all, RemoteUnmount::Confirmed { left: None });

        let fenced = with_edits(WorkspaceFlushState::Fenced);
        let RemoteUnmount::Confirmed { left: Some(left) } = read(unmounted(true, Some(fenced)))
        else {
            panic!("the edits of a fenced workspace are in quarantine");
        };
        assert!(left.contains("local changes in repo/"), "{left}");
        let RemoteUnmount::Confirmed { left: Some(left) } = read(unmounted(true, None)) else {
            panic!("a daemon without a key refuses if there may be edits");
        };
        assert!(left.contains("may have data"), "{left}");

        for state in [
            WorkspaceFlushState::Pending,
            WorkspaceFlushState::Flushing,
            WorkspaceFlushState::Failing,
            WorkspaceFlushState::Suspended,
        ] {
            let outcome = read(unmounted(true, Some(with_edits(state))));
            let RemoteUnmount::Unconfirmed { reason, reachable } = outcome else {
                panic!("edits that are {state} are not stored");
            };
            assert!(reachable && reason.contains("edits of 'main'"), "{reason}");
        }
        // Something is kept that has no name.
        let unnamed = read(unmounted(true, Some(DurabilityStatus::default())));
        assert!(matches!(unnamed, RemoteUnmount::Unconfirmed { .. }));
    }

    #[test]
    fn a_space_named_like_the_capability_is_refused_on_a_node() {
        let refused = check_can_run_on_node("default").unwrap_err();
        assert_eq!(crate::exit_code::code_for(&refused), 2);
        assert!(refused
            .to_string()
            .contains("'default' cannot run on a Node"));
        for name in ["defaults", "work"] {
            check_can_run_on_node(name).unwrap();
        }
    }

    #[test]
    fn no_other_answer_confirms_an_unmount() {
        let reply = |response: &SpaceIpcResponse| CoreFrame::CapabilityControlReply {
            payload_b64: B64.encode(serde_json::to_vec(response).unwrap()),
        };
        let failed = |code| SpaceIpcResponse::Error {
            code,
            reason: "why".into(),
        };
        let refused = |code| CoreFrame::Error {
            code,
            reason: "why".into(),
        };
        let unconfirmed = |reason: &str| RemoteUnmount::Unconfirmed {
            reason: reason.into(),
            reachable: true,
        };
        let read_unmount_reply = |frame| read_unmount_answer(&demo(), read_node_answer(frame));
        let missing = read_unmount_reply(refused(CoreErrorCode::NotFound));
        assert_eq!(missing, RemoteUnmount::NotAttached);
        // An object that the flush did not find is no sign that the Space is not attached.
        for code in [SpaceIpcErrorCode::NotFound, SpaceIpcErrorCode::Io] {
            let failed = read_unmount_reply(reply(&failed(code)));
            assert_eq!(failed, unconfirmed("why"));
        }
        let refused = read_unmount_reply(refused(CoreErrorCode::Io));
        assert_eq!(refused, unconfirmed("why"));
        let unreadable = CoreFrame::CapabilityControlReply {
            payload_b64: "%".into(),
        };
        for frame in [unreadable, CoreFrame::Ok, reply(&SpaceIpcResponse::Ok)] {
            let outcome = read_unmount_reply(frame);
            assert_eq!(outcome, unconfirmed("the answer cannot be read"));
        }
    }

    #[test]
    fn worker_and_ipc_io_errors_exit_74_and_keep_their_message() {
        for reason in [
            "garbage collection stopped after deleting 2 objects: at 'leases/ws-ab.sealed'",
            "flush of workspace 'agent-1' is incomplete: chunk ab of 'ws/agent-1/in.bin'",
        ] {
            let code = SpaceIpcErrorCode::Io;
            let err = map_space_ipc_error(code, "demo", Some("agent-1"), reason.into());
            assert!(err.to_string().contains(reason), "{err}");
            assert_eq!(crate::exit_code::code_for(&err), 74);
        }
    }
    use kleya_core::sources::SessionSources;
    use space_core::access::AccessHeads;
    use space_core::crypto::{
        open_attach_subkeys, AttachSubkeys, MlKem768KeyPair, SpaceDomainKeys,
    };
    use space_core::model::KeyId;

    #[test]
    fn attach_grant_roundtrips_mlkem768_wrap_and_signature() -> Result<()> {
        let tmp = tempfile::tempdir_in("/tmp")?;
        let spaces_dir = tmp.path().join("spaces");

        let root = HybridSigningKeyPair::generate().unwrap();
        let master = [0x42u8; 32];
        let space_cfg = SpaceConfig {
            space_name: SpaceName::new("demo").unwrap(),
            space_id: root.space_id(),
            bucket: "my-bucket".into(),
            prefix: String::new(),
            endpoint_url: None,
            region: Some("eu-west-1".into()),
            key_store: KeyStoreKind::File,
            key_selector: None,
            cache_max_gib: 20,
            commit_signing: true,
            credential_sources: SessionSources::new(),
            author_template: None,
            hydration: None,
            host_files: None,
        };
        ensure_private_dir(&spaces_dir)?;
        init::create_in(&spaces_dir, &space_cfg, &root.to_key_envelope(&master))?;
        assert_eq!(load_space_config_in(&spaces_dir, "demo")?, space_cfg);

        // Simulate remote kleya-spaced EnrollInfo.
        let member_kp = HybridSigningKeyPair::generate().unwrap();
        let kem = MlKem768KeyPair::generate().unwrap();
        let enroll_resp = SpaceIpcResponse::EnrollInfo {
            endpoint_id: SpaceEndpointId::from_hex(&"a".repeat(64)).unwrap(),
            member_public_key: member_kp.public_key().clone(),
            mlkem768_encaps_key_b64: kem.encapsulation_key_b64(),
            mount_support: None,
            format: None,
        };

        let owner = {
            let (find_worker, cancel) = (|| Ok(PathBuf::new()), CancellationToken::new());
            let opened = Owner::open_in(spaces_dir, "demo", find_worker, &cancel);
            tokio::runtime::Runtime::new()?.block_on(opened)?
        };
        let first = SpaceDomainKeys::derive_from_master(&master, KeyId::FIRST);
        let current = owner.current_of(&AccessHeads::join(None, None, &[], &first))?;
        let options = AttachOptions {
            mountpoint: Some("/home/dev/space/demo".into()),
            headless: false,
            copy: false,
            scope: Scope::to_enter(None, false)?,
            lease_mode: Some(LeaseMode::Strict),
            grant_ttl_hours: 12,
            site: Some(SiteLabel::new("home").unwrap()),
        };
        let (grant, req) = build_attach_grant_request(&owner, &current, enroll_resp, &options)?;
        let SpaceIpcRequest::AttachGrant {
            mlkem768_ciphertext_b64,
            sealed_subkeys_b64,
            ..
        } = req
        else {
            panic!("expected AttachGrant");
        };
        assert_eq!(grant.space_id, root.space_id());
        assert_eq!(grant.site, options.site);
        assert_eq!(grant.workspaces, [WorkspaceName::new("main").unwrap()]);
        let recovered =
            open_attach_subkeys(&kem, &grant, &mlkem768_ciphertext_b64, &sealed_subkeys_b64)
                .unwrap();
        let expected = SpaceDomainKeys::derive_from_master(&master, KeyId::FIRST);
        assert_eq!(recovered.domain_keys.k_obj_root, expected.k_obj_root);
        assert_eq!(recovered.domain_keys.k_wire_psk, expected.k_wire_psk);
        assert_eq!(recovered.root_public_key, *root.public_key());
        Ok(())
    }

    #[test]
    fn only_a_local_mount_takes_its_site_from_the_configuration() {
        let site = |label: &str| Some(SiteLabel::new(label).unwrap());
        let root = HybridSigningKeyPair::generate().unwrap();
        let config = |local_site: Option<SiteLabel>| -> SpaceConfig {
            let mut config: SpaceConfig = serde_json::from_value(serde_json::json!({
                "space_name": "demo",
                "space_id": root.space_id(),
                "bucket": "b",
                "prefix": "",
                "key_store": "file",
            }))
            .unwrap();
            assert_eq!(config.hydration, None);
            config.hydration = Some(space_core::model::HydrationPolicy {
                local_site,
                rules: Vec::new(),
            });
            config
        };
        assert_eq!(local_site(None, &config(site("home"))), site("home"));
        assert_eq!(local_site(site("lab"), &config(site("home"))), site("lab"));
        assert_eq!(local_site(None, &config(None)), None);
    }

    #[test]
    fn a_host_is_attached_only_under_its_own_endpoint() {
        let member = HybridSigningKeyPair::generate().unwrap();
        let enrolled = |endpoint_id| SpaceIpcResponse::EnrollInfo {
            endpoint_id,
            member_public_key: member.public_key().clone(),
            mlkem768_encaps_key_b64: String::new(),
            mount_support: None,
            format: None,
        };
        let own = enrolled(SpaceEndpointId::from_bytes([0xBB; 32]));
        let other = enrolled(SpaceEndpointId::from_bytes([0xBC; 32]));
        let paired = "bb".repeat(32);
        assert!(check_enrolled(Some(&paired), &own).is_ok());
        let err = check_enrolled(Some(&paired), &other).unwrap_err();
        assert_eq!(crate::exit_code::code_for(&err), 74);
        assert!(check_enrolled(None, &other).is_ok());
        let command = enrolled(SpaceEndpointId::of_command([1; 16]));
        assert!(check_enrolled(None, &command).is_err());
    }

    #[test]
    fn fenced_ipc_error_maps_to_exit_code_75() {
        let err = map_space_ipc_error(
            SpaceIpcErrorCode::Fenced,
            "demo",
            Some("main"),
            "superseded by epoch 7".into(),
        );
        assert_eq!(crate::exit_code::code_for(&err), 75);
    }
}
