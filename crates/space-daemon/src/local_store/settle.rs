//! Which place counts: the setting, the record and the stores that exist have one result.
//!
//! The table is "Every combination" in "Place of the local store" of
//! `05-loopback-nfs-and-recovery.md`. [`StoreDir::settle`] is the only one that decides by it.
//! Everything here runs while the daemon holds the lock of the Space and has not opened the
//! store, unless [`Wish::is_open`] says otherwise.

use super::{
    place_err,
    target::{check_taken, Found, Target},
    volume::volume_of,
    StoreDir,
};
use kleya_ipc::store_place::{
    has_store_in, named_place, names_place, quoted, ChosenPlace, Missing, StoreLocation, StorePlace,
};
use space_core::{model::StoreVolume, Result, SpaceError};
use space_nfs::crash_point;
use std::path::{Path, PathBuf};
use tracing::{info, warn};

/// Rows that change the record and have the table read again. Each can come once.
const SETTLE_STEPS_MAX: usize = 6;

/// The `store_dir` of the configuration, as far as the caller knows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Setting<P> {
    /// The caller has not looked at a configuration.
    Unknown,
    /// This directory, or none, which means the default place.
    Is(Option<P>),
}

/// Who asks for the place, and what they know.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Wish<'a> {
    pub(crate) setting: Setting<&'a Path>,
    /// Whether this daemon has the store open, so that nothing may be changed.
    pub(crate) is_open: bool,
}

/// The place that counts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Settled {
    pub(crate) place: PathBuf,
    /// The place that the setting names. The same if it agrees, and without a setting.
    pub(crate) configured: PathBuf,
    pub(crate) has_store: bool,
    /// Whether this host had a record or a store before.
    pub(crate) was_recorded: bool,
    pub(crate) taken_over: bool,
    pub(crate) volume: Option<StoreVolume>,
}

impl Settled {
    pub(crate) fn agrees(&self) -> bool {
        self.place == self.configured
    }
}

/// The rows of the table. Row 1, a record that cannot be read, is an error before that.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Row {
    /// 2: the place has only got another path.
    HasAnotherPath(ChosenPlace),
    /// 3
    Missing(Missing),
    /// 4 and 9
    TwoStores(String),
    /// 5
    DefaultCounts,
    /// 6: finish it.
    FinishTakeover(ChosenPlace),
    /// 7
    DropTakeover(ChosenPlace),
    /// 8
    Ready,
    /// 10
    Differs,
    /// 11
    TakeOver(PathBuf),
    /// 12
    Refused(String),
    /// 13
    UseEmpty(Target),
}

pub(super) fn refused(reason: String) -> SpaceError {
    SpaceError::Validation { reason }
}

impl StoreDir {
    /// Decide which place counts, and record it. Nothing that may be a store is ever deleted,
    /// and none is created.
    pub(crate) fn settle(&self, wish: Wish<'_>) -> Result<Settled> {
        let recorded = self.location()?;
        let was_recorded = recorded.is_some() || has_store_in(&self.default_place())?;
        let mut location = recorded.unwrap_or(StoreLocation::new(StorePlace::DEFAULT));
        let mut taken_over = false;
        for _ in 0..SETTLE_STEPS_MAX {
            if !wish.is_open {
                location = self.clear_leftover(location)?;
            }
            match self.row(&location, wish)? {
                Row::HasAnotherPath(place) => {
                    info!(place = %place.path, "the place of the local store has another path");
                    forget_path(&mut location, &place.path);
                    location.current = StorePlace::Chosen(place);
                    self.write_location(&location)?;
                }
                Row::Missing(missing) => {
                    let place = self.path_of(&location.current);
                    return Err(refused(missing.message(self.space(), &place)));
                }
                Row::TwoStores(reason) | Row::Refused(reason) => return Err(refused(reason)),
                Row::DefaultCounts => self.let_default_count(&mut location)?,
                Row::FinishTakeover(place) => {
                    check_taken(&place)
                        .map_err(|missing| self.takeover_missing(&place, &missing))?;
                    self.take_over(&mut location, Path::new(&place.path))?;
                    taken_over = true;
                }
                Row::TakeOver(place) => {
                    self.take_over(&mut location, &place)?;
                    taken_over = true;
                }
                Row::DropTakeover(place) => self.drop_takeover(&mut location, &place)?,
                Row::UseEmpty(target) => self.use_empty(&mut location, target)?,
                row @ (Row::Ready | Row::Differs) => {
                    if row == Row::Ready && !wish.is_open {
                        // Before a key is asked for, and not only when the store is opened.
                        self.hold_place(&self.path_of(&location.current), false)?;
                    }
                    if row == Row::Ready && !wish.is_open && self.location()?.is_none() {
                        self.write_location(&location)?;
                    }
                    let mut settled = self.settled(&location, wish, row == Row::Ready)?;
                    (settled.was_recorded, settled.taken_over) = (was_recorded, taken_over);
                    return Ok(settled);
                }
            }
        }
        Err(SpaceError::Io(std::io::Error::other(
            "the place of the local store changes while it is looked at; repeat the command",
        )))
    }

