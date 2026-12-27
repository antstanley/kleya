//! Requests to several Nodes at once, some of which do not answer.

use super::*;

/// A Node whose `kleyad` accepts connections and never says anything.
struct SilentNode {
    lab: Lab,
    endpoint: kleya_net::Endpoint,
    addrs: Vec<String>,
}

impl SilentNode {
    async fn beside(lab: &Lab, host_id: &str) -> Result<Self> {
        let lab = lab.beside(host_id)?;
        let (endpoint, addrs) = lab.node_endpoint().await?;
        Ok(Self {
            lab,
            endpoint,
            addrs,
        })
    }

    fn at(&self) -> RemoteCoreOptions {
        RemoteCoreOptions {
            direct_addrs: self.addrs.clone(),
            ..RemoteCoreOptions::default()
        }
    }
}

/// The reason for one lock for each Node.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn node_that_does_not_answer_holds_up_no_other_node() -> Result<()> {
    let lab = Lab::new()?;
    let ctrl = lab.controller().await?;
    let node = lab.node("rev-new").await?;
    let silent = SilentNode::beside(&lab, "box-silent").await?;

    let mut unanswered =
        Box::pin(ctrl.ask(None, &silent.lab.binding, CoreFrame::Park, silent.at()));
    let _reached = tokio::select! {
        incoming = silent.endpoint.accept() => incoming.unwrap().await.unwrap(),
        ended = &mut unanswered => unreachable!("ended {ended:?}"),
    };
    // The silent Node has the connection now, and its request waits for a greeting. The order of
    // the two answers counts, not how long they take.
    tokio::select! {
        biased;
        ended = &mut unanswered => unreachable!("the other Node had to wait for {ended:?}"),
        parked = ctrl.park(&node, &lab.binding) => parked.unwrap(),
    }
    drop(unanswered);
    node.stop().await;
    ctrl.stop().await;
    Ok(())
}
