//! Steps at which tests end the process, to see what a crash there leaves behind.

/// Name of the environment variable with the number of the step at which to end.
#[cfg(any(test, feature = "crash-points"))]
pub const CRASH_AT_VAR: &str = "KLEYA_TEST_CRASH_AT_STEP";

/// Name of the environment variable with the number of the write that finds a full disk.
#[cfg(any(test, feature = "crash-points"))]
pub const FULL_AT_VAR: &str = "KLEYA_TEST_DISK_FULL_AT_WRITE";

/// Mark a write that a full disk can refuse.
///
/// This does nothing in a program that is not built for tests. In one that is, the write that
/// [`FULL_AT_VAR`] numbers, counted from 1, fails as if no space were left.
#[inline]
#[allow(clippy::missing_const_for_fn, clippy::unnecessary_wraps)] // As in tests.
pub fn full_disk_point() -> std::io::Result<()> {
    #[cfg(any(test, feature = "crash-points"))]
    counted::write()?;
    Ok(())
}

/// Name of the file beside a store that holds up every copy of the store while it is there.
#[cfg(any(test, feature = "crash-points"))]
pub const HELD_COPY_FILE: &str = "copy-held-by-test";

/// Mark a point in the copy of the store `from` at which a slow disk can hold it up.
///
/// This does nothing in a program that is not built for tests. In one that is, the thread waits
/// while there is a [`HELD_COPY_FILE`] beside the store. Like a slow disk, it looks at nothing
/// else.
#[inline]
#[allow(clippy::missing_const_for_fn)] // As in tests.
pub fn slow_copy_point(from: &std::path::Path) {
    #[cfg(any(test, feature = "crash-points"))]
    while from.with_file_name(HELD_COPY_FILE).exists() {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    #[cfg(not(any(test, feature = "crash-points")))]
    let _ = from;
}

/// Mark a step between two changes to what is stored.
///
/// This does nothing in a program that is not built for tests. In one that is, the process ends
/// with `SIGKILL` at the step that [`CRASH_AT_VAR`] numbers, counted from 1.
#[inline]
pub fn crash_point() {
    #[cfg(any(test, feature = "crash-points"))]
    counted::step();
}

#[cfg(any(test, feature = "crash-points"))]
pub use counted::{steps_taken, writes_begun};

#[cfg(any(test, feature = "crash-points"))]
mod counted {
    use std::sync::{
        atomic::{AtomicU64, Ordering},
        OnceLock,
    };

    static STEPS: AtomicU64 = AtomicU64::new(0);
    static END_AT: OnceLock<Option<u64>> = OnceLock::new();
    static WRITES: AtomicU64 = AtomicU64::new(0);
    static FULL_AT: OnceLock<Option<u64>> = OnceLock::new();

    fn number_in(variable: &str) -> Option<u64> {
        let wanted = std::env::var(variable).ok();
        wanted.and_then(|step| step.parse().ok())
    }

    pub(super) fn write() -> std::io::Result<()> {
        let write = WRITES.fetch_add(1, Ordering::SeqCst) + 1;
        if *FULL_AT.get_or_init(|| number_in(super::FULL_AT_VAR)) == Some(write) {
            return Err(std::io::ErrorKind::StorageFull.into());
        }
        Ok(())
    }

    /// How many writes that a full disk can refuse this process has begun.
    #[must_use]
    pub fn writes_begun() -> u64 {
        WRITES.load(Ordering::SeqCst)
    }

    pub(super) fn step() {
        let step = STEPS.fetch_add(1, Ordering::SeqCst) + 1;
        let end_at = END_AT.get_or_init(|| number_in(super::CRASH_AT_VAR));
        if *end_at == Some(step) {
            let _ = nix::sys::signal::raise(nix::sys::signal::Signal::SIGKILL);
        }
    }

    /// How many steps this process has passed.
    #[must_use]
    pub fn steps_taken() -> u64 {
        STEPS.load(Ordering::SeqCst)
    }
}
