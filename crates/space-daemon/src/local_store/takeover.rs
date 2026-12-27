//! Taking over what an earlier version has left below `XDG_STATE_HOME`.
//!
//! Nothing of the store is copied. What the state directory has to know, the lease marks and the
//! access record, is brought there before the place counts. Every step can be repeated.

use super::{
    settle::{refused, set_leftover},
    StoreDir,
};
use crate::{
    access::{ACCESS_FILE, ACCESS_OTHER_FILE},
    lease_marks::{merge_marks, replace_file, space_of_marks, LEASE_MARKS_FILE},
};
use kleya_ipc::store_place::{quoted, store_in, ChosenPlace, StoreLocation, StorePlace};
use space_core::{
    limits::ACCESS_RECORD_BYTES_MAX,
    model::{LocalStoreRecord, SpaceId},
    Result, SpaceError,
};
use space_nfs::crash_point;
use std::{
    fs::{self, File},
    io::{ErrorKind, Read as _},
    path::Path,
};
use tracing::info;

impl StoreDir {
    /// Make `place`, which an earlier version has used, the one that counts.
    pub(super) fn take_over(&self, location: &mut StoreLocation, place: &Path) -> Result<()> {
        self.check_same_space(place)?;
        self.hold_place(place, true)?;
        let known = location.takeover.take().and_then(|known| match known {
            StorePlace::Chosen(known) if Path::new(&known.path) == place => Some(known),
            _ => None,
        });
        let place = match known {
            Some(place) => place,
            None => ChosenPlace {
                path: super::text_of(place)?,
                place_id: super::new_place_id()?,
            },
        };
        location.takeover = Some(StorePlace::Chosen(place.clone()));
        self.write_location(location)?;
        super::write_marker(&place)?;
        self.bring_records(Path::new(&place.path))?;
        location.takeover = None;
        let current = StorePlace::Chosen(place);
        let before = std::mem::replace(&mut location.current, current);
        set_leftover(location, Some(before).filter(|before| !before.is_default()));
        self.write_location(location)?;
        info!("took over the local data of an earlier version");
        Ok(())
    }

    /// Step 1: whatever says to which Space it belongs has to say the same.
    pub(super) fn check_same_space(&self, place: &Path) -> Result<()> {
        let own = self.default_place();
        let record = LocalStoreRecord::read(&store_in(place))?;
        let of: [Option<SpaceId>; 3] = [
            record.map(|record| record.space_id),
            space_of_marks(&place.join(LEASE_MARKS_FILE))?,
            space_of_marks(&own.join(LEASE_MARKS_FILE))?,
        ];
        let mut ids = of.into_iter().flatten();
        let first = ids.next();
        if ids.all(|id| Some(id) == first) {
            return Ok(());
        }
        Err(refused(format!(
            "{} has data of another Space with the name '{}' than {}. Nothing was changed",
            quoted(place),
            self.space(),
            quoted(&own)
        )))
    }

    /// Steps 4 and 5: bring the lease marks and the access record to the state directory, and
    /// only then delete them there.
    pub(super) fn bring_records(&self, place: &Path) -> Result<()> {
        let own = self.default_place();
        let marks = place.join(LEASE_MARKS_FILE);
        merge_marks(&own.join(LEASE_MARKS_FILE), &marks)?;
        crash_point();
        let access = place.join(ACCESS_FILE);
        self.bring_access(&own, &access)?;
        crash_point();
        for file in [marks, access] {
            match fs::remove_file(file) {
                Err(err) if err.kind() != ErrorKind::NotFound => return Err(err.into()),
                _ => crash_point(),
            }
        }
        File::open(place)?.sync_all()?;
        crash_point();
        Ok(())
    }

    /// Another record than this host's is kept beside it until the next attach can judge both.
    fn bring_access(&self, own: &Path, access: &Path) -> Result<()> {
        let Some(theirs) = read_small(access)? else {
            return Ok(());
        };
        let target = match read_small(&own.join(ACCESS_FILE))? {
            None => own.join(ACCESS_FILE),
            Some(ours) if ours == theirs => return Ok(()),
            Some(_) => own.join(ACCESS_OTHER_FILE),
        };
        match read_small(&target)? {
            Some(waiting) if waiting == theirs => Ok(()),
            Some(_) => Err(refused(format!(
                "{} waits to be compared with the access record of space '{}'. Mount the Space \
                 where its local store is now, and then repeat the command",
                quoted(&target),
                self.space()
            ))),
            None => replace_file(&target, &theirs),
        }
    }
}

/// Read a regular file that is no larger than an access record. `None` if there is none.
fn read_small(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::symlink_metadata(path) {
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Ok(meta) if !meta.is_file() => {
            return Err(refused(format!("{} is not a regular file", quoted(path))));
        }
        Ok(_) => {}
        Err(err) => return Err(err.into()),
    }
    let limit = ACCESS_RECORD_BYTES_MAX;
    let mut bytes = Vec::new();
    let mut read = File::open(path)?.take(limit as u64 + 1);
    read.read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(SpaceError::PayloadTooLarge {
            kind: "access record",
            bytes: bytes.len(),
            max: limit,
        });
    }
    Ok(Some(bytes))
}
