//! What an interrupt (SIGINT) does to a command that works with a Node.

use kleya_core::{Error, Result};
use std::{
    future::Future,
    io,
    sync::atomic::{AtomicBool, Ordering},
};
use tokio::{
    signal::unix::{signal, SignalKind},
    sync::oneshot,
};
use tokio_util::sync::CancellationToken;

/// Whether a program of the user runs in the place of `kleya`.
static IS_FOR_PROGRAM: AtomicBool = AtomicBool::new(false);

/// From now on, an interrupt is a matter between a program in the foreground and the terminal. It
/// cancels nothing any more.
pub(crate) fn leave_to_program() {
    IS_FOR_PROGRAM.store(true, Ordering::Relaxed);
}

/// Whether [`leave_to_program`] was called.
pub fn is_left_to_program() -> bool {
    IS_FOR_PROGRAM.load(Ordering::Relaxed)
}

/// Run `work`, which talks to `node`, to its end or until the user interrupts it.
///
/// An interrupt drops `work` wherever it waits, and with it its connection to `kleyad`. `kleyad`
/// then closes the sessions of the command, and the Node ends the programs that belong to them.
/// So `work` needs no look at the interrupt itself, but it has to give way now and then: a part
/// that computes or uses the disk for long calls [`give_way`]. A part that must not stop half way
/// has no `await` in it.
pub(crate) async fn wait_or_cancel<T>(
    node: &str,
    cancel: &CancellationToken,
    work: impl Future<Output = Result<T>>,
) -> Result<T> {
    if cancel.is_cancelled() {
        return Err(cancelled(node));
    }
    tokio::select! {
        biased;
        // What has just been completed is not called interrupted.
        done = work => done,
        () = cancel.cancelled() => Err(cancelled(node)),
    }
}

/// Let an interrupt be noticed. The runtime of `kleya` has one thread.
pub(crate) async fn give_way() {
    tokio::task::yield_now().await;
}

/// Fail if the user has interrupted. For the last moment before something that costs money: the
/// signal can have come with the end of a wait, which [`wait_or_cancel`] does not call interrupted.
pub(crate) async fn refuse_interrupted(node: &str, cancel: &CancellationToken) -> Result<()> {
    // First the signal has to arrive, and then the task that passes it on has to run.
    for _ in 0..2 {
        give_way().await;
    }
    if cancel.is_cancelled() {
        return Err(cancelled(node));
    }
    Ok(())
}

/// Run `work` until it ends or the user interrupts, which is [`Error::UserAborted`].
///
/// For work on a runtime of its own, while the one thread of the runtime of `kleya` is blocked and
/// nobody can cancel its token.
pub(crate) async fn until_interrupt<T>(work: impl Future<Output = Result<T>>) -> Result<T> {
    let mut interrupt = signal(SignalKind::interrupt())?;
    tokio::select! {
        biased;
        done = work => done,
        _ = interrupt.recv() => Err(Error::UserAborted),
    }
}

/// Wait for a call that nothing can cancel, such as for a lock or for a question of the operating
/// system. An interrupt ends the wait, and the call ends with the process.
///
/// So `call` may not change anything that must not stop half way.
pub(crate) fn block_until_interrupt<T: Send + 'static>(
    call: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    // This thread can belong to a runtime already, and then cannot run another.
    std::thread::scope(|scope| {
        let waiter = scope.spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            runtime.block_on(until_interrupt(in_thread(call)))
        });
        waiter.join().unwrap_or_else(|_| Err(call_failed()))
    })
}

fn call_failed() -> Error {
    Error::Io(io::Error::other("a blocking call has failed"))
}

/// Make a call that nothing can cancel in a thread of its own. If nobody waits for it any more, it
/// ends with the process, so `call` may not change anything that must not stop half way.
pub(crate) async fn in_thread<T: Send + 'static>(
    call: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    let (sender, done) = oneshot::channel();
    // Not a task of a runtime, which would wait for it before it ends.
    std::thread::spawn(move || {
        let _ = sender.send(call());
    });
    done.await.unwrap_or_else(|_| Err(call_failed()))
}

/// The error of a command about `node` that ended with `error`: a wait that the user interrupted
/// is not the same as a question that the user declined.
pub(crate) fn told_apart(error: Error, node: &str, cancel: &CancellationToken) -> Error {
    match error {
        Error::UserAborted if cancel.is_cancelled() => cancelled(node),
        other => other,
    }
}

fn cancelled(node: &str) -> Error {
    Error::NodeWaitCancelled {
        node: node.to_owned(),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::exit_code::code_for;
    use std::future::{pending, ready};

    #[tokio::test]
    async fn work_that_waits_or_computes_ends_with_an_interrupt() {
        let cancel = CancellationToken::new();
        let (held, dropped) = tokio::sync::oneshot::channel::<()>();
        let waits = async {
            let _held = held;
            pending::<Result<()>>().await
        };
        let interrupt = async { cancel.cancel() };
        let (ended, ()) = tokio::join!(wait_or_cancel("box-1", &cancel, waits), interrupt);
        assert_eq!(code_for(&ended.unwrap_err()), 130);
        assert!(dropped.await.is_err(), "the work still holds something");

        let cancel = CancellationToken::new();
        let interrupt = async { cancel.cancel() };
        let computes = async {
            loop {
                give_way().await;
            }
        };
        let (ended, ()) = tokio::join!(wait_or_cancel::<()>("b", &cancel, computes), interrupt);
        assert_eq!(ended.unwrap_err().to_string(), "cancelled: b");
    }

    #[tokio::test]
    async fn work_is_not_begun_after_an_interrupt_and_keeps_its_result_before_one() {
        let cancel = CancellationToken::new();
        let done = async {
            cancel.cancel();
            Ok(7)
        };
        assert_eq!(wait_or_cancel("box-1", &cancel, done).await.unwrap(), 7);
        let late = wait_or_cancel("box-1", &cancel, ready(Ok(7))).await;
        assert_eq!(code_for(&late.unwrap_err()), 130);
    }

    #[test]
    fn a_declined_question_is_not_an_interrupt() {
        let cancel = CancellationToken::new();
        let code = |error| code_for(&told_apart(error, "box-1", &cancel));
        assert_eq!(code(Error::UserAborted), 10);
        cancel.cancel();
        assert_eq!(code(Error::UserAborted), 130);
        assert_eq!(code(Error::Io(std::io::Error::other("x"))), 74);
    }
}
