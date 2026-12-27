use crate::{
    fake::{FakeAws, REGION},
    world::{is_write, key_arn, own_tags, Fault, World, ACCOUNT},
};
use kleya_node_aws::{
    config::AwsProviderConfig,
    enrollment::preflight,
    setup::{self, Prepared},
    AwsPluginError,
};
use node_core::{
    ProviderErrorCode, SetupAction, SetupDirection, SetupPlan, SetupSpec, SpaceAccess,
};
use serde_json::Value;
use std::fmt::Write as _;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

type Damage = fn(&mut World);

const NODE: &str = "kleya-node-eu-west-1";

/// Check that everything for `region` is there once and fits together.
#[track_caller]
pub fn check_complete(fake: &FakeAws, region: &str) {
    fake.with(|world| {
        assert!(world.unexpected.is_empty(), "{:?}", world.unexpected);
        let named = &world.aliases[region];
        let mut live = world.keys.iter().filter(|key| {
            key.region == region && key.tags == own_tags(region) && key.state != "PendingDeletion"
        });
        let key = live.next().expect("a key");
        assert_eq!((&key.id, key.state, key.rotates), (named, "Enabled", true));
        assert_eq!(live.next(), None, "a second key costs money");
        let name = format!("kleya-node-{region}");
        let role = &world.roles[&name];
        assert_eq!(role.tags, own_tags(region));
        assert!(role.trust.contains("ec2.amazonaws.com"));
        let policy: Value = serde_json::from_str(&role.policies["kleya-enroll"]).unwrap();
        assert_eq!(policy["Statement"][0]["Resource"], key_arn(region, named));
        assert_eq!(role.policies.len(), 1);
        let profile = &world.profiles[&name];
        assert_eq!(profile.roles, [name]);
        assert_eq!(profile.tags, own_tags(region));
    });
}

fn actions(plan: &SetupPlan) -> Vec<SetupAction> {
    plan.steps.iter().map(|step| step.action).collect()
}

/// An account in which a setup is complete.
pub async fn complete() -> FakeAws {
    let fake = FakeAws::default();
    fake.setup(REGION).await.unwrap();
    fake.with(|world| world.calls.clear());
    fake
}

#[tokio::test(start_paused = true)]
async fn an_empty_account_gets_everything_and_a_second_run_changes_nothing() {
    let fake = FakeAws::default();
    let plan = fake.setup(REGION).await.unwrap();
    assert_eq!(actions(&plan), [SetupAction::Create; 4]);
    assert_eq!(plan.scope, format!("{ACCOUNT}/{REGION}"));
    check_complete(&fake, REGION);
    let mut writes = String::new();
    fake.with(|world| {
        for (action, params) in world.calls.iter().filter(|(action, _)| is_write(action)) {
            writeln!(writes, "{action} {params:#}").unwrap();
        }
        world.calls.clear();
    });
    insta::assert_snapshot!("writes_of_a_setup", writes);

    let again = fake.setup(REGION).await.unwrap();
    assert_eq!(actions(&again), [SetupAction::Keep; 4]);
    assert_eq!(fake.with(|world| world.writes()), [] as [String; 0]);
}

#[tokio::test(start_paused = true)]
async fn each_region_has_its_own_resources() {
    let fake = FakeAws::default();
    let regions = [REGION, "us-east-1"];
    for region in regions {
        assert_eq!(
            actions(&fake.setup(region).await.unwrap()),
            [SetupAction::Create; 4]
        );
    }
    for region in regions {
        check_complete(&fake, region);
    }
    fake.with(|world| assert_eq!((world.keys.len(), world.roles.len()), (2, 2)));
}

/// Every call that a setup of an empty account makes to change something.
const WRITES: [&str; 7] = [
    "CreateKey",
    "EnableKeyRotation",
    "CreateAlias",
    "CreateRole",
    "PutRolePolicy",
    "CreateInstanceProfile",
    "AddRoleToInstanceProfile",
];

