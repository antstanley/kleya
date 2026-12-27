//! The control stream of a session with a Node, from its request to its end.

use crate::{
    bus::name_of_node,
    memory::{SessionEnd, Unsaid},
    node::{random_digest, read_next_node_frame},
    node_session::is_hang_up,
};
use kleya_core::{limits::NODE_REASON_SECONDS_MAX, Error, Result};
use kleya_ipc::{write_frame, FrameReader};
use node_core::{NodeFrame, NodeRequest, TerminalSize};
use std::{future::Future, io, time::Duration};
use tokio::net::UnixStream;

const REASON_LIMIT: Duration = Duration::from_secs(NODE_REASON_SECONDS_MAX);

/// The control stream of a session whose Node has been asked for something.
///
/// The Node can refuse that, or lose the session, at any time. So a command that waits for
/// anything else of the session does that [`Self::beside`] this stream.
///
/// After an error the command drops its connection to `kleyad`, which then closes the session.
/// It cannot ask for that itself, because a request that it has given up may still be open there.
pub(crate) struct Control {
    stream: UnixStream,
    /// One for all reads, because each of them can be dropped within a frame.
    frames: FrameReader,
    /// What came while the command waited for something else. The next frame that it receives.
    early: Option<NodeFrame>,
    /// Says what the session has lost if the command ends before it receives `early`.
    unsaid: Unsaid,
    host_id: String,
    runs_program: bool,
}

impl Control {
    /// Ask the Node `host_id`, which is ready, for `request`.
    pub async fn start(
        stream: UnixStream,
        host_id: &str,
        request: NodeRequest,
        ignore_readiness: bool,
    ) -> Result<Self> {
        let runs_program = matches!(
            request,
            NodeRequest::Run { .. } | NodeRequest::Shell { .. } | NodeRequest::Apply { .. }
        );
        let mut control = Self::new(stream, host_id, runs_program);
        let start = NodeFrame::Start {
            id: random_digest()?.as_str().to_owned(),
            request,
            ignore_readiness,
        };
        control.send(&start).await?;
        Ok(control)
    }

    pub(crate) fn new(stream: UnixStream, host_id: &str, runs_program: bool) -> Self {
        Self {
            stream,
            frames: FrameReader::default(),
            early: None,
            unsaid: Unsaid::default(),
            host_id: host_id.to_owned(),
            runs_program,
        }
    }

    /// Send a frame, or return why the Node no longer takes it.
    pub async fn send(&mut self, frame: &NodeFrame) -> Result<()> {
        match write_frame(&mut self.stream, frame).await {
            Ok(()) => Ok(()),
            Err(error) => Err(self.reason_for(error).await),
        }
    }

    /// Pass on the size of the terminal. If that fails, the next frame says why.
    pub async fn resize(&mut self, size: TerminalSize) {
        let _ = write_frame(&mut self.stream, &NodeFrame::Resize { size }).await;
    }

    /// Receive the next frame. A refusal, a failure and the end of the session are errors.
    ///
    /// This can be dropped and called again.
    pub async fn receive(&mut self) -> Result<NodeFrame> {
        if let Some(frame) = self.early.take() {
            self.unsaid.release();
            return Ok(frame);
        }
        match read_next_node_frame(&mut self.frames, &mut self.stream).await {
            Ok(NodeFrame::Invalid { reason }) => Err(Error::ConfigInvalid { reason }),
            Ok(NodeFrame::Failed { reason }) => Err(Error::Io(io::Error::other(reason))),
            Err(error) if is_hang_up(&error) => Err(self.lost()),
            received => received,
        }
    }

    /// Do `work`, which needs the Node, unless that refuses or the session ends before.
    ///
    /// Any other frame is kept for [`Self::receive`]: `kleyad` announces streams over another
    /// connection, so the end of a program can arrive before its output does.
    pub async fn beside<T>(&mut self, work: impl Future<Output = Result<T>>) -> Result<T> {
        tokio::pin!(work);
        if self.early.is_none() {
            let done = tokio::select! {
                biased;
                frame = self.receive() => {
                    self.keep(frame?);
                    None
                }
                done = &mut work => Some(done),
            };
            match done {
                Some(Ok(done)) => return Ok(done),
                Some(Err(error)) => return Err(self.reason_for(error).await),
                None => {}
            }
        }
        assert!(self.early.is_some());
        work.await
    }

    /// The end of a program whose streams did not open because of `error`. Its output is lost,
    /// which only a status other than 0 outweighs.
    pub fn end_without_output(&mut self, error: Error) -> Result<SessionEnd> {
        match self.early {
            Some(NodeFrame::Finished { status, memory }) if status != 0 => {
                self.unsaid.release();
                Ok(SessionEnd::new(status, memory))
            }
            _ => Err(error),
        }
    }

    fn keep(&mut self, frame: NodeFrame) {
        debug_assert!(self.early.is_none(), "only one frame is read early");
        if let NodeFrame::Finished { status, memory } = frame {
            self.unsaid.hold(SessionEnd::new(status, memory));
        }
        self.early = Some(frame);
    }

    /// Why `error` came about. A Node that gives up closes its streams and says why on this one,
    /// and nothing keeps the order between them.
    async fn reason_for(&mut self, error: Error) -> Error {
        if self.early.is_some() || is_of_this_host(&error) {
            return error;
        }
        match tokio::time::timeout(REASON_LIMIT, self.receive()).await {
            Ok(Err(reason)) => reason,
            Ok(Ok(frame)) => {
                self.keep(frame);
                error
            }
            Err(_) => error,
        }
    }

    /// The error of a session that ended without an answer.
    fn lost(&self) -> Error {
        let node = name_of_node(&self.host_id);
        let reason = if self.runs_program {
            format!(
                "the connection to Node '{node}' ended before the program did. kleyad or \
                 kleya-noded may have restarted there, and the program was then ended"
            )
        } else {
            format!(
                "the connection to Node '{node}' ended before it answered. kleyad or kleya-noded \
                 may have restarted there"
            )
        };
        Error::Io(io::Error::new(io::ErrorKind::UnexpectedEof, reason))
    }
}

/// Whether `error` is one of the operating system about something else than a connection, such as
/// a full disk. The Node has nothing to say about that.
fn is_of_this_host(error: &Error) -> bool {
    matches!(error, Error::Io(e) if e.raw_os_error().is_some()) && !is_hang_up(error)
}
