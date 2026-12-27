//! `kleya space init`: create a Space, and never replace what this host has of another one.
//!
//! It first looks at this host and at the prefix in the bucket, and stops before it writes
//! anything if either has something of a Space. Then the configuration, the root key and the
//! manifest are created in this order, each only if nothing has its name. The configuration comes
//! first because it has one name for every key store, so that it decides which of two `init`
//! goes on.

use super::{
    access::{interrupted, INTERRUPTED},
    author, find_trusted_spaced, invoke_spaced_worker, load_space_config_in, map_key_store_arg,
    map_space_err, map_space_ipc_error, now_unix, output,
    owner::{access_copy_path, unexpected},
    parse_space_name, spaces_config_dir,
};
use crate::{
    bindings::{create_private, place_private, sync_entry},
    clap_args::{SpaceInitArgs, VcsModeArg},
};
use kleya_core::{Error, ParsedConfig, Result};
use space_core::{
    crypto::{
        random_bytes, sign_space_manifest, AttachSubkeys, HybridSigningKeyPair, SpaceDomainKeys,
    },
    limits::{CACHE_MAX_GIB_DEFAULT, INIT_WORKER_SECONDS},
    model::{
        worker::{WorkerRequest, WorkerResponse},
        InitState, KeyEnvelope, KeyId, KeyStoreKind, SpaceConfig, SpaceIpcErrorCode, SpaceName,
        VcsMode,
    },
};
use std::{
    fs,
    future::Future,
    io,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

pub(crate) use command::quoted as shell_word;

mod command;
pub(crate) use command::quoted;
mod finish;
mod prefix;

/// Keychain status: no item matches.
#[cfg(any(test, target_os = "macos"))]
const ERR_SEC_ITEM_NOT_FOUND: i32 = -25_300;
/// Keychain status: the user has no keychain, and so no item in one.
#[cfg(any(test, target_os = "macos"))]
const ERR_SEC_NO_DEFAULT_KEYCHAIN: i32 = -25_307;
/// Keychain status: an item of this service and account exists.
#[cfg(target_os = "macos")]
const ERR_SEC_DUPLICATE_ITEM: i32 = -25_299;

/// Service under which the macOS keychain holds the root key of a Space.
pub(super) fn keychain_service(name: &SpaceName) -> String {
    format!("dev.kleya.space.{name}")
}

/// Dispatch `kleya space init`.
pub(super) async fn run_init(
    args: SpaceInitArgs,
    cfg: &ParsedConfig,
    cancel: &CancellationToken,
) -> Result<i32> {
    let name = parse_space_name(&args.name)?;
    let dir = spaces_config_dir()?;
    if let Some(config) = finish::candidate(&dir, &name)? {
        return finish::run(&args, cfg, &dir, &config, cancel).await;
    }
    let config_file = args.config_file.as_deref();
    refuse_existing(&dir, &name, config_file)?;

    let signer = HybridSigningKeyPair::generate().map_err(map_space_err)?;
    let master_key = Zeroizing::new(random_bytes::<32>().map_err(map_space_err)?);
    let config = new_config(&args, name, &signer, cfg)?;
    config.validate().map_err(map_space_err)?;
    check_key_store(config.key_store)?;
    let spaced = usable_spaced(cfg)?;
    let root = (&signer, &*master_key);

    let looked = prefix::require_empty(&spaced, &args, &config, first_keys(root), cancel).await;
    if cancel.is_cancelled() || matches!(looked, Err(Error::UserAborted)) {
        return Ok(interrupted());
    }
    if matches!(looked, Err(Error::ConfigInvalid { .. })) {
        // What is there may be of another `init` on this host, which has been faster.
        refuse_existing(&dir, &config.space_name, config_file)?;
    }
    looked?;
    let envelope = signer.to_key_envelope(&master_key);
    create_in(&dir, &config, &envelope, config_file)?;

    to_bucket(&spaced, &args, &dir, &config, root, cancel).await
}

/// Store the manifest of `config`, whose files are on this host, and say what came of it.
async fn to_bucket(
    spaced: &Path,
    args: &SpaceInitArgs,
    dir: &Path,
    config: &SpaceConfig,
    root: (&HybridSigningKeyPair, &[u8; 32]),
    cancel: &CancellationToken,
) -> Result<i32> {
    settle(args, dir, config)?;
    let vcs = args.vcs.map_or(VcsMode::Both, map_vcs_mode);
    let name = &config.space_name;
    match store_manifest(spaced, config, vcs, root, cancel).await {
        Ok(None) => {
            report(dir, config)?;
            Ok(0)
        }
        Ok(Some(InitState::Occupied)) => Err(prefix::taken(args, dir, config)),
        Ok(Some(_)) => Err(Error::ConfigInvalid {
            reason: format!(
                "another init has just finished space '{name}', with other settings, and those \
                 stay. To use it, run: {}",
                command::mount(name, args.config_file.as_deref())
            ),
        }),
        // A worker that got the signal first ends without an answer.
        Err(Error::UserAborted | Error::Io(_)) if cancel.is_cancelled() => {
            output::hint(prefix::unconfirmed(args, config, "interrupted"));
            Ok(INTERRUPTED)
        }
        Err(Error::Io(e)) => {
            let reason = prefix::unconfirmed(args, config, &e.to_string());
            Err(Error::Io(io::Error::new(e.kind(), reason)))
        }
        Err(other) => Err(other),
    }
}

/// Write the configuration and the root key to the disk. A manifest whose key a crash of the host
/// takes away would be a Space without an owner.
///
/// Both files stay if this fails, because another `init` on this host may already use the key.
fn settle(args: &SpaceInitArgs, dir: &Path, config: &SpaceConfig) -> Result<()> {
    let name = &config.space_name;
    let key = (config.key_store == KeyStoreKind::File).then(|| key_path(dir, name));
    let paths = [Some(config_path(dir, name)), key, Some(dir.to_owned())];
    for path in paths.into_iter().flatten() {
        sync_entry(&path).map_err(|e| {
            let reason = prefix::unsettled(args, config, &path, &e);
            Error::Io(io::Error::new(e.kind(), reason))
        })?;
    }
    Ok(())
}

fn report(dir: &Path, config: &SpaceConfig) -> Result<()> {
    let (name, space_id) = (&config.space_name, &config.space_id);
    output::line(format_args!(
        "initialized space '{name}' (space_id={space_id})"
    ))?;
    let path = config_path(dir, name);
    output::line(author::of_commits(config.author_template.as_ref(), &path))
}

/// The `kleya-spaced` that looks at the bucket and stores the manifest.
fn usable_spaced(cfg: &ParsedConfig) -> Result<PathBuf> {
    find_trusted_spaced(cfg).map_err(|e| {
        let why = match e {
            Error::ConfigInvalid { reason } => reason,
            other => other.to_string(),
        };
        let enable = "kleya cap enable spaces";
        let way_on = if why.contains(enable) {
            String::new()
        } else {
            format!(". Correct this, or run: {enable}")
        };
        Error::ConfigInvalid {
            reason: format!("a Space cannot be made without kleya-spaced: {why}{way_on}"),
        }
    })
}

/// Keys of the first generation, as a worker needs them.
fn first_keys((signer, master_key): (&HybridSigningKeyPair, &[u8; 32])) -> AttachSubkeys {
    AttachSubkeys {
        domain_keys: SpaceDomainKeys::derive_from_master(master_key, KeyId::FIRST),
        root_public_key: signer.public_key().clone(),
        s3_credentials: None,
    }
}

fn map_vcs_mode(arg: VcsModeArg) -> VcsMode {
    match arg {
        VcsModeArg::Git => VcsMode::Git,
        VcsModeArg::Jj => VcsMode::Jj,
        VcsModeArg::Both => VcsMode::Both,
    }
}

fn new_config(
    args: &SpaceInitArgs,
    space_name: SpaceName,
    signer: &HybridSigningKeyPair,
    cfg: &ParsedConfig,
) -> Result<SpaceConfig> {
    let author_template =
        author::template_for_init(args.author_name.clone(), args.author_email.clone())?;
    Ok(SpaceConfig {
        space_name,
        space_id: signer.space_id(),
        bucket: args.bucket.clone(),
        prefix: args.prefix.clone().unwrap_or_default(),
        endpoint_url: args.endpoint_url.clone(),
        region: args.region.clone(),
        key_store: args.key_store.map_or(KeyStoreKind::File, map_key_store_arg),
        key_selector: args.key_selector.clone(),
        cache_max_gib: args.cache_max_gib.unwrap_or(CACHE_MAX_GIB_DEFAULT),
        commit_signing: !args.no_commit_signing,
        credential_sources: cfg.credentials.clone(),
        author_template,
        hydration: None,
    })
}

/// What this host has under the name of a Space.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Existing {
    /// `<name>.json`, if anything has this name.
    config: Option<PathBuf>,
    /// `<name>.key`, if anything has this name.
    key: Option<PathBuf>,
    /// `<name>.access`, if anything has this name.
    access: Option<PathBuf>,
    /// Service of an item in the macOS keychain.
    keychain: Option<String>,
}

