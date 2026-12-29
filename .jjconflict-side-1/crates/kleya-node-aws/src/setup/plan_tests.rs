use super::*;
use crate::identity::Identity;
use std::borrow::Borrow;

const KEY_ARN: &str = "arn:aws:kms:eu-west-1:111122223333:key/k-1";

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

fn key() -> Key {
    Key {
        id: "k-1".into(),
        arn: KEY_ARN.into(),
        tags: own_tags(),
        state: KeyState::Enabled,
        seals: true,
        rotates: Some(true),
    }
}

/// The plan of a setup without Spaces.
fn plan(place: &Place, readings: &Readings) -> Vec<Planned> {
    super::plan(place, &Wanted::default(), readings).unwrap()
}

fn role() -> Role {
    Role {
        tags: own_tags(),
        trust: trust_policy(&place()),
        policies: [(ENROLL_POLICY.to_owned(), enroll_policy(KEY_ARN))].into(),
    }
}

fn profile() -> Profile {
    Profile {
        arn: "arn:aws:iam::111122223333:instance-profile/kleya-node-eu-west-1".into(),
        tags: own_tags(),
        roles: vec!["kleya-node-eu-west-1".into()],
    }
}

fn complete() -> Readings {
    Readings {
        key: KeyReading::Aliased(key()),
        role: Some(role()),
        profile: Some(profile()),
        bucket: None,
        elsewhere: BTreeMap::new(),
    }
}

fn empty() -> Readings {
    Readings {
        key: KeyReading::Absent { unreadable: 0 },
        role: None,
        profile: None,
        bucket: None,
        elsewhere: BTreeMap::new(),
    }
}

fn verdict_of(readings: &Readings, component: impl Borrow<Component>) -> Verdict {
    let plan = plan(&place(), readings);
    verdict_on(&plan, component.borrow()).unwrap().clone()
}

/// Check the action for `component`, and that its detail has `part`.
#[track_caller]
fn expect(readings: &Readings, component: impl Borrow<Component>, action: SetupAction, part: &str) {
    let verdict = verdict_of(readings, component);
    assert_eq!(verdict.action, action, "{}", verdict.detail);
    assert!(verdict.detail.contains(part), "{part}: {}", verdict.detail);
}

#[test]
fn an_empty_account_gets_everything_in_order() {
    let plan = plan(&place(), &empty());
    let steps: Vec<_> = plan.iter().map(|step| shown(step, &place())).collect();
    let steps = serde_json::to_string_pretty(&steps).unwrap();
    insta::assert_snapshot!("plan_for_an_empty_account", steps);
    for (at, (component, _)) in plan.iter().enumerate() {
        let before = |needed: &Component| plan[..at].iter().any(|(other, _)| other == needed);
        assert!(component.needs().iter().all(before));
    }
}

#[test]
fn a_complete_account_needs_nothing() {
    let plan = plan(&place(), &complete());
    let kept = |(_, verdict): &Planned| verdict.action == SetupAction::Keep;
    assert!(plan.iter().all(kept), "{plan:?}");
    let key = verdict_of(&complete(), Component::EnrollmentKey);
    assert_eq!(key.detail, "the key k-1");
}

#[test]
fn the_policies_of_each_partition() {
    for (partition, region) in [
        ("aws", "eu-west-1"),
        ("aws-cn", "cn-north-1"),
        ("aws-us-gov", "us-gov-west-1"),
    ] {
        let place = place_in(partition, region);
        let key = format!("arn:{partition}:kms:{region}:111122223333:key/k-1");
        let policies = json!({"trust": trust_policy(&place), "enroll": enroll_policy(&key)});
        let policies = serde_json::to_string_pretty(&policies).unwrap();
        insta::assert_snapshot!(format!("policies_{partition}"), policies);
    }
}

#[test]
fn each_tag_is_needed_for_ownership() {
    let region = "eu-west-1";
    assert_eq!(check_owner(&own_tags(), region), Ok(()));
    let mut more = own_tags();
    more.insert("team".into(), "blue".into());
    assert_eq!(check_owner(&more, region), Ok(()));
    for (tag, _) in ownership_tags(region) {
        let mut tags = own_tags();
        tags.remove(tag);
        assert!(check_owner(&tags, region).is_err(), "without {tag}");
        tags.insert(tag.into(), "x".into());
        assert!(check_owner(&tags, region).is_err(), "wrong {tag}");
    }
    let with = |tag: &str, value: &str| {
        let mut tags = own_tags();
        tags.insert(tag.into(), value.into());
        check_owner(&tags, region).map_err(|why| why.to_string())
    };
    assert_eq!(with("kleya:setup", "v1"), Ok(()));
    assert!(with("kleya:setup", "v2").unwrap_err().contains("newer"));
    assert!(!with("kleya:setup", "v0").unwrap_err().contains("newer"));
    let other = with("kleya:region", "us-east-1").unwrap_err();
    assert!(other.contains("us-east-1"), "{other}");
    // Without kleya's first tag, the others prove nothing.
    let mut foreign = own_tags();
    foreign.remove("kleya:managed");
    foreign.insert("kleya:setup".into(), "v2".into());
    assert_eq!(check_owner(&foreign, region), Err(NotOwn::Untagged));
    // The region is the reason only on what kleya made, and only if it is another one.
    let untagged = "it does not have kleya's tags";
    foreign.insert("kleya:region".into(), "us-east-1".into());
    assert_eq!(check_owner(&foreign, region), Err(NotOwn::Untagged));
    assert_eq!(with("kleya:setup", "v0").unwrap_err(), untagged);
}

