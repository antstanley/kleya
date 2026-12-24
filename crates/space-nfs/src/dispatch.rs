//! Serves the calls of one NFS connection concurrently.
//!
//! One task reads calls and writes replies. Each call has a task of its own, so its reply is sent
//! when it is ready, whatever the calls before it wait for.

use crate::{
    limits::{NFS_COLD_RPCS_MAX, NFS_INFLIGHT_RPCS_MAX},
    listener::Stream,
    proto::NfsStat3,
    rpc::{parse_rpc_call, read_rpc_record, write_rpc_record},
    server::{dispatch_rpc, ServerCtx, Stop},
};
use space_core::{Result, SpaceError};
use std::{
    future::{poll_fn, Future},
    io,
    pin::pin,
    sync::Arc,
    task::Poll,
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::{mpsc, watch, OwnedSemaphorePermit, Semaphore},
    task::{coop::unconstrained, JoinSet},
};
use tracing::debug;

/// What the calls of one connection share.
pub(crate) struct Connection {
    /// Places for calls that wait.
    waiting: Semaphore,
    /// Whether the client has gone, so that nobody needs the reply of a call that waits.
    gone: watch::Sender<bool>,
}

impl Connection {
    fn new() -> Self {
        Self {
            waiting: Semaphore::new(NFS_COLD_RPCS_MAX),
            gone: watch::channel(false).0,
        }
    }

    /// One on which as many calls wait as may.
    #[cfg(test)]
    pub(crate) fn without_places() -> Self {
        let connection = Self::new();
        connection.waiting.forget_permits(NFS_COLD_RPCS_MAX);
        connection
    }

    /// Run a procedure to its end if it need not wait, or if it may.
    ///
    /// A procedure waits only for the store, a peer, an inode lock or the check of a lease, and
    /// only before it changes anything. So one that is given up here has changed nothing: with
    /// `NFS3ERR_JUKEBOX` if `NFS_COLD_RPCS_MAX` others wait already, or with `NFS3ERR_STALE` if
    /// the server stops or the client has gone meanwhile.
    ///
    /// A change in `shared/claims/` is the exception: the store decides it, and that goes on
    /// without the call. The client repeats the call and gets the outcome of the first one.
    pub(crate) async fn run(
        &self,
        ctx: &ServerCtx,
        procedure: impl Future<Output = Vec<u8>>,
    ) -> std::result::Result<Vec<u8>, NfsStat3> {
        // Without the scheduler's budget, a procedure is pending only while it waits.
        let mut procedure = pin!(unconstrained(procedure));
        let first = poll_fn(|cx| Poll::Ready(procedure.as_mut().poll(cx))).await;
        if let Poll::Ready(reply) = first {
            return Ok(reply);
        }
        let Ok(_place) = self.waiting.try_acquire() else {
            return Err(NfsStat3::Jukebox);
        };
        assert!(self.waiting.available_permits() < NFS_COLD_RPCS_MAX);
        let mut gone = self.gone.subscribe();
        tokio::select! {
            biased;
            reply = procedure => Ok(reply),
            () = ctx.stopped(Stop::ColdReads) => Err(NfsStat3::Stale),
            _ = gone.wait_for(|gone| *gone) => Err(NfsStat3::Stale),
        }
    }
}

/// A reply on its way to the client, or `None` if its call could not be answered.
struct Reply {
    record: Option<Vec<u8>>,
    /// Freed once the reply is written, so that a client that reads none cannot pile them up.
    _place: OwnedSemaphorePermit,
}

/// Obligation to answer one call. If its task ends without an answer, for example because it
/// panicked, the connection is closed, and the client repeats the call on another one.
struct Answer {
    replies: mpsc::Sender<Reply>,
    place: Option<OwnedSemaphorePermit>,
}

impl Answer {
    fn send(mut self, record: Vec<u8>) {
        self.finish(Some(record));
        assert!(self.place.is_none());
    }

    fn finish(&mut self, record: Option<Vec<u8>>) {
        if let Some(place) = self.place.take() {
            let reply = Reply {
                record,
                _place: place,
            };
            // There is room for one reply for each place. The queue is closed if the client has
            // gone.
            let sent = self.replies.try_send(reply);
            debug_assert!(!matches!(sent, Err(mpsc::error::TrySendError::Full(_))));
        }
    }
}

impl Drop for Answer {
    fn drop(&mut self) {
        self.finish(None);
    }
}

/// Serve a connection until the client or the server ends it.
///
/// Returns once every call that has begun has ended, so that nothing changes the Space afterwards.
/// Calls that wait are given up, and the others finish.
pub(crate) async fn serve_connection(stream: Box<dyn Stream>, ctx: &Arc<ServerCtx>) -> Result<()> {
    let (reader, writer) = tokio::io::split(stream);
    let connection = Arc::new(Connection::new());
    let (replies, queue) = mpsc::channel(NFS_INFLIGHT_RPCS_MAX);
    let mut calls = JoinSet::new();
    let mut writing = pin!(write_replies(writer, queue, ctx));
    let (read, written) = tokio::select! {
        biased;
        written = &mut writing => (Ok(()), Some(written)),
        read = read_calls(reader, ctx, &connection, &mut calls, replies) => (read, None),
    };
    connection.gone.send_replace(true);
    while calls.join_next().await.is_some() {}
    assert!(calls.is_empty());
    let written = match written {
        Some(written) => written,
        None => writing.await,
    };
    read.and(written)
}

/// Read calls and start a task for each, until the client closes the connection or the server
/// stops.
async fn read_calls(
    mut reader: impl AsyncRead + Unpin,
    ctx: &Arc<ServerCtx>,
    connection: &Arc<Connection>,
    calls: &mut JoinSet<()>,
    replies: mpsc::Sender<Reply>,
) -> Result<()> {
    let places = Arc::new(Semaphore::new(NFS_INFLIGHT_RPCS_MAX));
    loop {
        let next = async {
            let place = Arc::clone(&places).acquire_owned().await;
            let place = place.map_err(|_| SpaceError::Io(io::Error::other("closed")))?;
            Ok::<_, SpaceError>((place, read_rpc_record(&mut reader).await?))
        };
        let (place, record) = tokio::select! {
            biased;
            () = ctx.stopped(Stop::Connections) => return Ok(()),
            next = next => next?,
        };
        let Some(record) = record else {
            return Ok(());
        };
        while calls.try_join_next().is_some() {}
        let answer = Answer {
            replies: replies.clone(),
            place: Some(place),
        };
        let (ctx, connection) = (Arc::clone(ctx), Arc::clone(connection));
        calls.spawn(async move {
            match parse_rpc_call(&record) {
                Ok(call) => answer.send(dispatch_rpc(&ctx, &connection, &call).await),
                Err(err) => debug!(error = %err, "malformed ONC-RPC call"),
            }
        });
    }
}

/// Write each reply as a whole, in the order in which they are ready.
async fn write_replies(
    mut writer: impl AsyncWrite + Unpin,
    mut queue: mpsc::Receiver<Reply>,
    ctx: &ServerCtx,
) -> Result<()> {
    while let Some(reply) = queue.recv().await {
        let Some(record) = &reply.record else {
            let unanswered = io::Error::other("a call could not be answered");
            return Err(SpaceError::Io(unanswered));
        };
        tokio::select! {
            biased;
            written = write_rpc_record(&mut writer, record) => written?,
            // The client does not read its replies, so it cannot hold up the shutdown.
            () = ctx.stopped(Stop::Connections) => return Ok(()),
        }
    }
    Ok(())
}