#[tokio::test(start_paused = true)]
async fn a_run_after_a_failure_at_any_step_completes() {
    let fake = FakeAws::default();
    fake.setup(REGION).await.unwrap();
    assert_eq!(fake.with(|world| world.writes()), WRITES);

    for refused in WRITES {
        let fake = FakeAws::default();
        let denied = Fault::Refused("AccessDeniedException");
        fake.with(|world| world.faults.insert(refused, [Some(denied)].into()));
        let err = fake.setup(REGION).await.unwrap_err();
        assert_eq!(err.code(), ProviderErrorCode::Provider, "{refused}");
        let text = err.sanitized_message();
        assert!(text.contains("AccessDenied"), "{refused}: {text}");
        match refused {
            "EnableKeyRotation" | "CreateAlias" => assert!(text.contains("key-1"), "{text}"),
            "AddRoleToInstanceProfile" => assert!(text.contains(NODE), "{text}"),
            _ => {}
        }
        let last = fake.with(|world| world.writes().pop());
        assert_eq!(last.as_deref(), Some(refused), "nothing follows a failure");
        fake.setup(REGION).await.unwrap();
        check_complete(&fake, REGION);
        fake.with(|world| assert_eq!(world.keys.len(), 1, "{refused}"));
    }
}

#[tokio::test(start_paused = true)]
async fn an_answer_that_is_lost_makes_nothing_twice() {
    for lost in WRITES {
        let fake = FakeAws::default();
        fake.with(|world| world.faults.insert(lost, [Some(Fault::Lost)].into()));
        let first = fake.setup(REGION).await;
        // A second key would cost money, so that call alone is not repeated.
        assert_eq!(first.is_err(), lost == "CreateKey", "{lost}: {first:?}");
        if let Err(err) = first {
            let text = err.sanitized_message();
            assert!(text.contains("the next setup uses it"), "{text}");
            fake.with(|world| assert_eq!(world.writes(), ["CreateKey"]));
            let plan = fake.setup(REGION).await.unwrap();
            assert_eq!(plan.steps[0].action, SetupAction::Update);
        }
        check_complete(&fake, REGION);
        fake.with(|world| assert_eq!(world.keys.len(), 1, "{lost}"));
    }
}

/// Damage a complete account, and check that a setup repairs it with just these calls.
async fn repairs(damage: impl FnOnce(&mut World), writes: &[&str]) {
    let fake = complete().await;
    fake.with(damage);
    fake.setup(REGION).await.unwrap();
    assert_eq!(fake.with(|world| world.writes()), writes);
    check_complete(&fake, REGION);
}

#[tokio::test(start_paused = true)]
async fn own_resources_are_brought_back_with_what_the_plan_shows() {
    repairs(|w| w.key("key-1").rotates = false, &["EnableKeyRotation"]).await;
    repairs(|w| w.key("key-1").state = "Disabled", &["EnableKey"]).await;
    let bring_back = ["CancelKeyDeletion", "EnableKey", "EnableKeyRotation"];
    repairs(|w| w.key("key-1").state = "PendingDeletion", &bring_back).await;
    repairs(|w| w.aliases.clear(), &["CreateAlias"]).await;
    let retrust = |w: &mut World| w.roles.get_mut(NODE).unwrap().trust = "{}".into();
    repairs(retrust, &["UpdateAssumeRolePolicy"]).await;
    let clear = |w: &mut World| w.roles.get_mut(NODE).unwrap().policies.clear();
    repairs(clear, &["PutRolePolicy"]).await;
    let empty = |w: &mut World| w.profiles.get_mut(NODE).unwrap().roles.clear();
    repairs(empty, &["AddRoleToInstanceProfile"]).await;
}

#[tokio::test(start_paused = true)]
async fn the_oldest_enabled_key_without_an_alias_is_used() {
    let fake = FakeAws::default();
    fake.with(|world| {
        world.add_key(REGION, own_tags("us-east-1"));
        let scheduled = world.add_key(REGION, own_tags(REGION));
        world.key(&scheduled).state = "PendingDeletion";
        let signing = world.add_key(REGION, own_tags(REGION));
        world.key(&signing).spec = "RSA_2048";
        world.add_key(REGION, own_tags(REGION));
        let hidden = world.add_key(REGION, own_tags(REGION));
        world.key(&hidden).readable = false;
    });
    fake.setup(REGION).await.unwrap();
    fake.with(|world| assert_eq!(world.aliases[REGION], "key-4"));
    let untouched = |id: &str| fake.with(|world| world.key(id).rotates);
    assert!(!["key-1", "key-2", "key-3", "key-5"]
        .into_iter()
        .any(untouched));
}