impl Existing {
    fn find(dir: &Path, name: &SpaceName) -> Result<Self> {
        let service = keychain_service(name);
        Ok(Self {
            config: entry(config_path(dir, name))?,
            key: entry(key_path(dir, name))?,
            access: entry(access_copy_path(dir, name))?,
            keychain: has_keychain_item(&service)?.then_some(service),
        })
    }

    /// Everything that was found, as a message names it.
    fn listed(&self) -> Vec<String> {
        let files = [&self.config, &self.key, &self.access];
        let files = files.into_iter().flatten();
        let mut listed: Vec<_> = files.map(|path| format!("'{}'", path.display())).collect();
        let item = self.keychain.iter();
        listed.extend(item.map(|service| format!("the keychain item of service '{service}'")));
        listed
    }
}

fn config_path(dir: &Path, name: &SpaceName) -> PathBuf {
    dir.join(format!("{name}.json"))
}

fn key_path(dir: &Path, name: &SpaceName) -> PathBuf {
    dir.join(format!("{name}.key"))
}

/// `path`, if a directory entry has this name. A symbolic link counts wherever it leads.
fn entry(path: PathBuf) -> Result<Option<PathBuf>> {
    match fs::symlink_metadata(&path) {
        Ok(_) => Ok(Some(path)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Error::Io(io::Error::new(
            e.kind(),
            format!("cannot look at '{}': {e}", path.display()),
        ))),
    }
}

