//! The bucket for Spaces, and the access of the Nodes to it.

use crate::{
    buckets::{inner, tagging, Bucket, MINIMUM},
    fake::{FakeAws, Until, REGION},
    world::{is_write, own_tags, Fault, Tags, World, ACCOUNT},
};
use kleya_node_aws::AwsPluginError;
use node_core::{ProviderErrorCode, SetupAction, SetupPlan, SetupSpec, SpaceAccess};
use serde_json::Value;
use std::fmt::Write as _;
use tokio_util::sync::CancellationToken;

const NODE: &str = "kleya-node-eu-west-1";
const OTHER: &str = "444455556666";

fn space(name: &str, region: Option<&str>) -> SetupSpec {
    let mut spec = SetupSpec::setup(None, Vec::new());
    spec.spaces = vec![name.into()];
    spec.space_region = region.map(ToOwned::to_owned);
    spec
}

fn access(bucket: &str, prefix: &str) -> SetupSpec {
    let mut spec = SetupSpec::setup(None, Vec::new());
    let (bucket, prefix) = (bucket.into(), prefix.into());
    spec.space_access = vec![SpaceAccess { bucket, prefix }];
    spec
}

/// The step for the bucket in a plan.
fn bucket_step(plan: &SetupPlan) -> &node_core::SetupStep {
    plan.steps.iter().find(|s| s.id == "space-bucket").unwrap()
}

fn bucket_name(world: &World) -> String {
    let mut names = world.buckets.all.keys();
    let name = names.find(|name| name.starts_with("kleya-spaces-eu-west-1-"));
    name.expect("the bucket of the setup").clone()
}

fn own_bucket(world: &mut World) -> &mut Bucket {
    let name = bucket_name(world);
    world.buckets.all.get_mut(&name).unwrap()
}

/// Check that the bucket is there as specified, and that the role reaches `prefix` in it.
#[track_caller]
fn check_space(fake: &FakeAws, region: &str, prefix: &str) {
    fake.with(|world| {
        assert!(world.unexpected.is_empty(), "{:?}", world.unexpected);
        let name = bucket_name(world);
        let bucket = &world.buckets.all[&name];
        assert_eq!(
            (bucket.owner.as_str(), bucket.region.as_str()),
            (ACCOUNT, region)
        );
        let setting = |word: &str| bucket.settings[word].as_str();
        assert_eq!(setting("publicAccessBlock").matches("true").count(), 4);
        assert!(setting("ownershipControls").contains("BucketOwnerEnforced"));
        assert!(setting("encryption").contains("AES256"));
        assert_eq!(inner(setting("versioning"), "Status"), Some("Enabled"));
        let lifecycle = setting("lifecycle");
        assert_eq!(inner(lifecycle, "DaysAfterInitiation"), Some("7"));
        assert_eq!(inner(lifecycle, "NoncurrentDays"), Some("14"));
        assert!(!lifecycle.contains("<Days>") && !lifecycle.contains("<Date>"));
        let policy: Value = serde_json::from_str(setting("policy")).unwrap();
        assert_eq!(policy["Statement"][0]["Effect"], "Deny");
        for (key, value) in own_tags(REGION) {
            let tag = format!("<Key>{key}</Key><Value>{value}</Value>");
            assert!(setting("tagging").contains(&tag), "{tag}");
        }
        let objects = format!("arn:aws:s3:::{name}/{prefix}/*");
        let mut policies = world.roles[NODE].policies.values();
        assert!(policies.any(|policy| policy.contains(&objects)));
    });
}

