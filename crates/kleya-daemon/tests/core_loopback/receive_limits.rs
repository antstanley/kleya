//! Receive limits of `kleya/core/1` peers before and after they are authenticated.

use super::*;
use kleya_core::limits::UNAUTHENTICATED_RECEIVE_WINDOW_BYTES;

/// Long enough for a loopback round trip, so that what has not happened by then waits.
const SILENCE: Duration = Duration::from_millis(300);
/// The age limit of a held connection, one period of the timer that enforces it, and slack.
const HELD_LIMIT: Duration = Duration::from_millis(7_500);
const UNAUTHORIZED: u32 = 4;

/// Whether the peer behind `conn`, which has its control stream open, can open no other stream.
async fn restricted(conn: &Connection) -> bool {
    let uni = tokio::time::timeout(SILENCE, conn.open_uni()).await;
    let bi = tokio::time::timeout(SILENCE, conn.open_bi()).await;
    assert_eq!(uni.is_err(), bi.is_err());
    uni.is_err()
}

/// Wait for the other side to close `conn` and return its close code.
async fn close_code(conn: &Connection, limit: Duration) -> u64 {
    let closed = tokio::time::timeout(limit, conn.closed()).await;
    let reason = closed.unwrap().to_string();
    let code = reason.rsplit("code ").next().unwrap();
    let digits: String = code.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn capability_binary_larger_than_the_first_window_is_installed() -> Result<()> {
    let lab = Lab::new()?;
    let ctrl = lab.controller().await?;
    let node = lab.node("rev-new").await?;
    let body = vec![7u8; 4 * UNAUTHENTICATED_RECEIVE_WINDOW_BYTES as usize + 1];
    let path = lab.tmp.path().join("noded");
    std::fs::write(&path, &body)?;
    let frame = CoreFrame::InstallCapability {
        capability: CapabilityName::new("nodes")?,
        size: body.len() as u64,
        blake3: Blake3Digest::from_bytes(blake3::hash(&body).as_bytes()),
        revision: "rev-new".into(),
        restart_mode: RestartMode::StageOnly,
    };
    let options = RemoteCoreOptions {
        install_binary_path: Some(path.display().to_string()),
        ..RemoteCoreOptions::default()
    };
    let answer = ctrl.ask(Some(&node), &lab.binding, frame, options).await;
    assert_eq!(answer.unwrap().frame, CoreFrame::Ok);
    assert_eq!(std::fs::read(lab.bin().join("kleya-noded"))?, body);
    node.stop().await;
    ctrl.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn held_stranger_stays_restricted_and_is_closed_without_further_dials() -> Result<()> {
    let lab = Lab::new()?;
    let ctrl = lab.controller().await?;
    let stranger = HostIdentity::generate_ephemeral()?.transport;
    let stranger = bind_endpoint(stranger, vec![], true).await?;
    let addr = build_endpoint_addr(&lab.ctrl_id.endpoint_id(), None, &ctrl.addrs)?;
    let conn = dial_alpn(&stranger, addr, &AlpnName::core_v1()).await?;
    let dialed = tokio::time::Instant::now();
    let _control = conn.open_bi().await.unwrap();
    assert!(restricted(&conn).await);
    assert_eq!(ctrl.handler.held_dial_count(), 1);
    assert_eq!(close_code(&conn, HELD_LIMIT).await, u64::from(UNAUTHORIZED));
    assert!(dialed.elapsed() >= Duration::from_secs(5));
    ctrl.stop().await;
    close_endpoint(&stranger).await;
    Ok(())
}

/// The test plays the controller, because `kleyad` never keeps two sessions with one Node.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn newest_waiting_connection_of_the_controller_replaces_the_one_before() -> Result<()> {
    let lab = Lab::new()?;
    let node = lab.node("rev-new").await?;
    let endpoint = bind_endpoint(lab.ctrl_id.transport.clone(), vec![], true).await?;
    let dial = || async {
        let addr = build_endpoint_addr(&lab.node_id.endpoint_id(), None, &node.addrs)?;
        dial_alpn(&endpoint, addr, &AlpnName::core_v1()).await
    };
    let first = dial().await?;
    let _control = lab.greet(&first).await?;
    let second = dial().await?;
    // The Node opens a control stream only when it is the turn of a connection.
    let waits = tokio::time::timeout(SILENCE, second.accept_bi()).await;
    assert!(waits.is_err());
    let third = dial().await?;
    assert_eq!(
        close_code(&second, LAB_LIMIT).await,
        u64::from(UNAUTHORIZED)
    );
    assert!(first.close_reason().is_none());

    first.close(0u32.into(), b"done");
    let mut control = tokio::time::timeout(LAB_LIMIT, lab.greet(&third))
        .await
        .unwrap()?;
    control.send(&CoreFrame::Park).await?;
    assert_eq!(control.receive().await?, CoreFrame::Parked);
    node.stop().await;
    close_endpoint(&endpoint).await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn node_that_gets_a_revocation_notice_stays_restricted() -> Result<()> {
    for dialer in [Dialer::Controller, Dialer::Node] {
        let lab = Lab::new()?;
        let ctrl = lab.controller().await?;
        let (endpoint, addrs) = lab.node_endpoint().await?;
        let revoked = ctrl.revoke_host(&lab.binding).await.unwrap().binding;
        let mut options = RemoteCoreOptions::default();
        let held = match dialer {
            Dialer::Controller => {
                options.direct_addrs = addrs;
                None
            }
            Dialer::Node => {
                let addr = build_endpoint_addr(&lab.ctrl_id.endpoint_id(), None, &ctrl.addrs)?;
                Some(dial_alpn(&endpoint, addr, &AlpnName::core_v1()).await?)
            }
        };
        let node = async {
            let conn = match held {
                Some(conn) => conn,
                None => endpoint.accept().await.unwrap().await.unwrap(),
            };
            let mut control = lab.prove(&conn).await?;
            assert_eq!(control.receive().await?, CoreFrame::Revoke);
            assert!(restricted(&conn).await, "{dialer:?}");
            control.send(&CoreFrame::Ok).await?;
            conn.closed().await;
            Ok::<_, Error>(())
        };
        if dialer == Dialer::Node {
            while ctrl.handler.held_dial_count() == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
        let ask = ctrl.ask(None, &revoked, CoreFrame::Revoke, options);
        let (answer, scripted) = tokio::join!(ask, node);
        scripted?;
        assert_eq!(answer.unwrap().frame, CoreFrame::Ok);
        ctrl.stop().await;
        close_endpoint(&endpoint).await;
    }
    Ok(())
}
