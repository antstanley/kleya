use crate::fake::{account, Answer, FakeEc2, SCOPE};
use kleya_node_aws::AwsPluginError;
use node_core::{ProviderErrorCode, ProviderNodeId};

const NODE: &str = "i-0123456789abcdef0";

async fn missing(script: Vec<(&'static str, Answer)>) -> AwsPluginError {
    let id = ProviderNodeId::new(NODE).unwrap();
    let fake = FakeEc2::answering(script.clone());
    let direct = fake.connected().await.describe(&id).await.unwrap_err();
    assert_eq!(fake.calls().len(), 2);
    // The plugin asks through the trait, and has to say the same.
    let fake = FakeEc2::answering(script);
    let error = fake.backend().describe(&id).await.unwrap_err();
    assert_eq!(fake.calls().len(), 2);
    assert_eq!(error.verified_absence(), direct.verified_absence());
    assert_eq!(error.sanitized_message(), direct.sanitized_message());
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

/// An emulator knows no instance of the account whose ID it repeats, and EC2 alone can be
/// redirected while the real STS names the real account.
#[tokio::test]
async fn an_endpoint_in_place_of_aws_proves_nothing() {
    for service in [Some("EC2"), Some("STS"), None] {
        let fake = FakeEc2::answering(vec![account(), refused("InvalidInstanceID.NotFound")]);
        let provider = fake.redirected(service).await;
        assert_eq!(provider.scope, SCOPE, "a Node there still has a scope");
        let id = ProviderNodeId::new(NODE).unwrap();
        let error = provider.describe(&id).await.unwrap_err();
        assert_eq!(error.code(), ProviderErrorCode::NotFound);
        assert_eq!(error.verified_absence(), None, "{service:?}");
        assert!(error.to_string().contains("in place of AWS"), "{error}");
        assert_eq!(fake.calls().len(), 2);

        let fake = FakeEc2::answering(vec![account(), refused("InvalidInstanceID.NotFound")]);
        let backend = fake.redirected_backend(service);
        let error = backend.describe(&id).await.unwrap_err();
        assert_eq!(error.verified_absence(), None, "{service:?}");
        assert!(error.to_string().contains("in place of AWS"), "{error}");
        assert_eq!(fake.calls().len(), 2);
    }
    // Another service says nothing about EC2.
    let fake = FakeEc2::answering(vec![account(), refused("InvalidInstanceID.NotFound")]);
    let provider = fake.redirected(Some("S3")).await;
    let id = ProviderNodeId::new(NODE).unwrap();
    let error = provider.describe(&id).await.unwrap_err();
    assert_eq!(error.verified_absence(), Some(SCOPE));
    let fake = FakeEc2::answering(vec![account(), refused("InvalidInstanceID.NotFound")]);
    let error = fake.redirected_backend(Some("S3")).describe(&id).await;
    assert_eq!(error.unwrap_err().verified_absence(), Some(SCOPE));
}