#[test]
fn the_tags_are_written_as_each_command_takes_them() {
    assert_eq!(
        cli_tags("eu-west-1", "Key", "Value"),
        "Key=kleya:managed,Value=true Key=kleya:setup,Value=v1 \
         Key=kleya:region,Value=eu-west-1"
    );
    assert_eq!(
        cli_tags("us-east-1", "TagKey", "TagValue"),
        "TagKey=kleya:managed,TagValue=true TagKey=kleya:setup,TagValue=v1 \
         TagKey=kleya:region,TagValue=us-east-1"
    );
}

#[test]
fn a_foreign_resource_is_a_conflict_that_names_the_way_on() {
    let mut readings = complete();
    let mut foreign = key();
    foreign.tags.clear();
    // Whatever else is wrong with it, a key of others is not touched.
    foreign.state = KeyState::Disabled;
    foreign.rotates = None;
    readings.key = KeyReading::Aliased(foreign);
    let key = Component::EnrollmentKey;
    expect(
        &readings,
        &key,
        SetupAction::Conflict,
        "aws kms tag-resource",
    );
    expect(&readings, key, SetupAction::Conflict, "--key-id k-1");

    let mut readings = complete();
    if let Some(role) = &mut readings.role {
        role.tags.clear();
        role.trust = Value::Null;
    }
    let role = Component::NodeRole;
    expect(&readings, role, SetupAction::Conflict, "aws iam tag-role");
    let policy = Component::EnrollmentPolicy;
    expect(&readings, policy, SetupAction::Conflict, "not kleya's");

    let mut readings = complete();
    if let Some(profile) = &mut readings.profile {
        profile.tags.clear();
        profile.roles.clear();
    }
    let command = "aws iam tag-instance-profile";
    let profile = Component::NodeProfile;
    expect(&readings, profile, SetupAction::Conflict, command);
}

#[test]
fn an_own_key_is_brought_back() {
    let update = SetupAction::Update;
    for (state, rotates, aliased, action, part) in [
        (
            KeyState::Enabled,
            Some(true),
            true,
            SetupAction::Keep,
            "k-1",
        ),
        (KeyState::Enabled, Some(false), true, update, "k-1: rotate"),
        (
            KeyState::Enabled,
            Some(true),
            false,
            update,
            "k-1: give it the alias",
        ),
        (
            KeyState::Disabled,
            Some(true),
            true,
            update,
            "k-1: enable it",
        ),
        (
            KeyState::PendingDeletion,
            None,
            false,
            update,
            "cancel its deletion, enable it, rotate it each year, give it the alias",
        ),
        (
            KeyState::Other("PendingImport".into()),
            None,
            true,
            SetupAction::Conflict,
            "PendingImport",
        ),
    ] {
        let key = Key {
            state,
            rotates,
            ..key()
        };
        let mut readings = complete();
        readings.key = if aliased {
            KeyReading::Aliased(key)
        } else {
            KeyReading::Unaliased(key)
        };
        expect(&readings, Component::EnrollmentKey, action, part);
    }
}

#[test]
fn a_key_that_cannot_seal_is_a_conflict() {
    let mut readings = complete();
    let seals = false;
    readings.key = KeyReading::Aliased(Key { seals, ..key() });
    let delete = "aws kms delete-alias";
    expect(
        &readings,
        Component::EnrollmentKey,
        SetupAction::Conflict,
        delete,
    );
}

#[test]
fn keys_that_cannot_be_read_are_named() {
    let mut readings = empty();
    readings.key = KeyReading::Absent { unreadable: 3 };
    let component = Component::EnrollmentKey;
    expect(&readings, &component, SetupAction::Create, "3 keys");
    let unnamed = verdict_of(&empty(), component);
    assert!(!unnamed.detail.contains("cannot be read"));
}

#[test]
fn another_policy_or_a_missing_role_is_an_update() {
    let mut readings = complete();
    if let Some(role) = &mut readings.role {
        role.trust = json!({"Statement": []});
        let other = enroll_policy("arn:aws:kms:eu-west-1:111122223333:key/k-2");
        role.policies.insert(ENROLL_POLICY.into(), other);
    }
    let update = SetupAction::Update;
    expect(&readings, Component::NodeRole, update, "trust policy");
    expect(&readings, Component::EnrollmentPolicy, update, "replace");
    // The key is gone, so the policy that names it is wrong as well.
    readings = complete();
    readings.key = KeyReading::Absent { unreadable: 0 };
    expect(&readings, Component::EnrollmentPolicy, update, "replace");
    if let Some(role) = &mut readings.role {
        role.policies.clear();
    }
    let policy = Component::EnrollmentPolicy;
    expect(&readings, policy, SetupAction::Create, "kms:Decrypt");
}

