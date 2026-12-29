use super::{super::plan as planner, *};
use crate::{identity::Identity, AwsPluginError};
use aws_sdk_s3::types::{NoncurrentVersionTransition, Tag, Transition};
use node_core::SETUP_DETAIL_CHARS_MAX;
use planner::{enroll_policy, trust_policy, KeyReading, KEY_ALIAS};

const KEY_ARN: &str = "arn:aws:kms:eu-west-1:111122223333:key/00000000-0000-0000-0000-000000000000";

type Damage = fn(&mut Bucket);

fn place_in(partition: &str, region: &str) -> Place {
    let identity = Identity {
        account: "111122223333".into(),
        partition: partition.into(),
        arn: format!("arn:{partition}:iam::111122223333:user/operator"),
    };
    Place::of(&identity, region, None)
}

fn place() -> Place {
    place_in("aws", "eu-west-1")
}

fn own_tags() -> Tags {
    let tags = ownership_tags("eu-west-1");
    tags.map(|(key, value)| (key.to_owned(), value)).into()
}

fn access(bucket: &str, prefix: &str) -> SpaceAccess {
    let (bucket, prefix) = (bucket.into(), prefix.into());
    SpaceAccess { bucket, prefix }
}

/// A wish for the Space `work` in the bucket of the setup.
fn work() -> Wanted {
    Wanted {
        bucket: true,
        region: None,
        access: vec![access(&place().space_bucket(), "work")],
    }
}

fn sse(algorithm: &str) -> Vec<ServerSideEncryptionRule> {
    let default = aws_sdk_s3::types::ServerSideEncryptionByDefault::builder()
        .sse_algorithm(algorithm.into())
        .build()
        .unwrap();
    let rule = ServerSideEncryptionRule::builder();
    vec![rule
        .apply_server_side_encryption_by_default(default)
        .build()]
}

fn arn() -> String {
    place().bucket_arn(&place().space_bucket())
}

/// The bucket as setup leaves it.
fn bucket() -> Bucket {
    Bucket {
        region: "eu-west-1".into(),
        tags: own_tags(),
        private: true,
        owner_enforced: true,
        encryption: sse("AES256"),
        versioned: true,
        policy: Some(json!({"Version": "2012-10-17", "Statement": [tls_statement(&arn())]})),
        lifecycle: own_rules().unwrap().into(),
        transition_minimum: None,
    }
}

fn judge(bucket: Bucket) -> Verdict {
    let reading = BucketReading::Found(Box::new(bucket));
    judge_bucket(&place(), &work(), Some(&reading)).unwrap()
}

#[track_caller]
fn expect(verdict: &Verdict, action: SetupAction, part: &str) {
    assert_eq!(verdict.action, action, "{}", verdict.detail);
    assert!(verdict.detail.contains(part), "{part}: {}", verdict.detail);
}

fn role_with(policies: BTreeMap<String, Value>) -> Role {
    Role {
        tags: own_tags(),
        trust: trust_policy(&place()),
        policies,
    }
}

fn readings(role: Option<Role>) -> Readings {
    Readings {
        key: KeyReading::Absent { unreadable: 0 },
        role,
        profile: None,
        bucket: Some(BucketReading::Absent),
        elsewhere: BTreeMap::new(),
    }
}

#[test]
fn names_are_fixed_and_differ_by_account_and_region() {
    let name = place().space_bucket();
    assert_eq!(name, "kleya-spaces-eu-west-1-c990481c180c");
    assert_ne!(name, place_in("aws", "us-east-1").space_bucket());
    let mut other = place();
    other.account = "111122223334".into();
    assert_ne!(name, other.space_bucket());
    // The longest region of AWS leaves room.
    let long = place_in("aws", "ap-southeast-1").space_bucket();
    assert!(access(&long, "work").validate().is_ok(), "{long}");
    let work = policy_name(&access("bucket", "work"));
    assert_eq!(work.len(), SPACE_POLICY_PREFIX.len() + HASH_DIGITS);
    assert_ne!(work, policy_name(&access("bucket", "work2")));
}

