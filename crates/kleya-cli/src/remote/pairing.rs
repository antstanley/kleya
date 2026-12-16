//! A controller owns a single pending challenge. No process frames are accepted
//! until both sides have committed the endpoint pair.
use super::{
    digest, failure,
    revision::{self, Verdict},
    trust::{self, Binding, State},
    wire::{protocol, Control, Frame},
};
use iroh::{endpoint::Connection, EndpointId};
use kleya_core::{
    remote::{Delivery, Enrollment, EnrollmentProvider},
    Result,
};
use std::{path::Path, time::Duration};
use tokio::io::AsyncReadExt as _;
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
    /// A dial from anyone but the service this record waits for is passed
    /// over, and so is whatever revision it announces. See
    /// [`revision::verdict`] for who may end the command.
    pub async fn accept(&mut self, c: &Connection) -> Result<Option<Control>> {
        let b = &mut *self.record;
        let peer = c.remote_id();
        if b.state == State::Revoked {
            return Err(rejected());
        }
        if b.service.is_some_and(|id| id != peer) {
            return Ok(None);
        }
        // The transport authenticated the dialer as the paired service.
        let known = b.service == Some(peer);
        let hello = async {
            let mut channel = Control::accept(c).await?;
            let theirs = revision::receive(&mut channel.rx).await?;
            revision::send(&mut channel.tx, revision::LOCAL).await?;
            let greeting = channel.receive().await;
            Ok::<_, kleya_core::Error>((channel, theirs, greeting))
        };
        let Ok(Ok((mut channel, theirs, greeting))) =
            tokio::time::timeout(Duration::from_secs(10), hello).await
        else {
            return Ok(None);
        };
        let matched = matches!(&greeting, Ok(Frame::Hello { instance, nonce, .. })
            if *instance == b.instance && *nonce == b.nonce);
        let allow = revision::allowed();
        let local = revision::LOCAL;
        let theirs = theirs.as_deref();
        match revision::verdict(theirs, local, known, matched, allow) {
            Verdict::Proceed => (),
            Verdict::Allowed => {
                revision::warn(&b.instance, theirs.unwrap_or(revision::UNKNOWN), local);
            }
            Verdict::Ignore => return Ok(None),
            Verdict::Refuse => {
                // The service logs why its sessions end.
                c.close(revision::REFUSED.into(), local.as_bytes());
                let theirs = theirs.unwrap_or(revision::UNKNOWN);
                return Err(revision::mismatch(&b.instance, theirs, local, allow));
            }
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

/// Announce this build's revision and greet, as a service does first on its
/// control stream. Both leave together, so the announcement costs no round
/// trip.
pub async fn greet<W: tokio::io::AsyncWrite + Unpin, R: tokio::io::AsyncRead + Unpin>(
    channel: &mut Control<W, R>,
    b: &Binding,
    boot: &str,
    announced: &str,
) -> Result<()> {
    revision::send(&mut channel.tx, announced).await?;
    channel
        .send(&Frame::Hello {
            instance: b.instance.clone(),
            nonce: b.nonce.clone(),
            boot: boot.to_owned(),
        })
        .await
}

/// The revision of a controller that closed this connection because it is
/// built from another one.
pub(super) fn refused(c: &Connection) -> Option<String> {
    use iroh::endpoint::ConnectionError;
    let Some(ConnectionError::ApplicationClosed(close)) = c.close_reason() else {
        return None;
    };
    if close.error_code != revision::REFUSED.into() {
        return None;
    }
    Some(String::from_utf8_lossy(&close.reason).into_owned())
}

fn differs(theirs: &str) {
    tracing::warn!(
        "the controller is built from revision {theirs} and this service from revision {}: \
         it refuses this service unless its operator allows the mismatch, until the service \
         on this box or the controller is updated",
        revision::LOCAL
    );
}

/// What a controller wants of a service it has greeted.
pub enum Greeted {
    /// A session, on a control stream both ends have committed to.
    Session(Control),
    /// To replace this service, see [`super::update`]. Nothing was committed.
    Update(Control),
}

/// A committed controller can repeat commit after losing an acknowledgement.
/// A controller that asks for an update instead is refused here: only a
/// service that can replace itself takes that, through [`greeted`].
pub async fn service(
    c: &Connection,
    local: EndpointId,
    b: &mut Binding,
    path: &Path,
    provider: Option<&dyn EnrollmentProvider>,
) -> Result<Control> {
    match greeted(c, local, b, path, provider).await? {
        Greeted::Session(channel) => Ok(channel),
        Greeted::Update(_) => Err(protocol()),
    }
}

pub async fn greeted(
    c: &Connection,
    local: EndpointId,
    b: &mut Binding,
    path: &Path,
    provider: Option<&dyn EnrollmentProvider>,
) -> Result<Greeted> {
    let mut said = false;
    let result = paired(c, local, b, path, provider, &mut said).await;
    if result.is_err() && !said {
        // The controller cannot be made to work, but this log can say why.
        if let Some(theirs) = refused(c) {
            differs(&theirs);
        }
    }
    result
}

async fn paired(
    c: &Connection,
    local: EndpointId,
    b: &mut Binding,
    path: &Path,
    provider: Option<&dyn EnrollmentProvider>,
    said: &mut bool,
) -> Result<Greeted> {
    if b.controller != c.remote_id()
        || b.state == State::Revoked
        || b.service.is_some_and(|id| id != local)
    {
        return Err(rejected());
    }
    let mut channel = Control::open(c).await?;
    greet(&mut channel, b, super::daemon::boot()?, revision::LOCAL).await?;
    // The controller announces itself before anything else. It is the one
    // that refuses, or goes on if its operator said so.
    let theirs = revision::receive(&mut channel.rx)
        .await?
        .ok_or_else(protocol)?;
    // Then a frame, or the request to replace this service, which is the
    // one thing a controller of another revision may ask of it.
    let first = channel.rx.read_u8().await;
    if matches!(first, Ok(first) if super::update::begins(first, &mut channel.rx).await?) {
        return Ok(Greeted::Update(channel));
    }
    if theirs != revision::LOCAL {
        differs(&theirs);
        *said = true;
    }
    let first = first?;
    let frame = super::wire::receive_after(first, &mut channel.rx).await?;
    commit(channel, frame, local, b, path, provider).await
}

async fn commit(
    mut channel: Control,
    mut frame: Frame,
    local: EndpointId,
    b: &mut Binding,
    path: &Path,
    provider: Option<&dyn EnrollmentProvider>,
) -> Result<Greeted> {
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
    Ok(Greeted::Session(channel))
}