/// Fail if this host has anything under the name of the Space, and say what the user may want.
fn refuse_existing(dir: &Path, name: &SpaceName, config_file: Option<&str>) -> Result<()> {
    let existing = Existing::find(dir, name)?;
    let listed = existing.listed();
    if listed.is_empty() {
        return Ok(());
    }
    let advice = advice(dir, name, &existing, config_file);
    Err(Error::ConfigInvalid {
        reason: format!(
            "this host already has a Space '{name}': {}. Nothing was changed, because nobody can \
             open a Space as its owner without its root key. {advice}",
            listed.join(", ")
        ),
    })
}

fn advice(dir: &Path, name: &SpaceName, existing: &Existing, config_file: Option<&str>) -> String {
    let path = config_path(dir, name);
    let path = path.display();
    // A keychain item cannot be moved to a directory, so its name stays in use.
    let new = if existing.keychain.is_some() {
        "For a new Space, choose another name; do not delete a key"
    } else {
        "For a new Space, choose another name, or move what is there to another directory and \
         repeat this command; do not delete a key"
    };
    if existing.config.is_none() {
        return format!(
            "To use that Space, put a copy of its configuration back at '{path}'. {new}"
        );
    }
    let Ok(config) = load_space_config_in(dir, name.as_str()) else {
        return format!(
            "Its configuration '{path}' cannot be used. To use that Space, put a good copy in its \
             place. {new}"
        );
    };
    if let Some(place) = missing_key(dir, &config, existing) {
        return format!(
            "Its root key is not in {place}. If you have a copy, put it back. If `kleya space \
             init` was interrupted before it stored a key, there is none to lose. {new}"
        );
    }
    format!(
        "To use it, run: {}. To change its settings, edit '{path}'. For a new Space, choose \
         another name",
        command::mount(name, config_file)
    )
}