#[test]
fn the_policies_of_a_space_in_each_partition() {
    for (partition, region) in [
        ("aws", "eu-west-1"),
        ("aws-cn", "cn-north-1"),
        ("aws-us-gov", "us-gov-west-1"),
    ] {
        let place = place_in(partition, region);
        let policies = json!({
            "access": space_policy(&place, &access("my-bucket", "team/work")),
            "bucket": tls_statement(&place.bucket_arn("my-bucket")),
        });
        let policies = serde_json::to_string_pretty(&policies).unwrap();
        insta::assert_snapshot!(format!("space_policies_{partition}"), policies);
    }
}

#[test]
fn a_missing_bucket_is_made_in_the_region_that_was_asked_for() {
    let mut wanted = work();
    let absent = Some(&BucketReading::Absent);
    let verdict = judge_bucket(&place(), &wanted, absent).unwrap();
    expect(&verdict, SetupAction::Create, "in eu-west-1: private");
    assert!(verdict.detail.contains("14 more days"), "{verdict:?}");
    wanted.region = Some("us-east-1".into());
    let verdict = judge_bucket(&place(), &wanted, absent).unwrap();
    expect(&verdict, SetupAction::Create, "in us-east-1");
}

#[test]
fn a_bucket_as_specified_stays_and_each_other_setting_is_an_update() {
    expect(&judge(bucket()), SetupAction::Keep, "in eu-west-1");
    let cases: [(Damage, &str); 8] = [
        (|b| b.private = false, "block all public access"),
        (|b| b.owner_enforced = false, "access control lists"),
        (|b| b.policy = None, "without TLS"),
        (|b| b.policy = Some(json!({"Statement": []})), "without TLS"),
        (|b| b.encryption = sse("aws:kms"), "SSE-S3"),
        (|b| b.encryption.clear(), "SSE-S3"),
        (|b| b.versioned = false, "versioning on"),
        (|b| b.lifecycle.truncate(1), "lifecycle rules"),
    ];
    for (damage, part) in cases {
        let mut damaged = bucket();
        damage(&mut damaged);
        let verdict = judge(damaged);
        expect(&verdict, SetupAction::Update, part);
        // Nothing else is announced.
        assert_eq!(verdict.detail.matches(", ").count(), 0, "{verdict:?}");
    }
}

#[test]
fn a_bucket_of_others_is_a_conflict_that_names_the_way_on() {
    let conflict = SetupAction::Conflict;
    let refused = judge_bucket(&place(), &work(), Some(&BucketReading::Refused)).unwrap();
    expect(&refused, conflict, "another account");
    expect(&refused, conflict, "--space-access");
    let mut foreign = bucket();
    foreign.tags.clear();
    foreign.private = false;
    let verdict = judge(foreign.clone());
    // `put-bucket-tagging` would delete the tags of others.
    expect(
        &verdict,
        conflict,
        "aws s3control tag-resource --region eu-west-1",
    );
    expect(&verdict, conflict, "Key=kleya:region,Value=eu-west-1");
    let region = ownership_tags("us-east-1").map(|(key, value)| (key.to_owned(), value));
    foreign.tags = region.into();
    expect(&judge(foreign.clone()), conflict, "us-east-1");
    foreign.tags.insert("kleya:setup".into(), "v2".into());
    let newer = judge(foreign);
    expect(&newer, conflict, "kleya update");
    assert!(!newer.detail.contains("aws "), "{newer:?}");
}

