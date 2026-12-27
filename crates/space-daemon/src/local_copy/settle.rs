//! Settling: files whose every later write will show in their times.
//!
//! A program that writes through a mapping changes the time of a file only with its first write to
//! a page, until the kernel has written that page to the disk. So files are read once more after a
//! write-back, in the order that [`space_core::local_copy::is_settled`] needs.

use super::disk::{at, state_of, Disk, OWN_DIR};
use space_core::{
    limits::COPY_CLOCK_WAIT_MS,
    local_copy::{clock_has_moved, DiskTime},
    Result,
};
use std::{
    io::Write,
    time::{Duration, Instant},
};

const CLOCK_FILE: &str = "clock";
/// Pause between two looks at the clock, in milliseconds.
const CLOCK_PAUSE_MS: u64 = 1;

/// Wait until the clock of the file system has left all times in `noted`, and then have it written
/// back. A file that has the same change time after that is settled if it is read once more.
///
/// Returns `false` if the clock stands still. Then nothing can be settled.
pub fn write_back(disk: &Disk, noted: &[DiskTime]) -> Result<bool> {
    let begin = Instant::now();
    let limit = Duration::from_millis(COPY_CLOCK_WAIT_MS);
    let path = format!("{OWN_DIR}/{CLOCK_FILE}");
    let fail = |err: &std::io::Error| at("write", &path, err);
    loop {
        match disk.delete_file(&path) {
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => return Err(fail(&err)),
            _ => {}
        }
        let mut file = disk.create_file(&path).map_err(|err| fail(&err))?;
        file.write_all(b"now").map_err(|err| fail(&err))?;
        let clock = state_of(&file).map_err(|err| fail(&err))?.state.ctime;
        if clock_has_moved(clock, noted.iter().copied()) {
            break;
        }
        if begin.elapsed() >= limit {
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(CLOCK_PAUSE_MS));
    }
    disk.sync().map_err(|err| at("write back", &path, &err))?;
    disk.delete_file(&path).map_err(|err| fail(&err))?;
    Ok(true)
}
