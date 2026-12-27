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
    /// As a local copy, at this path or in the home of the user.
    CopiedTo(Option<PathBuf>),
}

impl Place {
    pub(super) fn asked_for(mountpoint: Option<String>, headless: bool, copy: bool) -> Self {
        debug_assert!(!(headless && mountpoint.is_some()), "it is validated");
        match mountpoint {
            _ if copy => Self::CopiedTo(mountpoint.map(PathBuf::from)),
            Some(mountpoint) => Self::At(mountpoint.into()),
            None if headless => Self::Nowhere,
            None => Self::Usual,
        }
    }
}

impl SpaceDaemon {
    /// Refuse to move or take away a mount or a copy in which programs may work.
    pub(super) async fn check_place(&self, place: &Place) -> Result<()> {
        let (mounted_at, copied_to) = match &self.state.lock().await.space {
            SpaceState::Attached(attached) => (
                attached.mounted_at(),
                attached.live_copy().map(|copy| copy.path().to_path_buf()),
            ),
            SpaceState::Suspended(_) | SpaceState::Detached => (None, None),
        };
        if let Some(copied_to) = copied_to {
            return self.check_copy_stays(place, &copied_to);
        }
        let Some(mounted_at) = mounted_at else {
            return match place {
                Place::CopiedTo(path) => self.check_copy_place(path.as_deref()),
                _ => self.check_no_left_copy(),
            };
        };
        let stays = match place {
            Place::Usual => true,
            Place::At(path) => self.options.os_mounts.locate(path).await? == mounted_at,
            Place::Nowhere | Place::CopiedTo(_) => false,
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

    fn check_copy_stays(&self, place: &Place, copied_to: &Path) -> Result<()> {
        if let Place::CopiedTo(path) = place {
            if path.as_ref().is_none_or(|path| path == copied_to) {
                return Ok(());
            }
        }
        let space = &self.options.space;
        Err(SpaceError::Validation {
            reason: format!(
                "space '{space}' is already a local copy at '{}' and stays one; to change that, \
                 run `kleya space unmount {space}` on that host first",
                copied_to.display()
            ),
        })
    }

    /// Where a copy is made, or where the one is that was left.
    pub(super) fn copy_path(&self, path: Option<&Path>) -> Result<PathBuf> {
        if let Some(path) = path {
            return Ok(path.to_path_buf());
        }
        let left = self.copy_record()?.map(|record| record.path);
        left.or_else(|| self.default_path())
            .ok_or_else(needs_a_path)
    }

    fn default_path(&self) -> Option<PathBuf> {
        let home = self.options.home_dir.as_deref()?;
        Some(home.join(SPACES_DIR).join(self.options.space.as_str()))
    }

    /// The directory for `place`, if the Space is to be mounted. `earlier` is that of the last
    /// mount.
    pub(super) fn mountpoint_for(
        &self,
        place: &Place,
        earlier: Option<&Path>,
    ) -> Result<Option<PathBuf>> {
        match place {
            Place::Nowhere | Place::CopiedTo(_) => Ok(None),
            Place::At(path) => Ok(Some(path.clone())),
            Place::Usual => {
                let earlier = earlier.map(Path::to_path_buf);
                let path = earlier.or_else(|| self.default_path());
                path.map(Some).ok_or_else(needs_a_path)
            }
        }
    }
}

fn needs_a_path() -> SpaceError {
    SpaceError::Validation {
        reason: "kleya-spaced runs without HOME, so it needs a mountpoint".into(),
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
