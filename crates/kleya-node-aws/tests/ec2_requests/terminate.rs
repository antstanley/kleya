use crate::fake::{Answer, FakeEc2};
use kleya_node_aws::AwsPluginError;
use node_core::{ProviderErrorCode, ProviderNodeId};

const NODE: &str = "i-0123456789abcdef0";
const REQUEST: &str = "sir-0123abcd";
const MANAGED: &str = "<tagSet><item><key>kleya:managed</key><value>true</value></item></tagSet>";
const OLD: &str = "2026-01-01T00:00:00.000Z";
const NEW: &str = "2100-01-01T00:00:00.000Z";

fn reply(body: impl Into<String>) -> Answer {
    Answer::Reply(body.into())
}

fn instance(tags: &str, started: &str, spot: bool) -> (&'static str, Answer) {
    let request = format!("<spotInstanceRequestId>{REQUEST}</spotInstanceRequestId>");
    let request = if spot { request } else { String::new() };
    let body = format!(
        "<reservationSet><item><instancesSet><item><instanceId>{NODE}</instanceId>\
         <instanceState><name>running</name></instanceState><launchTime>{started}</launchTime>\
         {request}{tags}</item></instancesSet></item></reservationSet>"
    );
    ("DescribeInstances", reply(body))
}

fn request(kind: &str, state: &str, tags: &str, instance: &str) -> (&'static str, Answer) {
    let body = format!(
        "<spotInstanceRequestSet><item><spotInstanceRequestId>{REQUEST}</spotInstanceRequestId>\
         <type>{kind}</type><state>{state}</state><instanceId>{instance}</instanceId>{tags}\
         </item></spotInstanceRequestSet>"
    );
    ("DescribeSpotInstanceRequests", reply(body))
}

fn cancelled(state: &str) -> (&'static str, Answer) {
    let body = format!(
        "<spotInstanceRequestSet><item><spotInstanceRequestId>{REQUEST}</spotInstanceRequestId>\
         <state>{state}</state></item></spotInstanceRequestSet>"
    );
    ("CancelSpotInstanceRequests", reply(body))
}

fn terminated() -> (&'static str, Answer) {
    ("TerminateInstances", reply("<instancesSet/>"))
}

