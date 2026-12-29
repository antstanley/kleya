//! Work that holds up a thread of the runtime.

use tokio::runtime::{Handle, RuntimeFlavor};

/// Do `work`, which may wait for the disk or another process, and let another thread go on with
/// the tasks of this one meanwhile. The daemon has only a few, and most of its tasks need neither.
///
/// Starting a command is such work: it returns once the new process has closed its copies of open
/// files and found the program. If one of these is on a Space that this process serves, the kernel
/// asks this process first.
pub fn beside_tasks<T>(work: impl FnOnce() -> T) -> T {
    match Handle::try_current().map(|runtime| runtime.runtime_flavor()) {
        Ok(RuntimeFlavor::MultiThread) => tokio::task::block_in_place(work),
        _ => work(),
    }
}
