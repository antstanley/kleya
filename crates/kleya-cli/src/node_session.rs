//! Opening of an authenticated `kleya/node/1` session with the `kleya-noded` of a Node.

use crate::{
    bindings::{refuse_revoked, BindingStore},
    bus::{direct_addrs_from_env, resolve_runtime_paths, KleyadBus, LOCAL_REVISION},
    caller::Kleya,
    cap::map_core_error,
    lost_node::unanswered,
    node::read_node_frame,
    output,
};
use kleya_core::{
    limits::NODE_READY_REPLY_SECONDS_MAX, remote::Enrollment, AlpnName, Error, ParsedConfig, Result,
};
use kleya_ipc::{
    protocol::REVISION_BYTES_MAX, write_frame, CoreFrame, HostBinding, HostBindingState,
    RemoteCoreOptions, StreamDirection,
};
use node_core::NodeFrame;
use std::{fmt, io, time::Duration};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::UnixStream,
};

const REVISION_TIMEOUT: Duration = Duration::from_secs(15);
const READY_REPLY_LIMIT: Duration = Duration::from_secs(NODE_READY_REPLY_SECONDS_MAX);

fn failed(reason: impl Into<String>) -> Error {
    Error::Io(io::Error::other(reason.into()))
}

/// Whether the operator lets hosts of different builds work together.
pub(crate) fn mismatch_allowed() -> bool {
    std::env::var_os("KLEYA_ALLOW_REVISION_MISMATCH").is_some_and(|v| v == "1")
}

/// The error that names the revisions of `daemon` on a Node and of this `kleya`.
pub(crate) fn revision_mismatch(daemon: &str, host_id: &str, remote: &str, local: &str) -> Error {
    Error::RevisionMismatch {
        reason: format!(
            "{daemon} on {host_id} runs revision {remote} and this kleya is {local}; \
             run: {Kleya} node update {host_id}"
        ),
    }
}

/// Exchange build revisions with `kleya-noded` and return its own.
///
/// `kleya-noded` closes the session when it has read another revision, and what it has sent can
/// be lost by that. So it gets no more than the length, which it answers with its revision, until
/// `accept` has agreed to that.
async fn exchange_revisions(
    ctrl: &mut UnixStream,
    local: &str,
    accept: impl FnOnce(&str) -> Result<()>,
) -> Result<String> {
    assert!((1..=REVISION_BYTES_MAX).contains(&local.len()));
    let len = u8::try_from(local.len()).map_err(|_| failed("invalid local revision length"))?;
    ctrl.write_u8(len).await?;
    ctrl.flush().await?;
    let remote = read_revision(ctrl).await?;
    accept(&remote)?;
    ctrl.write_all(local.as_bytes()).await?;
    ctrl.flush().await?;
    Ok(remote)
}

async fn read_revision(ctrl: &mut UnixStream) -> Result<String> {
    let len = usize::from(ctrl.read_u8().await?);
    if len == 0 || len > REVISION_BYTES_MAX {
        return Err(failed("invalid remote kleya-noded revision header"));
    }
    let mut buf = vec![0u8; len];
    ctrl.read_exact(&mut buf).await?;
    if !buf.iter().all(u8::is_ascii_graphic) {
        return Err(failed("non-ASCII remote kleya-noded revision header"));
    }
    String::from_utf8(buf).map_err(|_| failed("invalid UTF-8 revision"))
}

/// Agree on a revision with the `kleya-noded` of `host_id`. If the two differ and `allowed`
/// admits that, return the error it stands for: the Node can still refuse.
async fn verify_revision(
    ctrl: &mut UnixStream,
    host_id: &str,
    local: &str,
    allowed: bool,
) -> Result<Option<Error>> {
    let mismatch = |remote: &str| revision_mismatch("kleya-noded", host_id, remote, local);
    let accept = |remote: &str| {
        if remote == local || allowed {
            Ok(())
        } else {
            Err(mismatch(remote))
        }
    };
    let exchange = exchange_revisions(ctrl, local, accept);
    let remote = tokio::time::timeout(REVISION_TIMEOUT, exchange)
        .await
        .map_err(|_| failed("kleya-noded revision handshake timed out"))??;
    Ok((remote != local).then(|| mismatch(&remote)))
}

/// The binding of a Node that is paired, which one with a workload secret becomes here.
pub(crate) async fn paired(cfg: &ParsedConfig, binding: HostBinding) -> Result<HostBinding> {
    if binding.state == HostBindingState::Paired {
        return Ok(binding);
    }
    let mut bus = KleyadBus::connect_or_start(cfg, &resolve_runtime_paths()?).await?;
    ensure_paired_for_node_session(&binding, &mut bus).await
}

