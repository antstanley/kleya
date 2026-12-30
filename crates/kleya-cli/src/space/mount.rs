//! `kleya space mount`.

use super::{
    access::INTERRUPTED,
    attach_space,
    checkout::{Checkouts, Host},
    default_mountpoint, load_space_config,
    local_copy::{Asked, Followed},
    local_site,
    owner::Owner,
    place::{self, Compared, Setting},
    status, AttachHost, AttachOptions, Scope, GRANT_TTL_HOURS,
};
use crate::output;
use kleya_core::{ParsedConfig, Result};
use space_core::model::{LeaseMode, SiteLabel, SpaceConfig, WorkspaceName};
use std::path::{Path, PathBuf};
use tokio_util::sync::CancellationToken;

/// How to mount a Space on this host, or copy a workspace of it.
pub(super) struct Options {
    pub(super) mountpoint: Option<PathBuf>,
    pub(super) workspace: Option<WorkspaceName>,
    /// Copy `workspace` instead.
    pub(super) copy: bool,
    pub(super) lease_mode: Option<LeaseMode>,
    pub(super) site: Option<SiteLabel>,
}

impl Options {
    /// The workspace to copy, if this is no mount.
    fn copied(&self) -> Option<&WorkspaceName> {
        self.workspace.as_ref().filter(|_| self.copy)
    }

    /// What to ask the daemon for. `mountpoint` is absolute.
    fn attach(&self, mountpoint: &Path, config: &SpaceConfig) -> AttachOptions {
        let (scope, usual_mode) = match self.copied() {
            Some(workspace) => (Scope::of_copy(workspace.clone()), LeaseMode::Strict),
            None => (
                Scope::of_owner(self.workspace.clone()),
                LeaseMode::Optimistic,
            ),
        };
        AttachOptions {
            mountpoint: Some(mountpoint.display().to_string()),
            headless: false,
            copy: self.copy,
            scope,
            lease_mode: Some(self.lease_mode.unwrap_or(usual_mode)),
            grant_ttl_hours: GRANT_TTL_HOURS,
            site: local_site(self.site.clone(), config),
        }
    }
}

/// Dispatch `kleya space mount NAME`. `kleya-spaced` is started if it does not run.
pub(super) async fn run(
    cfg: &ParsedConfig,
    name: &str,
    options: Options,
    cancel: &CancellationToken,
) -> Result<i32> {
    let space = load_space_config(name)?.space_name;
    let mountpoint = match &options.mountpoint {
        Some(chosen) => chosen.clone(),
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
    let attach = options.attach(&absolute, &owner.config);
    let host = AttachHost::Local { only_renews };
    attach_space(cfg, &mut owner, host, &attach, cancel).await?;
    if options.copied().is_none() {
        output::line(format_args!(
            "mounted space '{space}' at {}",
            mountpoint.display()
        ))?;
    }
    // Before the wait for a copy, which can be interrupted: all of this has happened already.
    let now = status::after_mount(&space, cancel).await;
    if let Some(chosen) = chosen {
        place::report_attached(&space, &setting, &chosen, now.store_dir.as_deref());
    }
    if let Some(unrestored) = now.unrestored {
        unrestored.hint(&space, None);
    }
    let Some(workspace) = options.copied() else {
        if let Some(workspace) = &options.workspace {
            if let Some(found) = Checkouts::here(&space, cancel).await {
                found.hint_begin(Host::Here, &space, workspace);
            }
        }
        return Ok(0);
    };
    let asked = Asked {
        cfg,
        host,
        space: &space,
        cancel,
    };
    if asked.follow(workspace).await? == Followed::Interrupted {
        return Ok(INTERRUPTED);
    }
    output::line(format_args!(
        "copied space '{space}' to {}",
        mountpoint.display()
    ))?;
    Ok(0)
}