    fn settled(&self, location: &StoreLocation, wish: Wish<'_>, agrees: bool) -> Result<Settled> {
        let place = self.path_of(&location.current);
        let configured = match wish.setting {
            Setting::Is(dir) if !agrees => named_place(dir, self.state_dir(), self.space()),
            _ => place.clone(),
        };
        // It only informs the user.
        let volume = volume_of(&place).inspect_err(|err| warn!(error = %err, "unknown volume"));
        Ok(Settled {
            has_store: has_store_in(&place)?,
            configured,
            place,
            was_recorded: false,
            taken_over: false,
            volume: volume.ok().filter(|_| agrees),
        })
    }

    /// Find the first row of the table that fits.
    fn row(&self, location: &StoreLocation, wish: Wish<'_>) -> Result<Row> {
        let current = &location.current;
        let has_store = match self.look_at(current) {
            Ok(has_store) => has_store,
            Err(missing) => return Ok(self.row_of_missing(current, missing, wish)),
        };
        if !wish.is_open {
            if !current.is_default() && has_store_in(&self.default_place())? {
                return Ok(if has_store {
                    Row::TwoStores(self.two_stores_default(current))
                } else {
                    Row::DefaultCounts
                });
            }
            if let Some(StorePlace::Chosen(taken)) = &location.takeover {
                if let Some(row) = self.row_of_takeover(taken, has_store, wish) {
                    return Ok(row);
                }
            }
        }
        let Setting::Is(dir) = wish.setting else {
            return Ok(Row::Ready);
        };
        if names_place(dir, self.state_dir(), current) {
            return Ok(Row::Ready);
        }
        if wish.is_open {
            return Ok(Row::Differs);
        }
        let target = Target::find(self.state_dir(), self.space(), dir);
        Ok(if has_store {
            self.row_beside_store(current, target)
        } else {
            row_without_store(target)
        })
    }

    /// Rows 2 and 3.
    fn row_of_missing(&self, current: &StorePlace, missing: Missing, wish: Wish<'_>) -> Row {
        let (StorePlace::Chosen(chosen), Setting::Is(Some(dir)), false) =
            (current, wish.setting, wish.is_open)
        else {
            return Row::Missing(missing);
        };
        let Target::At { path, .. } = Target::find(self.state_dir(), self.space(), Some(dir))
        else {
            return Row::Missing(missing);
        };
        // Whatever makes a place unfit, such as its mode, would also do so under another path.
        let place_id = chosen.place_id.clone();
        let there = ChosenPlace { path, place_id };
        match there.look() {
            Ok(_) => Row::HasAnotherPath(there),
            Err(_) => Row::Missing(missing),
        }
    }