#[tokio::test(start_paused = true)]
async fn keys_that_cannot_be_read_are_left_alone_and_named() {
    let fake = FakeAws::default();
    fake.with(|world| {
        for _ in 0..3 {
            let id = world.add_key(REGION, own_tags(REGION));
            world.key(&id).readable = false;
        }
    });
    let plan = fake.setup(REGION).await.unwrap();
    assert!(plan.steps[0].detail.contains("3 keys"), "{plan:?}");
    fake.with(|world| assert_eq!(world.aliases[REGION], "key-4"));
}

/// Check that a plan has a conflict in the step `at`, and that no step of it can be carried out.
async fn conflicts(damage: impl FnOnce(&mut World), at: usize) {
    let fake = complete().await;
    // Something to do, so that a plan which ignored the conflict would show it.
    fake.with(|world| world.profiles.clear());
    fake.with(damage);
    let (prepared, plan) = fake.prepare(REGION).await.unwrap();
    assert_eq!(plan.steps[at].action, SetupAction::Conflict, "{plan:?}");
    for step in &plan.steps {
        let refused = prepared.step(&step.id, &CancellationToken::new()).await;
        assert_eq!(
            refused.unwrap_err().code(),
            ProviderErrorCode::ConfigInvalid
        );
    }
    assert_eq!(fake.with(|world| world.writes()), [] as [String; 0]);
}

#[tokio::test(start_paused = true)]
async fn nothing_changes_if_anything_is_not_kleyas() {
    conflicts(|w| w.key("key-1").tags.clear(), 0).await;
    conflicts(|w| w.key("key-1").state = "PendingImport", 0).await;
    conflicts(|w| w.key("key-1").spec = "RSA_2048", 0).await;
    conflicts(|w| w.roles.get_mut(NODE).unwrap().tags.clear(), 1).await;
    let tags = own_tags("us-east-1");
    conflicts(|w| w.roles.get_mut(NODE).unwrap().tags = tags, 1).await;
    let with = |tags, roles: &[&str]| {
        let roles = roles.iter().map(ToString::to_string).collect();
        let profile = crate::world::Profile { tags, roles };
        move |w: &mut World| {
            w.profiles.insert(NODE.into(), profile);
        }
    };
    conflicts(with(own_tags(REGION), &["other"]), 3).await;
    conflicts(with(crate::world::Tags::new(), &[]), 3).await;
}

#[tokio::test(start_paused = true)]
async fn a_resource_that_changed_since_the_plan_is_left_as_it_is() {
    let damages: [(&str, Damage); 4] = [
        ("enrollment-key", |w| {
            let id = w.add_key(REGION, crate::world::Tags::new());
            w.aliases.insert(REGION.into(), id);
        }),
        ("enrollment-key", |w| {
            w.add_key(REGION, own_tags(REGION));
        }),
        ("node-role", |w| {
            w.roles.insert(NODE.into(), crate::world::Role::default());
        }),
        ("node-profile", |w| {
            w.roles.insert(NODE.into(), crate::world::Role::default());
        }),
    ];
    for (step, damage) in damages {
        let fake = FakeAws::default();
        let (prepared, _) = fake.prepare(REGION).await.unwrap();
        fake.with(damage);
        let start = Instant::now();
        let err = prepared.step(step, &CancellationToken::new()).await;
        let err = err.unwrap_err();
        assert_eq!(err.code(), ProviderErrorCode::Conflict, "{step}: {err}");
        assert!(start.elapsed().is_zero(), "waiting cannot help");
        assert_eq!(fake.with(|world| world.writes()), [] as [String; 0]);
    }
}

