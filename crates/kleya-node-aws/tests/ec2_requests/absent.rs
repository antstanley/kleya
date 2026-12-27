use crate::fake::{account, Answer, FakeEc2, SCOPE};
use kleya_node_aws::AwsPluginError;
use node_core::{ProviderErrorCode, ProviderNodeId};

const NODE: &str = "i-0123456789abcdef0";

async fn missing(script: Vec<(&'static str, Answer)>) -> AwsPluginError {
    let fake = FakeEc2::answering(script);
    let id = ProviderNodeId::new(NODE).unwrap();
    let error = fake.connected().await.describe(&id).await.unwrap_err();
    assert_eq!(fake.calls().len(), 2);
    error
}

fn refused(code: &'static str) -> (&'static str, Answer) {
    ("DescribeInstances", Answer::Refusal(400, code))
}

/// `kleya` removes the only record of a machine on this answer.
#[tokio::test]
async fn an_absence_is_verified_only_if_ec2_and_sts_have_both_answered() {
    let gone = || refused("InvalidInstanceID.NotFound");
    let error = missing(vec![account(), gone()]).await;
    assert_eq!(error.code(), ProviderErrorCode::NotFound);
    assert_eq!(error.verified_absence(), Some(SCOPE));

    let no_account = [
        Answer::Refusal(403, "ExpiredToken"),
        Answer::Lost,
        // It names no account.
        Answer::Reply("<GetCallerIdentityResult/>".into()),
    ];
    for answer in no_account {
        let shown = format!("{answer:?}");
        let error = missing(vec![("GetCallerIdentity", answer), gone()]).await;
        assert_eq!(error.code(), ProviderErrorCode::NotFound, "{shown}");
        assert_eq!(error.verified_absence(), None, "{shown}");
    }

    let empty = Answer::Reply("<reservationSet/>".into());
    for (answer, code) in [
        (
            refused("InvalidInstanceID.Malformed"),
            ProviderErrorCode::NotFound,
        ),
        // EC2 never answers so to a question for one ID. It proves nothing.
        (("DescribeInstances", empty), ProviderErrorCode::NotFound),
        (refused("AuthFailure"), ProviderErrorCode::Provider),
        (refused("RequestLimitExceeded"), ProviderErrorCode::Provider),
        (
            ("DescribeInstances", Answer::Lost),
            ProviderErrorCode::Provider,
        ),
    ] {
        let shown = format!("{answer:?}");
        let error = missing(vec![account(), answer]).await;
        assert_eq!(error.verified_absence(), None, "{shown}");
        assert_eq!(error.code(), code, "{shown}");
    }
}