    /// Rows 6 and 7. An attach without a setting finishes a takeover only if it would create a
    /// store otherwise.
    fn row_of_takeover(&self, taken: &ChosenPlace, has_store: bool, wish: Wish<'_>) -> Option<Row> {
        let place = StorePlace::Chosen(taken.clone());
        let is_named = match wish.setting {
            Setting::Unknown => true,
            Setting::Is(Some(dir)) => {
                // Its disk may not be connected now, which is no reason to forget it.
                dir.join(self.space()) == Path::new(&taken.path)
                    || names_place(Some(dir), self.state_dir(), &place)
            }
            Setting::Is(None) => false,
        };
        match (is_named, has_store) {
            (true, false) => Some(Row::FinishTakeover(taken.clone())),
            (true, true) if wish.setting == Setting::Unknown => None,
            _ => Some(Row::DropTakeover(taken.clone())),
        }
    }

    /// Rows 9 and 10.
    fn row_beside_store(&self, current: &StorePlace, target: Target) -> Row {
        let StorePlace::Chosen(chosen) = current else {
            return match target {
                Target::At {
                    path,
                    found: Found::Earlier { has_store: true },
                } => Row::TwoStores(self.two_stores_named(current, Path::new(&path))),
                _ => Row::Differs,
            };
        };
        match target {
            Target::At {
                path,
                found: Found::Earlier { has_store: true },
            } => Row::TwoStores(self.two_stores_named(current, Path::new(&path))),
            Target::At {
                path,
                found:
                    Found::Marked {
                        place_id,
                        has_store: true,
                    },
            } if place_id == chosen.place_id => {
                Row::TwoStores(self.two_stores_copied(current, Path::new(&path)))
            }
            _ => Row::Differs,
        }
    }

    fn two_stores(&self, current: &StorePlace, other: &Path) -> String {
        format!(
            "space '{}' has two local stores on this host, and each may have edits that are \
             stored nowhere else. Neither was changed.\n  the one in use: {}\n  the other one:  {}",
            self.space(),
            quoted(&self.path_of(current)),
            quoted(other)
        )
    }

    /// The other one is at the default place, where an earlier version makes it.
    pub(super) fn two_stores_default(&self, current: &StorePlace) -> String {
        let (space, place) = (self.space(), self.default_place());
        let store = quoted(&place.join("store"));
        let aside = quoted(&place.join("store.other"));
        format!(
            "{}\nto keep the edits of both, set the other one aside, mount the Space, and unmount \
             it without --offline:\n  mv {store} {aside}\n  kleya space mount {space}\n  kleya \
             space unmount {space}\nonce that has deleted the store in use, go on with the other \
             one:\n  mv {aside} {store}\n  kleya space store move {space}",
            self.two_stores(current, &place)
        )
    }

    /// The other one is where the configuration wants the store to be.
    fn two_stores_named(&self, current: &StorePlace, other: &Path) -> String {
        let space = self.space();
        let place = self.path_of(current);
        let above = place.parent().unwrap_or(&place);
        format!(
            "{}\nto keep the edits of both, set spaces.{space}.store_dir to {}, mount the Space, \
             and unmount it without --offline. Once that has deleted the store in use, name the \
             other directory again and mount",
            self.two_stores(current, other),
            quoted(above)
        )
    }

    /// The other one has the marker of the one in use, so somebody has copied it.
    fn two_stores_copied(&self, current: &StorePlace, other: &Path) -> String {
        let place = self.path_of(current);
        let mut aside = place.clone().into_os_string();
        aside.push(".other");
        format!(
            "{}\none is a copy of the other. To go on with the store in use, change store_dir \
             back. To go on with the copy, run this and mount:\n  mv {} {}",
            self.two_stores(current, other),
            quoted(&place),
            quoted(Path::new(&aside))
        )
    }

    fn takeover_missing(&self, place: &ChosenPlace, missing: &Missing) -> SpaceError {
        let space = self.space();
        refused(format!(
            "space '{space}' is about to go on with the local store of an earlier version at {}, \
             {}. Nothing was changed. Connect the disk and repeat the command. To go on without \
             that store, change `spaces.store_dir` or `spaces.{space}.store_dir`",
            quoted(Path::new(&place.path)),
            missing.why()
        ))
    }