#[tokio::test(start_paused = true)]
async fn a_space_gets_a_bucket_and_access_to_its_own_prefix_alone() {
    let fake = FakeAws::default();
    fake.setup(REGION).await.unwrap();
    fake.with(|world| world.calls.clear());
    let plan = fake.setup_for(REGION, &space("work", None)).await.unwrap();
    check_space(&fake, REGION, "work");
    let init = format!(
        "  kleya space init work --bucket {} --prefix work --region eu-west-1",
        fake.with(|world| bucket_name(world))
    );
    assert!(plan.next.contains(&init), "{:?}", plan.next);
    let mut writes = String::new();
    fake.with(|world| {
        for (action, params) in world.calls.iter().filter(|(action, _)| is_write(action)) {
            writeln!(writes, "{action} {params:#}").unwrap();
        }
        world.calls.clear();
    });
    insta::assert_snapshot!("writes_for_a_space", writes);

    let again = fake.setup_for(REGION, &space("work", None)).await.unwrap();
    assert!(
        again.steps.iter().all(|s| s.action == SetupAction::Keep),
        "{again:?}"
    );
    // Another Space shares the bucket and leaves the first alone.
    let more = fake.setup_for(REGION, &space("play", None)).await.unwrap();
    assert_eq!(more.changes().count(), 1);
    check_space(&fake, REGION, "work");
    check_space(&fake, REGION, "play");
    assert_eq!(fake.with(|world| world.writes()), ["PutRolePolicy"]);
}

#[tokio::test(start_paused = true)]
async fn the_bucket_can_lie_in_another_region_and_is_found_there() {
    for region in ["us-east-1", "eu-central-1"] {
        let fake = FakeAws::default();
        let there = space("work", Some(region));
        let plan = fake.setup_for(REGION, &there).await.unwrap();
        check_space(&fake, region, "work");
        assert!(plan.next.iter().any(|line| line.ends_with(region)));
        let again = fake.setup_for(REGION, &space("work", None)).await.unwrap();
        assert_eq!(again.changes().count(), 0, "{again:?}");
        assert!(again.next.iter().any(|line| line.ends_with(region)));
        let moved = space("work", Some("us-west-2"));
        let (_, plan) = fake.prepare_for(REGION, &moved).await.unwrap();
        assert_eq!(bucket_step(&plan).action, SetupAction::Conflict);
    }
}

/// Every call that a setup of a Space makes to change something, once EC2 is set up.
const WRITES: [&str; 5] = [
    "CreateBucket",
    "PutBucketPolicy",
    "PutBucketVersioning",
    "PutBucketLifecycleConfiguration",
    "PutRolePolicy",
];

