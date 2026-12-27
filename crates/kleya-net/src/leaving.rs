//! What becomes of a request on the bus when the client that sent it leaves.
//!
//! A client has left once it can neither send nor receive any more, because it has closed its
//! connection or ended. One that has only closed its writing half still waits for its answer.
//! Nothing is read from the client to find out, so what it has sent beyond its request stays
//! where it is until its turn comes.
//!
//! A request whose client has left is dropped where it waits, which ends all that it holds and
//! has opened. It is not dropped while it has a [`Commitment`]: a part that has begun and must
//! not stop half way. The request itself knows where these parts are.

use std::{
    future::{poll_fn, Future},
    io::{self, ErrorKind},
    os::{fd::AsFd as _, unix::net::UnixStream as StdUnixStream},
    pin::pin,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    task::Poll,
};
use tokio::{io::Interest, net::UnixStream};

/// The parts of one request that have begun and must come to their end.
#[derive(Debug, Clone, Default)]
pub struct Commitments(Arc<AtomicUsize>);

/// Keeps a request from ending with its client until this is dropped.
#[derive(Debug)]
pub struct Commitment(Arc<AtomicUsize>);

impl Commitments {
    /// From now on the request goes on without its client, until the returned value is dropped.
    ///
    /// Only the request itself may call this, not a task that it has started: whether the request
    /// may end is looked at each time that it waits.
    #[must_use]
    pub fn begin(&self) -> Commitment {
        let before = self.0.fetch_add(1, Ordering::Relaxed);
        assert!(before < usize::MAX);
        Commitment(Arc::clone(&self.0))
    }

    fn any(&self) -> bool {
        self.0.load(Ordering::Relaxed) > 0
    }
}

impl Drop for Commitment {
    fn drop(&mut self) {
        let before = self.0.fetch_sub(1, Ordering::Relaxed);
        debug_assert!(before > 0);
    }
}

/// How a request ended.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Attended<T> {
    /// The client waits for this answer.
    Answered(T),
    /// The request came to its end, but nobody can take the answer any more.
    Unheard(T),
    /// The client left, and the request was dropped where it waited.
    Dropped,
}

/// Run `request` to its end, or until `departure` has ended and `request` waits without a
/// commitment. Then it is dropped before this returns.
pub(crate) async fn attend<T>(
    request: impl Future<Output = T>,
    commitments: &Commitments,
    departure: impl Future<Output = ()>,
) -> Attended<T> {
    let mut request = pin!(request);
    let mut departure = pin!(departure);
    let (mut has_waited, mut left) = (false, false);
    poll_fn(|cx| {
        let polled = request.as_mut().poll(cx);
        // Most requests never wait. They do without a look at the client.
        if polled.is_pending() || has_waited {
            left = left || departure.as_mut().poll(cx).is_ready();
        }
        has_waited = true;
        // A commitment begins and ends only while the request is polled, which has just happened.
        match polled {
            Poll::Ready(answer) if left => Poll::Ready(Attended::Unheard(answer)),
            Poll::Ready(answer) => Poll::Ready(Attended::Answered(answer)),
            Poll::Pending if left && !commitments.any() => Poll::Ready(Attended::Dropped),
            Poll::Pending => Poll::Pending,
        }
    })
    .await
}

/// Ends when the peer of the Unix socket `stream` has left. Reads nothing.
///
/// If the socket cannot be watched, for example because no descriptor is free, this never ends,
/// and the request runs to its end.
pub(crate) async fn departed(stream: &UnixStream) {
    if let Err(error) = hung_up(stream).await {
        tracing::warn!(%error, "cannot watch a local client; its request runs to its end");
        std::future::pending::<()>().await;
    }
}

