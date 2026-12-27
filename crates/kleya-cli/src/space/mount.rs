//! `kleya space mount`.

use super::{
    attach_space, default_mountpoint, load_space_config, local_site,
    owner::Owner,
    place::{self, Compared, Setting},
    status, AttachHost, AttachOptions, Scope, GRANT_TTL_HOURS,
};
use crate::output;
use kleya_core::{ParsedConfig, Result};
use space_core::model::{LeaseMode, SiteLabel, WorkspaceName};
use std::path::PathBuf;
use tokio_util::sync::CancellationToken;

/// How to mount a Space on this host.
pub(super) struct Options {
    pub(super) mountpoint: Option<PathBuf>,
    pub(super) workspace: Option<WorkspaceName>,
    pub(super) lease_mode: LeaseMode,
    pub(super) site: Option<SiteLabel>,
}

/// Dispatch `kleya space mount NAME`. `kleya-spaced` is started if it does not run.
pub(super) async fn run(
    cfg: &ParsedConfig,
    name: &str,
    options: Options,
    cancel: &CancellationToken,
) -> Result<i32> {
    let space = load_space_config(name)?.space_name;
    let mountpoint = match options.mountpoint {
        Some(chosen) => chosen,
        None => default_mountpoint(&space)?,
    };
    // All of this comes before the root key, for which a key store can ask its user.
    place::check_earlier(cfg, &space, &format!("mount {space}"))?;
    let setting = Setting::of(cfg, &space)?;
    let (chosen, only_renews) = match place::compare(cfg, &space, &setting, cancel).await? {
        Compared::Ready(chosen) => (Some(chosen), false),
        Compared::KeepsStore => (None, false),
        Compared::OnlyRenews => (None, true),
        Compared::Refused(code) => return Ok(code),
    };
    let mut owner = Owner::open(cfg, name, cancel).await?;
    // The daemon has another working directory. It creates the mountpoint itself, because only it
    // can tell whether an earlier mount there still has a server.
    let absolute = std::path::absolute(&mountpoint)?;
    let attach = AttachOptions {
        mountpoint: Some(absolute.display().to_string()),
        headless: false,
        scope: Scope::of_owner(options.workspace),
        lease_mode: Some(options.lease_mode),
        grant_ttl_hours: GRANT_TTL_HOURS,
        site: local_site(options.site, &owner.config),
    };
    let host = AttachHost::Local { only_renews };
    attach_space(cfg, &mut owner, host, &attach, cancel).await?;
    output::line(format_args!(
        "mounted space '{space}' at {}",
        mountpoint.display()
    ))?;
    let now = status::after_mount(&space, cancel).await;
    if let Some(chosen) = chosen {
        place::report_attached(&space, &setting, &chosen, now.store_dir.as_deref());
    }
    if let Some(unrestored) = now.unrestored {
        unrestored.hint(&space, None);
    }
    Ok(0)
}
