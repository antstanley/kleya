use super::*;
use crate::{
    decode_rpc_line, encode_rpc_line, NodeProviderRequest, NodeProviderResponse, ProviderErrorCode,
    NODE_PROVIDER_PROTOCOL,
};
use serde_json::json;

fn spec() -> SetupSpec {
    SetupSpec::setup(Some("111122223333".into()), vec!["ec2".into()])
}

fn accepts(change: impl FnOnce(&mut SetupSpec)) -> bool {
    let mut changed = spec();
    change(&mut changed);
    changed.validate().is_ok()
}

fn step(number: usize) -> SetupStep {
    SetupStep {
        id: format!("step-{number}"),
        action: SetupAction::Create,
        resource: "iam-role".into(),
        name: "kleya-node-eu-west-1".into(),
        detail: "new".into(),
    }
}

fn plan(steps: usize) -> SetupPlan {
    SetupPlan {
        scope: "111122223333/eu-west-1".into(),
        caller: "arn:aws:iam::111122223333:user/admin".into(),
        steps: (0..steps).map(step).collect(),
        next: vec!["kleya launch --name dev".into()],
    }
}

#[test]
fn a_bucket_and_a_prefix_are_bounded_and_hold_no_wildcard() {
    let valid = |bucket: &str, prefix: &str| {
        let (bucket, prefix) = (bucket.into(), prefix.into());
        SpaceAccess { bucket, prefix }.validate().is_ok()
    };
    for (length, expected) in [
        (2, false),
        (3, true),
        (4, true),
        (62, true),
        (63, true),
        (64, false),
    ] {
        assert_eq!(valid(&"b".repeat(length), "work"), expected, "{length}");
    }
    for (length, expected) in [
        (0, false),
        (1, true),
        (255, true),
        (256, true),
        (257, false),
    ] {
        assert_eq!(valid("spaces", &"p".repeat(length)), expected, "{length}");
    }
    assert!(valid("my.bucket-1", "team/Work_1.x"));
    for bad in [
        "*",
        "?",
        "${aws:username}",
        "\"",
        "/a",
        "a/",
        "a//b",
        "a b",
        "ä",
    ] {
        assert!(!valid("spaces", bad), "{bad}");
        assert!(!valid(&format!("sp{bad}aces"), "work"), "{bad}");
    }
    for bad in ["-ab", "ab-", ".ab", "ab.", "Abc", "a_b"] {
        assert!(!valid(bad, "work"), "{bad}");
    }
}

#[test]
fn a_spec_is_bounded_and_names_everything_once() {
    let names = |count: usize| (0..count).map(|n| format!("n{n}")).collect::<Vec<_>>();
    for (count, expected) in [(0, true), (7, true), (8, true), (9, false)] {
        assert_eq!(accepts(|s| s.backends = names(count)), expected, "{count}");
    }
    let access = |count: usize| {
        let in_bucket = |bucket| SpaceAccess {
            bucket,
            prefix: "p".into(),
        };
        (0..count)
            .map(|n| in_bucket(format!("bucket{n}")))
            .collect()
    };
    for (count, expected) in [
        (SPACE_GRANTS_MAX - 1, true),
        (SPACE_GRANTS_MAX, true),
        (SPACE_GRANTS_MAX + 1, false),
    ] {
        assert_eq!(accepts(|s| s.spaces = names(count)), expected, "{count}");
        assert_eq!(accepts(|s| s.space_access = access(count)), expected);
    }
    assert!(!accepts(|s| s.backends = vec!["ec2".into(), "ec2".into()]));
    assert!(!accepts(|s| s.backends = vec!["EC2".into()]));
    assert!(!accepts(|s| s.spaces = vec!["a".into(), "a".into()]));
    assert!(!accepts(|s| s.spaces = vec!["a/b".into()]));
    assert!(!accepts(|s| s.account = Some(String::new())));
    assert!(!accepts(|s| s.space_region = Some(String::new())));
}

