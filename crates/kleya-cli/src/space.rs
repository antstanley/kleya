//! Spaces capability CLI (`kleya space ...`) over local `caps/spaces/<space>.sock`,
//! remote `CoreFrame::CapabilityControl`, and one-shot `kleya-spaced worker` stdio JSON.
//!
//! `kleya-cli` links zero `aws-sdk-s3`, zero `redb`, and zero `space-nfs` crates.

use crate::{
    bindings::{read_bounded_file, read_private_secret_file, write_private_atomic, BindingStore},
    bus::{
        ask_space, invalid_reply, is_invalid_reply, resolve_bin_dir, resolve_runtime_paths,
        KleyadBus,
    },
    cap::map_core_error,
    clap_args::{
        KeyStoreArg, LeaseModeArg, SignCommitArgs, SpaceCommand, SpaceCredsCommand,
        SpaceDaemonCommand, SpaceScratchCommand, SpaceWsCommand, VcsModeArg,
    },
    envelope::{print_json_data, print_json_list},
    output, session,
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use kleya_core::{
    limits::{MALLOC_ARENAS_VARIABLE, SPACE_MALLOC_ARENAS_MAX},
    remote::{FILE_MAX, FRAME_MAX},
    CapabilityName, Error, ParsedConfig, Result,
};
use kleya_ipc::{
    capability_socket_path, ensure_private_dir, is_system_runtime_dir, verify_trusted_bin_dir,
    verify_trusted_executable, BusErrorCode, CoreErrorCode, CoreFrame, HostBinding,
    HostBindingState, RemoteCoreOptions,
};
use space_core::{
    access::AccessState,
    crypto::{
        random_bytes, seal_attach_subkeys, seal_credentials, sign_space_grant, sign_space_grant_at,
        sign_space_manifest, AttachSubkeys, DecodedKeyEnvelope, HybridSigningKeyPair,
        SpaceDomainKeys,
    },
    limits::{ACCESS_ATTEMPTS_MAX, GC_GRANT_TTL_SECONDS, IPC_VERSION_V1, RECOVER_LOST_BYTES_MAX},
    model::{
        worker::{WorkerLockAuthority, WorkerRequest, WorkerResponse},
        AuthorIdentity, CommitVcs, GrantRole, IrohEndpointId as SpaceEndpointId, KeyEnvelope,
        KeyId, KeyStoreKind, LeaseMode, MountSupport, SiteLabel, SpaceConfig, SpaceGrant,
        SpaceIpcErrorCode, SpaceIpcRequest, SpaceIpcResponse, SpaceName, VcsMode, WorkspaceName,
    },
};
use std::{
    fs,
    io::{self, IsTerminal as _, Read as _},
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
mod exec;
mod grants;
mod lost_record;
mod node_access;
mod owner;
mod quarantine;
mod recover;
mod status;
mod unmount;

pub(crate) use access::Change;
use access::INTERRUPTED;
pub(crate) use grants::{attach_new_node, enter_on_node, Scope};
pub(crate) use node_access::{find_node, NodeAccess, NodeMember};
use owner::{overtaken, CurrentAccess, Owner};
pub(crate) use unmount::unmount_at;

/// Instance by which a Node knows a capability that has no instances of its own.
const CAPABILITY_INSTANCE: &str = "default";
/// Lifetime of a grant for which the operator has not chosen one.
const GRANT_TTL_HOURS: u64 = 24;
const SPACED_AUTOSTART_TIMEOUT: Duration = Duration::from_secs(5);
const SPACED_AUTOSTART_POLL: Duration = Duration::from_millis(50);
/// Longest `kleya-spaced worker` response in bytes (16 MiB). A plan of `recover --ws` can list
/// `RECOVER_LOST_BYTES_MAX` of paths.
const WORKER_STDOUT_MAX: u64 = 16 * 1024 * 1024;
/// Time in which this process learns of a Ctrl-C that has already ended its worker.
const INTERRUPT_NOTICE_TIMEOUT: Duration = Duration::from_secs(1);
const _: () = assert!(WORKER_STDOUT_MAX >= 2 * RECOVER_LOST_BYTES_MAX as u64);

/// Dispatch `kleya space <subcommand>`.
#[allow(clippy::too_many_lines)]
pub async fn run_space(
    action: SpaceCommand,
    cfg: &ParsedConfig,
    cancel: &CancellationToken,
) -> Result<i32> {
    match action {
        SpaceCommand::Init {
            name,
            bucket,
            prefix,
            endpoint_url,
            region,
            key_store,
            key_selector,
            vcs,
            cache_max_gib,
            no_commit_signing,
            author_name,
            author_email,
        } => {
            let space_name = parse_space_name(&name)?;
            let signer = HybridSigningKeyPair::generate().map_err(map_space_err)?;
            let master_key = Zeroizing::new(random_bytes::<32>().map_err(map_space_err)?);
            let envelope = signer.to_key_envelope(&master_key);
            let space_id = signer.space_id();
            let author_template = match (author_name, author_email) {
                (Some(n), Some(e)) => {
                    let a = AuthorIdentity {
                        author_name: n,
                        author_email: e,
                    };
                    a.validate().map_err(map_space_err)?;
                    Some(a)
                }
                (None, None) => None,
                _ => {
                    return Err(Error::ConfigInvalid {
                        reason: "--author-name and --author-email must be provided together".into(),
                    });
                }
            };
            let space_cfg = SpaceConfig {
                space_name: space_name.clone(),
                space_id,
                bucket,
                prefix,
                endpoint_url,
                region,
                key_store: map_key_store_arg(key_store),
                key_selector,
                cache_max_gib,
                commit_signing: !no_commit_signing,
                credential_sources: cfg.credentials.clone(),
                author_template,
                hydration: None,
            };
            space_cfg.validate().map_err(map_space_err)?;
            save_space_config(&space_cfg)?;
            save_key_envelope(&space_cfg, &envelope)?;

            if let Ok(spaced) = find_trusted_spaced(cfg) {
                let vcs_mode = match vcs {
                    VcsModeArg::Git => VcsMode::Git,
                    VcsModeArg::Jj => VcsMode::Jj,
                    VcsModeArg::Both => VcsMode::Both,
                };
                let domain_keys = SpaceDomainKeys::derive_from_master(&master_key, KeyId::FIRST);
                let manifest = sign_space_manifest(
                    &signer,
                    &domain_keys,
                    space_name.clone(),
                    vcs_mode,
                    now_unix()?,
                    Vec::new(),
                )
                .map_err(map_space_err)?;
                let subkeys = AttachSubkeys {
                    domain_keys,
                    root_public_key: signer.public_key().clone(),
                    s3_credentials: None,
                };
                let req = WorkerRequest::Init {
                    config: Box::new(space_cfg),
                    manifest: Box::new(manifest),
                    subkeys: Box::new(subkeys),
                };
                match invoke_spaced_worker(&spaced, &req, Some(cancel)).await? {
                    WorkerResponse::Ok => {}
                    WorkerResponse::Error { code, reason } => {
                        return Err(map_space_ipc_error(code, space_name.as_str(), None, reason));
                    }
                    _ => {
                        return Err(Error::Io(io::Error::other(
                            "unexpected worker response to init",
                        )));
                    }
                }
            }
            output::line(format_args!(
                "initialized space '{space_name}' (space_id={space_id})"
            ))?;
            Ok(0)
        }
        SpaceCommand::Mount {
            name,
            mountpoint,
            ws,
            lease_mode,
            site,
        } => {
            let space_cfg = load_space_config(&name)?;
            let mp = match mountpoint {
                Some(p) => p,
                None => default_mountpoint(&space_cfg.space_name)?,
            };
            let ws_name = ws.as_deref().map(parse_ws_name).transpose()?;
            let mode = map_lease_mode(lease_mode);
            mount_local_space(cfg, &name, &mp, ws_name, mode, site, cancel).await?;
            output::line(format_args!(
                "mounted space '{}' at {}",
                space_cfg.space_name,
                mp.display()
            ))?;
            status::warn_of_ended_mounts(&space_cfg.space_name).await;
            Ok(0)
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
                unmount::run_unmount(&space, options).await
            }
        }
        SpaceCommand::Status { name, json } => {
            status::run_status(&parse_space_name(&name)?, json).await
        }
        SpaceCommand::Ws { action } => run_space_ws(action, cancel).await,
        SpaceCommand::Attach {
            name,
            node,
            ws,
            shared_write,
            mountpoint,
            lease_mode,
            grant_ttl_hours,
            site,
        } => {
            let options = |scope| AttachOptions {
                mountpoint,
                scope,
                lease_mode: Some(map_lease_mode(lease_mode)),
                grant_ttl_hours,
                site,
            };
            grants::run_attach(cfg, &name, &node, (&ws, shared_write), options, cancel).await
        }
        SpaceCommand::Scratch { action } => run_space_scratch(action).await,
        SpaceCommand::Artifact { action } => artifact::run(action, cancel).await,
        SpaceCommand::Quarantine { action } => quarantine::run(action, cancel).await,
        SpaceCommand::Creds { action } => run_space_creds(action, cfg, cancel).await,
        SpaceCommand::VerifyCommit { name, rev, json } => {
            run_verify_commit(cfg, &name, &rev, json, cancel).await
        }
        SpaceCommand::SignCommit(args) => run_sign_commit(&args).await,
        SpaceCommand::Exec { name, ws, argv } => exec::run_space_exec(&name, &ws, &argv).await,
        SpaceCommand::Gc { name, dry_run } => run_space_gc(cfg, &name, dry_run, cancel).await,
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
        } => match ws {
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
        },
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
                match send_local_space_ipc(
                    space_name.as_str(),
                    &SpaceIpcRequest::Status {
                        ipc_version: IPC_VERSION_V1,
                    },
                )
                .await
                {
                    Ok(SpaceIpcResponse::Status { mounted, .. }) => {
                        output::line(format_args!("running mounted={mounted}"))?;
                    }
                    Err(e) if is_invalid_reply(&e) => return Err(e),
                    _ => output::line("stopped")?,
                }
                Ok(0)
            }
            SpaceDaemonCommand::Stop { name, force } => {
                let space_name = parse_space_name(&name)?;
                let offline = false;
                let options = unmount::Options { force, offline };
                unmount::unmount(&space_name, options).await?;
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
    let (verified, cert_id, author) = match send_local_space_ipc(space_name.as_str(), &req).await {
        Ok(SpaceIpcResponse::CommitVerified {
            verified,
            cert_id,
            author,
        }) => (verified, cert_id, author),
        Ok(SpaceIpcResponse::Error { code, reason }) => {
            return Err(map_space_ipc_error(code, space_name.as_str(), None, reason));
        }
        Ok(_) => {
            return Err(Error::Io(io::Error::other(
                "unexpected SpaceIpcResponse to VerifyCommit",
            )));
        }
        Err(e) if is_invalid_reply(&e) => return Err(e),
        Err(_) => {
            let repo_path = std::env::current_dir()?.display().to_string();
            let request = |owner: &Owner, current: CurrentAccess| {
                Ok(WorkerRequest::VerifyCommit {
                    config: Box::new(owner.config.clone()),
                    subkeys: Box::new(current.subkeys),
                    repo_path: repo_path.clone(),
                    rev: rev.to_owned(),
                })
            };
            match Owner::open(cfg, name)?.ask(request, cancel).await? {
                WorkerResponse::CommitVerified {
                    verified,
                    cert_id,
                    author,
                } => (verified, cert_id, author),
                _ => {
                    return Err(Error::Io(io::Error::other(
                        "unexpected worker response to verify-commit",
                    )));
                }
            }
        }
    };
    if json {
        let payload = serde_json::json!({
            "verified": verified,
            "cert_id": cert_id,
            "author": author,
        });
        print_json_data(&payload)?;
    } else {
        output::line(format_args!(
            "verified={verified} cert_id={cert_id} author={} <{}>",
            author.author_name, author.author_email
        ))?;
    }
    Ok(i32::from(!verified))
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
    match Owner::open(cfg, name)?.ask(request, cancel).await? {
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

async fn run_space_ws(action: SpaceWsCommand, cancel: &CancellationToken) -> Result<i32> {
    match action {
        SpaceWsCommand::Attach {
            name,
            ws,
            lease_mode,
            takeover,
        } => {
            let space_name = parse_space_name(&name)?;
            let ws_name = parse_ws_name(&ws)?;
            let resp = send_local_space_ipc(
                space_name.as_str(),
                &SpaceIpcRequest::WsAttach {
                    ipc_version: IPC_VERSION_V1,
                    workspace: ws_name.clone(),
                    mode: lease_mode.map(map_lease_mode),
                    takeover,
                },
            )
            .await?;
            expect_space_ok(space_name.as_str(), Some(ws_name.as_str()), resp)?;
            output::line(format_args!(
                "attached workspace '{ws_name}' in space '{space_name}'"
            ))?;
            Ok(0)
        }
        SpaceWsCommand::Flush { name, ws } => {
            flush_workspace(&parse_space_name(&name)?, &parse_ws_name(&ws)?, cancel).await
        }
        SpaceWsCommand::Release { name, ws } => {
            let space_name = parse_space_name(&name)?;
            let ws_name = parse_ws_name(&ws)?;
            let resp = send_local_space_ipc(
                space_name.as_str(),
                &SpaceIpcRequest::WsRelease {
                    ipc_version: IPC_VERSION_V1,
                    workspace: ws_name.clone(),
                },
            )
            .await?;
            expect_space_ok(space_name.as_str(), Some(ws_name.as_str()), resp)?;
            output::line(format_args!(
                "released workspace '{ws_name}' in space '{space_name}'"
            ))?;
            status::warn_of_local_commits(&space_name, &ws_name).await;
            Ok(0)
        }
        SpaceWsCommand::List { name, json } => {
            list_workspaces(&parse_space_name(&name)?, json).await
        }
    }
}

async fn list_workspaces(space_name: &SpaceName, json: bool) -> Result<i32> {
    let resp = send_local_space_ipc(
        space_name.as_str(),
        &SpaceIpcRequest::Status {
            ipc_version: IPC_VERSION_V1,
        },
    )
    .await?;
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

async fn run_space_scratch(action: SpaceScratchCommand) -> Result<i32> {
    let (name, clean) = match action {
        SpaceScratchCommand::Path { name } => (name, false),
        SpaceScratchCommand::Clean { name } => (name, true),
    };
    let mp = mounted_space_root(&name).await?;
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

async fn run_space_creds(
    action: SpaceCredsCommand,
    cfg: &ParsedConfig,
    cancel: &CancellationToken,
) -> Result<i32> {
    match action {
        SpaceCredsCommand::Sync {
            name,
            presets,
            persist_s3,
            node,
        } => {
            let mut owner = Owner::open(cfg, &name)?;
            let preset_refs: Vec<&str> = presets.iter().map(String::as_str).collect();
            let mut sources = cfg.credentials.clone();
            sources.extend(owner.config.credential_sources.clone());
            let bin_dir = resolve_bin_dir(cfg).ok();
            let (packet, bytes) = session::authorize_presets(
                &preset_refs,
                &sources,
                bin_dir.as_deref(),
                &format!("space:{name}"),
                &mut session::consent,
            )?;
            // Last, because consent and the login of a source can take long.
            let current = owner.current(cancel).await?;
            let sealed = seal_credentials(
                &current.subkeys.domain_keys,
                &owner.root.signer,
                owner.config.space_id,
                packet.generation,
                packet.expires,
                &bytes,
            )
            .map_err(map_space_err)?;
            drop(owner);
            drop(current);
            drop(bytes);

            let req = SpaceIpcRequest::InstallCreds {
                ipc_version: IPC_VERSION_V1,
                sealed,
                persist_s3,
            };
            let resp = dispatch_space_request(cfg, &name, node.as_deref(), &req, cancel).await?;
            expect_space_ok(&name, None, resp)?;
            output::line(format_args!("installed credentials for space '{name}'"))?;
            Ok(0)
        }
        SpaceCredsCommand::Revoke { name, node } => {
            let req = SpaceIpcRequest::RevokeCreds {
                ipc_version: IPC_VERSION_V1,
            };
            let resp = dispatch_space_request(cfg, &name, node.as_deref(), &req, cancel).await?;
            expect_space_ok(&name, None, resp)?;
            output::line(format_args!("revoked credentials for space '{name}'"))?;
            Ok(0)
        }
    }
}

/// Implement the `ssh-keygen -Y <sign|verify|check-novalidate|find-principals>` shim.
pub async fn run_sign_commit(args: &SignCommitArgs) -> Result<i32> {
    match args.operation.as_str() {
        "sign" => {
            let space = args.space.as_deref().ok_or_else(|| Error::ConfigInvalid {
                reason: "sign-commit requires --space or KLEYA_SPACE".into(),
            })?;
            let ws = args.ws.as_deref().ok_or_else(|| Error::ConfigInvalid {
                reason: "sign-commit requires --ws or KLEYA_WORKSPACE".into(),
            })?;
            let space_name = parse_space_name(space)?;
            let ws_name = parse_ws_name(ws)?;

            let mut payload = Vec::new();
            let output_file = if let Some(file) = args.files.first() {
                payload = read_bounded_file(file, FILE_MAX)?;
                Some(PathBuf::from(format!("{}.sig", file.display())))
            } else {
                io::stdin()
                    .take(FILE_MAX as u64 + 1)
                    .read_to_end(&mut payload)?;
                if payload.len() > FILE_MAX {
                    return Err(Error::ConfigInvalid {
                        reason: "sign-commit stdin payload exceeds 1 MiB limit".into(),
                    });
                }
                None
            };
            let vcs = if args.namespace == "git" {
                CommitVcs::Git
            } else {
                CommitVcs::Jj
            };
            let resp = send_local_space_ipc(
                space_name.as_str(),
                &SpaceIpcRequest::SignCommit {
                    ipc_version: IPC_VERSION_V1,
                    workspace: ws_name.clone(),
                    vcs,
                    payload_b64: B64.encode(&payload),
                },
            )
            .await?;
            match resp {
                SpaceIpcResponse::CommitSigned { sshsig_pem, .. } => {
                    if let Some(sig_path) = output_file {
                        fs::write(sig_path, &sshsig_pem)?;
                    } else {
                        output::document(&sshsig_pem)?;
                    }
                    Ok(0)
                }
                SpaceIpcResponse::Error { code, reason } => Err(map_space_ipc_error(
                    code,
                    space_name.as_str(),
                    Some(ws_name.as_str()),
                    reason,
                )),
                _ => Err(Error::Io(io::Error::other(
                    "unexpected response from SignCommit",
                ))),
            }
        }
        "verify" | "check-novalidate" | "find-principals" => {
            let mut cmd = Command::new("ssh-keygen");
            cmd.arg("-Y").arg(&args.operation);
            if let Some(ref f) = args.key_file {
                cmd.arg("-f").arg(f);
            }
            cmd.arg("-n").arg(&args.namespace);
            if let Some(ref s) = args.sig_file {
                cmd.arg("-s").arg(s);
            }
            if let Some(ref p) = args.principal {
                cmd.arg("-I").arg(p);
            }
            cmd.args(&args.files);
            let status = cmd
                .stdin(Stdio::inherit())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit())
                .status()
                .await?;
            Ok(status.code().unwrap_or(1))
        }
        other => Err(Error::ConfigInvalid {
            reason: format!("unsupported ssh-keygen -Y operation '{other}'"),
        }),
    }
}

/// Where a Space is attached.
#[derive(Clone, Copy)]
enum AttachHost<'a> {
    Local,
    Node(&'a HostBinding),
}

/// What the operator wants to be attached there.
pub(crate) struct AttachOptions {
    pub(crate) mountpoint: Option<String>,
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

/// Mount a Space on this host, for which `kleya-spaced` is started if it does not run.
async fn mount_local_space(
    cfg: &ParsedConfig,
    name: &str,
    mountpoint: &Path,
    workspace: Option<WorkspaceName>,
    lease_mode: LeaseMode,
    site: Option<SiteLabel>,
    cancel: &CancellationToken,
) -> Result<()> {
    let mut owner = Owner::open(cfg, name)?;
    // The daemon has another working directory. It creates the mountpoint itself, because only it
    // can tell whether an earlier mount there still has a server.
    let mountpoint = std::path::absolute(mountpoint)?;
    let options = AttachOptions {
        mountpoint: Some(mountpoint.display().to_string()),
        scope: Scope::of_owner(workspace),
        lease_mode: Some(lease_mode),
        grant_ttl_hours: GRANT_TTL_HOURS,
        site: local_site(site, &owner.config),
    };
    attach_space(cfg, &mut owner, AttachHost::Local, &options, cancel)
        .await
        .map(drop)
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
    for _ in 0..ACCESS_ATTEMPTS_MAX {
        let enrolled = match host {
            AttachHost::Local => enroll_local_space(cfg, name.as_str(), cancel).await?,
            AttachHost::Node(binding) => {
                let request = SpaceIpcRequest::EnrollInfo {
                    ipc_version: IPC_VERSION_V1,
                };
                send_remote_space_ipc(cfg, binding, name.as_str(), &request, cancel).await?
            }
        };
        let paired = match host {
            AttachHost::Local => None,
            AttachHost::Node(binding) => binding.node_endpoint.as_ref(),
        };
        check_enrolled(paired.map(kleya_core::IrohEndpointId::as_str), &enrolled)?;
        if matches!(host, AttachHost::Local) {
            check_can_mount_here(&name, &enrolled)?;
        }
        let (grant, request) = build_attach_grant_request(owner, &current, enrolled, options)?;
        if current.state.revocations().names(&grant.member) && !has_warned {
            let member = &grant.member;
            output::hint(format_args!(
                "{member} was revoked from Space '{name}'; this gives it access again"
            ));
            has_warned = true;
        }
        let reply = match host {
            AttachHost::Local => send_local_space_ipc(name.as_str(), &request).await?,
            AttachHost::Node(binding) => {
                send_remote_space_ipc(cfg, binding, name.as_str(), &request, cancel).await?
            }
        };
        let refused = matches!(
            reply,
            SpaceIpcResponse::Error {
                code: SpaceIpcErrorCode::Unauthorized,
                ..
            }
        );
        if !refused {
            expect_space_ok(name.as_str(), workspace, reply)?;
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

/// Send one frame to the `kleyad` of a Node, and return its answer.
async fn ask_node(
    cfg: &ParsedConfig,
    binding: &HostBinding,
    frame: CoreFrame,
    cancel: &CancellationToken,
) -> Result<CoreFrame> {
    let mut bus = KleyadBus::connect_or_start(cfg, &resolve_runtime_paths()?).await?;
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(Error::UserAborted),
        reply = bus.remote_core(binding.clone(), frame) => reply,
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

/// Ask the local daemon of a Space for its keys, and start it if it does not answer.
async fn enroll_local_space(
    cfg: &ParsedConfig,
    name: &str,
    cancel: &CancellationToken,
) -> Result<SpaceIpcResponse> {
    let request = SpaceIpcRequest::EnrollInfo {
        ipc_version: IPC_VERSION_V1,
    };
    let running = send_local_space_ipc(name, &request).await;
    if running.as_ref().map_or_else(is_invalid_reply, |_| true) {
        return running;
    }
    start_local_space(cfg, name, &request, cancel).await
}

/// The command that starts the daemon of a Space, apart from this process.
///
/// The daemon gets the runtime directory of this process, where its answer is awaited. On a Node
/// it also has its state where systemd starts it, so that `kleyad` finds a local store there.
///
/// `has_arenas` says that the user has set [`MALLOC_ARENAS_VARIABLE`], which then stays.
fn serve_command(spaced: &Path, name: &str, run_dir: &Path, has_arenas: bool) -> Command {
    let mut command = Command::new(spaced);
    command
        .args(["serve", "--space", name, "--run-dir"])
        .arg(run_dir)
        .args(is_system_runtime_dir(run_dir).then_some("--system-node"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    if cfg!(target_os = "linux") && !has_arenas {
        command.env(MALLOC_ARENAS_VARIABLE, SPACE_MALLOC_ARENAS_MAX.to_string());
    }
    command
}

/// Start the daemon of a Space, and return its first answer to `request`.
async fn start_local_space(
    cfg: &ParsedConfig,
    name: &str,
    request: &SpaceIpcRequest,
    cancel: &CancellationToken,
) -> Result<SpaceIpcResponse> {
    let spaced = find_trusted_spaced(cfg)?;
    let paths = resolve_runtime_paths()?;
    let _ = KleyadBus::connect_or_start(cfg, &paths).await?;
    let has_arenas = std::env::var_os(MALLOC_ARENAS_VARIABLE).is_some();
    let _child = serve_command(&spaced, name, &paths.runtime_dir, has_arenas).spawn()?;
    let deadline = std::time::Instant::now() + SPACED_AUTOSTART_TIMEOUT;
    while std::time::Instant::now() < deadline {
        if cancel.is_cancelled() {
            return Err(Error::UserAborted);
        }
        match send_local_space_ipc(name, request).await {
            Err(e) if !is_invalid_reply(&e) => {}
            answered => return answered,
        }
        tokio::time::sleep(SPACED_AUTOSTART_POLL).await;
    }
    Err(Error::Io(io::Error::other(format!(
        "kleya-spaced for '{name}' did not start within {}s",
        SPACED_AUTOSTART_TIMEOUT.as_secs()
    ))))
}

/// Mint a signed `SpaceGrant` and wrap the current keys under the daemon's `ML-KEM-768`
/// encapsulation key bound to it.
fn build_attach_grant_request(
    owner: &Owner,
    current: &CurrentAccess,
    enrolled: SpaceIpcResponse,
    options: &AttachOptions,
) -> Result<(SpaceGrant, SpaceIpcRequest)> {
    let SpaceIpcResponse::EnrollInfo {
        endpoint_id,
        member_public_key,
        mlkem768_encaps_key_b64,
        ..
    } = enrolled
    else {
        return Err(Error::Io(io::Error::other(
            "expected EnrollInfo response from kleya-spaced",
        )));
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
    let mut names = Vec::new();
    for entry in fs::read_dir(spaces_config_dir()?)? {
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
        Ok(Ok(answer)) => read_unmount_answer(answer),
        // An answer that breaks the protocol is one. The next request may be understood.
        Ok(Err(err)) => unconfirmed(err.to_string(), is_invalid_reply(&err)),
        Err(_) => unconfirmed(format!("no answer within {} s", limit.as_secs()), true),
    })
}

/// What a Node said to a request for one of its Spaces.
#[derive(Debug, Clone, PartialEq)]
enum NodeAnswer {
    /// The Space itself answered.
    Space(Box<SpaceIpcResponse>),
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
        Ok(answer) => read_node_answer(answer.frame),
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
            Err(_) => "the answer cannot be read".to_owned(),
        },
        CoreFrame::Error {
            code: CoreErrorCode::NotFound,
            ..
        } => return NodeAnswer::NotAttached,
        CoreFrame::Error { reason, .. } => reason,
        _ => "the answer cannot be read".to_owned(),
    };
    NodeAnswer::Failed {
        reason,
        reachable: true,
    }
}

/// Only `unmounted` from the Space, without unflushed edits, confirms anything.
fn read_unmount_answer(answer: NodeAnswer) -> RemoteUnmount {
    let reason = match answer {
        NodeAnswer::Space(answer) => match *answer {
            SpaceIpcResponse::Unmounted {
                store_retained,
                durability,
                stuck_mount: _,
                lost_writes,
            } => {
                unmount::hint_each([None, lost_writes]);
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
            _ => "the answer cannot be read".to_owned(),
        },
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
fn read_space_reply(payload_b64: &str) -> Result<SpaceIpcResponse> {
    let invalid = || invalid_reply("the Node's kleya-spaced", "SpaceIpcResponse");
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
    sent?;
    if out_bytes.len() as u64 > WORKER_STDOUT_MAX {
        return Err(Error::Io(io::Error::other(
            "kleya-spaced worker response exceeded 16 MiB",
        )));
    }
    serde_json::from_slice(&out_bytes)
        .map_err(|_| invalid_reply("kleya-spaced worker", "WorkerResponse"))
}

async fn dispatch_space_request(
    cfg: &ParsedConfig,
    space_name: &str,
    node: Option<&str>,
    req: &SpaceIpcRequest,
    cancel: &CancellationToken,
) -> Result<SpaceIpcResponse> {
    if let Some(handle) = node {
        let binding = BindingStore::open_default()?.resolve_trusted(handle)?;
        send_remote_space_ipc(cfg, &binding, space_name, req, cancel).await
    } else {
        send_local_space_ipc(space_name, req).await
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
    output::line(format_args!(
        "flushed workspace '{workspace}' in space '{space}'"
    ))?;
    Ok(0)
}

pub(crate) async fn send_local_space_ipc(
    space_name: &str,
    req: &SpaceIpcRequest,
) -> Result<SpaceIpcResponse> {
    req.validate().map_err(map_space_err)?;
    let paths = resolve_runtime_paths()?;
    let cap = CapabilityName::new("spaces")?;
    ask_space(
        &capability_socket_path(&paths.runtime_dir, &cap, space_name)?,
        req,
    )
    .await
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
        CoreFrame::CapabilityControlReply { payload_b64 } => read_space_reply(&payload_b64),
        CoreFrame::Error { code, reason } => Err(map_core_error(code, &reason)),
        _ => Err(Error::Io(io::Error::other(
            "unexpected CoreFrame reply to CapabilityControl",
        ))),
    }
}

async fn mounted_space_root(name: &str) -> Result<PathBuf> {
    let space_name = parse_space_name(name)?;
    let resp = send_local_space_ipc(
        space_name.as_str(),
        &SpaceIpcRequest::Status {
            ipc_version: IPC_VERSION_V1,
        },
    )
    .await?;
    match resp {
        SpaceIpcResponse::Status {
            mounted: true,
            mountpoint: Some(mp),
            ..
        } => Ok(PathBuf::from(mp)),
        SpaceIpcResponse::Status { .. } => Err(Error::ConfigInvalid {
            reason: format!(
                "space '{space_name}' is not mounted; run: kleya space mount {space_name}"
            ),
        }),
        SpaceIpcResponse::Error { code, reason } => {
            Err(map_space_ipc_error(code, space_name.as_str(), None, reason))
        }
        _ => Err(Error::Io(io::Error::other("unexpected status reply"))),
    }
}

fn find_trusted_spaced(cfg: &ParsedConfig) -> Result<PathBuf> {
    let bin_dir = resolve_bin_dir(cfg)?;
    verify_trusted_bin_dir(&bin_dir)?;
    let candidate = bin_dir.join("kleya-spaced");
    if !candidate.exists() {
        return Err(Error::ConfigInvalid {
            reason: format!(
                "kleya-spaced is not installed in {}; run: kleya cap enable spaces",
                bin_dir.display()
            ),
        });
    }
    verify_trusted_executable(&bin_dir, "kleya-spaced")
}

fn spaces_config_dir() -> Result<PathBuf> {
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
    ensure_private_dir(&dir)?;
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

fn default_mountpoint(name: &SpaceName) -> Result<PathBuf> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .ok_or_else(|| Error::ConfigInvalid {
            reason: "HOME must be set to an absolute path".into(),
        })?;
    Ok(home.join("space").join(name.as_str()))
}

fn now_unix() -> Result<u64> {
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
                "space '{space_name}' is not configured; run: kleya space init {space_name} --bucket <BUCKET>"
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

/// Persist a validated [`SpaceConfig`] atomically with `0600` permissions.
pub fn save_space_config(cfg: &SpaceConfig) -> Result<()> {
    let dir = spaces_config_dir()?;
    save_space_config_in(&dir, cfg)
}

fn save_space_config_in(dir: &Path, cfg: &SpaceConfig) -> Result<()> {
    ensure_private_dir(dir)?;
    cfg.validate().map_err(map_space_err)?;
    let dest = dir.join(format!("{}.json", cfg.space_name));
    let bytes = serde_json::to_vec_pretty(cfg).map_err(|e| Error::Io(io::Error::other(e)))?;
    write_private_atomic(dir, &dest, &bytes)
}

fn save_key_envelope(cfg: &SpaceConfig, env: &KeyEnvelope) -> Result<()> {
    let dir = spaces_config_dir()?;
    save_key_envelope_in(&dir, cfg, env)
}

fn save_key_envelope_in(dir: &Path, cfg: &SpaceConfig, env: &KeyEnvelope) -> Result<()> {
    let bytes =
        Zeroizing::new(serde_json::to_vec(env).map_err(|e| Error::Io(io::Error::other(e)))?);
    match cfg.key_store {
        KeyStoreKind::File => {
            ensure_private_dir(dir)?;
            let dest = dir.join(format!("{}.key", cfg.space_name));
            write_private_atomic(dir, &dest, &bytes)
        }
        #[cfg(target_os = "macos")]
        KeyStoreKind::MacosKeychain => {
            let service = format!("dev.kleya.space.{}", cfg.space_name);
            let account = cfg.space_id.to_hex();
            security_framework::passwords::set_generic_password(&service, &account, &bytes)
                .map_err(|e| {
                    Error::Io(io::Error::other(format!("macOS keychain store failed: {e}")))
                })
        }
        #[cfg(not(target_os = "macos"))]
        KeyStoreKind::MacosKeychain => Err(Error::ConfigInvalid {
            reason: "macos-keychain key store is only supported on macOS".into(),
        }),
        KeyStoreKind::WindowsCredentialManager | KeyStoreKind::Op => Err(Error::ConfigInvalid {
            reason: format!(
                "key store '{:?}' requires importing the KeyEnvelope into that store manually or using --key-store file",
                cfg.key_store
            ),
        }),
    }
}

fn unlock_key_envelope_in(dir: &Path, cfg: &SpaceConfig) -> Result<DecodedKeyEnvelope> {
    let raw: Zeroizing<Vec<u8>> = match cfg.key_store {
        KeyStoreKind::File => {
            let path = dir.join(format!("{}.key", cfg.space_name));
            read_private_secret_file(&path, FRAME_MAX)?
        }
        #[cfg(target_os = "macos")]
        KeyStoreKind::MacosKeychain => {
            let service = format!("dev.kleya.space.{}", cfg.space_name);
            let account = cfg.space_id.to_hex();
            let data = security_framework::passwords::get_generic_password(&service, &account)
                .map_err(|e| {
                    Error::Io(io::Error::other(format!(
                        "macOS keychain unlock failed: {e}"
                    )))
                })?;
            Zeroizing::new(data)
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
            let out = std::process::Command::new("op")
                .args(["read", selector])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .output()?;
            if !out.status.success() {
                return Err(Error::ConfigInvalid {
                    reason: "1Password unlock failed for Space KeyEnvelope".into(),
                });
            }
            Zeroizing::new(out.stdout)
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

fn utc(unix: u64) -> String {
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

    #[test]
    fn the_daemon_gets_few_arenas_unless_the_user_has_chosen() {
        let set = |has_arenas| {
            let (spaced, run_dir) = (Path::new("/bin/kleya-spaced"), Path::new("/tmp/run"));
            let command = serve_command(spaced, "work", run_dir, has_arenas);
            let command = command.as_std();
            let args: Vec<_> = command.get_args().collect();
            assert_eq!(args, ["serve", "--space", "work", "--run-dir", "/tmp/run"]);
            let envs = command.get_envs();
            let envs = envs.map(|(name, value)| (name.to_owned(), value.unwrap().to_owned()));
            envs.collect::<Vec<_>>()
        };
        let few = vec![("MALLOC_ARENA_MAX".into(), "4".into())];
        let expected = if cfg!(target_os = "linux") {
            few
        } else {
            vec![]
        };
        assert_eq!(set(false), expected);
        assert_eq!(set(true), vec![]);
    }

    #[test]
    fn a_daemon_on_a_node_keeps_its_state_where_its_service_does() {
        let run_dir = Path::new("/run/kleya");
        let command = serve_command(Path::new("/bin/kleya-spaced"), "work", run_dir, true);
        let args: Vec<_> = command.as_std().get_args().collect();
        let expected = [
            "serve",
            "--space",
            "work",
            "--run-dir",
            "/run/kleya",
            "--system-node",
        ];
        assert_eq!(args, expected);
    }

    fn unmounted(store_retained: bool, status: Option<DurabilityStatus>) -> SpaceIpcResponse {
        SpaceIpcResponse::Unmounted {
            store_retained,
            durability: status,
            stuck_mount: None,
            lost_writes: None,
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
        let read = |answer| read_unmount_answer(NodeAnswer::Space(Box::new(answer)));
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
        let read_unmount_reply = |frame| read_unmount_answer(read_node_answer(frame));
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
    use space_core::crypto::{open_attach_subkeys, MlKem768KeyPair};

    #[test]
    fn attach_grant_roundtrips_mlkem768_wrap_and_signature() -> Result<()> {
        let tmp = tempfile::tempdir_in("/tmp")?;
        let spaces_dir = tmp.path().join("spaces");

        let root = HybridSigningKeyPair::generate().unwrap();
        let master = [0x42u8; 32];
        let env = root.to_key_envelope(&master);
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
        };
        save_space_config_in(&spaces_dir, &space_cfg)?;
        save_key_envelope_in(&spaces_dir, &space_cfg, &env)?;
        assert_eq!(load_space_config_in(&spaces_dir, "demo")?, space_cfg);

        // Simulate remote kleya-spaced EnrollInfo.
        let member_kp = HybridSigningKeyPair::generate().unwrap();
        let kem = MlKem768KeyPair::generate().unwrap();
        let enroll_resp = SpaceIpcResponse::EnrollInfo {
            endpoint_id: SpaceEndpointId::from_hex(&"a".repeat(64)).unwrap(),
            member_public_key: member_kp.public_key().clone(),
            mlkem768_encaps_key_b64: kem.encapsulation_key_b64(),
            mount_support: None,
        };

        let owner = Owner::open_in(spaces_dir, "demo", || Ok(PathBuf::new()))?;
        let first = SpaceDomainKeys::derive_from_master(&master, KeyId::FIRST);
        let current = owner.current_of(&AccessHeads::join(None, None, &[], &first))?;
        let options = AttachOptions {
            mountpoint: Some("/home/dev/space/demo".into()),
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
