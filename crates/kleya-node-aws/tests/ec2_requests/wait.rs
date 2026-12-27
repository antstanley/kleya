use crate::fake::{Answer, FakeEc2};
use node_core::{ProviderErrorCode, ProviderNodeId};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const NODE: &str = "i-0123456789abcdef0";

/// A Node that will never run is not waited for until the time is up.
#[tokio::test]
async fn the_wait_for_a_node_ends_with_the_node() {
    for state in ["shutting-down", "terminated", "stopped"] {
        let body = format!(
            "<reservationSet><item><instancesSet><item><instanceId>{NODE}</instanceId>\
             <instanceState><name>{state}</name></instanceState></item></instancesSet></item>\
             </reservationSet>"
        );
        // One call: a second one would not be answered.
        let fake = FakeEc2::answering(vec![("DescribeInstances", Answer::Reply(body))]);
        let id = ProviderNodeId::new(NODE).unwrap();
        let cancel = CancellationToken::new();
        let waited = fake
            .provider()
            .wait_running(&id, Duration::from_secs(60), &cancel)
            .await;
        let err = waited.unwrap_err();
        assert_eq!(err.code(), ProviderErrorCode::ConfigInvalid, "{state}");
        assert!(err.to_string().contains("terminal state"), "{err}");
        fake.calls();
    }
}