#[test]
fn a_profile_holds_the_role_of_the_region_alone() {
    let with = |roles: &[&str]| {
        let mut readings = complete();
        if let Some(profile) = &mut readings.profile {
            profile.roles = roles.iter().map(ToString::to_string).collect();
        }
        readings
    };
    let component = Component::NodeProfile;
    expect(&with(&[]), &component, SetupAction::Update, "add the role");
    let remove = "remove-role-from-instance-profile";
    expect(&with(&["other"]), component, SetupAction::Conflict, remove);
}

#[test]
fn a_step_is_compared_with_what_is_there_now() {
    let place = place();
    let shown = plan(&place, &empty());
    let [key_step, role_step, policy, profile] = shown.as_slice() else {
        panic!("four steps");
    };
    let now = |step, readings: &Readings| compare(step, &plan(&place, readings));
    for step in [key_step, role_step] {
        assert_eq!(now(step, &empty()), Now::Act);
    }
    for step in [policy, profile] {
        assert!(matches!(now(step, &empty()), Now::Wait(_)));
    }
    for step in &shown {
        assert_eq!(now(step, &complete()), Now::Done);
    }
    // The earlier steps are done, and the later ones have their turn.
    let mut readings = complete();
    readings.profile = None;
    assert_eq!(now(profile, &readings), Now::Act);
    // A profile without its role is half of what was shown, and a foreign one is not.
    let empty_profile = |tags| {
        let roles = Vec::new();
        Some(Profile {
            tags,
            roles,
            ..self::profile()
        })
    };
    readings.profile = empty_profile(own_tags());
    assert_eq!(now(profile, &readings), Now::Act);
    readings.profile = empty_profile(Tags::new());
    assert!(matches!(now(profile, &readings), Now::Conflict(_)));
    // Somebody made a key without the alias since then: that is another change.
    readings.key = KeyReading::Unaliased(key());
    assert!(matches!(now(key_step, &readings), Now::Changed(_)));
    assert!(matches!(now(policy, &readings), Now::Wait(_)));
    // Somebody took the name.
    if let Some(role) = &mut readings.role {
        role.tags.clear();
    }
    for step in [role_step, profile] {
        assert!(matches!(now(step, &readings), Now::Conflict(_)));
    }
}

#[test]
fn an_update_is_carried_out_only_as_it_was_shown() {
    let place = place();
    let mut readings = complete();
    readings.key = KeyReading::Aliased(Key {
        rotates: Some(false),
        ..key()
    });
    let shown = plan(&place, &readings);
    let step = &shown[0];
    assert_eq!(compare(step, &plan(&place, &readings)), Now::Act);
    readings.key = KeyReading::Aliased(Key {
        state: KeyState::Disabled,
        rotates: Some(false),
        ..key()
    });
    let fresh = plan(&place, &readings);
    assert!(matches!(compare(step, &fresh), Now::Changed(why) if why.contains("enable it")));
}

#[test]
fn what_was_to_be_changed_is_not_made_anew() {
    let place = place();
    let mut readings = complete();
    if let Some(role) = &mut readings.role {
        role.trust = Value::Null;
    }
    let shown = plan(&place, &readings);
    assert_eq!(shown[1].1.action, SetupAction::Update);
    assert_eq!(compare(&shown[1], &shown), Now::Act);
    // Somebody deleted the role since then.
    readings.role = None;
    let fresh = plan(&place, &readings);
    assert_eq!(fresh[1].1.action, SetupAction::Create);
    let now = compare(&shown[1], &fresh);
    assert!(matches!(now, Now::Changed(why) if why.contains("create")));
}

#[test]
fn a_new_key_is_made_whatever_the_note_on_it_says_now() {
    let place = place();
    let shown = plan(&place, &empty());
    let mut readings = empty();
    readings.key = KeyReading::Absent { unreadable: 2 };
    let fresh = plan(&place, &readings);
    assert_ne!(fresh[0].1, shown[0].1);
    assert_eq!(compare(&shown[0], &fresh), Now::Act);
}

#[test]
fn what_a_newer_kleya_made_is_not_offered_for_a_takeover() {
    // The command would put the older version on it, and the newer kleya would not know it.
    let mut newer = own_tags();
    newer.insert("kleya:setup".into(), "v2".into());
    let mut readings = complete();
    readings.key = KeyReading::Aliased(Key {
        tags: newer.clone(),
        ..key()
    });
    readings.role.as_mut().unwrap().tags = newer.clone();
    readings.profile.as_mut().unwrap().tags = newer;
    for component in [
        Component::EnrollmentKey,
        Component::NodeRole,
        Component::NodeProfile,
    ] {
        let conflict = SetupAction::Conflict;
        expect(&readings, &component, conflict, "kleya update");
        let detail = verdict_of(&readings, component).detail;
        assert!(!detail.contains("aws "), "{detail}");
    }
}
