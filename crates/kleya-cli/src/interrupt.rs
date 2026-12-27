//! What an interrupt (SIGINT) does to a command that works with a Node.

use kleya_core::{Error, Result};
use std::future::Future;
use tokio_util::sync::CancellationToken;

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
