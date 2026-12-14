//! Framed control messages and bounded, role-tagged QUIC payload streams.
use super::{digest, failure};
use iroh::{
    endpoint::{presets, Connection, RecvStream, SendStream},
    Endpoint, SecretKey,
};
use kleya_core::{
    remote::{Enrollment, FILE_MAX, FRAME_MAX},
    Error, Result,
};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub const ALPN: &[u8] = b"kleya/remote/1";
pub const INPUT: u8 = 1;
pub const OUTPUT: u8 = 2;
pub const STDERR: u8 = 3;
pub const MACHINE: u8 = 4;
pub const JOB: u8 = 5;
pub const SCRIPT: u8 = 6;

#[must_use]
pub fn channel_error<T>(_: T) -> Error {
    failure("remote channel interrupted")
}
#[must_use]
pub fn protocol() -> Error {
    failure("invalid remote protocol state")
}

pub async fn endpoint(key: SecretKey, listen: bool) -> Result<Endpoint> {
    // N0's publisher filters discovery records to relays only.
    let mut builder = Endpoint::builder(presets::N0).secret_key(key);
    if listen {
        builder = builder.alpns(vec![ALPN.to_vec()]);
    }
    builder.bind().await.map_err(channel_error)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Payload {
    size: usize,
    sha256: String,
}
impl Payload {
    #[must_use]
    pub fn new(data: &[u8]) -> Self {
        Self {
            size: data.len(),
            sha256: digest(data),
        }
    }
    pub async fn receive(&self, c: &Connection, role: u8) -> Result<Vec<u8>> {
        let max = if role == JOB { FRAME_MAX } else { FILE_MAX };
        if self.size > max {
            return Err(protocol());
        }
        let data = reader(c, role)
            .await?
            .read_to_end(self.size)
            .await
            .map_err(channel_error)?;
        if data.len() != self.size || digest(&data) != self.sha256 {
            return Err(failure("invalid payload digest or length"));
        }
        Ok(data)
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Size {
    pub rows: u16,
    pub cols: u16,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Request {
    Configure(Payload),
    Apply {
        document: Payload,
        script: Option<Payload>,
    },
    Run {
        argv: Vec<String>,
        pty: Option<Size>,
        term: Option<String>,
    },
    Shell {
        size: Size,
        term: Option<String>,
    },
    Terminal(Vec<String>),
    Revoke,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Frame {
    Hello {
        instance: String,
        nonce: String,
    },
    Challenge {
        envelope: String,
        challenge: [u8; 32],
    },
    Proof(Vec<u8>),
    Commit(Enrollment),
    Paired,
    Check,
    Ready(bool),
    Start {
        id: String,
        request: Request,
    },
    Step(u16),
    StepDone,
    Finished(i32),
    Created(String),
    Invalid,
    Failed,
    Resize(Size),
    Cancel,
    Drained,
    Close,
    Closed,
}

pub struct Control {
    pub tx: SendStream,
    pub rx: RecvStream,
}

impl Control {
    pub async fn open(conn: &Connection) -> Result<Self> {
        let (tx, rx) = conn.open_bi().await.map_err(channel_error)?;
        Ok(Self { tx, rx })
    }
    pub async fn accept(conn: &Connection) -> Result<Self> {
        let (tx, rx) = conn.accept_bi().await.map_err(channel_error)?;
        Ok(Self { tx, rx })
    }
    pub async fn send(&mut self, frame: &Frame) -> Result<()> {
        send(&mut self.tx, frame).await
    }
    pub async fn receive(&mut self) -> Result<Frame> {
        receive(&mut self.rx).await
    }
}

pub async fn send(writer: &mut (impl tokio::io::AsyncWrite + Unpin), frame: &Frame) -> Result<()> {
    let data = serde_json::to_vec(frame).map_err(|_| protocol())?;
    if data.len() > FRAME_MAX {
        return Err(protocol());
    }
    writer
        .write_u32(u32::try_from(data.len()).map_err(channel_error)?)
        .await?;
    writer.write_all(&data).await?;
    Ok(())
}

pub async fn receive(reader: &mut (impl tokio::io::AsyncRead + Unpin)) -> Result<Frame> {
    let size = reader.read_u32().await? as usize;
    if size == 0 || size > FRAME_MAX {
        return Err(protocol());
    }
    let mut buf = vec![0; size];
    reader.read_exact(&mut buf).await?;
    serde_json::from_slice(&buf).map_err(|_| protocol())
}

pub async fn writer(conn: &Connection, role: u8) -> Result<SendStream> {
    let mut stream = conn.open_uni().await.map_err(channel_error)?;
    stream.write_u8(role).await?;
    Ok(stream)
}

pub async fn reader(conn: &Connection, role: u8) -> Result<RecvStream> {
    let mut stream = conn.accept_uni().await.map_err(channel_error)?;
    if stream.read_u8().await? != role {
        return Err(protocol());
    }
    Ok(stream)
}
pub async fn upload(conn: &Connection, role: u8, bytes: &[u8]) -> Result<()> {
    let mut stream = writer(conn, role).await?;
    stream.write_all(bytes).await.map_err(channel_error)?;
    stream.finish().map_err(channel_error)
}

/// A dedicated duplex stream avoids heartbeat starvation behind process output.
pub async fn heartbeat(conn: &Connection, controller: bool) -> Result<()> {
    let (mut tx, mut rx) = if controller {
        conn.open_bi().await
    } else {
        conn.accept_bi().await
    }
    .map_err(channel_error)?;
    loop {
        tokio::time::timeout(Duration::from_secs(30), async {
            tx.write_u8(1).await?;
            if rx.read_u8().await? != 1 {
                return Err(protocol());
            }
            Ok(())
        })
        .await
        .map_err(|_| failure("remote heartbeat expired"))??;
        tokio::time::sleep(Duration::from_secs(10)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn frame_bounds() -> Result<()> {
        let mut bytes = Vec::new();
        send(&mut bytes, &Frame::Ready(true)).await?;
        assert!(matches!(
            receive(&mut &bytes[..]).await?,
            Frame::Ready(true)
        ));
        assert!(receive(&mut &bytes[..4]).await.is_err());
        assert!(receive(&mut &u32::MAX.to_be_bytes()[..]).await.is_err());
        assert!(
            send(&mut Vec::new(), &Frame::Created("x".repeat(FRAME_MAX)))
                .await
                .is_err()
        );
        Ok(())
    }
    async fn pair() -> Result<(Endpoint, Endpoint, Connection, Connection)> {
        let a = Endpoint::builder(presets::Minimal)
            .alpns(vec![ALPN.to_vec()])
            .bind()
            .await
            .map_err(channel_error)?;
        let b = Endpoint::bind(presets::Minimal)
            .await
            .map_err(channel_error)?;
        let mut address = iroh::EndpointAddr::new(a.id());
        for addr in a.bound_sockets() {
            if addr.is_ipv4() {
                address = address.with_ip_addr(([127, 0, 0, 1], addr.port()).into());
            }
        }
        let (client, server) = tokio::try_join!(
            async { b.connect(address, ALPN).await.map_err(channel_error) },
            async {
                a.accept()
                    .await
                    .ok_or_else(protocol)?
                    .await
                    .map_err(channel_error)
            }
        )?;
        assert_eq!(server.remote_id(), b.id());
        Ok((a, b, client, server))
    }

    #[tokio::test]
    async fn local_iroh() -> Result<()> {
        let (_a, _b, client, server) = pair().await?;
        let data = b"abc\x00\xff";
        upload(&client, JOB, data).await?;
        assert_eq!(Payload::new(data).receive(&server, JOB).await?, data);
        upload(&client, JOB, b"alter").await?;
        assert!(Payload::new(data).receive(&server, JOB).await.is_err());
        upload(&client, JOB, data).await?;
        assert!(reader(&server, SCRIPT).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn manual_and_binary_pipes() -> Result<()> {
        use crate::remote::{
            pairing, process,
            trust::{Binding, State},
        };
        let (a, b, client, server) = pair().await?;
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("controller");
        let remote = tmp.path().join("service");
        let mut record = Binding {
            provider: "test".into(),
            account: "test".into(),
            region: "test".into(),
            nonce: "1".repeat(64),
            instance: "i-12345678".into(),
            controller: a.id(),
            service: None,
            enrollment: Enrollment::Fingerprint,
            state: State::Pending,
            delivery_key: None,
        };
        let mut copy = record.clone();
        let fp = digest(b.id().as_bytes());
        let mut admission = pairing::Admission {
            record: &mut record,
            path: &path,
            fingerprint: Some(&fp),
            provider: None,
        };
        let (mut ch, local) = tokio::try_join!(
            pairing::service(&client, b.id(), &mut copy, &remote, None),
            admission.accept(&server)
        )?;
        let _local = local.ok_or_else(protocol)?;
        assert_eq!(record.state, State::Paired);
        assert_eq!(copy.state, State::Paired);
        let settings = process::Settings {
            cwd: tmp.path().to_owned(),
            env: std::collections::BTreeMap::from([("PATH".into(), "/bin:/usr/bin".into())]),
        };
        let argv = vec![
            "/bin/sh".into(),
            "-c".into(),
            "cat; head -c 524288 /dev/zero >&2; printf end; exit 37".into(),
        ];
        let child = process::pipes(&client, &mut ch, &settings, &argv, true);
        let local = async {
            upload(&server, INPUT, b"hi\x00\xff").await?;
            let mut out = reader(&server, OUTPUT).await?;
            let mut err = reader(&server, STDERR).await?;
            let (stdout, stderr) = tokio::try_join!(out.read_to_end(128), err.read_to_end(524_288))
                .map_err(channel_error)?;
            assert_eq!(stdout, b"hi\x00\xffend");
            assert_eq!(stderr, vec![0; 524_288]);
            Ok(())
        };
        let (status, ()) = tokio::time::timeout(Duration::from_secs(15), async {
            tokio::try_join!(child, local)
        })
        .await
        .map_err(channel_error)??;
        assert_eq!(status, 37);
        Ok(())
    }
}