#[test]
fn the_region_of_a_bucket_cannot_change() {
    let reading = BucketReading::Found(Box::new(bucket()));
    for (region, action) in [
        (None, SetupAction::Keep),
        (Some("eu-west-1"), SetupAction::Keep),
        (Some("us-east-1"), SetupAction::Conflict),
    ] {
        let mut wanted = work();
        wanted.region = region.map(ToOwned::to_owned);
        let verdict = judge_bucket(&place(), &wanted, Some(&reading)).unwrap();
        assert_eq!(verdict.action, action, "{region:?}: {verdict:?}");
    }
}

#[test]
fn what_others_added_to_a_bucket_stays() {
    let other = json!({"Sid": "Audit", "Effect": "Allow", "Principal": {"AWS": "1"}});
    let rule = LifecycleRule::builder()
        .id("team")
        .status(ExpirationStatus::Enabled);
    let rule = rule.build().unwrap();
    let mut shared = bucket();
    // A policy may hold one statement without a list.
    shared.policy = Some(json!({"Version": "2008-10-17", "Statement": other}));
    shared.lifecycle = vec![rule.clone(), own_rules().unwrap()[0].clone()];
    let policy = shared.policy_with_own(&arn());
    assert_eq!(policy["Version"], "2008-10-17");
    assert_eq!(policy["Statement"], json!([other, tls_statement(&arn())]));
    let rules = shared.lifecycle_with_own().unwrap();
    assert_eq!(rules[0], rule);
    assert_eq!(rules[1..], own_rules().unwrap());
    // Written like that, it is as specified, and the statement of others is pointed out.
    shared.policy = Some(policy.clone());
    shared.lifecycle = rules;
    expect(
        &judge(shared.clone()),
        SetupAction::Keep,
        "statements of others (1)",
    );
    // An own statement that somebody changed is replaced and not doubled.
    let mut changed = policy;
    changed["Statement"][1]["Effect"] = "Allow".into();
    shared.policy = Some(changed);
    expect(&judge(shared.clone()), SetupAction::Update, "without TLS");
    let statements = shared.policy_with_own(&arn())["Statement"].clone();
    assert_eq!(statements, json!([other, tls_statement(&arn())]));
}

#[test]
fn an_answer_that_says_the_same_in_another_form_is_as_specified() {
    let mut same = bucket();
    let mut statement = tls_statement(&arn());
    statement["Resource"].as_array_mut().unwrap().reverse();
    statement["Action"] = json!(["s3:*"]);
    statement["Condition"]["Bool"]["aws:SecureTransport"] = json!(false);
    same.policy = Some(json!({"Statement": statement}));
    same.lifecycle[0].filter = Some(LifecycleRuleFilter::builder().build());
    same.lifecycle[1].transitions = Some(Vec::new());
    expect(&judge(same.clone()), SetupAction::Keep, "");
    // For a part of the objects it is not the same.
    let part = LifecycleRuleFilter::builder().prefix("work/").build();
    same.lifecycle[0].filter = Some(part);
    expect(&judge(same.clone()), SetupAction::Update, "lifecycle");
    same.lifecycle[0] = own_rules().unwrap()[0].clone();
    same.lifecycle[1].status = ExpirationStatus::Disabled;
    expect(&judge(same), SetupAction::Update, "lifecycle");
}

#[test]
fn what_somebody_adds_to_a_rule_of_kleya_is_a_difference() {
    let archive = Transition::builder().days(1);
    let archive = archive.storage_class(TransitionStorageClass::Glacier);
    let mut moved = bucket();
    moved.lifecycle[0].transitions = Some(vec![archive.build()]);
    expect(&judge(moved), SetupAction::Update, "lifecycle");
    let early = NoncurrentVersionTransition::builder().noncurrent_days(1);
    let early = early.storage_class(TransitionStorageClass::Glacier);
    let mut moved = bucket();
    moved.lifecycle[1].noncurrent_version_transitions = Some(vec![early.build()]);
    expect(&judge(moved), SetupAction::Update, "lifecycle");
}

