//! Opening of an authenticated `kleya/node/1` session with the `kleya-noded` of a Node.

use crate::{
    bindings::{refuse_revoked, BindingStore},
    bus::{direct_addrs_from_env, resolve_runtime_paths, KleyadBus, LOCAL_REVISION},
    cap::map_core_error,
    node::read_frame_cancellable,
    plugin::build_provider_config,
};
use kleya_core::{remote::Enrollment, AlpnName, Error, ParsedConfig, Result};
use kleya_ipc::{
    protocol::REVISION_BYTES_MAX, write_frame, CoreFrame, HostBinding, HostBindingState,
    RemoteCoreOptions, StreamDirection,
};
use node_core::NodeFrame;
use std::{io, time::Duration};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::UnixStream,
};
use tokio_util::sync::CancellationToken;

const REVISION_TIMEOUT: Duration = Duration::from_secs(15);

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
             run: kleya node update {host_id}"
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

async fn ensure_paired_for_node_session(
    cfg: &ParsedConfig,
    binding: &HostBinding,
    bus: &mut KleyadBus,
    cancel: &CancellationToken,
) -> Result<HostBinding> {
    refuse_revoked(binding)?;
    let provider_config = if binding.state == HostBindingState::Pending {
        if binding.enrollment != Enrollment::Secret {
            return Err(Error::ConfigInvalid {
                reason: format!(
                    "node '{}' is pending fingerprint enrollment; run: \
                     kleya node enroll {} --fingerprint <64-HEX>",
                    binding.host_id, binding.host_id
                ),
            });
        }
        Some(build_provider_config(cfg, &binding.provider, None, None))
    } else {
        None
    };
    let opts = RemoteCoreOptions {
        provider_config,
        ..RemoteCoreOptions::default()
    };

    let (updated, reply) = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(Error::UserAborted),
        res = bus.remote_core_with_options(binding.clone(), CoreFrame::Park, opts) => res?,
    };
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

/// Open a session with a Node that is ready, and return its control stream.
pub(crate) async fn open_verified_node_session(
    cfg: &ParsedConfig,
    binding: &HostBinding,
    cancel: &CancellationToken,
) -> Result<(KleyadBus, String, UnixStream)> {
    let paths = resolve_runtime_paths()?;
    let mut bus = KleyadBus::connect_or_start(cfg, &paths).await?;
    let active_binding = ensure_paired_for_node_session(cfg, binding, &mut bus, cancel).await?;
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
            return Err(e);
        }
    };
    write_frame(&mut ctrl, &NodeFrame::Check).await?;
    match read_frame_cancellable(&mut ctrl, cancel).await {
        Ok(NodeFrame::Ready { ready: true }) => Ok((bus, session.session_id, ctrl)),
        Ok(NodeFrame::Ready { ready: false }) => {
            let _ = bus.close_session(&session.session_id).await;
            Err(Error::CloudInitFailed {
                status: "node readiness probe reported not ready".into(),
            })
        }
        Ok(other) => {
            let _ = bus.close_session(&session.session_id).await;
            Err(Error::Io(io::Error::other(format!(
                "unexpected readiness frame from kleya-noded: {}",
                other.kind()
            ))))
        }
        Err(e) => {
            let _ = bus.close_session(&session.session_id).await;
            // This end admitted the other revision, and the Node may not have.
            Err(mismatch.filter(|_| matches!(e, Error::Io(_))).unwrap_or(e))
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
            let text = error.map(|e| e.to_string()).unwrap_or_default();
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
}