/// Terminate the Node, and return the outcome and the names of the calls.
async fn terminate(
    script: Vec<(&'static str, Answer)>,
) -> (Result<(), AwsPluginError>, Vec<String>) {
    let fake = FakeEc2::answering(script);
    let id = ProviderNodeId::new(NODE).unwrap();
    let outcome = fake.provider().terminate(&id).await;
    let calls = fake.calls();
    let mut actions = Vec::new();
    for call in calls {
        let id = call
            .get("InstanceId.1")
            .or_else(|| call.get("SpotInstanceRequestId.1"));
        assert!(
            id.is_some_and(|id| id == NODE || id == REQUEST),
            "a call for another resource: {call:?}"
        );
        actions.push(call["Action"].clone());
    }
    (outcome, actions)
}

const ALL: [&str; 4] = [
    "DescribeInstances",
    "DescribeSpotInstanceRequests",
    "CancelSpotInstanceRequests",
    "TerminateInstances",
];

#[tokio::test]
async fn the_spot_request_ends_before_its_instance() {
    for (kind, state) in [
        ("persistent", "active"),
        ("persistent", "disabled"),
        ("one-time", "active"),
    ] {
        let (outcome, calls) = terminate(vec![
            instance(MANAGED, OLD, true),
            request(kind, state, MANAGED, NODE),
            cancelled("cancelled"),
            terminated(),
        ])
        .await;
        outcome.unwrap();
        assert_eq!(calls, ALL, "{kind} {state}");
    }
}

#[tokio::test]
async fn an_instance_without_an_open_request_is_only_terminated() {
    let (outcome, calls) = terminate(vec![instance(MANAGED, OLD, false), terminated()]).await;
    outcome.unwrap();
    assert_eq!(calls.len(), 2);

    // A repeated call finds the request cancelled, and one of an earlier version has no tags.
    for (kind, state) in [("persistent", "cancelled"), ("one-time", "active")] {
        let (outcome, calls) = terminate(vec![
            instance(MANAGED, OLD, true),
            request(kind, state, "", NODE),
            terminated(),
        ])
        .await;
        outcome.unwrap();
        assert_eq!(calls.len(), 3, "{kind} {state}");
    }
}

#[tokio::test]
async fn nothing_without_the_tag_is_touched() {
    let (outcome, calls) = terminate(vec![instance("", OLD, true)]).await;
    assert_eq!(outcome.unwrap_err().code(), ProviderErrorCode::Unmanaged);
    assert_eq!(calls.len(), 1);

    let (outcome, calls) = terminate(vec![
        instance(MANAGED, OLD, true),
        request("persistent", "active", "", NODE),
    ])
    .await;
    let err = outcome.unwrap_err();
    assert_eq!(err.code(), ProviderErrorCode::ConfigInvalid);
    let text = err.sanitized_message();
    for part in [NODE, "was not terminated", "create-tags", REQUEST] {
        assert!(text.contains(part), "{part}: {text}");
    }
    assert!(
        text.ends_with("Key=kleya:managed,Value=true"),
        "cut: {text}"
    );
    assert_eq!(calls.len(), 2);
}

#[tokio::test]
async fn the_instance_stays_while_its_request_can_start_another() {
    let denied = || Answer::Refusal(403, "UnauthorizedOperation");
    let open = || request("persistent", "active", MANAGED, NODE);
    let failures = [
        vec![("DescribeSpotInstanceRequests", denied())],
        vec![("DescribeSpotInstanceRequests", Answer::Lost)],
        vec![open(), ("CancelSpotInstanceRequests", denied())],
        vec![open(), ("CancelSpotInstanceRequests", Answer::Lost)],
        vec![open(), cancelled("active")],
        vec![
            open(),
            (
                "CancelSpotInstanceRequests",
                reply("<spotInstanceRequestSet/>"),
            ),
        ],
    ];
    for failure in failures {
        let shown = format!("{failure:?}");
        let mut script = vec![instance(MANAGED, OLD, true)];
        script.extend(failure);
        let (outcome, calls) = terminate(script).await;
        let err = outcome.unwrap_err();
        assert_eq!(err.code(), ProviderErrorCode::Provider, "{shown}");
        let text = err.sanitized_message();
        assert!(text.contains("was not terminated"), "{shown}: {text}");
        assert!(!calls.contains(&"TerminateInstances".to_owned()), "{shown}");
    }
}

#[tokio::test]
async fn a_missing_request_counts_as_gone_only_for_an_old_instance() {
    let unknown = || {
        let code = "InvalidSpotInstanceRequestID.NotFound";
        ("DescribeSpotInstanceRequests", Answer::Refusal(400, code))
    };
    let (outcome, calls) =
        terminate(vec![instance(MANAGED, OLD, true), unknown(), terminated()]).await;
    outcome.unwrap();
    assert_eq!(calls.len(), 3);

    let (outcome, calls) = terminate(vec![instance(MANAGED, NEW, true), unknown()]).await;
    let text = outcome.unwrap_err().sanitized_message();
    assert!(text.contains("was not terminated"), "{text}");
    assert_eq!(calls.len(), 2);
}

#[tokio::test]
async fn a_termination_that_fails_after_the_request_says_what_is_left() {
    for last in [Answer::Refusal(403, "UnauthorizedOperation"), Answer::Lost] {
        let (outcome, calls) = terminate(vec![
            instance(MANAGED, OLD, true),
            request("persistent", "active", MANAGED, NODE),
            cancelled("cancelled"),
            ("TerminateInstances", last),
        ])
        .await;
        let text = outcome.unwrap_err().sanitized_message();
        for part in [REQUEST, "is cancelled", "may still run", "repeat"] {
            assert!(text.contains(part), "{part}: {text}");
        }
        assert_eq!(calls, ALL);
    }
}

#[tokio::test]
async fn a_replacement_that_already_runs_is_named_and_not_touched() {
    let other = "i-0fedcba9876543210";
    let (outcome, calls) = terminate(vec![
        instance(MANAGED, OLD, true),
        request("persistent", "active", MANAGED, other),
        cancelled("cancelled"),
        terminated(),
    ])
    .await;
    let err = outcome.unwrap_err();
    assert_eq!(err.code(), ProviderErrorCode::Provider);
    let text = err.sanitized_message();
    assert!(
        text.contains(other) && text.contains("still runs"),
        "{text}"
    );
    assert_eq!(calls, ALL);
}