#[tokio::test(start_paused = true)]
async fn a_step_that_somebody_else_has_done_is_done() {
    let fake = FakeAws::default();
    let (prepared, plan) = fake.prepare(REGION).await.unwrap();
    fake.setup(REGION).await.unwrap();
    fake.with(|world| world.calls.clear());
    for step in &plan.steps {
        let done = prepared.step(&step.id, &CancellationToken::new()).await;
        done.unwrap();
    }
    assert_eq!(fake.with(|world| world.writes()), [] as [String; 0]);
}

#[tokio::test(start_paused = true)]
async fn what_an_earlier_step_made_may_take_a_minute_to_show() {
    // The role is read every 2 s, and shows at the attempt after `misses` others.
    for (misses, shows) in [(1, true), (30, true), (31, false)] {
        let fake = FakeAws::default();
        let (prepared, _) = fake.prepare(REGION).await.unwrap();
        let cancel = CancellationToken::new();
        prepared.step("node-role", &cancel).await.unwrap();
        let unseen = vec![Some(Fault::Refused("NoSuchEntity")); misses];
        fake.with(|world| world.faults.insert("GetRole", unseen.into()));
        let done = prepared.step("node-profile", &cancel).await;
        assert_eq!(done.is_ok(), shows, "{misses}: {done:?}");
        if let Err(err) = done {
            assert_eq!(err.code(), ProviderErrorCode::Timeout, "{err}");
            assert!(err.to_string().contains("node-role"), "{err}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn calls_that_come_too_early_are_repeated() {
    let fake = FakeAws::default();
    fake.with(|world| {
        for (action, code) in [
            ("EnableKeyRotation", "NotFoundException"),
            ("CreateAlias", "KMSInvalidStateException"),
            ("PutRolePolicy", "NoSuchEntity"),
            ("AddRoleToInstanceProfile", "NoSuchEntity"),
        ] {
            let unseen = [Some(Fault::Refused(code)); 3];
            world.faults.insert(action, unseen.into());
        }
    });
    fake.setup(REGION).await.unwrap();
    check_complete(&fake, REGION);
}

#[tokio::test(start_paused = true)]
async fn an_interruption_ends_a_wait() {
    let fake = FakeAws::default();
    let (prepared, _) = fake.prepare(REGION).await.unwrap();
    let cancel = CancellationToken::new();
    let step = prepared.step("node-profile", &cancel);
    let (done, ()) = tokio::join!(step, async {
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        cancel.cancel();
    });
    assert_eq!(done.unwrap_err().code(), ProviderErrorCode::Cancelled);
    assert_eq!(fake.with(|world| world.writes()), [] as [String; 0]);
}

async fn refused(spec: &SetupSpec, cfg: &AwsProviderConfig) -> (String, Vec<String>) {
    let fake = FakeAws::default();
    let refused = setup::prepare(&fake.sdk(REGION), spec, cfg).await;
    let Err(AwsPluginError::ConfigInvalid(why)) = refused else {
        panic!("not refused: {refused:?}");
    };
    let calls = fake.with(|world| world.calls.clone());
    (why, calls.into_iter().map(|(action, _)| action).collect())
}

#[tokio::test(start_paused = true)]
async fn in_another_account_nothing_but_its_number_is_asked_for() {
    let pinned = AwsProviderConfig {
        account_id: Some("444455556666".into()),
        ..AwsProviderConfig::default()
    };
    let by_config = SetupSpec::setup(None, Vec::new());
    let by_option = SetupSpec::setup(pinned.account_id.clone(), Vec::new());
    let plain = AwsProviderConfig::default();
    for (spec, cfg) in [(&by_config, &pinned), (&by_option, &plain)] {
        let (why, calls) = refused(spec, cfg).await;
        assert!(
            why.contains(ACCOUNT) && why.contains("444455556666"),
            "{why}"
        );
        assert_eq!(calls, ["GetCallerIdentity"]);
    }
    let both = SetupSpec::setup(Some(ACCOUNT.into()), Vec::new());
    assert_eq!(refused(&both, &pinned).await.1, [] as [String; 0]);
    let malformed = SetupSpec::setup(Some("1234".into()), Vec::new());
    assert_eq!(refused(&malformed, &plain).await.1, [] as [String; 0]);
}

#[tokio::test(start_paused = true)]
async fn what_this_version_cannot_set_up_makes_no_call() {
    let plain = SetupSpec::setup(None, Vec::new());
    let mut teardown = plain.clone();
    teardown.direction = SetupDirection::Teardown;
    let mut space = plain.clone();
    space.spaces = vec!["work".into()];
    let mut access = plain.clone();
    access.space_access = vec![SpaceAccess {
        bucket: "bucket".into(),
        prefix: "work".into(),
    }];
    let mut region = plain.clone();
    region.space_region = Some(REGION.into());
    let mut backend = plain.clone();
    backend.backends = vec!["ec2".into(), "ecs".into()];
    for spec in [teardown, space, access, region, backend] {
        let (_, calls) = refused(&spec, &AwsProviderConfig::default()).await;
        assert_eq!(calls, [] as [String; 0], "{spec:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn what_cannot_be_read_stops_the_plan() {
    for action in [
        "GetCallerIdentity",
        "DescribeKey",
        "ListKeys",
        "GetRole",
        "GetInstanceProfile",
    ] {
        let fake = FakeAws::default();
        let denied = Fault::Refused("AccessDeniedException");
        fake.with(|world| world.faults.insert(action, [Some(denied)].into()));
        let err = fake.prepare(REGION).await.unwrap_err();
        assert_eq!(err.code(), ProviderErrorCode::Provider, "{action}");
    }
}

#[tokio::test(start_paused = true)]
async fn two_calls_of_iam_at_the_same_moment_are_no_failure() {
    // IAM refuses both or one of two calls that make the same thing at once.
    for action in ["CreateRole", "CreateInstanceProfile"] {
        let fake = FakeAws::default();
        let busy = [Some(Fault::Refused("ConcurrentModification")); 2];
        fake.with(|world| world.faults.insert(action, busy.into()));
        fake.setup(REGION).await.unwrap();
        check_complete(&fake, REGION);
    }
}

#[tokio::test(start_paused = true)]
async fn a_new_key_may_take_a_minute_to_show_its_tags_and_rotation() {
    for (action, misses, shows) in [
        ("ListResourceTags", 1, true),
        ("ListResourceTags", 30, true),
        ("ListResourceTags", 31, false),
        ("GetKeyRotationStatus", 30, true),
    ] {
        let fake = FakeAws::default();
        let (prepared, _) = fake.prepare(REGION).await.unwrap();
        let cancel = CancellationToken::new();
        prepared.step("enrollment-key", &cancel).await.unwrap();
        let unseen = vec![Some(Fault::Refused("NotFoundException")); misses];
        fake.with(|world| world.faults.insert(action, unseen.into()));
        let done = prepared.step("node-role", &cancel).await;
        assert_eq!(done.is_ok(), shows, "{action} {misses}: {done:?}");
        if let Err(err) = done {
            assert_eq!(err.code(), ProviderErrorCode::Timeout, "{err}");
        }
        fake.with(|world| assert_eq!(world.keys.len(), 1));
    }
}

#[tokio::test(start_paused = true)]
async fn the_alias_on_another_key_does_not_finish_the_step_for_this_one() {
    // The policy names key-1, so the plan keeps it. With key-2 no Node could open its secret.
    let fake = complete().await;
    fake.with(|world| world.aliases.clear());
    let (prepared, plan) = fake.prepare(REGION).await.unwrap();
    assert_eq!(plan.steps[0].action, SetupAction::Update);
    assert_eq!(plan.steps[2].action, SetupAction::Keep);
    fake.with(|world| {
        let other = world.add_key(REGION, own_tags(REGION));
        world.key(&other).rotates = true;
        world.aliases.insert(REGION.into(), other);
    });
    let cancel = CancellationToken::new();
    let err = prepared.step("enrollment-key", &cancel).await.unwrap_err();
    assert_eq!(err.code(), ProviderErrorCode::Conflict, "{err}");
    // The next plan shows what is left.
    fake.with(|world| world.key("key-1").state = "PendingDeletion");
    let plan = fake.setup(REGION).await.unwrap();
    assert_eq!(plan.steps[2].action, SetupAction::Update);
    check_complete(&fake, REGION);
}

#[tokio::test(start_paused = true)]
async fn the_commands_of_a_conflict_name_the_profile() {
    let fake = complete().await;
    fake.with(|world| {
        world.key("key-1").tags.clear();
        world.roles.get_mut(NODE).unwrap().tags.clear();
        world.profiles.get_mut(NODE).unwrap().tags.clear();
    });
    for (profile, option) in [
        (Some("lab"), " --profile lab"),
        (Some("my lab"), " --profile 'my lab'"),
        (None, ""),
    ] {
        let cfg = AwsProviderConfig {
            region: REGION.into(),
            profile: profile.map(ToOwned::to_owned),
            ..AwsProviderConfig::default()
        };
        let spec = SetupSpec::setup(None, Vec::new());
        let planned = setup::prepare(&fake.sdk(REGION), &spec, &cfg).await;
        let (_, plan) = planned.unwrap();
        for (step, command) in [
            (0, "aws kms tag-resource"),
            (1, "aws iam tag-role"),
            (3, "aws iam tag-instance-profile"),
        ] {
            let detail = &plan.steps[step].detail;
            assert!(
                detail.contains(&format!("{command}{option} --")),
                "{detail}"
            );
        }
        let err = preflight(&fake.sdk(REGION), &cfg).await.unwrap_err();
        let command = format!("kleya node provider setup aws --region {REGION}{option}. ");
        let text = err.sanitized_message();
        assert!(text.contains(&command), "{text}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_spare_key_that_cannot_be_given_up_is_named_with_the_command() {
    let fake = FakeAws::default();
    let cfg = AwsProviderConfig {
        region: REGION.into(),
        profile: Some("lab".into()),
        ..AwsProviderConfig::default()
    };
    let spec = SetupSpec::setup(None, Vec::new());
    let planned = setup::prepare(&fake.sdk(REGION), &spec, &cfg).await;
    let (prepared, _) = planned.unwrap();
    fake.with(|world| {
        // Another setup is faster after this one has seen that there is no alias.
        let other = world.add_key(REGION, own_tags(REGION));
        world.key(&other).readable = false;
        let taken = Some(Fault::Refused("AlreadyExistsException"));
        world.faults.insert("CreateAlias", [taken].into());
        let denied = Some(Fault::Refused("AccessDeniedException"));
        world.faults.insert("ScheduleKeyDeletion", [denied].into());
        // Not there when the step starts, and there once the alias is refused.
        let unseen = Some(Fault::Refused("NotFoundException"));
        world.faults.insert("DescribeKey", [unseen].into());
        world.aliases.insert(REGION.into(), other);
    });
    let cancel = CancellationToken::new();
    let err = prepared.step("enrollment-key", &cancel).await.unwrap_err();
    let text = err.sanitized_message();
    let command = "aws kms schedule-key-deletion --profile lab --region eu-west-1 --key-id key-2 \
                   --pending-window-in-days 30";
    assert!(text.contains(command), "{text}");
    assert!(text.contains("costs money"), "{text}");
}

/// A setup that finds the alias taken by another one after it has made `key-2`.
async fn beaten(fault: &'static str, faults: Vec<Option<Fault>>) -> (FakeAws, Prepared) {
    let fake = FakeAws::default();
    let (prepared, _) = fake.prepare(REGION).await.unwrap();
    fake.with(|world| {
        let other = world.add_key(REGION, own_tags(REGION));
        world.key(&other).rotates = true;
        // Not there when the step starts, and there once the alias is refused.
        let unseen = Some(Fault::Refused("NotFoundException"));
        world.faults.insert("DescribeKey", [unseen].into());
        world.faults.insert("ListResourceTags", [unseen].into());
        world.aliases.insert(REGION.into(), other);
        world.faults.insert(fault, faults.into());
    });
    (fake, prepared)
}

#[tokio::test(start_paused = true)]
async fn a_spare_key_is_given_up_although_the_answer_is_lost_or_kms_is_late() {
    let unseen = Some(Fault::Refused("NotFoundException"));
    for faults in [vec![Some(Fault::Lost)], vec![unseen; 3]] {
        let (fake, prepared) = beaten("ScheduleKeyDeletion", faults.clone()).await;
        let cancel = CancellationToken::new();
        let done = prepared.step("enrollment-key", &cancel).await;
        assert!(done.is_ok(), "{faults:?}: {done:?}");
        fake.with(|world| {
            assert_eq!(world.key("key-2").state, "PendingDeletion");
            assert_eq!(world.aliases[REGION], "key-1");
            assert_eq!(world.key("key-1").state, "Enabled");
            assert_eq!(world.keys.len(), 2);
        });
    }
}

#[tokio::test(start_paused = true)]
async fn a_spare_key_that_is_in_another_state_is_not_taken_for_given_up() {
    let invalid = Some(Fault::Refused("KMSInvalidStateException"));
    let (fake, prepared) = beaten("ScheduleKeyDeletion", vec![invalid]).await;
    let cancel = CancellationToken::new();
    let err = prepared.step("enrollment-key", &cancel).await.unwrap_err();
    let text = err.sanitized_message();
    assert!(text.contains("--key-id key-2"), "{text}");
    fake.with(|world| assert_eq!(world.key("key-2").state, "Enabled"));
}

#[tokio::test(start_paused = true)]
async fn an_interrupted_step_names_its_key_and_when_that_is_a_spare_one() {
    let unseen = Some(Fault::Refused("NotFoundException"));
    for action in ["EnableKeyRotation", "ScheduleKeyDeletion"] {
        let (fake, prepared) = beaten(action, vec![unseen; 10]).await;
        let cancel = CancellationToken::new();
        let step = prepared.step("enrollment-key", &cancel);
        let (done, ()) = tokio::join!(step, async {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            cancel.cancel();
        });
        let err = done.unwrap_err();
        assert_eq!(err.code(), ProviderErrorCode::Cancelled, "{action}");
        let text = err.sanitized_message();
        let command = "aws kms schedule-key-deletion --region eu-west-1 --key-id key-2";
        assert!(text.contains(command), "{action}: {text}");
        fake.with(|world| assert_eq!(world.key("key-2").state, "Enabled"));
    }
}

#[tokio::test(start_paused = true)]
async fn calls_that_aws_throttles_are_repeated() {
    let fake = FakeAws::default();
    fake.setup(REGION).await.unwrap();
    let all = fake.with(|world| world.calls.clone());
    for (action, _) in all.iter().filter(|(action, _)| action != "CreateKey") {
        let fake = FakeAws::default();
        let action: &'static str = action.clone().leak();
        let busy = [Some(Fault::Refused("ThrottlingException")); 2];
        fake.with(|world| world.faults.insert(action, busy.into()));
        let done = fake.setup(REGION).await;
        assert!(done.is_ok(), "{action}: {done:?}");
        check_complete(&fake, REGION);
    }
}

#[tokio::test(start_paused = true)]
async fn after_a_race_no_second_key_is_made_while_kms_shows_none() {
    let fake = FakeAws::default();
    let (prepared, _) = fake.prepare(REGION).await.unwrap();
    fake.with(|world| {
        let other = world.add_key(REGION, own_tags(REGION));
        world.key(&other).rotates = true;
        world.aliases.insert(REGION.into(), other);
        // KMS shows the alias to the call after the race alone, and no tags in the first two
        // readings.
        let unseen = Some(Fault::Refused("NotFoundException"));
        let alias = [unseen, None, unseen];
        world.faults.insert("DescribeKey", alias.into());
        world.faults.insert("ListResourceTags", [unseen; 3].into());
    });
    let cancel = CancellationToken::new();
    prepared.step("enrollment-key", &cancel).await.unwrap();
    fake.with(|world| {
        assert_eq!(
            world.writes(),
            [
                "CreateKey",
                "EnableKeyRotation",
                "CreateAlias",
                "ScheduleKeyDeletion"
            ]
        );
        assert_eq!(world.keys.len(), 2, "one of the other setup, and the spare");
    });
}