async fn hung_up(stream: &UnixStream) -> io::Result<()> {
    // A descriptor of its own has its own readiness. Whoever writes to the client would miss that
    // it can go on, if this took the news from it.
    let own = StdUnixStream::from(stream.as_fd().try_clone_to_owned()?);
    let watched = UnixStream::from_std(own)?;
    loop {
        // The system says that writing is over once both directions are closed, and not for the
        // end of what the client sends.
        if watched.ready(Interest::WRITABLE).await?.is_write_closed() {
            return Ok(());
        }
        // Forget that the client can be written to, and wait for the next news.
        let nothing = || Err::<(), _>(ErrorKind::WouldBlock.into());
        let forgotten = watched.try_io(Interest::WRITABLE, nothing);
        assert!(forgotten.is_err());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::{
        io::{AsyncReadExt as _, AsyncWriteExt as _},
        sync::oneshot,
        time::timeout,
    };

    const LIMIT: Duration = Duration::from_secs(20);
    /// Long enough that the end of a client would have been seen. Too short only on a machine
    /// that is so slow that a test misses a fault, never so that it fails without one.
    const SILENCE: Duration = Duration::from_millis(100);

    /// Tells when it is dropped.
    struct Opened(Option<oneshot::Sender<()>>);

    impl Drop for Opened {
        fn drop(&mut self) {
            let _ = self.0.take().unwrap().send(());
        }
    }

    #[tokio::test]
    async fn a_request_that_waits_ends_with_its_client_and_drops_what_it_holds() {
        let (sender, dropped) = oneshot::channel();
        let request = async {
            let _opened = Opened(Some(sender));
            std::future::pending::<u8>().await
        };
        let commitments = Commitments::default();
        let ended = timeout(LIMIT, attend(request, &commitments, async {})).await;
        assert_eq!(ended.unwrap(), Attended::Dropped);
        assert_eq!(dropped.await, Ok(()));
    }

    #[tokio::test]
    async fn a_request_that_never_waits_is_answered_without_a_look_at_the_client() {
        let looked = async { unreachable!("looked at the client") };
        let done = attend(async { 7 }, &Commitments::default(), looked).await;
        assert_eq!(done, Attended::Answered(7));
    }

    #[tokio::test]
    async fn a_request_goes_on_while_any_commitment_lasts_and_no_longer() {
        let commitments = Commitments::default();
        let (first, second) = (oneshot::channel(), oneshot::channel());
        let third = oneshot::channel::<()>();
        let request = async {
            let one = commitments.begin();
            let two = commitments.clone().begin();
            first.1.await.unwrap();
            drop(one);
            second.1.await.unwrap();
            drop(two);
            third.1.await.unwrap();
        };
        let mut attended = Box::pin(attend(request, &commitments, async {}));
        assert!(timeout(SILENCE, &mut attended).await.is_err());
        first.0.send(()).unwrap();
        assert!(timeout(SILENCE, &mut attended).await.is_err());
        second.0.send(()).unwrap();
        // The third part waits for ever and has not been committed to.
        assert_eq!(timeout(LIMIT, attended).await.unwrap(), Attended::Dropped);
        drop(third.0);
    }

    #[tokio::test]
    async fn an_answer_that_comes_after_the_client_left_says_so() {
        let commitments = Commitments::default();
        let request = async {
            let _part = commitments.begin();
            tokio::task::yield_now().await;
            3
        };
        let ended = timeout(LIMIT, attend(request, &commitments, async {})).await;
        assert_eq!(ended.unwrap(), Attended::Unheard(3));
    }

    #[tokio::test]
    async fn a_client_has_left_only_when_both_directions_are_closed() {
        let (mut client, daemon) = UnixStream::pair().unwrap();
        let mut watching = Box::pin(departed(&daemon));
        assert!(timeout(SILENCE, &mut watching).await.is_err());
        client.write_all(b"more than was asked for").await.unwrap();
        assert!(timeout(SILENCE, &mut watching).await.is_err());
        client.shutdown().await.unwrap();
        assert!(timeout(SILENCE, &mut watching).await.is_err());
        drop(client);
        assert!(timeout(LIMIT, watching).await.is_ok());
        // A client that has already left, and nothing that it sent is lost.
        assert!(timeout(LIMIT, departed(&daemon)).await.is_ok());
        let mut sent = String::new();
        let mut daemon = daemon;
        daemon.read_to_string(&mut sent).await.unwrap();
        assert_eq!(sent, "more than was asked for");
    }

    /// The watch has its own readiness. If it shared that of the writer, the writer would wait
    /// for ever although the client reads.
    #[tokio::test]
    async fn a_write_to_the_client_goes_on_beside_the_watch() {
        const BYTES: usize = 4 * 1024 * 1024;
        let (mut client, daemon) = UnixStream::pair().unwrap();
        let (reader, mut writer) = daemon.into_split();
        let watch = departed(reader.as_ref());
        let written = async {
            writer.write_all(&vec![1; BYTES]).await.unwrap();
            writer
        };
        let read = async {
            let mut got = vec![0; BYTES];
            client.read_exact(&mut got).await.unwrap();
        };
        let both = async { tokio::join!(written, read) };
        tokio::select! {
            done = timeout(LIMIT, both) => assert!(done.is_ok()),
            () = watch => unreachable!("the client is still there"),
        }
    }
}