/// A rule of others with one action, for objects that start with `prefix`.
fn rule(prefix: &str, damage: impl FnOnce(&mut LifecycleRule)) -> LifecycleRule {
    let filter = LifecycleRuleFilter::builder().prefix(prefix).build();
    let rule = LifecycleRule::builder().id("team").filter(filter);
    let mut rule = rule.status(ExpirationStatus::Enabled).build().unwrap();
    damage(&mut rule);
    rule
}

#[test]
fn a_rule_that_would_destroy_a_space_is_a_conflict() {
    let after = |days| LifecycleExpiration::builder().days(days).build();
    let moves = |class| Transition::builder().days(1).storage_class(class).build();
    let versions = |days| {
        NoncurrentVersionExpiration::builder()
            .noncurrent_days(days)
            .build()
    };
    let with = |rule| {
        let mut bucket = bucket();
        bucket.lifecycle.push(rule);
        judge(bucket)
    };
    let (keep, conflict) = (SetupAction::Keep, SetupAction::Conflict);
    for (prefix, action) in [
        ("", conflict),
        ("wo", conflict),
        ("work/", conflict),
        ("work/objects/", conflict),
        ("work2/", keep),
        ("kleya-dev/", keep),
    ] {
        let verdict = with(rule(prefix, |rule| rule.expiration = Some(after(400))));
        assert_eq!(verdict.action, action, "{prefix}: {verdict:?}");
    }
    for (class, action) in [
        (TransitionStorageClass::Glacier, conflict),
        (TransitionStorageClass::DeepArchive, conflict),
        (TransitionStorageClass::IntelligentTiering, keep),
    ] {
        let verdict = with(rule("", |rule| rule.transitions = Some(vec![moves(class)])));
        assert_eq!(verdict.action, action, "{verdict:?}");
    }
    for (days, action) in [
        (SPACE_VERSION_DAYS - 1, conflict),
        (SPACE_VERSION_DAYS, keep),
        (SPACE_VERSION_DAYS + 1, keep),
    ] {
        let expire = Some(versions(days));
        let verdict = with(rule("", |rule| rule.noncurrent_version_expiration = expire));
        assert_eq!(verdict.action, action, "{days}: {verdict:?}");
    }
    let disabled = |rule: &mut LifecycleRule| {
        rule.expiration = Some(after(1));
        rule.status = ExpirationStatus::Disabled;
    };
    assert_eq!(with(rule("", disabled)).action, keep);
    // The prefix can also stand beside other filters, where the rule meets some of the objects.
    let both = |rule: &mut LifecycleRule| {
        let tag = Tag::builder().key("a").value("b").build().unwrap();
        let and = aws_sdk_s3::types::LifecycleRuleAndOperator::builder();
        let and = and.prefix("work/").tags(tag).build();
        rule.filter = Some(LifecycleRuleFilter::builder().and(and).build());
        rule.expiration = Some(after(1));
    };
    expect(&with(rule("", both)), conflict, "'team'");
    let archived = NoncurrentVersionTransition::builder()
        .noncurrent_days(1)
        .build();
    let archive = |rule: &mut LifecycleRule| {
        rule.noncurrent_version_transitions = Some(vec![archived]);
    };
    assert_eq!(with(rule("", archive)).action, keep);
}

#[test]
fn access_is_given_kept_or_replaced() {
    let (place, space) = (place(), access("bucket", "work"));
    let verdict = |role| judge_access(&place, &readings(role), &space);
    let create = SetupAction::Create;
    expect(
        &verdict(None),
        create,
        "read, write and delete bucket/work/",
    );
    expect(&verdict(Some(role_with(BTreeMap::new()))), create, "lets");
    let with = |policy| Some(role_with([(policy_name(&space), policy)].into()));
    let right = with(space_policy(&place, &space));
    expect(&verdict(right.clone()), SetupAction::Keep, "bucket/work/");
    let wide = with(space_policy(&place, &access("bucket", "other")));
    expect(&verdict(wide), SetupAction::Update, "replace it");
    let mut foreign = right.unwrap();
    foreign.tags.clear();
    expect(
        &verdict(Some(foreign)),
        SetupAction::Conflict,
        "not kleya's",
    );
}

