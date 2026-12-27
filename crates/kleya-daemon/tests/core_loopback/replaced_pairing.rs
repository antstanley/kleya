//! A handle under which another machine has been enrolled.

use super::*;

/// The old session is parked, so without a check no handshake would tell that the pairing is over.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replaced_pairing_reaches_the_old_node_no_more() -> Result<()> {
    let lab = Lab::new()?;
    let ctrl = lab.controller().await?;
    let old_node = lab.node("rev-new").await?;
    ctrl.write_record(&lab.binding)?;
    ctrl.park(&old_node, &lab.binding).await.unwrap();
    assert_eq!(ctrl.sessions().await, (0, 1, 1));

    let beside = lab.beside(&lab.binding.host_id)?;
    let pending = beside.pending(&lab.binding.host_id)?;
    let new_node = beside.node("rev-new").await?;
    // A pairing that has not come about replaces nothing.
    ctrl.park(&old_node, &lab.binding).await.unwrap();
    let options = RemoteCoreOptions {
        target_endpoint: Some(beside.node_id.endpoint_id()),
        ..beside.by_fingerprint()
    };
    let enrolled = ctrl.ask(Some(&new_node), &pending, CoreFrame::Park, options);
    let binding = enrolled.await.unwrap().binding;
    assert_eq!(binding.node_endpoint, Some(beside.node_id.endpoint_id()));

    let refused = ctrl.park(&old_node, &lab.binding).await;
    let (code, reason) = refused.expect_err("the replaced pairing was used");
    assert_eq!(code, BusErrorCode::Unauthorized);
    assert!(reason.contains("another pairing"), "{reason}");
    // The session of the old Node ended with its pairing, and with it the role of the Node.
    assert_eq!(ctrl.sessions().await, (0, 1, 1));
    ctrl.park(&new_node, &binding).await.unwrap();

    // The old Node can still be revoked, which leaves the new one alone.
    let revoked = ctrl.revoke_host(&lab.binding).await.unwrap();
    assert_eq!(revoked.binding.nonce, lab.binding.nonce);
    ctrl.park(&new_node, &binding).await.unwrap();
    for daemon in [old_node, new_node, ctrl] {
        daemon.stop().await;
    }
    Ok(())
}