async fn ensure_paired_for_node_session(
    binding: &HostBinding,
    bus: &mut KleyadBus,
) -> Result<HostBinding> {
    refuse_revoked(binding)?;
    if binding.state == HostBindingState::Pending && binding.enrollment != Enrollment::Secret {
        return Err(Error::ConfigInvalid {
            reason: format!(
                "node '{}' is pending fingerprint enrollment; run: \
                 {Kleya} node enroll {} --fingerprint <64-HEX>",
                binding.host_id, binding.host_id
            ),
        });
    }
    let opts = RemoteCoreOptions::default();

    let asked = bus.remote_core_with_options(binding.clone(), CoreFrame::Park, opts);
    let (updated, reply) = asked.await?;
    if let CoreFrame::Error { code, reason } = reply {
        return Err(map_core_error(code, &reason));
    }
    let current = if let Some(b) = updated {
        if &b != binding {
            if let Ok(store) = BindingStore::open_default() {
                let _ = store.save(&b, None);
            }
        }
        b
    } else {
        binding.clone()
    };
    if current.state != HostBindingState::Paired {
        return Err(Error::ConfigInvalid {
            reason: format!("node '{}' is not paired yet", current.host_id),
        });
    }
    Ok(current)
}

/// An open session: the bus that owns it, its ID and its control stream.
pub(crate) type NodeSession = (KleyadBus, String, UnixStream);

/// Why a Node refuses to work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NotReady {
    pub(crate) reason: String,
    /// Whether waiting is useless.
    pub(crate) is_final: bool,
}

impl fmt::Display for NotReady {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the Node is not ready: {}", self.reason)
    }
}

/// Why there is no session with a ready Node.
#[derive(Debug)]
pub(crate) enum Refusal {
    NotReady(NotReady),
    Failed(Error),
}

impl From<Error> for Refusal {
    fn from(error: Error) -> Self {
        Self::Failed(error)
    }
}

impl From<Refusal> for Error {
    fn from(refusal: Refusal) -> Self {
        match refusal {
            Refusal::NotReady(refusal) => Self::CloudInitFailed {
                status: refusal.to_string(),
            },
            Refusal::Failed(error) => error,
        }
    }
}

/// A session with a Node that has said whether it is ready.
struct Opened {
    session: NodeSession,
    refusal: Option<NotReady>,
}

/// Open a session with a Node that is ready.
pub(crate) async fn open_ready_session(
    bus: KleyadBus,
    binding: &HostBinding,
) -> std::result::Result<NodeSession, Refusal> {
    let opened = open_node_session(bus, binding).await?;
    let (mut bus, id, ctrl) = opened.session;
    if let Some(refusal) = opened.refusal {
        let _ = bus.close_session(&id).await;
        return Err(Refusal::NotReady(refusal));
    }
    Ok((bus, id, ctrl))
}

/// Open a session for a command that needs a ready Node.
pub(crate) async fn open_verified_node_session(
    cfg: &ParsedConfig,
    binding: &HostBinding,
) -> Result<NodeSession> {
    let bus = KleyadBus::connect_or_start(cfg, &resolve_runtime_paths()?).await?;
    // Boxed, because the future is large and part of those of most commands.
    let opened = Box::pin(open_ready_session(bus, binding)).await;
    opened.map_err(Error::from)
}

/// Open a session for a request about tasks that starts nothing, which a Node also carries out
/// when it is not ready.
pub(crate) async fn open_session_for_tasks(
    cfg: &ParsedConfig,
    binding: &HostBinding,
) -> Result<NodeSession> {
    let bus = KleyadBus::connect_or_start(cfg, &resolve_runtime_paths()?).await?;
    let opened = Box::pin(open_node_session(bus, binding)).await?;
    Ok(opened.session)
}

/// Open a session for a program or shell that may examine a Node which is not ready.
pub(crate) async fn open_session_to_run(
    cfg: &ParsedConfig,
    binding: &HostBinding,
    ignore_readiness: bool,
) -> Result<NodeSession> {
    if !ignore_readiness {
        return open_verified_node_session(cfg, binding).await;
    }
    let bus = KleyadBus::connect_or_start(cfg, &resolve_runtime_paths()?).await?;
    let opened = Box::pin(open_node_session(bus, binding)).await?;
    if let Some(refusal) = opened.refusal {
        output::hint(refusal);
    }
    Ok(opened.session)
}