#[test]
fn a_setup_deletes_nothing_and_a_teardown_makes_nothing() {
    assert!(!accepts(|s| s.delete_enrollment_key = true));
    assert!(!accepts(|s| s.delete_space_bucket = Some("bucket".into())));
    let teardown = |change: fn(&mut SetupSpec)| {
        accepts(|s| {
            s.direction = SetupDirection::Teardown;
            change(s);
        })
    };
    assert!(teardown(|s| s.delete_enrollment_key = true));
    assert!(teardown(|s| s.delete_space_bucket = Some("bucket".into())));
    assert!(!teardown(|s| s.delete_space_bucket = Some("*".into())));
    let access = || "my-bucket/work".parse::<SpaceAccess>().unwrap();
    assert!(accepts(|s| {
        s.direction = SetupDirection::Teardown;
        s.space_access = vec![access()];
    }));
    for delete in [
        |s: &mut SetupSpec| s.delete_enrollment_key = true,
        |s: &mut SetupSpec| s.delete_space_bucket = Some("bucket".into()),
    ] {
        assert!(!accepts(|s| {
            s.direction = SetupDirection::Teardown;
            s.space_access = vec![access()];
            delete(s);
        }));
    }
    assert!(!teardown(|s| s.spaces = vec!["work".into()]));
    assert!(!teardown(|s| s.space_region = Some("eu-west-1".into())));
}

#[test]
fn a_plan_has_at_most_64_steps_and_each_id_once() {
    for (count, valid) in [
        (0, true),
        (SETUP_STEPS_MAX - 1, true),
        (SETUP_STEPS_MAX, true),
        (SETUP_STEPS_MAX + 1, false),
    ] {
        assert_eq!(plan(count).validate().is_ok(), valid, "{count}");
    }
    let mut twice = plan(2);
    twice.steps[1].id = twice.steps[0].id.clone();
    assert!(twice.validate().is_err());
}

#[test]
fn each_text_of_a_plan_is_bounded() {
    type Change = fn(&mut SetupPlan, String);
    let cases: [(usize, usize, Change); 6] = [
        (1, 64, |p, text| p.steps[0].id = text),
        (1, 64, |p, text| p.steps[0].resource = text),
        (1, 256, |p, text| p.steps[0].name = text),
        (0, 512, |p, text| p.steps[0].detail = text),
        (0, 512, |p, text| p.next[0] = text),
        (1, 2_048, |p, text| p.caller = text),
    ];
    for (index, (min, max, change)) in cases.into_iter().enumerate() {
        for (length, valid) in [(0, min == 0), (1, true), (max, true), (max + 1, false)] {
            let mut changed = plan(1);
            change(&mut changed, "x".repeat(length));
            assert_eq!(changed.validate().is_ok(), valid, "{index}: {length}");
        }
    }
    for id in ["1a", "-a", "A", "a_b", "a b"] {
        let mut changed = plan(1);
        changed.steps[0].id = id.into();
        assert!(changed.validate().is_err(), "{id}");
    }
    for (lines, valid) in [(15, true), (16, true), (17, false)] {
        let mut changed = plan(1);
        changed.next = vec!["x".into(); lines];
        assert_eq!(changed.validate().is_ok(), valid, "{lines}");
    }
}

#[test]
fn the_largest_plan_fits_into_a_reply_with_every_name_whole() {
    let mut largest = plan(SETUP_STEPS_MAX);
    for step in &mut largest.steps {
        step.name = "n".repeat(SETUP_NAME_CHARS_MAX);
        // A control character takes six bytes in JSON.
        step.detail = "\u{1}".repeat(SETUP_DETAIL_CHARS_MAX);
    }
    largest.validate().unwrap();
    let fitted = largest.clone().fitted();
    let reply = NodeProviderResponse::SetupPlan {
        id: u64::MAX,
        plan: fitted.clone(),
    };
    reply.validate().unwrap();
    encode_rpc_line(&reply).unwrap();
    for (before, after) in largest.steps.iter().zip(&fitted.steps) {
        assert_eq!((&before.id, &before.name), (&after.id, &after.name));
        assert!(after.detail.ends_with('…') && after.detail.len() < before.detail.len());
    }
    assert_eq!(plan(3).fitted(), plan(3), "a plan that fits is not changed");
}

#[test]
fn an_outcome_is_cut_and_a_step_that_was_asked_for_has_begun() {
    for (length, kept) in [(511, 511), (512, 512), (513, 512)] {
        let reason = Some("ä".repeat(length));
        let outcome = SetupStepOutcome::new("node-role", SetupStepState::Failed, reason);
        let detail = outcome.detail.as_ref().unwrap();
        assert_eq!(detail.chars().count(), kept);
        assert_eq!(detail.ends_with('…'), length > 512, "{length}");
        outcome.validate_reply().unwrap();
    }
    let never = SetupStepOutcome::new("node-role", SetupStepState::NotStarted, None);
    assert!(never.validate_reply().is_err());
    let unnamed = SetupStepOutcome::new("Node", SetupStepState::Done, None);
    assert!(unnamed.validate_reply().is_err());
}

