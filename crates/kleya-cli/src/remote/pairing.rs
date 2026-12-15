//! A controller owns a single pending challenge. No process frames are accepted
//! until both sides have committed the endpoint pair.
use super::{
    digest, failure,
    trust::{self, Binding, State},
    wire::{self, protocol, Control, Frame},
};
use iroh::{endpoint::Connection, EndpointId};
use kleya_core::{
    remote::{Delivery, Enrollment, EnrollmentProvider},
    Result,
};
use std::{path::Path, time::Duration};
use zeroize::Zeroizing;

const WINDOW: Duration = Duration::from_secs(60);

fn rejected() -> kleya_core::Error {
    failure("enrollment rejected")
}
fn timeout() -> kleya_core::Error {
    failure("enrollment proof expired")
}

async fn automatic<W: tokio::io::AsyncWrite + Unpin, R: tokio::io::AsyncRead + Unpin>(
    channel: &mut Control<W, R>,
    b: &Binding,
    service: EndpointId,
    provider: &dyn EnrollmentProvider,
) -> Result<()> {
    let secret = Zeroizing::new(trust::random()?);
    let challenge = trust::random()?;
    let data = trust::transcript(
        &trust::nonce_bytes(&b.nonce)?,
        b.controller,
        service,
        &challenge,
    );
    let delivery = Delivery {
        instance: &b.instance,
        nonce: &b.nonce,
        controller: &b.controller.to_string(),
        service: &service.to_string(),
    };
    let envelope = hex::encode(provider.seal(&delivery, &secret).await?);
    channel
        .send(&Frame::Challenge {
            envelope,
            challenge,
        })
        .await?;
    let Frame::Proof(tag) = channel.receive().await? else {
        return Err(rejected());
    };
    trust::verify(&secret, &data, &tag)
}

/// The local key must correspond to the record. Other boxes dialing the same
/// controller are ignored until their own invocation.
pub struct Admission<'a> {
    pub record: &'a mut Binding,
    pub path: &'a Path,
    pub fingerprint: Option<&'a str>,
    pub provider: Option<&'a dyn EnrollmentProvider>,
}

impl Admission<'_> {
    pub async fn accept(&mut self, c: &Connection) -> Result<Option<Control>> {
        let b = &mut *self.record;
        let peer = c.remote_id();
        if b.state == State::Revoked {
            return Err(rejected());
        }
        if b.service.is_some_and(|id| id != peer) {
            return Ok(None);
        }
        let hello = async {
            let mut channel = Control::accept(c).await?;
            let Frame::Hello {
                instance, nonce, ..
            } = channel.receive().await?
            else {
                return Err(protocol());
            };
            Ok((channel, instance, nonce))
        };
        let Ok(Ok((mut channel, instance, nonce))) =
            tokio::time::timeout(Duration::from_secs(10), hello).await
        else {
            return Ok(None);
        };
        if b.instance != instance || b.nonce != nonce {
            return Ok(None);
        }
        self.verify(peer, &mut channel).await?;
        Ok(Some(channel))
    }

    pub(super) async fn verify<
        W: tokio::io::AsyncWrite + Unpin,
        R: tokio::io::AsyncRead + Unpin,
    >(
        &mut self,
        peer: EndpointId,
        channel: &mut Control<W, R>,
    ) -> Result<()> {
        let b = &mut *self.record;
        if b.state == State::Revoked || b.service.is_some_and(|id| id != peer) {
            return Err(rejected());
        }
        if b.state == State::Pending {
            match b.enrollment {
                Enrollment::Fingerprint => {
                    let expected = self.fingerprint.ok_or_else(|| {
                        failure("verify the service fingerprint using kleya remote enroll")
                    })?;
                    if !digest(peer.as_bytes()).eq_ignore_ascii_case(expected) {
                        return Err(rejected());
                    }
                }
                Enrollment::Secret => {
                    let provider = self.provider.ok_or_else(rejected)?;
                    tokio::time::timeout(WINDOW, automatic(channel, b, peer, provider))
                        .await
                        .map_err(|_| timeout())??;
                }
            }
            b.commit(self.path, peer)?;
        }
        channel.send(&Frame::Commit(b.enrollment)).await?;
        if !matches!(channel.receive().await?, Frame::Paired) {
            return Err(rejected());
        }
        Ok(())
    }
}

async fn respond(
    channel: &mut Control,
    b: &Binding,
    service: EndpointId,
    provider: &dyn EnrollmentProvider,
    envelope: &str,
    challenge: &[u8; 32],
) -> Result<()> {
    let delivery = Delivery {
        instance: &b.instance,
        nonce: &b.nonce,
        controller: &b.controller.to_string(),
        service: &service.to_string(),
    };
    let secret = provider
        .open(&delivery, &hex::decode(envelope).map_err(|_| protocol())?)
        .await?;
    let data = trust::transcript(
        &trust::nonce_bytes(&b.nonce)?,
        b.controller,
        service,
        challenge,
    );
    let proof = trust::proof(&secret, &data);
    drop(secret);
    channel.send(&Frame::Proof(proof)).await
}

/// A committed controller can repeat commit after losing an acknowledgement.
pub async fn service(
    c: &Connection,
    local: EndpointId,
    b: &mut Binding,
    path: &Path,
    provider: Option<&dyn EnrollmentProvider>,
) -> Result<Control> {
    if b.controller != c.remote_id()
        || b.state == State::Revoked
        || b.service.is_some_and(|id| id != local)
    {
        return Err(rejected());
    }
    let mut channel = Control::open(c).await?;
    // An earlier controller rejects a greeting with a field it does not know.
    let boot = if wire::current(c) {
        Some(super::daemon::boot()?.to_owned())
    } else {
        None
    };
    channel
        .send(&Frame::Hello {
            instance: b.instance.clone(),
            nonce: b.nonce.clone(),
            boot,
        })
        .await?;
    let mut frame = channel.receive().await?;
    if let Frame::Challenge {
        envelope,
        challenge,
    } = frame
    {
        if b.state != State::Pending || b.enrollment != Enrollment::Secret {
            return Err(rejected());
        }
        let result = tokio::time::timeout(
            WINDOW,
            respond(
                &mut channel,
                b,
                local,
                provider.ok_or_else(rejected)?,
                &envelope,
                &challenge,
            ),
        )
        .await
        .map_err(|_| timeout())?;
        if let Err(e) = result {
            channel
                .send(&Frame::Failed("enrollment proof unavailable".into()))
                .await?;
            return Err(e);
        }
        frame = channel.receive().await?;
    }
    let Frame::Commit(method) = frame else {
        return Err(protocol());
    };
    if method != b.enrollment {
        if method != Enrollment::Fingerprint {
            return Err(rejected());
        }
        b.manual(path)?;
    }
    b.commit(path, local)?;
    channel.send(&Frame::Paired).await?;
    Ok(channel)
}