/// Ask whether the Node is ready, and return why not.
async fn ask_readiness(ctrl: &mut UnixStream) -> Result<Option<NotReady>> {
    write_frame(ctrl, &NodeFrame::Check).await?;
    let answer = read_node_frame(ctrl);
    let answer = tokio::time::timeout(READY_REPLY_LIMIT, answer)
        .await
        .map_err(|_| {
            failed(format!(
                "kleya-noded did not say within {NODE_READY_REPLY_SECONDS_MAX} s whether the Node \
                 is ready"
            ))
        })?;
    match answer? {
        NodeFrame::Ready { ready: true, .. } => Ok(None),
        NodeFrame::Ready {
            reason, is_final, ..
        } => Ok(Some(NotReady {
            reason: reason.unwrap_or_default(),
            is_final: is_final.unwrap_or_default(),
        })),
        other => Err(failed(format!(
            "unexpected readiness frame from kleya-noded: {}",
            other.kind()
        ))),
    }
}

/// Whether the other end closed the session, as a Node does that refuses a revision. An answer
/// that comes late or is not understood is no refusal.
pub(crate) fn is_hang_up(error: &Error) -> bool {
    // `NotConnected` is what a system can say about a socket whose other end has gone, for example
    // when it is asked who that was.
    use io::ErrorKind::{BrokenPipe, ConnectionReset, NotConnected, UnexpectedEof};
    matches!(error, Error::Io(e)
        if matches!(e.kind(), BrokenPipe | ConnectionReset | NotConnected | UnexpectedEof))
}