#[test]
fn the_messages_have_the_shape_of_the_schema() {
    let protocol = || NODE_PROVIDER_PROTOCOL.to_owned();
    let asked = NodeProviderRequest::SetupPlan {
        id: 1,
        protocol: protocol(),
        spec: SetupSpec::setup(None, Vec::new()),
        provider_config: json!({}),
    };
    asked.validate().unwrap();
    let sent = serde_json::to_value(&asked).unwrap();
    // Fields that are not set are left out.
    let expected = json!({
        "kind": "setup-plan", "id": 1, "protocol": "node-provider/v1", "provider_config": {},
        "spec": {
            "direction": "setup", "backends": [], "spaces": [], "space_access": [],
            "release_artifacts": [], "delete_enrollment_key": false,
        },
    });
    assert_eq!(sent, expected);
    let line = encode_rpc_line(&asked).unwrap();
    assert_eq!(
        decode_rpc_line::<NodeProviderRequest>(&line).unwrap(),
        asked
    );

    let step = |step: &str| NodeProviderRequest::SetupStep {
        id: 2,
        protocol: protocol(),
        step: step.into(),
    };
    let sent = serde_json::to_value(step("node-role")).unwrap();
    assert_eq!(sent["kind"], "setup-step");
    assert_eq!(sent["step"], "node-role");
    step("node-role").validate().unwrap();
    assert!(step("Node role").validate().is_err());

    let answer = r#"{"id":2,"kind":"setup-step","outcome":{"id":"node-role","state":"done"}}"#;
    let answer: NodeProviderResponse = decode_rpc_line(answer).unwrap();
    answer.validate().unwrap();
    let code = serde_json::to_value(ProviderErrorCode::Conflict).unwrap();
    assert_eq!(code, "conflict");
}

#[test]
fn an_action_has_the_name_that_it_has_on_the_wire() {
    for (action, name, changes) in [
        (SetupAction::Create, "create", true),
        (SetupAction::Update, "update", true),
        (SetupAction::Keep, "keep", false),
        (SetupAction::Delete, "delete", true),
        (SetupAction::Conflict, "conflict", false),
    ] {
        assert_eq!(action.as_str(), name);
        assert_eq!(serde_json::to_value(action).unwrap(), name);
        assert_eq!(action.changes(), changes, "{name}");
    }
}

/// A valid plan that takes `bytes` as JSON.
fn plan_of(bytes: usize) -> SetupPlan {
    let size = |plan: &SetupPlan| serde_json::to_vec(plan).unwrap().len();
    let mut sized = plan(SETUP_STEPS_MAX);
    for at in 0..sized.steps.len() {
        sized.steps[at].detail.clear();
    }
    for at in 0..sized.steps.len() {
        // A control character takes six bytes, and one letter takes one.
        let missing = bytes - size(&sized);
        let wide = (missing / 6).min(SETUP_DETAIL_CHARS_MAX - 5);
        let narrow = (missing - 6 * wide).min(5);
        sized.steps[at].detail = "\u{1}".repeat(wide) + &"a".repeat(narrow);
    }
    assert_eq!(size(&sized), bytes);
    sized.validate().unwrap();
    sized
}

#[test]
fn a_plan_is_cut_once_its_reply_would_not_fit() {
    // The reply holds up to 256 bytes besides the plan.
    let max = FRAME_MAX - 256;
    for (bytes, is_cut) in [(max - 1, false), (max, false), (max + 1, true)] {
        let sized = plan_of(bytes);
        assert_eq!(sized.clone().fitted() != sized, is_cut, "{bytes}");
    }
}

#[test]
fn changes_and_conflicts_are_told_apart() {
    let mut mixed = plan(5);
    let actions = [
        SetupAction::Keep,
        SetupAction::Create,
        SetupAction::Conflict,
        SetupAction::Update,
        SetupAction::Delete,
    ];
    for (step, action) in mixed.steps.iter_mut().zip(actions) {
        step.action = action;
    }
    let changes: Vec<_> = mixed.changes().map(|step| step.action).collect();
    assert_eq!(changes, [actions[1], actions[3], actions[4]]);
    let conflicts: Vec<_> = mixed.conflicts().map(|step| step.action).collect();
    assert_eq!(conflicts, [SetupAction::Conflict]);
}

#[test]
fn a_bucket_and_prefix_are_read_from_one_word() {
    let access: SpaceAccess = "my-bucket/team/work".parse().unwrap();
    assert_eq!(
        (&*access.bucket, &*access.prefix),
        ("my-bucket", "team/work")
    );
    for wrong in [
        "my-bucket",
        "my-bucket/",
        "/work",
        "my-bucket//work",
        "my-bucket/work/",
        "",
    ] {
        assert!(wrong.parse::<SpaceAccess>().is_err(), "{wrong}");
    }
}
