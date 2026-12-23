//! Steps at which tests end the process, to see what a crash there leaves behind.

/// Name of the environment variable with the number of the step at which to end.
#[cfg(any(test, feature = "crash-points"))]
pub const CRASH_AT_VAR: &str = "KLEYA_TEST_CRASH_AT_STEP";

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
pub use counted::steps_taken;

#[cfg(any(test, feature = "crash-points"))]
mod counted {
    use std::sync::{
        atomic::{AtomicU64, Ordering},
        OnceLock,
    };

    static STEPS: AtomicU64 = AtomicU64::new(0);
    static END_AT: OnceLock<Option<u64>> = OnceLock::new();

    pub(super) fn step() {
        let step = STEPS.fetch_add(1, Ordering::SeqCst) + 1;
        let end_at = END_AT.get_or_init(|| {
            let wanted = std::env::var(super::CRASH_AT_VAR).ok();
            wanted.and_then(|step| step.parse().ok())
        });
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