    /// Row 5. The place that counted before has no store.
    fn let_default_count(&self, location: &mut StoreLocation) -> Result<()> {
        assert!(!location.current.is_default());
        warn!("a local store at the default place counts again; an earlier version has made it");
        let before = std::mem::replace(&mut location.current, StorePlace::DEFAULT);
        set_leftover(location, Some(before));
        self.write_location(location)?;
        self.release_place();
        Ok(())
    }

    /// Row 13: make an empty place `current`. There is no store that could be left behind.
    fn use_empty(&self, location: &mut StoreLocation, target: Target) -> Result<()> {
        let place = match target {
            Target::Default => StorePlace::DEFAULT,
            Target::At { path, .. } => {
                let place = ChosenPlace {
                    path,
                    place_id: super::new_place_id()?,
                };
                // First, so that a crash leaves nothing that this host does not know.
                set_leftover(location, Some(StorePlace::Chosen(place.clone())));
                self.write_location(location)?;
                super::make_place(&place)?;
                StorePlace::Chosen(place)
            }
            Target::Unusable(reason) => return Err(refused(reason)),
        };
        let before = std::mem::replace(&mut location.current, place);
        location.leftover = Some(before).filter(|before| !before.is_default());
        self.write_location(location)?;
        self.release_place();
        Ok(())
    }

    /// Row 7. The marker goes first, so that a place without a record never keeps one.
    fn drop_takeover(&self, location: &mut StoreLocation, place: &ChosenPlace) -> Result<()> {
        self.release_place();
        if place.look().is_ok() {
            super::remove_marker(Path::new(&place.path))?;
            crash_point();
        }
        location.takeover = None;
        self.write_location(location)
    }

    /// Whether the place is there, and has a store.
    pub(super) fn look_at(&self, place: &StorePlace) -> std::result::Result<bool, Missing> {
        match place {
            StorePlace::Default(_) => {
                has_store_in(&self.default_place()).map_err(|err| Missing::Unfit(err.to_string()))
            }
            StorePlace::Chosen(chosen) => chosen.look(),
        }
    }

    /// The record, or `None` if this host has recorded nothing.
    pub(super) fn location(&self) -> Result<Option<StoreLocation>> {
        StoreLocation::read(self.state_dir(), self.space()).map_err(place_err)
    }
}

/// Record `place` as a leftover. There is room for one, so another one is forgotten.
pub(super) fn set_leftover(location: &mut StoreLocation, place: Option<StorePlace>) {
    if let Some(StorePlace::Chosen(forgotten)) = &location.leftover {
        warn!(
            place = %forgotten.path,
            "an old local store could not be deleted and is not remembered any more; delete it"
        );
    }
    location.leftover = place;
}

/// Forget other entries with the path at which the current place is now. Their disk was there
/// before.
fn forget_path(location: &mut StoreLocation, path: &str) {
    for entry in [&mut location.leftover, &mut location.takeover] {
        let is_there = matches!(entry, Some(StorePlace::Chosen(other)) if other.path == path);
        if is_there {
            warn!(place = %path, "another disk is there now, and the one before is forgotten");
            *entry = None;
        }
    }
}

/// Rows 11, 12 and 13.
pub(super) fn row_without_store(target: Target) -> Row {
    match target {
        Target::Unusable(reason) => Row::Refused(reason),
        Target::At {
            path,
            found: Found::Marked { .. },
        } => Row::Refused(format!(
            "{} is the place of a local store that this host has not recorded: it belongs to \
             another computer, or this one has given it up. Nothing was changed. Only if you are \
             sure that no other computer uses it, delete {} and repeat the command",
            quoted(Path::new(&path)),
            quoted(&Path::new(&path).join(kleya_ipc::store_place::STORE_PLACE_FILE))
        )),
        Target::At {
            path,
            found: Found::Earlier { .. },
        } => Row::TakeOver(PathBuf::from(path)),
        empty => Row::UseEmpty(empty),
    }
}
