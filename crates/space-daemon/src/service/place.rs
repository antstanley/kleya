//! Where an attached Space is mounted.

use super::{state::AttachedSpace, SpaceDaemon, SpaceState};
use space_core::{Result, SpaceError};
use std::path::{Path, PathBuf};

/// Directory in the home of the user below which each Space is mounted by default.
const SPACES_DIR: &str = "space";

/// Where the host that attaches wants the Space to be mounted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Place {
    /// Where it was mounted before on this host, or else in the home of the user.
    Usual,
    At(PathBuf),
    Nowhere,
}

impl Place {
    pub(super) fn asked_for(mountpoint: Option<String>, headless: bool) -> Self {
        debug_assert!(!(headless && mountpoint.is_some()), "it is validated");
        match mountpoint {
            Some(mountpoint) => Self::At(mountpoint.into()),
            None if headless => Self::Nowhere,
            None => Self::Usual,
        }
    }
}

impl SpaceDaemon {
    /// Refuse to move or take away a mount in which programs may work.
    pub(super) async fn check_place(&self, place: &Place) -> Result<()> {
        let mounted_at = match &self.state.lock().await.space {
            SpaceState::Attached(attached) => attached.mounted_at(),
            SpaceState::Suspended(_) | SpaceState::Detached => None,
        };
        let Some(mounted_at) = mounted_at else {
            return Ok(());
        };
        let stays = match place {
            Place::Usual => true,
            Place::At(path) => self.options.os_mounts.locate(path).await? == mounted_at,
            Place::Nowhere => false,
        };
        if stays {
            return Ok(());
        }
        let space = &self.options.space;
        Err(SpaceError::Validation {
            reason: format!(
                "space '{space}' is already mounted at '{}' and stays there; to change that, run \
                 `kleya space unmount {space}` on that host first",
                mounted_at.display()
            ),
        })
    }

    /// The directory for `place`, if the Space is to be mounted. `earlier` is that of the last
    /// mount.
    pub(super) fn mountpoint_for(
        &self,
        place: &Place,
        earlier: Option<&Path>,
    ) -> Result<Option<PathBuf>> {
        let home = self.options.home_dir.as_deref();
        let usual = || home.map(|home| home.join(SPACES_DIR).join(self.options.space.as_str()));
        match place {
            Place::Nowhere => Ok(None),
            Place::At(path) => Ok(Some(path.clone())),
            Place::Usual => match earlier.map(Path::to_path_buf).or_else(usual) {
                Some(path) => Ok(Some(path)),
                None => Err(SpaceError::Validation {
                    reason: "kleya-spaced runs without HOME, so it needs a mountpoint".into(),
                }),
            },
        }
    }
}

impl AttachedSpace {
    /// Go on without a mount, also after a restart.
    pub(super) fn forget_mountpoint(&mut self) -> Result<()> {
        assert!(self.nfs.is_none());
        // The store can also name a place at which a mount has failed.
        self.save_with_mountpoint(None, |_| Ok(()))?;
        self.mountpoint = None;
        Ok(())
    }
}