#[test]
fn what_is_known_about_a_bucket_from_elsewhere_is_said() {
    // The longest names still leave room for the warning at the end.
    let space = access(&"b".repeat(63), &"p".repeat(256));
    assert!(space.validate().is_ok());
    for (found, action, part) in [
        (
            Elsewhere::Absent,
            SetupAction::Conflict,
            "there is no bucket",
        ),
        (Elsewhere::Versioned, SetupAction::Create, "/"),
        (
            Elsewhere::Unversioned,
            SetupAction::Create,
            "Versioning is off",
        ),
        (
            Elsewhere::Unreadable,
            SetupAction::Create,
            "check that it is yours",
        ),
    ] {
        let mut readings = readings(None);
        readings.elsewhere.insert(space.bucket.clone(), found);
        let verdict = judge_access(&place(), &readings, &space);
        expect(&verdict, action, part);
        let chars = verdict.detail.chars().count();
        assert!(chars <= SETUP_DETAIL_CHARS_MAX, "{chars}");
    }
}

#[test]
fn the_role_holds_sixteen_spaces() {
    let place = place();
    let grants = |count: usize| {
        let all = (0..count).map(|at| access("bucket", &format!("s{at}")));
        all.collect::<Vec<_>>()
    };
    // Half are there already, one of them is wanted again, and one is by somebody else.
    let there = grants(SPACE_GRANTS_MAX / 2).into_iter();
    let mut policies: BTreeMap<_, _> = there
        .map(|one| (policy_name(&one), space_policy(&place, &one)))
        .collect();
    policies.insert("audit".into(), json!({}));
    for (count, allowed) in [
        (SPACE_GRANTS_MAX - 1, true),
        (SPACE_GRANTS_MAX, true),
        (SPACE_GRANTS_MAX + 1, false),
    ] {
        let mut wanted = Wanted {
            access: grants(count),
            ..Wanted::default()
        };
        wanted.access.drain(1..SPACE_GRANTS_MAX / 2);
        let readings = readings(Some(role_with(policies.clone())));
        let checked = planner::check_role_limits(&place, &wanted, &readings);
        assert_eq!(checked.is_ok(), allowed, "{count}: {checked:?}");
        if let Err(err) = checked {
            assert!(matches!(err, AwsPluginError::ConfigInvalid(_)), "{err:?}");
            assert!(err.to_string().contains("17 Spaces"), "{err}");
        }
    }
}

#[test]
fn the_policies_of_a_role_have_a_limit_without_white_space() {
    let (place, space) = (place(), access("bucket", "work"));
    let own = policy_chars(&enroll_policy(KEY_ARN)) + policy_chars(&space_policy(&place, &space));
    let left = ROLE_INLINE_POLICY_CHARS_MAX - own;
    let wanted = Wanted {
        access: vec![space],
        ..Wanted::default()
    };
    for (chars, allowed) in [(left - 1, true), (left, true), (left + 1, false)] {
        // The quotation marks count, the spaces do not.
        let policy = Value::from(format!("{}   ", "x".repeat(chars - 2)));
        assert_eq!(policy_chars(&policy), chars);
        let readings = readings(Some(role_with([("other".into(), policy)].into())));
        let checked = planner::check_role_limits(&place, &wanted, &readings);
        assert_eq!(checked.is_ok(), allowed, "{chars}: {checked:?}");
    }
    assert!(KEY_ALIAS.starts_with("alias/"));
}

#[test]
#[should_panic(expected = "no wildcard")]
fn a_wildcard_never_reaches_a_policy() {
    let _ = space_policy(&place(), &access("bucket", "*"));
}