#[tokio::test(start_paused = true)]
async fn a_failure_or_a_lost_answer_at_any_step_leaves_a_run_that_completes() {
    for fault in [Fault::Refused("AccessDenied"), Fault::Lost] {
        for action in WRITES {
            let fake = FakeAws::default();
            fake.setup(REGION).await.unwrap();
            fake.with(|world| {
                world.calls.clear();
                world.faults.insert(action, [Some(fault)].into());
            });
            let first = fake.setup_for(REGION, &space("work", None)).await;
            assert_eq!(first.is_err(), fault != Fault::Lost, "{action}: {first:?}");
            if let Err(err) = first {
                assert_eq!(err.code(), ProviderErrorCode::Provider, "{action}");
                let last = fake.with(|world| world.writes().pop());
                assert_eq!(last.as_deref(), Some(action), "nothing follows a failure");
                let text = err.sanitized_message();
                let named = text.contains("the bucket kleya-spaces-eu-west-1-");
                assert_eq!(named, action.starts_with("PutBucket"), "{text}");
                fake.setup_for(REGION, &space("work", None)).await.unwrap();
            }
            check_space(&fake, REGION, "work");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn only_what_differs_is_written() {
    let damages: [(&str, &str); 6] = [
        ("publicAccessBlock", "PutPublicAccessBlock"),
        ("ownershipControls", "PutBucketOwnershipControls"),
        ("policy", "PutBucketPolicy"),
        ("encryption", "PutBucketEncryption"),
        ("versioning", "PutBucketVersioning"),
        ("lifecycle", "PutBucketLifecycleConfiguration"),
    ];
    for (setting, write) in damages {
        let fake = FakeAws::default();
        fake.setup_for(REGION, &space("work", None)).await.unwrap();
        fake.with(|world| {
            own_bucket(world).settings.remove(setting);
            world.calls.clear();
        });
        fake.setup_for(REGION, &space("work", None)).await.unwrap();
        assert_eq!(fake.with(|world| world.writes()), [write]);
        check_space(&fake, REGION, "work");
    }
}

#[tokio::test(start_paused = true)]
async fn settings_of_others_survive_an_update() {
    let fake = FakeAws::default();
    fake.setup_for(REGION, &space("work", None)).await.unwrap();
    fake.with(|world| {
        let settings = &mut own_bucket(world).settings;
        settings.insert(
            "lifecycle",
            "<LifecycleConfiguration><Rule><ID>team</ID><Filter><Prefix>logs/</Prefix></Filter>\
             <Status>Enabled</Status><Expiration><Days>30</Days></Expiration></Rule>\
             </LifecycleConfiguration>"
                .into(),
        );
        settings.insert("policy", r#"{"Statement":{"Sid":"Audit"}}"#.into());
        let kms = settings["encryption"].replace("AES256", "aws:kms");
        settings.insert("encryption", kms);
        world.calls.clear();
    });
    fake.setup_for(REGION, &space("work", None)).await.unwrap();
    fake.with(|world| {
        let mut calls = world.calls.iter();
        let rules = calls.find(|(action, _)| action == "PutBucketLifecycleConfiguration");
        assert_eq!(
            rules.unwrap().1["Minimum"],
            MINIMUM,
            "it is written as a whole"
        );
        let settings = &own_bucket(world).settings;
        assert!(
            settings["lifecycle"].contains("<ID>team</ID>"),
            "{settings:?}"
        );
        assert!(settings["lifecycle"].contains("<NoncurrentDays>14<"));
        assert!(settings["policy"].contains("Audit") && settings["policy"].contains("Deny"));
        assert!(settings["encryption"].contains("AES256"), "{settings:?}");
        // The key of the default goes with its kind, and the blocked kinds stay.
        assert!(settings["encryption"].contains("SSE-C"), "{settings:?}");
    });
}

/// Check that a bucket under the name of the setup is a conflict, and stays as it is.
async fn conflicts(owner: &str, tags: Option<Tags>, part: &str) {
    let fake = FakeAws::default();
    let (_, plan) = fake
        .prepare_for(REGION, &space("work", None))
        .await
        .unwrap();
    let name = bucket_step(&plan).name.clone();
    let mut bucket = Bucket::new(owner, REGION);
    if let Some(tags) = &tags {
        bucket.settings.insert("tagging", tagging(tags));
    }
    fake.with(|world| world.buckets.all.insert(name.clone(), bucket.clone()));
    let (prepared, plan) = fake
        .prepare_for(REGION, &space("work", None))
        .await
        .unwrap();
    let step = bucket_step(&plan);
    assert_eq!(step.action, SetupAction::Conflict, "{step:?}");
    assert!(step.detail.contains(part), "{}", step.detail);
    for step in &plan.steps {
        let refused = prepared.step(&step.id, &CancellationToken::new()).await;
        assert_eq!(
            refused.unwrap_err().code(),
            ProviderErrorCode::ConfigInvalid
        );
    }
    fake.with(|world| {
        assert_eq!(world.writes(), [] as [String; 0]);
        assert_eq!(world.buckets.all[&name], bucket);
    });
}

#[tokio::test(start_paused = true)]
async fn a_bucket_that_is_not_kleyas_is_never_taken_over() {
    conflicts(OTHER, None, "another account").await;
    // Whoever prepares a bucket of that name can also give it the tags.
    conflicts(OTHER, Some(own_tags(REGION)), "another account").await;
    conflicts(ACCOUNT, None, "aws s3control tag-resource").await;
    conflicts(ACCOUNT, Some(own_tags("us-east-1")), "us-east-1").await;
}

#[tokio::test(start_paused = true)]
async fn a_name_that_is_taken_after_the_plan_gets_no_access() {
    for owner in [OTHER, ACCOUNT] {
        let fake = FakeAws::default();
        fake.setup(REGION).await.unwrap();
        let (prepared, plan) = fake
            .prepare_for(REGION, &space("work", None))
            .await
            .unwrap();
        let name = bucket_step(&plan).name.clone();
        let taken = Bucket::new(owner, REGION);
        fake.with(|world| {
            world.calls.clear();
            world.buckets.all.insert(name.clone(), taken.clone());
        });
        for step in plan.changes() {
            let refused = prepared.step(&step.id, &CancellationToken::new()).await;
            let err = refused.unwrap_err();
            assert_eq!(
                err.code(),
                ProviderErrorCode::Conflict,
                "{}: {err}",
                step.id
            );
        }
        fake.with(|world| {
            assert_eq!(world.writes(), [] as [String; 0]);
            assert_eq!(world.buckets.all[&name], taken);
        });
    }
    // The other account is faster than the call.
    let fake = FakeAws::default();
    let (prepared, _) = fake
        .prepare_for(REGION, &space("work", None))
        .await
        .unwrap();
    let taken = Some(Fault::Refused("BucketAlreadyExists"));
    fake.with(|world| world.faults.insert("CreateBucket", [taken].into()));
    let refused = prepared
        .step("space-bucket", &CancellationToken::new())
        .await;
    assert_eq!(refused.unwrap_err().code(), ProviderErrorCode::Conflict);
}

#[tokio::test(start_paused = true)]
async fn access_to_a_bucket_from_elsewhere_changes_nothing_in_it() {
    let versioned = "<VersioningConfiguration><Status>Enabled</Status></VersioningConfiguration>";
    for (owner, versioning, part) in [
        (ACCOUNT, Some(versioned), "bucket-of-mine/team/work/"),
        (ACCOUNT, None, "Versioning is off"),
        (OTHER, None, "check that it is yours"),
    ] {
        let fake = FakeAws::default();
        let mut bucket = Bucket::new(owner, "us-east-1");
        if let Some(versioning) = versioning {
            bucket.settings.insert("versioning", versioning.into());
        }
        let name = "bucket-of-mine";
        fake.with(|world| world.buckets.all.insert(name.into(), bucket.clone()));
        let wanted = access(name, "team/work");
        let plan = fake.setup_for(REGION, &wanted).await.unwrap();
        let step = plan.steps.last().unwrap();
        assert!(step.detail.contains(part), "{}", step.detail);
        fake.with(|world| {
            assert_eq!(world.buckets.all[name], bucket);
            assert_eq!(world.buckets.all.len(), 1, "no bucket of a setup");
            let policies = &world.roles[NODE].policies;
            let all: String = policies.values().cloned().collect();
            assert!(
                all.contains("arn:aws:s3:::bucket-of-mine/team/work/*"),
                "{all}"
            );
        });
    }
    let fake = FakeAws::default();
    let (_, plan) = fake
        .prepare_for(REGION, &access("nobodys", "work"))
        .await
        .unwrap();
    assert_eq!(plan.steps[4].action, SetupAction::Conflict, "{plan:?}");
}

#[tokio::test(start_paused = true)]
async fn what_cannot_be_read_stops_the_plan() {
    for action in [
        "ListRolePolicies",
        "GetRolePolicy",
        "GetBucketTagging",
        "GetPublicAccessBlock",
        "GetBucketOwnershipControls",
        "GetBucketEncryption",
        "GetBucketLifecycleConfiguration",
        "GetBucketPolicy",
        "GetBucketVersioning",
    ] {
        let fake = FakeAws::default();
        fake.setup_for(REGION, &space("work", None)).await.unwrap();
        let denied = Some(Fault::Refused("AccessDenied"));
        fake.with(|world| world.faults.insert(action, [denied].into()));
        let refused = fake.prepare_for(REGION, &space("work", None)).await;
        let err = refused.unwrap_err();
        assert_eq!(err.code(), ProviderErrorCode::Provider, "{action}");
        assert!(
            err.sanitized_message().contains("cannot"),
            "{action}: {err}"
        );
    }
    // An answer that is neither yes nor no about the bucket itself.
    let fake = FakeAws::default();
    let expired = Some(Fault::Refused("ExpiredToken"));
    fake.with(|world| world.faults.insert("HeadBucket", [expired].into()));
    let refused = fake.prepare_for(REGION, &space("work", None)).await;
    assert_eq!(refused.unwrap_err().code(), ProviderErrorCode::Provider);
}

#[tokio::test(start_paused = true)]
async fn calls_that_come_too_early_or_at_once_are_repeated() {
    let fake = FakeAws::default();
    let busy = Some(Fault::Refused("OperationAborted"));
    let unseen = Some(Fault::Refused("NoSuchBucket"));
    fake.with(|world| {
        world.faults.insert("CreateBucket", [busy; 2].into());
        // The bucket does not show at first after it was made: two readings are for the plan
        // and the step.
        let late = [None, None, None, None, unseen, unseen];
        world.faults.insert("HeadBucket", late.into());
        world.faults.insert("GetBucketTagging", [unseen; 2].into());
        world
            .faults
            .insert("PutBucketPolicy", [unseen, busy].into());
        world.faults.insert("PutBucketVersioning", [busy; 3].into());
    });
    fake.setup_for(REGION, &space("work", None)).await.unwrap();
    check_space(&fake, REGION, "work");
}

#[tokio::test(start_paused = true)]
async fn two_operators_at_once_make_one_bucket() {
    let mut calls = 0;
    loop {
        let fake = FakeAws::default();
        fake.setup(REGION).await.unwrap();
        fake.with(|world| world.calls.clear());
        fake.take_turns(&[
            ("a", Until::Calls(calls)),
            ("b", Until::End),
            ("a", Until::End),
        ]);
        let run = |who, name| {
            let fake = fake.run(who);
            async move {
                let done = fake.setup_for(REGION, &space(name, None)).await;
                fake.end();
                done
            }
        };
        let (a, b) = Box::pin(async { tokio::join!(run("a", "work"), run("b", "play")) }).await;
        for done in [&a, &b] {
            assert!(done.is_ok(), "a paused after {calls} calls: {done:?}");
        }
        check_space(&fake, REGION, "work");
        check_space(&fake, REGION, "play");
        let own = fake.with(|world| world.calls.len());
        if calls >= own / 2 + 2 {
            break;
        }
        calls += 1;
    }
    assert!(calls > 20, "{calls}");
}

async fn refused(spec: &SetupSpec) -> (String, usize) {
    let fake = FakeAws::default();
    let refused = fake.prepare_for(REGION, spec).await;
    let Err(AwsPluginError::ConfigInvalid(why)) = refused else {
        panic!("not refused: {refused:?}");
    };
    (why, fake.with(|world| world.calls.len()))
}

#[tokio::test(start_paused = true)]
async fn what_makes_no_sense_makes_no_call() {
    let mut alone = space("work", Some("us-east-1"));
    alone.spaces.clear();
    let mut directory = access("fast--use1-az4--x-s3", "work");
    assert!(refused(&alone).await.0.contains("--space NAME"));
    assert!(refused(&directory).await.0.contains("directory"));
    directory.space_access[0].bucket = "fast--use1-az4--xa-s3".into();
    for spec in [alone, directory, space("work", Some("evil.example/"))] {
        assert_eq!(refused(&spec).await.1, 0, "{spec:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn too_many_spaces_change_nothing() {
    let fake = FakeAws::default();
    let mut all = space("s0", None);
    all.spaces = (0..16).map(|at| format!("s{at}")).collect();
    let plan = fake.setup_for(REGION, &all).await.unwrap();
    assert!(plan.next.len() <= node_core::SETUP_NEXT_MAX);
    assert!(plan.next.iter().any(|line| line.contains("init NAME")));
    fake.with(|world| world.calls.clear());
    let refused = fake.setup_for(REGION, &space("s16", None)).await;
    let Err(AwsPluginError::ConfigInvalid(why)) = refused else {
        panic!("not refused: {refused:?}");
    };
    assert!(why.contains("17 Spaces"), "{why}");
    assert_eq!(fake.with(|world| world.writes()), [] as [String; 0]);
}

#[tokio::test(start_paused = true)]
async fn versioning_that_may_not_be_read_is_said_and_any_other_failure_stops_the_plan() {
    let fake = FakeAws::default();
    let mine = Bucket::new(ACCOUNT, REGION);
    fake.with(|world| world.buckets.all.insert("mine".into(), mine));
    for (code, planned) in [("AccessDenied", true), ("ExpiredToken", false)] {
        let refused = Some(Fault::Refused(code));
        fake.with(|world| world.faults.insert("GetBucketVersioning", [refused].into()));
        let plan = fake.prepare_for(REGION, &access("mine", "work")).await;
        assert_eq!(plan.is_ok(), planned, "{code}");
        if let Ok((_, plan)) = plan {
            let detail = &plan.steps.last().unwrap().detail;
            assert!(detail.contains("has versioning on"), "{detail}");
        }
    }
}

/// S3 refuses the second of two missing settings for a moment. The first is written by then.
#[tokio::test(start_paused = true)]
async fn an_update_goes_on_after_s3_was_busy_part_way() {
    let fake = FakeAws::default();
    fake.setup_for(REGION, &space("work", None)).await.unwrap();
    fake.with(|world| {
        let settings = &mut own_bucket(world).settings;
        settings.remove("policy");
        settings.remove("versioning");
        world.calls.clear();
        let busy = Some(Fault::Refused("OperationAborted"));
        world.faults.insert("PutBucketVersioning", [busy].into());
    });
    fake.setup_for(REGION, &space("work", None)).await.unwrap();
    check_space(&fake, REGION, "work");
    let writes = fake.with(|world| world.writes());
    let versioning = "PutBucketVersioning";
    assert_eq!(writes, ["PutBucketPolicy", versioning, versioning]);
}

/// Another setup, or an administrator, has done a part of what was shown.
#[tokio::test(start_paused = true)]
async fn an_update_does_what_is_left_and_nothing_that_was_not_shown() {
    for (also_wrong, allowed) in [(None, true), (Some("encryption"), false)] {
        let fake = FakeAws::default();
        fake.setup_for(REGION, &space("work", None)).await.unwrap();
        let whole = fake.with(|world| {
            let settings = &mut own_bucket(world).settings;
            settings.remove("versioning");
            settings.remove("policy").unwrap()
        });
        let wanted = space("work", None);
        let (prepared, _) = fake.prepare_for(REGION, &wanted).await.unwrap();
        fake.with(|world| {
            let settings = &mut own_bucket(world).settings;
            settings.insert("policy", whole);
            if let Some(setting) = also_wrong {
                settings.remove(setting);
            }
            world.calls.clear();
        });
        let done = prepared
            .step("space-bucket", &CancellationToken::new())
            .await;
        assert_eq!(done.is_ok(), allowed, "{also_wrong:?}: {done:?}");
        let expected: &[&str] = if allowed {
            &["PutBucketVersioning"]
        } else {
            &[]
        };
        assert_eq!(fake.with(|world| world.writes()), expected);
    }
}

#[tokio::test(start_paused = true)]
async fn a_bucket_from_elsewhere_that_changed_hands_after_the_plan_gets_no_access() {
    let fake = FakeAws::default();
    let mut mine = Bucket::new(ACCOUNT, REGION);
    let versioned = "<VersioningConfiguration><Status>Enabled</Status></VersioningConfiguration>";
    mine.settings.insert("versioning", versioned.into());
    let name = "bucket-of-mine";
    fake.with(|world| world.buckets.all.insert(name.into(), mine));
    fake.setup(REGION).await.unwrap();
    let wanted = access(name, "work");
    let (prepared, plan) = fake.prepare_for(REGION, &wanted).await.unwrap();
    fake.with(|world| {
        world.calls.clear();
        let theirs = Bucket::new(OTHER, REGION);
        world.buckets.all.insert(name.into(), theirs);
    });
    let id = &plan.steps.last().unwrap().id;
    let refused = prepared.step(id, &CancellationToken::new()).await;
    assert_eq!(refused.unwrap_err().code(), ProviderErrorCode::Conflict);
    assert_eq!(fake.with(|world| world.writes()), [] as [String; 0]);
}

/// S3 can answer `404` for what was just written until versioning is on everywhere.
#[tokio::test(start_paused = true)]
async fn the_next_step_names_the_wait_only_after_versioning_was_turned_on() {
    let fake = FakeAws::default();
    let wanted = space("work", None);
    let waits = |plan: &SetupPlan| plan.next.iter().any(|line| line.contains("15 minutes"));
    assert!(waits(&fake.setup_for(REGION, &wanted).await.unwrap()));
    assert!(!waits(&fake.setup_for(REGION, &wanted).await.unwrap()));
    fake.with(|world| own_bucket(world).settings.remove("versioning"));
    assert!(waits(&fake.setup_for(REGION, &wanted).await.unwrap()));
}
