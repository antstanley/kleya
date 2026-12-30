//! The control stream of a session with a Node, from its request to its end.

use crate::{
    bus::is_invalid_reply,
    lost_node,
    memory::{SessionEnd, Unsaid},
    node::{random_digest, read_next_node_frame},
    node_session::is_hang_up,
};
use kleya_core::{limits::NODE_REASON_SECONDS_MAX, Error, Result};
use kleya_ipc::{write_frame, FrameReader};
use node_core::{NodeFrame, NodeRequest, TerminalSize};
use std::{fmt, future::Future, io, time::Duration};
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
    /// Whether the Node has said that it did not do what it was asked for.
    was_refused: bool,
}

impl Control {
    /// Ask the Node `host_id`, which is ready, for `request`.
    pub async fn start(
        stream: UnixStream,
        host_id: &str,
        request: NodeRequest,
        ignore_readiness: bool,
    ) -> Result<Self> {
        let op_id = random_digest()?;
        Self::start_as(op_id.as_str(), stream, host_id, request, ignore_readiness).await
    }

    /// [`Self::start`] with an operation ID that the caller has to know: 64 hexadecimal digits.
    pub async fn start_as(
        op_id: &str,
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
            id: op_id.to_owned(),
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
            was_refused: false,
        }
    }

    /// Whether the Node itself has refused the request or said that it failed. After any other
    /// error, it can have done what it was asked for.
    pub const fn was_refused(&self) -> bool {
        self.was_refused
    }

    /// Send a frame, or return why the Node no longer takes it.
    pub async fn send(&mut self, frame: &NodeFrame) -> Result<()> {
        match write_frame(&mut self.stream, frame).await {
            Ok(()) => Ok(()),
            // The frame is too large, so the Node has got nothing that it could answer.
            Err(error) if is_invalid_reply(&error) => Err(error),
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
        let received = read_next_node_frame(&mut self.frames, &mut self.stream).await;
        self.was_refused |= matches!(
            received,
            Ok(NodeFrame::Invalid { .. } | NodeFrame::Failed { .. })
        );
        match received {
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
                // First, so that it takes what has arrived for it before the session ended.
                done = &mut work => Some(done),
                frame = self.receive() => {
                    self.keep(frame?);
                    None
                }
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
        if self.runs_program {
            lost_node::unfinished(&self.host_id)
        } else {
            lost_node::unanswered(&self.host_id)
        }
    }
}

/// An error of a file of this host, whatever its kind. That of a file system whose server has gone
/// can be the same as that of a connection.
#[derive(Debug)]
struct OfFile(io::Error);

impl fmt::Display for OfFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for OfFile {}

/// Mark `error` as one about a file of this host, for work that is done [`Control::beside`].
pub(crate) fn of_file(error: io::Error) -> Error {
    Error::Io(io::Error::new(error.kind(), OfFile(error)))
}

/// Whether the Node has nothing to say about `error`: it is about a file, a wait beside which the
/// Node could have spoken all the time, or anything else of the operating system but a connection.
fn is_of_this_host(error: &Error) -> bool {
    let Error::Io(e) = error else {
        return false;
    };
    let inner = e.get_ref().and_then(|e| e.downcast_ref::<OfFile>());
    let is_of_file = inner.is_some();
    let is_of_system = e.raw_os_error().is_some() && !is_hang_up(error);
    is_of_file || is_of_system || e.kind() == io::ErrorKind::TimedOut
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::exit_code::code_for;
    use std::future::{pending, ready};
    use tokio::{io::AsyncWriteExt as _, time::Instant};

    const STEP: Duration = Duration::from_millis(10);

    fn session() -> (Control, UnixStream) {
        let (stream, node) = UnixStream::pair().unwrap();
        (Control::new(stream, "box-1", true), node)
    }

    fn failed(reason: &str) -> NodeFrame {
        NodeFrame::Failed {
            reason: reason.to_owned(),
        }
    }

    async fn encoded(frame: &NodeFrame) -> Vec<u8> {
        let mut bytes = Vec::new();
        write_frame(&mut bytes, frame).await.unwrap();
        bytes
    }

    /// `kleyad` refuses a stream of a session that it no longer has.
    fn no_session() -> Error {
        Error::ConfigInvalid {
            reason: "not found on kleyad bus".into(),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_frame_that_arrives_across_two_waits_is_read_whole() {
        let sent = encoded(&NodeFrame::finished(3)).await;
        for cut in 0..=sent.len() {
            let (mut control, mut node) = session();
            node.write_all(&sent[..cut]).await.unwrap();
            let opening = async {
                tokio::time::sleep(STEP).await;
                Ok(7)
            };
            assert_eq!(control.beside(opening).await.unwrap(), 7);
            assert_eq!(control.early.is_some(), cut == sent.len());
            node.write_all(&sent[cut..]).await.unwrap();
            assert_eq!(control.receive().await.unwrap(), NodeFrame::finished(3));
            drop(node);
            let end = control.receive().await.unwrap_err().to_string();
            assert!(end.contains("before the program did"), "{end}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_frame_that_is_read_early_is_kept_through_further_waits() {
        let (mut control, mut node) = session();
        node.write_all(&encoded(&NodeFrame::StepDone).await)
            .await
            .unwrap();
        // The session has ended too, but the frame before that is still to be received.
        drop(node);
        for _ in 0..2 {
            let opening = async {
                tokio::time::sleep(STEP).await;
                Ok(())
            };
            control.beside(opening).await.unwrap();
        }
        assert_eq!(control.receive().await.unwrap(), NodeFrame::StepDone);
        assert_eq!(code_for(&control.receive().await.unwrap_err()), 74);
    }

    #[tokio::test(start_paused = true)]
    async fn the_reason_of_the_node_replaces_the_error_that_it_causes() {
        let broken = || Error::Io(io::ErrorKind::BrokenPipe.into());
        for error in [broken(), no_session()] {
            let (mut control, mut node) = session();
            let failed = encoded(&failed("disk full")).await;
            let saying = async {
                tokio::time::sleep(REASON_LIMIT.saturating_sub(STEP)).await;
                node.write_all(&failed).await.unwrap();
            };
            let work = control.beside(ready(Err::<(), _>(error)));
            let (done, ()) = tokio::join!(work, saying);
            assert_eq!(done.unwrap_err().to_string(), "io: disk full");
        }
        // The Node is gone, or does not say why in time.
        let (mut control, node) = session();
        drop(node);
        let done = control.beside(ready(Err::<(), _>(no_session()))).await;
        assert_eq!(code_for(&done.unwrap_err()), 74);
        let (mut control, _node) = session();
        let started = Instant::now();
        let done = control.beside(ready(Err::<(), _>(no_session()))).await;
        assert_eq!(code_for(&done.unwrap_err()), 2);
        assert_eq!(started.elapsed(), REASON_LIMIT);
    }

    #[tokio::test(start_paused = true)]
    async fn an_error_of_this_host_is_reported_without_a_wait() {
        let (mut control, _node) = session();
        let started = Instant::now();
        let full = io::Error::from(rustix::io::Errno::NOSPC);
        let done = control.beside(ready(Err::<(), _>(Error::Io(full)))).await;
        assert!(done.unwrap_err().to_string().contains("space"));
        assert_eq!(started.elapsed(), Duration::ZERO);
        // One of a connection is not of this host only.
        for errno in [
            rustix::io::Errno::PIPE,
            rustix::io::Errno::CONNRESET,
            rustix::io::Errno::NOTCONN,
        ] {
            assert!(!is_of_this_host(&Error::Io(errno.into())), "{errno}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_error_of_a_file_is_not_taken_for_one_of_the_connection() {
        let (mut control, mut node) = session();
        // The Node misses the rest of the file, and says so.
        let truncated = encoded(&failed("unexpected end of file")).await;
        let saying = async {
            tokio::time::sleep(STEP).await;
            node.write_all(&truncated).await.unwrap();
        };
        let gone = of_file(rustix::io::Errno::NOTCONN.into());
        let text = gone.to_string();
        assert!(is_hang_up(&gone), "its kind alone does not tell");
        let work = control.beside(ready(Err::<(), _>(gone)));
        let (done, ()) = tokio::join!(work, saying);
        assert_eq!(done.unwrap_err().to_string(), text);
        assert!(text.contains("not connected"), "{text}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_that_is_too_large_is_refused_without_a_wait() {
        let (mut control, _node) = session();
        let started = Instant::now();
        let reference = "x".repeat(kleya_ipc::FRAME_MAX);
        let sent = control.send(&NodeFrame::Created { reference }).await;
        let refused = sent.unwrap_err().to_string();
        assert!(refused.contains("exceeds FRAME_MAX"), "{refused}");
        assert_eq!(started.elapsed(), Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn a_node_that_no_longer_reads_has_said_why() {
        let (mut control, mut node) = session();
        node.write_all(&encoded(&failed("disk full")).await)
            .await
            .unwrap();
        drop(node);
        let sent = control.send(&NodeFrame::Drained).await;
        assert_eq!(sent.unwrap_err().to_string(), "io: disk full");
        let sent = control.send(&NodeFrame::Drained).await;
        assert_eq!(code_for(&sent.unwrap_err()), 74);
    }

    #[tokio::test(start_paused = true)]
    async fn only_a_status_other_than_0_outweighs_lost_streams() {
        for (status, code) in [(0, 2), (1, 1), (137, 137)] {
            let (mut control, mut node) = session();
            let finished = encoded(&NodeFrame::finished(status)).await;
            node.write_all(&finished).await.unwrap();
            let opening = async {
                tokio::time::sleep(STEP).await;
                Err::<(), _>(no_session())
            };
            let error = control.beside(opening).await.unwrap_err();
            let end = control.end_without_output(error);
            assert_eq!(end.map_or_else(|e| code_for(&e), |end| end.status), code);
        }
        let (mut control, _node) = session();
        assert!(control.end_without_output(no_session()).is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn work_that_can_be_done_is_done_before_a_refusal_counts() {
        let (mut control, mut node) = session();
        let refusal = encoded(&failed("disk full")).await;
        node.write_all(&refusal).await.unwrap();
        control.stream.readable().await.unwrap();
        assert_eq!(control.beside(ready(Ok(7))).await.unwrap(), 7);
        let refused = control.receive().await.unwrap_err().to_string();
        assert_eq!(refused, "io: disk full");
    }

    #[tokio::test(start_paused = true)]
    async fn a_session_that_ends_drops_the_work_beside_it() {
        for runs_program in [true, false] {
            let (stream, node) = UnixStream::pair().unwrap();
            let mut control = Control::new(stream, "box-1", runs_program);
            drop(node);
            let end = control.beside(pending::<Result<()>>()).await.unwrap_err();
            assert_eq!(code_for(&end), 74);
            let end = end.to_string();
            let program = end.contains("the program was then ended");
            assert_eq!(program, runs_program, "{end}");
            assert!(end.contains("Node 'box-1' ended before"), "{end}");
        }
    }

    #[tokio::test]
    async fn a_new_size_reaches_the_node() {
        let (mut control, mut node) = session();
        let size = TerminalSize { rows: 7, cols: 9 };
        control.resize(size).await;
        drop(control);
        let sent: NodeFrame = kleya_ipc::read_frame(&mut node).await.unwrap();
        assert_eq!(sent, NodeFrame::Resize { size });
    }

    #[tokio::test]
    async fn an_invalid_frame_is_not_the_end_of_the_connection() {
        let (mut control, mut node) = session();
        node.write_all(&[0, 0, 0, 2, b'{', b'}']).await.unwrap();
        let invalid = control.receive().await.unwrap_err().to_string();
        assert_eq!(invalid, "io: kleya-noded sent an invalid NodeFrame");
    }
}
