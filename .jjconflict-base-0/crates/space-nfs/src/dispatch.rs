//! Serves the calls of one NFS connection concurrently.
//!
//! One task reads calls and writes replies. Each call has a task of its own, so its reply is sent
//! when it is ready, whatever the calls before it wait for.

use crate::{
    inode_locks::InodeLocks,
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

/// Tells whether a call that waits may have to do so for long.
pub(crate) struct Patience<'a> {
    /// Lock that the call waits for, if it is known that it waits for nothing else unless it says
    /// so.
    lock: Option<(&'a InodeLocks, u64)>,
    waits_long: watch::Sender<bool>,
}

impl<'a> Patience<'a> {
    /// For a call that may wait for anything.
    pub(crate) fn for_any_wait() -> Self {
        Self {
            lock: None,
            waits_long: watch::Sender::new(true),
        }
    }

    /// For a call that waits for the lock of `ino`.
    pub(crate) fn for_lock(locks: &'a InodeLocks, ino: u64) -> Self {
        Self {
            lock: Some((locks, ino)),
            waits_long: watch::Sender::new(false),
        }
    }

    /// Say that the call is about to wait for something else.
    pub(crate) fn wait_long(&self) {
        self.waits_long.send_replace(true);
    }

    /// Return once the wait of the call can take long.
    async fn is_needed(&self) {
        let Some((locks, ino)) = self.lock else {
            return;
        };
        let mut waits_long = self.waits_long.subscribe();
        tokio::select! {
            () = locks.held_long(ino) => {}
            _ = waits_long.wait_for(|long| *long) => {}
        }
    }
}

/// What the calls of one connection share.
pub(crate) struct Connection {
    /// Places for calls that may wait for long.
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
    ///
    /// A client sends many writes to one file at a time. All but one wait for the lock of the
    /// file, and each only for as long as the ones before it take. Such calls need no place until
    /// the holder of the lock has to wait itself, because they keep the calls behind them from
    /// being read for no longer than any other work does.
    pub(crate) async fn run(
        &self,
        ctx: &ServerCtx,
        procedure: impl Future<Output = Vec<u8>>,
        patience: &Patience<'_>,
    ) -> std::result::Result<Vec<u8>, NfsStat3> {
        // Without the scheduler's budget, a procedure is pending only while it waits.
        let mut procedure = pin!(unconstrained(procedure));
        let first = poll_fn(|cx| Poll::Ready(procedure.as_mut().poll(cx))).await;
        if let Poll::Ready(reply) = first {
            return Ok(reply);
        }
        let mut gone = self.gone.subscribe();
        let mut given_up = pin!(async {
            tokio::select! {
                () = ctx.stopped(Stop::ColdReads) => {}
                _ = gone.wait_for(|gone| *gone) => {}
            }
        });
        tokio::select! {
            biased;
            reply = &mut procedure => return Ok(reply),
            () = &mut given_up => return Err(NfsStat3::Stale),
            () = patience.is_needed() => {}
        }
        let Ok(_place) = self.waiting.try_acquire() else {
            return Err(NfsStat3::Jukebox);
        };
        assert!(self.waiting.available_permits() < NFS_COLD_RPCS_MAX);
        tokio::select! {
            biased;
            reply = procedure => Ok(reply),
            () = given_up => Err(NfsStat3::Stale),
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