/// Open a session and ask whether the Node is ready. The caller drops this at an interrupt, and
/// `kleyad` closes the session of a client that has left.
async fn open_node_session(mut bus: KleyadBus, binding: &HostBinding) -> Result<Opened> {
    let active_binding = ensure_paired_for_node_session(binding, &mut bus).await?;
    let peer = active_binding
        .node_endpoint
        .clone()
        .ok_or_else(|| Error::ConfigInvalid {
            reason: format!("node '{}' is not paired yet", active_binding.host_id),
        })?;
    let session = bus
        .dial_peer(
            peer,
            AlpnName::node_v1(),
            None,
            None,
            direct_addrs_from_env(),
        )
        .await?;
    if let (Some(actual_pqc), Some(expected_pqc)) =
        (&session.verified_peer_pqc, &active_binding.node_pqc)
    {
        if actual_pqc != expected_pqc {
            let _ = bus.close_session(&session.session_id).await;
            return Err(Error::ConfigInvalid {
                reason: "remote Node ML-DSA-65 identity does not match pinned HostBinding".into(),
            });
        }
    }
    let (_stream_id, _token, mut ctrl) = bus
        .open_and_claim_stream(&session.session_id, StreamDirection::Bi, None)
        .await?;
    let host_id = &active_binding.host_id;
    let agreed = verify_revision(&mut ctrl, host_id, LOCAL_REVISION, mismatch_allowed()).await;
    let mismatch = match agreed {
        Ok(mismatch) => mismatch,
        Err(e) => {
            let _ = bus.close_session(&session.session_id).await;
            return Err(if is_hang_up(&e) {
                unanswered(host_id)
            } else {
                e
            });
        }
    };
    match ask_readiness(&mut ctrl).await {
        Ok(refusal) => Ok(Opened {
            session: (bus, session.session_id, ctrl),
            refusal,
        }),
        Err(e) => {
            let _ = bus.close_session(&session.session_id).await;
            if !is_hang_up(&e) {
                return Err(e);
            }
            // This end admitted the other revision, and the Node may not have.
            Err(mismatch.unwrap_or_else(|| unanswered(host_id)))
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::exit_code::code_for;

    const NODE: &str = "0123456789ab";
    const OURS: &str = "ba9876543210";

    /// `kleya-noded` up to v0.1.0-rc.8: it sends its revision, reads the other one and closes the
    /// session at once if they differ. Nothing that is on its way then arrives, so it sends its
    /// own only when it has not seen a whole revision by then.
    async fn older_node(mut node: UnixStream) -> bool {
        let len = usize::from(node.read_u8().await.unwrap());
        let mut peer = vec![0; len];
        let pause = Duration::from_millis(100);
        let whole = tokio::time::timeout(pause, node.read_exact(&mut peer)).await;
        if whole.is_ok() && peer != NODE.as_bytes() {
            return false;
        }
        node.write_u8(u8::try_from(NODE.len()).unwrap())
            .await
            .unwrap();
        node.write_all(NODE.as_bytes()).await.unwrap();
        node.read_exact(&mut peer).await.is_ok() && peer == NODE.as_bytes()
    }

    #[tokio::test]
    async fn the_revision_of_an_older_node_is_named_although_it_closes_at_once() {
        for (local, allowed, code) in [(NODE, false, None), (OURS, false, Some(74))] {
            let (mut ctrl, node) = UnixStream::pair().unwrap();
            let node = tokio::spawn(older_node(node));
            let agreed = verify_revision(&mut ctrl, "box-1", local, allowed).await;
            drop(ctrl);
            assert_eq!(node.await.unwrap(), code.is_none());
            let error = agreed.err();
            assert_eq!(error.as_ref().map(code_for), code);
            let text = error.map_or_else(String::new, |e| e.to_string());
            for part in [NODE, OURS, "kleya node update box-1"] {
                assert_eq!(text.contains(part), code.is_some(), "{text}");
            }
        }
    }

    /// What `kleya` makes of `bytes` from a Node.
    async fn announced(bytes: &[u8], allowed: bool) -> Result<Option<Error>> {
        let (mut ctrl, mut node) = UnixStream::pair().unwrap();
        node.write_all(bytes).await.unwrap();
        node.shutdown().await.unwrap();
        verify_revision(&mut ctrl, "box-1", OURS, allowed).await
    }

    fn header(revision: &str) -> Vec<u8> {
        let len = u8::try_from(revision.len()).unwrap();
        [&[len], revision.as_bytes()].concat()
    }

    #[tokio::test]
    async fn an_admitted_mismatch_is_kept_for_a_node_that_refuses_it() {
        let kept = announced(&header(NODE), true).await.unwrap().unwrap();
        assert!(kept.to_string().contains(NODE), "{kept}");
        assert!(announced(&header(OURS), true).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_revision_is_short_and_printable() {
        for (len, valid) in [
            (0, false),
            (1, true),
            (REVISION_BYTES_MAX - 1, true),
            (REVISION_BYTES_MAX, true),
            (REVISION_BYTES_MAX + 1, false),
        ] {
            let outcome = announced(&header(&"r".repeat(len)), false).await;
            let named = matches!(outcome, Err(Error::RevisionMismatch { .. }));
            assert_eq!(named, valid, "{len} bytes");
        }
        for revision in ["rev 1", "rev\u{1b}[2J", "r\u{e9}v"] {
            let outcome = announced(&header(revision), true).await;
            assert!(matches!(outcome, Err(Error::Io(_))), "{revision:?}");
        }
    }

    /// What `kleya` makes of the answer `json` to its question.
    async fn answered(json: &str) -> Result<Option<NotReady>> {
        let (mut ctrl, mut node) = UnixStream::pair().unwrap();
        let length = u32::try_from(json.len()).unwrap().to_be_bytes();
        node.write_all(&length).await.unwrap();
        node.write_all(json.as_bytes()).await.unwrap();
        ask_readiness(&mut ctrl).await
    }

    #[tokio::test]
    async fn a_node_that_is_not_ready_is_an_error_with_its_reason() {
        let ready = answered(r#"{"kind":"ready","ready":true}"#).await;
        assert_eq!(ready.unwrap(), None);
        for is_final in [false, true] {
            let json = format!(
                r#"{{"kind":"ready","ready":false,"reason":"port 22","is_final":{is_final}}}"#
            );
            let refusal = answered(&json).await.unwrap().unwrap();
            assert_eq!(refusal.is_final, is_final);
            let error = Error::from(Refusal::NotReady(refusal));
            assert_eq!(code_for(&error), 8);
            assert_eq!(error.to_string(), "the Node is not ready: port 22");
        }
        for json in [
            r#"{"kind":"ready","ready":false}"#,
            r#"{"kind":"ready","ready":true,"reason":"x"}"#,
            r#"{"kind":"finished","status":0}"#,
        ] {
            assert_eq!(code_for(&answered(json).await.unwrap_err()), 74, "{json}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_node_cannot_keep_the_question_open() {
        let (mut ctrl, _node) = UnixStream::pair().unwrap();
        let started = tokio::time::Instant::now();
        let asked = ask_readiness(&mut ctrl).await;
        assert_eq!(code_for(&asked.unwrap_err()), 74);
        assert_eq!(started.elapsed(), READY_REPLY_LIMIT);
    }
}
