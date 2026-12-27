//! When the managed setting of `jj` is made: before anything here changes the refs or operations
//! that a `jj` repository sees, and before a client is told that a workspace is there.

use super::SpaceDaemon;
use crate::{
    contributions::{
        jj_setting::Files,
        tools::{RepoTools, UserConfig},
    },
    limits::JJ_SETTING_TIMEOUT,
};
use space_core::model::WorkspaceName;
use std::{collections::BTreeSet, sync::Arc};

/// Name beside the scratch directories of the private configuration directory of the `jj` that
/// asks about operations. It has only what `jj` notes there of a repository with settings.
pub(super) const JJ_CONFIG: &str = "jj-config";

impl SpaceDaemon {
    /// Have `jj` keep the commits of refs that are gone, in each repository of a held workspace
    /// that this host may change. Nothing else depends on whether that works. If it does not, the
    /// status says why.
    pub(super) async fn keep_unreachable_commits(&self, again: bool) {
        let (tools, files, workspaces, writes_shared) = {
            let Ok(attached) = self.lock_attached().await else {
                return;
            };
            let Some(at) = attached.files_at() else {
                return;
            };
            let files = match attached.mounted_at() {
                Some(_) => Files::Store(Arc::clone(&attached.vfs)),
                None => Files::Disk,
            };
            let in_use = Arc::clone(&self.contributions.in_use);
            let held = attached.leases.iter();
            let held = held.filter(|(workspace, active)| {
                !active.is_superseded && attached.grant.allows_workspace_write(workspace)
            });
            let held: BTreeSet<WorkspaceName> = held.map(|(name, _)| name.clone()).collect();
            let tools = RepoTools::new(at, JJ_SETTING_TIMEOUT, in_use);
            (tools, files, held, attached.writes_shared())
        };
        let user = UserConfig {
            home: self.options.home_dir.clone(),
            config_home: self.options.config_home.clone(),
        };
        // Whoever takes the keys away waits until the store is no longer read.
        let (keys, stop) = self.flushes.keys().await;
        let mut settings = self.contributions.settings.lock().await;
        if again {
            settings.try_again();
        }
        // A host that contributes names a missing `jj` among what stays on it.
        let kept = settings.keep((&tools, &files), &user, &workspaces, writes_shared);
        tokio::select! {
            biased;
            () = stop.cancelled() => {}
            problem = kept => self.contributions.report().jj_problem = problem,
        }
        drop(keys);
    }
}