/// Where the root key of `config` should be, if this host can see that it is not there.
fn missing_key(dir: &Path, config: &SpaceConfig, existing: &Existing) -> Option<String> {
    let is_there = match config.key_store {
        KeyStoreKind::File => {
            let key = key_path(dir, &config.space_name);
            // Commands that read the key do not follow a link.
            fs::symlink_metadata(&key).is_ok_and(|key| key.is_file())
        }
        KeyStoreKind::MacosKeychain => existing.keychain.is_some(),
        KeyStoreKind::Op | KeyStoreKind::WindowsCredentialManager => true,
    };
    (!is_there).then(|| key_place(dir, config))
}

/// Where the root key of `config` is, as a message names it.
fn key_place(dir: &Path, config: &SpaceConfig) -> String {
    let name = &config.space_name;
    match config.key_store {
        KeyStoreKind::File => format!("'{}'", key_path(dir, name).display()),
        KeyStoreKind::MacosKeychain => {
            format!("the keychain (service '{}')", keychain_service(name))
        }
        KeyStoreKind::Op => "1Password".into(),
        KeyStoreKind::WindowsCredentialManager => "the Windows credential manager".into(),
    }
}

/// Fail for a key store that [`create_key`] cannot write to.
fn check_key_store(store: KeyStoreKind) -> Result<()> {
    match store {
        KeyStoreKind::File => Ok(()),
        KeyStoreKind::MacosKeychain if cfg!(target_os = "macos") => Ok(()),
        KeyStoreKind::MacosKeychain => Err(Error::ConfigInvalid {
            reason: "macos-keychain key store is only supported on macOS".into(),
        }),
        KeyStoreKind::WindowsCredentialManager | KeyStoreKind::Op => Err(Error::ConfigInvalid {
            reason: format!(
                "key store '{store:?}' requires importing the KeyEnvelope into that store \
                 manually or using --key-store file"
            ),
        }),
    }
}

/// Create the configuration and then the key of a Space, and replace neither.
///
/// If the key cannot be created, the configuration of a Space without a key is removed again.
/// Once the key has its name it stays, because another `init` may use it from then on.
///
/// `config_file` is the `--config` of the user, for the commands of a refusal.
pub(super) fn create_in(
    dir: &Path,
    config: &SpaceConfig,
    envelope: &KeyEnvelope,
    config_file: Option<&str>,
) -> Result<()> {
    config.validate().map_err(map_space_err)?;
    assert_eq!(config.space_id, envelope.space_id);
    let name = &config.space_name;
    let path = config_path(dir, name);
    let bytes = serde_json::to_vec_pretty(config).map_err(|e| Error::Io(io::Error::other(e)))?;
    create_private(dir, &path, &bytes).map_err(|e| overtaken_or(dir, name, config_file, e))?;

    let Err(failure) = create_key(dir, config, envelope) else {
        return Ok(());
    };
    if let Err(e) = fs::remove_file(&path) {
        let path = path.display();
        output::hint(format_args!(
            "'{path}' names a Space without a key and cannot be removed: {e}"
        ));
    }
    Err(overtaken_or(dir, name, config_file, failure))
}

/// The refusal of an `init` that found a name in use only when it wanted to create it.
fn overtaken_or(dir: &Path, name: &SpaceName, config_file: Option<&str>, failure: Error) -> Error {
    let is_taken = matches!(&failure, Error::Io(e) if e.kind() == io::ErrorKind::AlreadyExists);
    match refuse_existing(dir, name, config_file) {
        Err(refusal) if is_taken => refusal,
        _ => failure,
    }
}

fn create_key(dir: &Path, config: &SpaceConfig, envelope: &KeyEnvelope) -> Result<()> {
    check_key_store(config.key_store)?;
    let bytes = serde_json::to_vec(envelope).map_err(|e| Error::Io(io::Error::other(e)))?;
    let bytes = Zeroizing::new(bytes);
    if config.key_store == KeyStoreKind::File {
        return place_private(dir, &key_path(dir, &config.space_name), &bytes);
    }
    let service = keychain_service(&config.space_name);
    add_keychain_item(&service, &config.space_id.to_hex(), &bytes)
}

