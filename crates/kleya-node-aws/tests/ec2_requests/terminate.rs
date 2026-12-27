use crate::fake::{Answer, FakeEc2};
use kleya_node_aws::AwsPluginError;
use node_core::{ProviderErrorCode, ProviderNodeId};

const NODE: &str = "i-0123456789abcdef0";
/// What the spot request of [`NODE`] started in its place.
const OTHER: &str = "i-0fedcba9876543210";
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
            id.is_some_and(|id| id == NODE || id == REQUEST)
                || (call["Action"] == "DescribeInstances" && call["InstanceId.1"] == OTHER),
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

fn other(state: &str, tags: &str) -> (&'static str, Answer) {
    in_state(OTHER, state, tags)
}

fn in_state(id: &str, state: &str, tags: &str) -> (&'static str, Answer) {
    let body = format!(
        "<reservationSet><item><instancesSet><item><instanceId>{id}</instanceId>\
         <instanceState><name>{state}</name></instanceState><launchTime>{OLD}</launchTime>\
         <spotInstanceRequestId>{REQUEST}</spotInstanceRequestId>{tags}\
         </item></instancesSet></item></reservationSet>"
    );
    ("DescribeInstances", reply(body))
}

#[tokio::test]
async fn a_replacement_that_already_runs_is_named_and_not_touched() {
    let unread = |code| ("DescribeInstances", Answer::Refusal(400, code));
    let by_hand = "aws ec2 terminate-instances --region eu-west-1 --instance-ids";
    // The second call finds the request as the first one left it.
    for state in ["active", "cancelled"] {
        for (shown, way_on) in [
            (other("running", MANAGED), "kleya terminate"),
            (other("stopped", MANAGED), "kleya terminate"),
            // AWS does not promise the tags of the request to the instances that it starts.
            (other("running", ""), by_hand),
            // It can be too new to be shown.
            (unread("InvalidInstanceID.NotFound"), by_hand),
            (unread("UnauthorizedOperation"), by_hand),
        ] {
            let mut script = vec![
                instance(MANAGED, OLD, true),
                request("persistent", state, MANAGED, OTHER),
            ];
            if state == "active" {
                script.push(cancelled("cancelled"));
            }
            script.extend([terminated(), shown.clone()]);
            let (outcome, _) = terminate(script).await;
            let err = outcome.expect_err(state);
            assert_eq!(err.code(), ProviderErrorCode::Provider);
            let text = err.sanitized_message();
            for part in [&format!("{way_on} {OTHER}"), "costs money"] {
                assert!(text.contains(part), "{state} {shown:?}: {text}");
            }
        }
    }
}

#[tokio::test]
async fn a_replacement_that_has_ended_lets_the_command_complete() {
    for state in ["shutting-down", "terminated"] {
        let (outcome, _) = terminate(vec![
            instance(MANAGED, OLD, true),
            request("persistent", "cancelled", MANAGED, OTHER),
            terminated(),
            other(state, ""),
        ])
        .await;
        outcome.unwrap();
    }
}

#[tokio::test]
async fn a_replacement_started_just_before_the_cancellation_is_found() {
    let script = |again| {
        vec![
            in_state(NODE, "terminated", MANAGED),
            request("persistent", "open", MANAGED, NODE),
            cancelled("cancelled"),
            again,
        ]
    };
    let mut found = script(request("persistent", "cancelled", MANAGED, OTHER));
    found.push(other("pending", ""));
    let (outcome, _) = terminate(found).await;
    let text = outcome.unwrap_err().sanitized_message();
    assert!(text.contains(OTHER), "{text}");

    let lost = script(("DescribeSpotInstanceRequests", Answer::Lost));
    let (outcome, _) = terminate(lost).await;
    let text = outcome.unwrap_err().sanitized_message();
    assert!(
        text.contains(REQUEST) && text.contains("not certain"),
        "{text}"
    );
}

#[tokio::test]
async fn a_new_spot_instance_without_a_visible_request_stays() {
    let spot = |started: &str, id: &str| {
        let body = format!(
            "<reservationSet><item><instancesSet><item><instanceId>{NODE}</instanceId>\
             <instanceState><name>running</name></instanceState><launchTime>{started}</launchTime>\
             <instanceLifecycle>spot</instanceLifecycle>{id}{MANAGED}\
             </item></instancesSet></item></reservationSet>"
        );
        ("DescribeInstances", reply(body))
    };
    for id in ["", "<spotInstanceRequestId></spotInstanceRequestId>"] {
        let (outcome, _) = terminate(vec![spot(NEW, id)]).await;
        let text = outcome.unwrap_err().sanitized_message();
        assert!(text.contains("was not terminated"), "{text}");
        let (outcome, _) = terminate(vec![spot(OLD, id), terminated()]).await;
        outcome.unwrap();
    }
}

#[tokio::test]
async fn a_termination_without_an_answer_says_that_the_node_may_run() {
    let lost = ("TerminateInstances", Answer::Lost);
    let (outcome, _) = terminate(vec![instance(MANAGED, OLD, false), lost]).await;
    let text = outcome.unwrap_err().sanitized_message();
    assert!(
        text.contains(NODE) && text.contains("may still run"),
        "{text}"
    );
}

/// EC2 takes the tags off an instance that has ended, and a policy that asks for the tag would
/// refuse to terminate it.
#[tokio::test]
async fn an_instance_that_has_ended_leaves_no_request_and_is_not_terminated_again() {
    for state in ["shutting-down", "terminated"] {
        for tags in [MANAGED, ""] {
            let (outcome, calls) = terminate(vec![
                in_state(NODE, state, tags),
                request("persistent", "active", MANAGED, NODE),
                cancelled("cancelled"),
                // It could have started another one at the last moment.
                request("persistent", "cancelled", MANAGED, NODE),
            ])
            .await;
            outcome.unwrap();
            assert_eq!(calls, [&ALL[..3], &ALL[1..2]].concat(), "{state}");

            let (outcome, _) = terminate(vec![
                in_state(NODE, state, tags),
                request("persistent", "cancelled", MANAGED, OTHER),
                other("running", ""),
            ])
            .await;
            let text = outcome.unwrap_err().sanitized_message();
            assert!(text.contains(OTHER), "{text}");

            // The request of somebody else stays, and that is said.
            let (outcome, calls) = terminate(vec![
                in_state(NODE, state, tags),
                request("persistent", "active", "", NODE),
            ])
            .await;
            let text = outcome.unwrap_err().sanitized_message();
            assert!(text.contains("has ended, but"), "{text}");
            assert!(!text.contains("was not terminated"), "{text}");
            assert_eq!(calls, ALL[..2]);
        }
    }
    // One that is only stopped can come back, so it is terminated, and only if it is kleya's.
    for state in ["stopping", "stopped"] {
        let (outcome, calls) = terminate(vec![in_state(NODE, state, "")]).await;
        assert_eq!(outcome.unwrap_err().code(), ProviderErrorCode::Unmanaged);
        assert_eq!(calls.len(), 1);
        let (outcome, calls) = terminate(vec![
            in_state(NODE, state, MANAGED),
            request("persistent", "disabled", MANAGED, NODE),
            cancelled("cancelled"),
            terminated(),
        ])
        .await;
        outcome.unwrap();
        assert_eq!(calls, ALL, "{state}");
    }
}