/// Add an item to the default keychain. Fails with `AlreadyExists` instead of updating one.
#[cfg(target_os = "macos")]
fn add_keychain_item(service: &str, account: &str, bytes: &[u8]) -> Result<()> {
    let keychain = security_framework::os::macos::keychain::SecKeychain::default();
    let added = keychain.and_then(|k| k.add_generic_password(service, account, bytes));
    added.map_err(|e| {
        let kind = match e.code() {
            ERR_SEC_DUPLICATE_ITEM => io::ErrorKind::AlreadyExists,
            _ => io::ErrorKind::Other,
        };
        let reason = format!("macOS keychain store failed: {e}");
        Error::Io(io::Error::new(kind, reason))
    })
}

#[cfg(not(target_os = "macos"))]
fn add_keychain_item(_service: &str, _account: &str, _bytes: &[u8]) -> Result<()> {
    check_key_store(KeyStoreKind::MacosKeychain)
}

/// Whether the keychain has an item of `service`, whatever its account. Does not read the key.
#[cfg(target_os = "macos")]
fn has_keychain_item(service: &str) -> Result<bool> {
    use security_framework::item::{ItemClass, ItemSearchOptions};
    let found = ItemSearchOptions::new()
        .class(ItemClass::generic_password())
        .service(service)
        .load_attributes(true)
        .limit(1)
        .search();
    let found = found.map(|items| items.len());
    read_keychain_search(
        service,
        found.map_err(security_framework::base::Error::code),
    )
}

#[cfg(not(target_os = "macos"))]
#[allow(clippy::unnecessary_wraps)] // The search on macOS can fail.
fn has_keychain_item(_service: &str) -> Result<bool> {
    Ok(false)
}

#[cfg(any(test, target_os = "macos"))]
fn read_keychain_search(service: &str, found: std::result::Result<usize, i32>) -> Result<bool> {
    match found {
        Ok(items) => Ok(items > 0),
        Err(ERR_SEC_ITEM_NOT_FOUND | ERR_SEC_NO_DEFAULT_KEYCHAIN) => Ok(false),
        Err(code) => Err(Error::Io(io::Error::other(format!(
            "cannot look for service '{service}' in the macOS keychain (status {code})"
        )))),
    }
}

/// Send the manifest to the bucket. Returns what is there instead, or `None` if it is stored.
async fn store_manifest(
    spaced: &Path,
    config: &SpaceConfig,
    vcs: VcsMode,
    root: (&HybridSigningKeyPair, &[u8; 32]),
    cancel: &CancellationToken,
) -> Result<Option<InitState>> {
    let subkeys = first_keys(root);
    let name = config.space_name.clone();
    let ignore = Vec::new();
    let manifest =
        sign_space_manifest(root.0, &subkeys.domain_keys, name, vcs, now_unix()?, ignore)
            .map_err(map_space_err)?;
    let request = WorkerRequest::Init {
        config: Box::new(config.clone()),
        manifest: Box::new(manifest),
        subkeys: Box::new(subkeys),
    };
    match ask(spaced, &request, cancel).await? {
        WorkerResponse::Ok => Ok(None),
        WorkerResponse::InitState { state, found } if state.fits(found) => Ok(Some(state)),
        WorkerResponse::Error {
            code: SpaceIpcErrorCode::Io,
            reason,
        } => Err(Error::Io(io::Error::other(reason))),
        WorkerResponse::Error { code, reason } => {
            let name = config.space_name.as_str();
            Err(map_space_ipc_error(code, name, None, reason))
        }
        _ => Err(unexpected("init")),
    }
}

/// Send a request to the worker, and wait for at most `INIT_WORKER_SECONDS`.
///
/// The worker ends with the wait, so an upload can then have reached the store or not.
async fn ask(
    spaced: &Path,
    request: &WorkerRequest,
    cancel: &CancellationToken,
) -> Result<WorkerResponse> {
    in_time(invoke_spaced_worker(spaced, request, Some(cancel))).await
}

async fn in_time<T>(answer: impl Future<Output = Result<T>>) -> Result<T> {
    let limit = Duration::from_secs(INIT_WORKER_SECONDS);
    let answered = tokio::time::timeout(limit, answer).await;
    answered.unwrap_or_else(|_| {
        let reason = format!("no answer within {INIT_WORKER_SECONDS} s");
        let late = io::Error::new(io::ErrorKind::TimedOut, reason);
        Err(Error::Io(late))
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests;
