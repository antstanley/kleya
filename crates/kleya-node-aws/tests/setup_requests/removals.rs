//! The teardown: what goes, what stays, and what stops it.

use crate::{
    buckets::{tagging, Bucket},
    fake::{teardown, FakeAws, Until, REGION},
    runs::check_complete,
    world::{is_write, own_tags, Fault, Group, Node, Tags, World, ACCOUNT},
};
use kleya_node_aws::{setup::Stepped, AwsPluginError};
use node_core::{ProviderErrorCode, SetupAction, SetupPlan, SetupSpec, SetupStep, SpaceAccess};
use tokio_util::sync::CancellationToken;

const NODE: &str = "kleya-node-eu-west-1";
const OTHER_REGION: &str = "us-east-1";
/// What a client says about its own upload.
const VERSION: &str = "<Version><Key>work/a</Key><VersionId>1</VersionId><IsLatest>true\
     </IsLatest></Version>";
const MARKER: &str = "<DeleteMarker><Key>work/a</Key><VersionId>2</VersionId><IsLatest>true\
     </IsLatest></DeleteMarker>";
const UPLOAD: &str = "<Upload><Key>work/a</Key><UploadId>u</UploadId></Upload>";

fn group(id: &str, region: &str, tags: Tags) -> Group {
    let (id, region) = (id.into(), region.into());
    Group {
        id,
        region,
        tags,
        used: 0,
    }
}

fn node(id: &str, state: &'static str) -> Node {
    Node {
        id: id.into(),
        region: REGION.into(),
        name: "dev".into(),
        state,
        instance: String::new(),
        managed: true,
        profile: String::new(),
    }
}

/// An instance that somebody else gave the instance profile of the Nodes.
fn foreign(id: &str, state: &'static str) -> Node {
    let mut other = node(id, state);
    other.managed = false;
    other.name = "batch".into();
    other.profile = format!("arn:aws:iam::{ACCOUNT}:instance-profile/{NODE}");
    other
}

/// Two regions with everything of kleya's, and things of others beside it.
async fn furnished() -> FakeAws {
    let fake = FakeAws::default();
    for region in [REGION, OTHER_REGION] {
        let mut spec = SetupSpec::setup(None, Vec::new());
        spec.spaces = vec!["work".into()];
        let (bucket, prefix) = ("my-bucket".into(), "team/work".into());
        spec.space_access = vec![SpaceAccess { bucket, prefix }];
        fake.with(|world| {
            let elsewhere = Bucket::new(ACCOUNT, REGION);
            world.buckets.all.insert("my-bucket".into(), elsewhere);
            world
                .groups
                .push(group(&format!("sg-{region}"), region, own_tags(region)));
        });
        fake.setup_for(region, &spec).await.unwrap();
    }
    fake.with(|world| {
        world.groups.push(group("sg-old", REGION, Tags::new()));
        world.add_key(REGION, Tags::new());
        world.instances.push(node("i-gone", "terminated"));
        let mut elsewhere = node("i-elsewhere", "running");
        elsewhere.region = OTHER_REGION.into();
        world.instances.push(elsewhere);
        world.calls.clear();
    });
    fake
}

fn own_bucket(world: &World) -> String {
    let mut names = world.buckets.all.keys();
    let name = names.find(|name| name.starts_with("kleya-spaces-eu-west-1-"));
    name.unwrap().clone()
}

/// A teardown that deletes everything that may be deleted.
fn everything(bucket: String) -> impl Fn(&mut SetupSpec) {
    move |spec| {
        spec.delete_enrollment_key = true;
        spec.delete_space_bucket = Some(bucket.clone());
    }
}

/// Check that the other region and what is not kleya's are untouched.
#[track_caller]
fn check_others(fake: &FakeAws) {
    fake.with(|world| {
        assert!(world.unexpected.is_empty(), "{:?}", world.unexpected);
        assert!(world.buckets.all.contains_key("my-bucket"));
        assert!(world.groups.iter().any(|group| group.id == "sg-old"));
        let foreign = |tags: &Tags| tags.is_empty();
        let mut keys = world.keys.iter().filter(|key| foreign(&key.tags));
        assert_eq!(keys.next().unwrap().state, "Enabled");
        let name = format!("kleya-node-{OTHER_REGION}");
        assert_eq!(world.roles[&name].policies.len(), 3);
        assert_eq!(world.profiles[&name].roles, [name.as_str()]);
        assert!(world.aliases.contains_key(OTHER_REGION));
        assert!(world.groups.iter().any(|g| g.region == OTHER_REGION));
        let mut buckets = world.buckets.all.keys();
        assert!(buckets.any(|name| name.starts_with("kleya-spaces-us-east-1-")));
    });
}

fn step<'a>(plan: &'a SetupPlan, id: &str) -> &'a SetupStep {
    let mut found = plan.steps.iter().filter(|step| step.id.starts_with(id));
    found.next().unwrap_or_else(|| panic!("{id}: {plan:?}"))
}

fn writes(fake: &FakeAws) -> Vec<String> {
    fake.with(|world| world.writes())
}

#[tokio::test(start_paused = true)]
async fn a_teardown_keeps_the_key_and_the_bucket_and_says_what_they_cost() {
    let fake = furnished().await;
    let plan = fake.tear_down(REGION, |_| {}).await.unwrap();
    check_others(&fake);
    let bucket = fake.with(|world| {
        assert!(!world.roles.contains_key(NODE) && !world.profiles.contains_key(NODE));
        assert!(!world.groups.iter().any(|g| g.id == "sg-eu-west-1"));
        assert!(world.aliases.contains_key(REGION));
        own_bucket(world)
    });
    assert_eq!(
        writes(&fake),
        [
            "DeleteRolePolicy",
            "DeleteRolePolicy",
            "DeleteRolePolicy",
            "RemoveRoleFromInstanceProfile",
            "DeleteInstanceProfile",
            "DeleteRole",
            "DeleteSecurityGroup",
        ]
    );
    // The policy for kleya's own bucket goes first.
    let first = &plan.steps[0];
    assert!(
        first.detail.contains(&format!("{bucket}/work")),
        "{first:?}"
    );
    assert!(plan.steps[1].detail.contains("my-bucket/team/work"));
    assert_eq!(plan.steps[2].id, "enrollment-policy");
    let kept = |id: &str, text: &str| {
        let step = step(&plan, id);
        assert_eq!(step.action, SetupAction::Keep, "{step:?}");
        assert!(step.detail.contains(text), "{step:?}");
    };
    kept("enrollment-key", "1 US dollar a month");
    kept("space-bucket", "costs what it stores");
    kept("space-bucket", &format!("--delete-space-bucket {bucket}"));
    kept("security-group-sg-old", "does not have kleya's tags");

    // What the plan names brings everything back.
    let back = &plan.next[1];
    for part in [
        "kleya node provider setup aws --region eu-west-1",
        "--space-access my-bucket/team/work",
        &format!("--space-access {bucket}/work"),
    ] {
        assert!(back.contains(part), "{part}: {back}");
    }
    let mut spec = SetupSpec::setup(None, Vec::new());
    let words: Vec<_> = back.split(' ').collect();
    for pair in words.windows(2).filter(|w| w[0] == "--space-access") {
        spec.space_access.push(pair[1].parse().unwrap());
    }
    let again = fake.setup_for(REGION, &spec).await.unwrap();
    assert_eq!(step(&again, "enrollment-key").action, SetupAction::Keep);
    fake.with(|world| assert_eq!(world.roles[NODE].policies.len(), 3));
}

#[tokio::test(start_paused = true)]
async fn everything_goes_if_the_operator_names_it_and_the_key_can_come_back() {
    let fake = furnished().await;
    let bucket = fake.with(|world| own_bucket(world));
    let spare = fake.with(|world| world.add_key(REGION, own_tags(REGION)));
    let named = everything(bucket.clone());
    let plan = fake.tear_down(REGION, &named).await.unwrap();
    check_others(&fake);
    fake.with(|world| {
        assert!(!world.buckets.all.contains_key(&bucket));
        assert!(!world.aliases.contains_key(REGION));
        let own = |tags: &Tags| *tags == own_tags(REGION);
        let keys = world.keys.iter().filter(|key| own(&key.tags));
        let states: Vec<_> = keys.map(|key| key.state).collect();
        assert_eq!(states, ["PendingDeletion"; 2], "also the key {spare}");
        world.calls.clear();
    });
    assert!(plan.next[1].contains("--space work"), "{:?}", plan.next);

    // A second run finds nothing to do and says that the keys wait.
    let again = fake.tear_down(REGION, &named).await.unwrap();
    assert_eq!(again.changes().count(), 0, "{again:?}");
    assert_eq!(writes(&fake), [] as [String; 0]);
    let key = step(&again, "enrollment-key");
    assert!(key.detail.contains("a setup brings it back"), "{key:?}");

    fake.setup(REGION).await.unwrap();
    fake.with(|world| {
        let named = &world.aliases[REGION];
        let key = world.keys.iter().find(|key| key.id == *named).unwrap();
        assert_eq!((key.state, key.rotates), ("Enabled", true));
    });
}

#[tokio::test(start_paused = true)]
async fn the_way_back_makes_a_deleted_bucket_where_it_was() {
    let fake = FakeAws::default();
    let mut spec = SetupSpec::setup(None, Vec::new());
    spec.spaces = vec!["work".into()];
    spec.space_region = Some("us-east-1".into());
    fake.setup_for(REGION, &spec).await.unwrap();
    let bucket = fake.with(|world| own_bucket(world));
    // --space cannot name this one, and --space-access takes it beside a --space.
    let mut more = SetupSpec::setup(None, Vec::new());
    more.space_access = vec![format!("{bucket}/team/play").parse().unwrap()];
    fake.setup_for(REGION, &more).await.unwrap();
    let plan = fake.tear_down(REGION, everything(bucket)).await.unwrap();
    let options = "setup aws --region eu-west-1 --space work --space-region us-east-1 \
         --space-access";
    assert!(plan.next[1].contains(options), "{:?}", plan.next);
    fake.setup_for(REGION, &printed(&plan)).await.unwrap();
    fake.with(|world| {
        assert_eq!(world.buckets.all.len(), 1);
        assert_eq!(world.roles[NODE].policies.len(), 3);
    });
}

#[tokio::test(start_paused = true)]
async fn an_empty_account_has_nothing_to_remove() {
    let fake = FakeAws::default();
    let plan = fake.tear_down(REGION, |s| s.delete_enrollment_key = true);
    let plan = plan.await.unwrap();
    assert_eq!((plan.steps.len(), plan.next.len()), (0, 0), "{plan:?}");
    assert_eq!(writes(&fake), [] as [String; 0]);
}

#[tokio::test(start_paused = true)]
async fn nothing_goes_while_a_node_is_left() {
    for state in [
        "pending",
        "running",
        "shutting-down",
        "stopping",
        "stopped",
        "new-state",
    ] {
        let fake = furnished().await;
        fake.with(|world| world.instances.push(node("i-left", state)));
        let err = fake.tear_down(REGION, |_| {}).await.unwrap_err();
        assert_eq!(err.code(), ProviderErrorCode::ConfigInvalid);
        let text = err.to_string();
        assert!(text.contains(&format!("dev (i-left, {state})")), "{text}");
        assert!(!text.contains("i-gone") && !text.contains("i-elsewhere"));
        assert!(text.contains("kleya terminate NAME --provider aws --region eu-west-1"));
        assert_eq!(writes(&fake), [] as [String; 0]);
    }
}

#[tokio::test(start_paused = true)]
async fn a_spot_request_that_can_start_a_node_counts_as_one() {
    for (state, instance, counts) in [
        ("open", "", true),
        ("active", "i-unseen", true),
        ("disabled", "", true),
        // A persistent request outlives its instance, and starts another one.
        ("active", "i-gone", true),
        ("open", "i-gone", true),
        ("cancelled", "", false),
        ("closed", "", false),
        ("failed", "", false),
    ] {
        let fake = furnished().await;
        let mut request = node("sir-1", state);
        request.instance = instance.into();
        fake.with(|world| world.spot_requests.push(request));
        let done = fake.tear_down(REGION, |_| {}).await;
        assert_eq!(done.is_err(), counts, "{state} {instance}");
        if let Err(err) = done {
            assert!(err.to_string().contains("sir-1"), "{err}");
            assert_eq!(writes(&fake), [] as [String; 0]);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn the_message_on_nodes_has_the_commands_that_end_them() {
    let fake = furnished().await;
    fake.with(|world| {
        world.instances.push(node("i-left", "running"));
        let mut own = node("sir-own", "active");
        own.instance = "i-left".into();
        world.spot_requests.push(own);
    });
    let err = fake.tear_down(REGION, |_| {}).await.unwrap_err();
    let text = err.to_string();
    let command = "kleya terminate NAME --provider aws --region eu-west-1";
    assert!(text.contains(command), "{text}");
    assert!(!text.contains("sir-"), "its instance names it: {text}");
    assert!(!text.contains("cancel-spot"), "{text}");

    fake.with(|world| world.spot_requests.push(node("sir-open", "open")));
    let err = fake.tear_down(REGION, |_| {}).await.unwrap_err();
    let text = err.to_string();
    let command = "aws ec2 cancel-spot-instance-requests --region eu-west-1 \
         --spot-instance-request-ids ID";
    assert!(text.contains(command), "{text}");
}

#[tokio::test(start_paused = true)]
async fn nothing_goes_while_an_instance_of_others_uses_the_profile() {
    for (state, counts) in [
        ("pending", true),
        ("running", true),
        ("shutting-down", true),
        ("stopping", true),
        ("stopped", true),
        ("new-state", true),
        ("terminated", false),
    ] {
        let fake = furnished().await;
        fake.with(|world| world.instances.push(foreign("i-batch", state)));
        let done = fake.tear_down(REGION, |_| {}).await;
        assert_eq!(done.is_err(), counts, "{state}");
        let Err(err) = done else { continue };
        assert_eq!(err.code(), ProviderErrorCode::ConfigInvalid);
        let text = err.to_string();
        for part in [&format!("i-batch ({state})"), "Kleya did not start", NODE] {
            assert!(text.contains(part), "{part}: {text}");
        }
        assert!(!text.contains("kleya terminate"), "it would refuse: {text}");
        assert_eq!(writes(&fake), [] as [String; 0]);
    }
}

#[tokio::test(start_paused = true)]
async fn an_instance_of_others_without_the_profile_does_not_stop_a_teardown() {
    let fake = furnished().await;
    fake.with(|world| {
        let mut none = foreign("i-none", "running");
        none.profile = String::new();
        let mut other = foreign("i-other", "running");
        other.profile =
            format!("arn:aws:iam::{ACCOUNT}:instance-profile/kleya-node-{OTHER_REGION}");
        world.instances.extend([none, other]);
    });
    fake.tear_down(REGION, |_| {}).await.unwrap();
    check_others(&fake);
}

/// A teardown leaves a profile without kleya's tags alone, so its instances lose nothing.
#[tokio::test(start_paused = true)]
async fn an_instance_with_a_profile_that_only_has_the_name_does_not_stop_a_teardown() {
    let fake = furnished().await;
    fake.with(|world| {
        world.roles.get_mut(NODE).unwrap().tags.clear();
        world.profiles.get_mut(NODE).unwrap().tags.clear();
        world.instances.push(foreign("i-batch", "running"));
    });
    let plan = fake.tear_down(REGION, |_| {}).await.unwrap();
    for id in ["node-profile", "node-role"] {
        assert_eq!(step(&plan, id).action, SetupAction::Keep);
    }
    fake.with(|world| assert!(world.profiles.contains_key(NODE) && world.roles.contains_key(NODE)));

    // The role is kleya's: then nothing goes.
    let fake = furnished().await;
    fake.with(|world| {
        world.profiles.get_mut(NODE).unwrap().tags.clear();
        world.instances.push(foreign("i-batch", "running"));
    });
    let spec = teardown(|_| {});
    let (_, plan) = fake.prepare_for(REGION, &spec).await.unwrap();
    assert_eq!(step(&plan, "node-role").action, SetupAction::Conflict);
    // What cannot be read counts as kleya's.
    fake.with(|world| {
        let denied = Some(Fault::Refused("AccessDenied"));
        world.faults.insert("GetInstanceProfile", [denied].into());
    });
    assert!(fake.prepare_for(REGION, &spec).await.is_err());
    assert_eq!(writes(&fake), [] as [String; 0]);
}

/// The first page of a list says nothing about the last one.
#[tokio::test(start_paused = true)]
async fn an_instance_on_the_last_page_stops_a_teardown() {
    for last in [node("i-last", "running"), foreign("i-last", "running")] {
        let fake = furnished().await;
        fake.with(|world| {
            for n in 0..5 {
                let mut gone = last.clone();
                (gone.id, gone.state) = (format!("i-gone-{n}"), "terminated");
                world.instances.push(gone);
            }
            world.instances.push(last.clone());
        });
        let err = fake.tear_down(REGION, |_| {}).await.unwrap_err();
        assert!(err.to_string().contains("i-last"), "{err}");
        assert_eq!(writes(&fake), [] as [String; 0]);
    }
}

#[tokio::test(start_paused = true)]
async fn each_step_looks_for_instances_of_others_again() {
    let fake = furnished().await;
    // It runs before the plan, and gets the profile after it.
    fake.with(|world| {
        let mut other = foreign("i-batch", "running");
        other.profile = String::new();
        world.instances.push(other);
    });
    let bucket = fake.with(|world| own_bucket(world));
    let spec = teardown(everything(bucket));
    let (prepared, plan) = fake.prepare_for(REGION, &spec).await.unwrap();
    fake.with(|world| {
        let batch = world.instances.iter_mut().find(|node| node.id == "i-batch");
        batch.unwrap().profile = foreign("", "").profile;
    });
    for step in plan.changes() {
        let ended = prepared.step(&step.id, &CancellationToken::new()).await;
        let err = ended.unwrap_err();
        assert_eq!(err.code(), ProviderErrorCode::Conflict, "{err}");
        assert!(err.to_string().contains("i-batch (running)"), "{err}");
    }
    assert_eq!(writes(&fake), [] as [String; 0]);
}

/// AWS does not give the tags of a persistent spot request to an instance that it starts later.
#[tokio::test(start_paused = true)]
async fn a_spot_request_is_named_although_its_untagged_instance_is_too() {
    let fake = furnished().await;
    fake.with(|world| {
        world.instances.push(foreign("i-again", "running"));
        let mut request = node("sir-1", "active");
        request.instance = "i-again".into();
        world.spot_requests.push(request);
    });
    let err = fake.tear_down(REGION, |_| {}).await.unwrap_err();
    let text = err.to_string();
    for part in [
        "sir-1",
        "cancel-spot-instance-requests",
        "i-again (running)",
    ] {
        assert!(text.contains(part), "{part}: {text}");
    }
}

/// The setup that the plan prints, as `kleya` would ask for it.
fn printed(plan: &SetupPlan) -> SetupSpec {
    let mut spec = SetupSpec::setup(None, Vec::new());
    let end = plan.next[1..].iter().position(|line| !line.ends_with('\\'));
    let all = plan.next[1..=end.unwrap() + 1].join(" ").replace('\\', " ");
    let words: Vec<_> = all.split_whitespace().collect();
    for pair in words.windows(2) {
        match pair[0] {
            "--space-access" => spec.space_access.push(pair[1].parse().unwrap()),
            "--space" => spec.spaces.push(pair[1].into()),
            "--space-region" => spec.space_region = Some(pair[1].into()),
            _ => {}
        }
    }
    spec
}

#[tokio::test(start_paused = true)]
async fn the_way_back_works_although_a_bucket_is_gone() {
    // The bucket from elsewhere, and that of the setup.
    for own in [false, true] {
        let fake = furnished().await;
        let gone = fake.with(|world| {
            let gone = if own {
                own_bucket(world)
            } else {
                "my-bucket".into()
            };
            world.buckets.all.remove(&gone);
            gone
        });
        let plan = fake.tear_down(REGION, |_| {}).await.unwrap();
        let spec = printed(&plan);
        let again = fake.setup_for(REGION, &spec).await;
        assert!(again.is_ok(), "{gone}: {:?} {again:?}", plan.next);
        if own {
            assert_eq!(spec.spaces, ["work"]);
        } else {
            let last = plan.next.last().unwrap();
            assert!(last.contains("my-bucket/team/work"), "{:?}", plan.next);
        }
    }
}

/// `--space` cannot name an access with a slash in it.
#[tokio::test(start_paused = true)]
async fn the_way_back_has_every_access_to_a_deleted_bucket_or_names_it() {
    for with_space in [true, false] {
        let fake = furnished().await;
        let bucket = fake.with(|world| own_bucket(world));
        let mut more = SetupSpec::setup(None, Vec::new());
        more.space_access = vec![format!("{bucket}/team/play").parse().unwrap()];
        fake.setup_for(REGION, &more).await.unwrap();
        if !with_space {
            let one = format!("{bucket}/work").parse().unwrap();
            let one = fake.tear_down(REGION, |s| s.space_access = vec![one]);
            one.await.unwrap();
        }
        let policies = fake.with(|world| world.roles[NODE].policies.len());
        let named = everything(bucket.clone());
        let plan = fake.tear_down(REGION, named).await.unwrap();
        let spec = printed(&plan);
        fake.setup_for(REGION, &spec).await.unwrap();
        if with_space {
            fake.with(|world| assert_eq!(world.roles[NODE].policies.len(), policies));
        } else {
            let text = plan.next.join("\n");
            assert!(text.contains("--space NAME"), "{text}");
            assert!(text.contains(&format!("{bucket}/team/play")), "{text}");
        }
    }
}

/// A name that no step can have as its ID.
#[tokio::test(start_paused = true)]
async fn a_policy_of_others_that_starts_like_one_of_kleyas_is_a_conflict() {
    for name in [
        "kleya-space-Mine_2",
        "kleya-space-",
        "kleya-space-0123456789AB",
    ] {
        let fake = furnished().await;
        fake.with(|world| {
            let policies = &mut world.roles.get_mut(NODE).unwrap().policies;
            policies.insert(name.into(), "{}".into());
        });
        let (_, plan) = fake.prepare_for(REGION, &teardown(|_| {})).await.unwrap();
        let role = step(&plan, "node-role");
        assert_eq!(role.action, SetupAction::Conflict, "{plan:?}");
        assert!(role.detail.contains(&format!("--policy-name {name}")));
    }
}

#[tokio::test(start_paused = true)]
async fn the_command_for_a_policy_with_a_long_path_is_whole_and_quoted() {
    let fake = furnished().await;
    let arn = format!(
        "arn:aws:iam::111122223333:policy/a$b/{}/end",
        "p".repeat(200)
    );
    fake.with(|world| world.roles.get_mut(NODE).unwrap().attached = vec![arn.clone()]);
    let (_, plan) = fake.prepare_for(REGION, &teardown(|_| {})).await.unwrap();
    let detail = &step(&plan, "node-role").detail;
    assert!(
        detail.ends_with(&format!("--policy-arn '{arn}'")),
        "{detail}"
    );
}

/// A setup brings back only one key: the one that is oldest.
#[tokio::test(start_paused = true)]
async fn only_the_key_that_a_setup_would_take_is_said_to_come_back() {
    let fake = FakeAws::default();
    fake.setup(REGION).await.unwrap();
    fake.with(|world| world.add_key(REGION, own_tags(REGION)));
    for delete in [false, true] {
        let spec = teardown(|s| s.delete_enrollment_key = delete);
        let (_, plan) = fake.prepare_for(REGION, &spec).await.unwrap();
        let spare = &step(&plan, "enrollment-key-key-2").detail;
        assert!(!spare.contains("next setup uses it"), "{spare}");
        assert!(!spare.contains("a setup brings"), "{spare}");
        if delete {
            assert!(spare.contains("aws kms cancel-key-deletion"), "{spare}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn what_cannot_be_read_never_counts_as_nothing() {
    for (action, code) in [
        ("DescribeInstances", "UnauthorizedOperation"),
        ("DescribeSpotInstanceRequests", "UnauthorizedOperation"),
        ("DescribeSecurityGroups", "UnauthorizedOperation"),
        ("GetRole", "AccessDenied"),
        ("ListRolePolicies", "AccessDenied"),
        ("GetRolePolicy", "AccessDenied"),
        ("ListAttachedRolePolicies", "AccessDenied"),
        ("ListInstanceProfilesForRole", "AccessDenied"),
        ("GetInstanceProfile", "AccessDenied"),
        ("GetBucketTagging", "AccessDenied"),
        ("ListBucketVersions", "AccessDenied"),
        ("ListBucketMultipartUploads", "AccessDenied"),
        ("ListKeys", "AccessDeniedException"),
        ("DescribeKey", "AccessDeniedException"),
    ] {
        let fake = furnished().await;
        let bucket = fake.with(|world| own_bucket(world));
        let refused = [Some(Fault::Refused(code))].into();
        fake.with(|world| world.faults.insert(action, refused));
        let err = fake.tear_down(REGION, everything(bucket)).await;
        assert_eq!(
            err.unwrap_err().code(),
            ProviderErrorCode::Provider,
            "{action}"
        );
        assert_eq!(writes(&fake), [] as [String; 0], "{action}");
    }
}

/// Everything in the way of a clean teardown, the step that says so, and what it says.
type Obstacle = (fn(&mut World), &'static str, &'static str);

const OBSTACLES: [Obstacle; 9] = [
    (
        |w| {
            let arn = "arn:aws:iam::aws:policy/ReadOnlyAccess";
            w.roles.get_mut(NODE).unwrap().attached = vec![arn.into()];
        },
        "node-role",
        "aws iam detach-role-policy --role-name kleya-node-eu-west-1 --policy-arn arn:aws",
    ),
    (
        |w| {
            let policies = &mut w.roles.get_mut(NODE).unwrap().policies;
            policies.insert("logs".into(), "{}".into());
        },
        "node-role",
        "aws iam delete-role-policy --role-name kleya-node-eu-west-1 --policy-name logs",
    ),
    (
        |w| {
            let mut other = w.profiles[NODE].clone();
            other.tags = Tags::new();
            w.profiles.insert("batch".into(), other);
        },
        "node-role",
        "--instance-profile-name batch",
    ),
    (
        |w| w.profiles.get_mut(NODE).unwrap().tags = Tags::new(),
        "node-role",
        "which is not kleya's, holds it too",
    ),
    (
        |w| w.profiles.get_mut(NODE).unwrap().roles = vec!["batch".into()],
        "node-profile",
        "--role-name batch",
    ),
    (
        |w| {
            let policies = &mut w.roles.get_mut(NODE).unwrap().policies;
            policies.insert("kleya-space-000000000000".into(), "{}".into());
        },
        "kleya-space-000000000000",
        "no longer that of kleya",
    ),
    (
        |w| {
            let tags = &mut w.roles.get_mut(NODE).unwrap().tags;
            tags.insert("kleya:setup".into(), "v2".into());
        },
        "node-role",
        "a newer kleya made it",
    ),
    (
        |w| {
            let id = w.aliases[REGION].clone();
            let tags = &mut w.key(&id).tags;
            tags.insert("kleya:setup".into(), "v2".into());
        },
        "enrollment-key",
        "a newer kleya made it",
    ),
    (
        |w| {
            let id = w.aliases[REGION].clone();
            w.key(&id).state = "Updating";
        },
        "enrollment-key",
        "in the state Updating",
    ),
];

#[tokio::test(start_paused = true)]
async fn what_others_added_is_a_conflict_with_the_way_out() {
    for (obstacle, id, text) in OBSTACLES {
        let fake = furnished().await;
        fake.with(obstacle);
        let spec = teardown(|s| s.delete_enrollment_key = true);
        let (prepared, plan) = fake.prepare_for(REGION, &spec).await.unwrap();
        let step = step(&plan, id);
        assert_eq!(step.action, SetupAction::Conflict, "{plan:?}");
        assert!(step.detail.contains(text), "{text}: {step:?}");
        assert!(!step.detail.contains("tag-role"), "{step:?}");
        // The plugin refuses too, whatever `kleya` asks for.
        for step in &plan.steps {
            let asked = prepared.step(&step.id, &CancellationToken::new()).await;
            assert_eq!(asked.unwrap_err().code(), ProviderErrorCode::ConfigInvalid);
        }
        assert_eq!(writes(&fake), [] as [String; 0], "{text}");
    }
}

#[tokio::test(start_paused = true)]
async fn what_does_not_have_the_tags_stays() {
    for tags in [Tags::new(), own_tags("eu-central-1")] {
        let fake = furnished().await;
        let bucket = fake.with(|world| {
            world.roles.get_mut(NODE).unwrap().tags = tags.clone();
            world.profiles.get_mut(NODE).unwrap().tags = tags.clone();
            let id = world.aliases[REGION].clone();
            world.key(&id).tags = tags.clone();
            world.groups[0].tags = tags.clone();
            let name = own_bucket(world);
            let bucket = world.buckets.all.get_mut(&name).unwrap();
            bucket.settings.insert("tagging", tagging(&tags));
            name
        });
        let plan = fake.tear_down(REGION, |s| s.delete_enrollment_key = true);
        let plan = plan.await.unwrap();
        assert!(plan.steps.iter().all(|s| s.action == SetupAction::Keep));
        assert!(plan.steps.len() >= 5, "each is named: {plan:?}");
        assert_eq!(writes(&fake), [] as [String; 0]);
        // Named, it is a conflict and still stays.
        let spec = teardown(everything(bucket));
        let (_, plan) = fake.prepare_for(REGION, &spec).await.unwrap();
        assert_eq!(step(&plan, "space-bucket").action, SetupAction::Conflict);
        assert!(!step(&plan, "space-bucket").detail.contains("tag-resource"));
    }
}

#[tokio::test(start_paused = true)]
async fn a_bucket_that_holds_anything_is_never_deleted() {
    let old = VERSION.replace("true", "false");
    let truncated = "<IsTruncated>true</IsTruncated>";
    for (versions, uploads, text) in [
        (VERSION, "", "1 objects, 0 old versions"),
        (old.as_str(), "", "0 objects, 1 old versions"),
        (MARKER, "", "1 delete markers"),
        (truncated, "", "or more"),
        ("", UPLOAD, "1 unfinished uploads"),
        ("", truncated, "0 unfinished uploads"),
    ] {
        let fake = furnished().await;
        let name = fake.with(|world| {
            let name = own_bucket(world);
            let bucket = world.buckets.all.get_mut(&name).unwrap();
            bucket.versions = versions.into();
            bucket.uploads = uploads.into();
            name
        });
        let spec = teardown(everything(name.clone()));
        let (_, plan) = fake.prepare_for(REGION, &spec).await.unwrap();
        let step = step(&plan, "space-bucket");
        assert_eq!(step.action, SetupAction::Conflict);
        assert!(step.detail.contains(text), "{text}: {step:?}");
        // Without the option it is kept, and nobody looks into it.
        fake.with(|world| world.calls.clear());
        fake.tear_down(REGION, |_| {}).await.unwrap();
        fake.with(|world| {
            assert!(world.buckets.all.contains_key(&name));
            let looked = |(action, _): &(String, _)| action.starts_with("ListBucket");
            assert!(!world.calls.iter().any(looked));
        });
    }
}

#[tokio::test(start_paused = true)]
async fn only_the_bucket_of_this_setup_can_be_named() {
    let fake = furnished().await;
    let other = fake.with(|world| {
        let mut names = world.buckets.all.keys();
        names
            .find(|name| name.contains("us-east-1"))
            .unwrap()
            .clone()
    });
    for name in ["my-bucket".to_owned(), other] {
        let err = fake.tear_down(REGION, everything(name)).await.unwrap_err();
        assert_eq!(err.code(), ProviderErrorCode::ConfigInvalid);
        assert!(err.to_string().contains("kleya-spaces-eu-west-1-"), "{err}");
        assert_eq!(writes(&fake), [] as [String; 0]);
    }
    // One of the right name that another account took meanwhile.
    let name = fake.with(|world| {
        let name = own_bucket(world);
        let stolen = Bucket::new("444455556666", REGION);
        world.buckets.all.insert(name.clone(), stolen);
        name
    });
    let spec = teardown(everything(name.clone()));
    let (_, plan) = fake.prepare_for(REGION, &spec).await.unwrap();
    assert_eq!(step(&plan, "space-bucket").action, SetupAction::Conflict);
    let plan = fake.tear_down(REGION, |_| {}).await.unwrap();
    assert_eq!(step(&plan, "space-bucket").action, SetupAction::Keep);
    // One that is gone already.
    fake.with(|world| world.buckets.all.remove(&name));
    let plan = fake.tear_down(REGION, everything(name)).await.unwrap();
    assert!(step(&plan, "space-bucket")
        .detail
        .contains("no such bucket"));
}

#[tokio::test(start_paused = true)]
async fn one_access_goes_alone_also_while_nodes_run() {
    let fake = furnished().await;
    fake.with(|world| world.instances.push(node("i-left", "running")));
    let access = |text: &str| {
        let access: SpaceAccess = text.parse().unwrap();
        move |spec: &mut SetupSpec| spec.space_access = vec![access]
    };
    let plan = fake.tear_down(REGION, access("my-bucket/team/work"));
    let plan = plan.await.unwrap();
    assert_eq!(plan.steps.len(), 1, "{plan:?}");
    assert_eq!(writes(&fake), ["DeleteRolePolicy"]);
    assert!(plan.next[1].ends_with("--space-access my-bucket/team/work"));
    fake.with(|world| {
        assert_eq!(world.roles[NODE].policies.len(), 2);
        assert!(world
            .calls
            .iter()
            .all(|(action, _)| action != "DescribeInstances"));
        world.calls.clear();
    });
    check_others(&fake);
    // A second run, and one with a slip of the pen, say that there is nothing.
    for text in ["my-bucket/team/work", "my-bucket/tema/work"] {
        let plan = fake.tear_down(REGION, access(text)).await.unwrap();
        assert_eq!(plan.steps[0].action, SetupAction::Keep);
        let why = format!("no access to {text} from kleya");
        assert!(plan.steps[0].detail.contains(&why), "{plan:?}");
    }
    assert_eq!(writes(&fake), [] as [String; 0]);
    fake.with(|world| world.roles.get_mut(NODE).unwrap().tags = Tags::new());
    let bucket = fake.with(|world| own_bucket(world));
    let spec = teardown(access(&format!("{bucket}/work")));
    let (_, plan) = fake.prepare_for(REGION, &spec).await.unwrap();
    assert_eq!(plan.steps[0].action, SetupAction::Conflict, "{plan:?}");
}

/// A plan as an operator reads it.
fn lines(plan: &SetupPlan) -> String {
    let step = |s: &SetupStep| {
        let (action, resource) = (s.action.as_str(), &s.resource);
        format!("{action} {resource} {}\n    {}\n", s.name, s.detail)
    };
    let steps: String = plan.steps.iter().map(step).collect();
    format!("{steps}\n{}\n", plan.next.join("\n"))
}

#[tokio::test(start_paused = true)]
async fn more_than_a_plan_holds_is_refused_and_counted() {
    let most = kleya_core::limits::SETUP_STEPS_MAX;
    for (count, fits) in [(most - 1, true), (most, true), (most + 1, false)] {
        let fake = FakeAws::default();
        let groups = (0..count).map(|n| group(&format!("sg-{n}"), REGION, own_tags(REGION)));
        fake.with(|world| world.groups = groups.collect());
        let done = fake.prepare_for(REGION, &teardown(|_| {})).await;
        assert_eq!(done.is_ok(), fits, "{count}");
        if let Err(err) = done {
            assert_eq!(err.code(), ProviderErrorCode::ConfigInvalid);
            assert!(err.to_string().contains("65 security groups"), "{err}");
        }
    }
}

/// Every call of a teardown that changes something.
const REMOVALS: [&str; 10] = [
    "DeleteRolePolicy",
    "RemoveRoleFromInstanceProfile",
    "DeleteInstanceProfile",
    "DeleteRole",
    "DeleteSecurityGroup",
    "DeleteBucket",
    "ScheduleKeyDeletion",
    "DeleteAlias",
    // Two more policies, so that each of them fails once.
    "DeleteRolePolicy",
    "DeleteRolePolicy",
];

#[tokio::test(start_paused = true)]
async fn a_run_after_a_failure_or_a_lost_answer_at_any_step_completes() {
    let mut nth = std::collections::BTreeMap::new();
    for action in REMOVALS {
        let before = *nth.entry(action).and_modify(|n| *n += 1).or_insert(0);
        for fault in [Fault::Refused("AccessDenied"), Fault::Lost] {
            let fake = furnished().await;
            let bucket = fake.with(|world| own_bucket(world));
            let mut faults = vec![None; before];
            faults.push(Some(fault));
            fake.with(|world| world.faults.insert(action, faults.into()));
            let named = everything(bucket.clone());
            let done = fake.tear_down(REGION, &named).await;
            if fault == Fault::Lost {
                // The SDK asks again and finds it done.
                assert!(done.is_ok(), "{action}: {done:?}");
            } else {
                assert!(done.is_err(), "{action}");
                fake.tear_down(REGION, &named).await.unwrap();
            }
            check_others(&fake);
            fake.with(|world| {
                assert!(!world.roles.contains_key(NODE) && !world.profiles.contains_key(NODE));
                assert!(!world.buckets.all.contains_key(&bucket), "{action}");
                assert!(!world.aliases.contains_key(REGION), "{action}");
                assert!(!world.groups.iter().any(|g| g.id == "sg-eu-west-1"));
            });
        }
    }
}

#[tokio::test(start_paused = true)]
async fn calls_at_the_same_moment_lead_to_a_new_reading() {
    for (action, code) in [
        ("DeleteRolePolicy", "ConcurrentModification"),
        ("RemoveRoleFromInstanceProfile", "ConcurrentModification"),
        ("DeleteInstanceProfile", "DeleteConflict"),
        ("DeleteRole", "DeleteConflict"),
        ("DeleteBucket", "OperationAborted"),
        ("DeleteBucket", "BucketNotEmpty"),
        ("ScheduleKeyDeletion", "KMSInvalidStateException"),
        ("GetBucketTagging", "NoSuchBucket"),
    ] {
        let fake = furnished().await;
        let bucket = fake.with(|world| own_bucket(world));
        let skip = usize::from(action == "GetBucketTagging");
        let faults = vec![None; skip].into_iter();
        let faults = faults.chain([Some(Fault::Refused(code))]);
        fake.with(|world| world.faults.insert(action, faults.collect()));
        let done = fake.tear_down(REGION, everything(bucket)).await;
        assert!(done.is_ok(), "{action} {code}: {done:?}");
        check_others(&fake);
    }
    // One that never ends is a conflict, and not an endless wait.
    let fake = furnished().await;
    let always = vec![Some(Fault::Refused("DeleteConflict")); 100];
    fake.with(|world| world.faults.insert("DeleteRole", always.into()));
    let err = fake.tear_down(REGION, |_| {}).await.unwrap_err();
    assert_eq!(err.code(), ProviderErrorCode::Conflict, "{err}");
}

#[tokio::test(start_paused = true)]
async fn a_group_in_use_is_pending_and_names_the_way_to_look() {
    let fake = furnished().await;
    fake.with(|world| world.groups[0].used = 1);
    let (prepared, _) = fake.prepare_for(REGION, &teardown(|_| {})).await.unwrap();
    let cancel = CancellationToken::new();
    let step = |id| prepared.step(id, &cancel);
    let Stepped::Pending(why) = step("security-group-sg-eu-west-1").await.unwrap() else {
        panic!("something uses it");
    };
    assert!(why.contains("aws ec2 describe-network-interfaces --region eu-west-1"));
    let again = step("security-group-sg-eu-west-1").await.unwrap();
    assert_eq!(again, Stepped::Done);
    check_others(&fake);
}

/// Something that happens between the plan and the step.
type Change = (&'static str, fn(&mut World), bool);

const CHANGES: [Change; 13] = [
    (
        "enrollment-policy",
        |w| w.roles.get_mut(NODE).unwrap().tags = Tags::new(),
        false,
    ),
    (
        "enrollment-policy",
        |w| {
            w.roles
                .get_mut(NODE)
                .unwrap()
                .policies
                .remove("kleya-enroll");
        },
        true,
    ),
    (
        "node-role",
        |w| w.roles.get_mut(NODE).unwrap().tags = Tags::new(),
        false,
    ),
    (
        "node-role",
        |w| w.roles.get_mut(NODE).unwrap().attached = vec!["arn:aws:iam::aws:policy/A".into()],
        false,
    ),
    (
        "node-profile",
        |w| w.profiles.get_mut(NODE).unwrap().tags = Tags::new(),
        false,
    ),
    (
        "node-profile",
        |w| w.instances.push(node("i-new", "pending")),
        false,
    ),
    (
        "space-bucket",
        |w| w.instances.push(node("i-new", "pending")),
        false,
    ),
    (
        "space-bucket",
        |w| {
            let name = own_bucket(w);
            w.buckets.all.get_mut(&name).unwrap().versions = VERSION.into();
        },
        false,
    ),
    (
        "space-bucket",
        |w| {
            let name = own_bucket(w);
            w.buckets
                .all
                .insert(name, Bucket::new("444455556666", REGION));
        },
        false,
    ),
    (
        "security-group-sg-eu-west-1",
        |w| w.groups[0].tags = Tags::new(),
        false,
    ),
    (
        "space-bucket",
        |w| {
            let name = own_bucket(w);
            w.buckets.all.remove(&name);
        },
        true,
    ),
    (
        "node-profile",
        |w| {
            w.profiles.remove(NODE);
        },
        true,
    ),
    (
        "security-group-sg-eu-west-1",
        |w| w.groups.retain(|g| g.id == "sg-old"),
        true,
    ),
];

#[tokio::test(start_paused = true)]
async fn what_changed_since_the_plan_is_looked_at_again() {
    for (id, change, done) in CHANGES {
        let fake = furnished().await;
        let bucket = fake.with(|world| own_bucket(world));
        let spec = teardown(everything(bucket));
        let (prepared, _) = fake.prepare_for(REGION, &spec).await.unwrap();
        fake.with(change);
        let ended = prepared.step(id, &CancellationToken::new()).await;
        match ended {
            Ok(Stepped::Done) if done => {}
            Err(err) if !done => assert_eq!(err.code(), ProviderErrorCode::Conflict, "{err}"),
            other => panic!("{id}: {other:?}"),
        }
        assert_eq!(writes(&fake), [] as [String; 0], "{id}");
    }
}

#[tokio::test(start_paused = true)]
async fn an_alias_that_names_another_key_by_now_stays() {
    let fake = furnished().await;
    let spec = teardown(|s| s.delete_enrollment_key = true);
    let (prepared, plan) = fake.prepare_for(REGION, &spec).await.unwrap();
    let own = fake.with(|world| {
        let own = world.aliases[REGION].clone();
        let other = world.add_key(REGION, Tags::new());
        world.aliases.insert(REGION.into(), other);
        own
    });
    let id = &step(&plan, "enrollment-key").id;
    prepared.step(id, &CancellationToken::new()).await.unwrap();
    assert_eq!(writes(&fake), ["ScheduleKeyDeletion"]);
    fake.with(|world| {
        assert_eq!(world.key(&own).state, "PendingDeletion");
        assert!(world.aliases.contains_key(REGION));
    });
}

#[tokio::test(start_paused = true)]
async fn another_account_than_the_pinned_one_is_refused_before_any_other_call() {
    let fake = furnished().await;
    let err = fake.tear_down(REGION, |s| s.account = Some("444455556666".into()));
    assert_eq!(
        err.await.unwrap_err().code(),
        ProviderErrorCode::ConfigInvalid
    );
    let calls = fake.with(|world| world.calls.iter().map(|c| c.0.clone()).collect::<Vec<_>>());
    assert_eq!(calls, ["GetCallerIdentity"]);
}

#[tokio::test(start_paused = true)]
async fn a_key_of_another_kind_and_keys_that_cannot_be_read_are_named() {
    let fake = furnished().await;
    fake.with(|world| {
        let id = world.aliases[REGION].clone();
        world.key(&id).spec = "RSA_2048";
        let secret = world.add_key(REGION, Tags::new());
        world.key(&secret).readable = false;
    });
    let plan = fake.tear_down(REGION, |s| s.delete_enrollment_key = true);
    let plan = plan.await.unwrap();
    assert_eq!(step(&plan, "enrollment-key").action, SetupAction::Keep);
    let last = plan.next.last().unwrap();
    assert!(last.contains("the tags of 1 KMS keys"), "{last}");
    assert!(!writes(&fake).contains(&"ScheduleKeyDeletion".to_owned()));
}

/// Two teardowns, or a teardown and a setup, with every pause of the one between two calls of the
/// other. Nobody is told that AWS failed, and a last run of the teardown leaves nothing.
async fn race(calls: usize, setup: bool) -> bool {
    let fake = FakeAws::default();
    fake.setup(REGION).await.unwrap();
    fake.with(|world| {
        world.groups.push(group("sg-1", REGION, own_tags(REGION)));
        world.calls.clear();
    });
    fake.take_turns(&[
        ("a", Until::Calls(calls)),
        ("b", Until::End),
        ("a", Until::End),
    ]);
    let keys = |s: &mut SetupSpec| s.delete_enrollment_key = true;
    let (a, b) = (fake.run("a"), fake.run("b"));
    let one = async {
        let done = a.tear_down(REGION, keys).await.map(drop);
        a.end();
        done
    };
    let other = async {
        let done = if setup {
            b.setup(REGION).await.map(drop)
        } else {
            b.tear_down(REGION, keys).await.map(drop)
        };
        b.end();
        done
    };
    let (one, other): (Result<(), AwsPluginError>, _) = tokio::join!(one, other);
    for done in [&one, &other] {
        if let Err(err) = done {
            assert_eq!(
                err.code(),
                ProviderErrorCode::Conflict,
                "after {calls} calls: {err}"
            );
        }
    }
    assert!(setup || (one.is_ok() && other.is_ok()), "{one:?} {other:?}");
    let more = fake.with(|world| world.calls.len()) > calls;
    fake.tear_down(REGION, keys).await.unwrap();
    fake.with(|world| {
        assert!(world.unexpected.is_empty(), "{:?}", world.unexpected);
        assert!(world.roles.is_empty() && world.profiles.is_empty() && world.groups.is_empty());
        assert!(world.aliases.is_empty());
        assert!(world.keys.iter().all(|key| key.state == "PendingDeletion"));
    });
    // Whatever happened, a setup starts from there.
    fake.setup(REGION).await.unwrap();
    check_complete(&fake, REGION);
    more
}

/// Calls of a teardown of one region, at the least.
const CALLS_MIN: usize = 40;

#[tokio::test(start_paused = true)]
async fn two_teardowns_at_once_remove_everything() {
    let mut calls = 0;
    while race(calls, false).await {
        calls += 1;
    }
    assert!(calls > CALLS_MIN);
}

#[tokio::test(start_paused = true)]
async fn a_setup_during_a_teardown_ends_in_a_state_that_both_can_go_on_from() {
    let mut calls = 0;
    while race(calls, true).await {
        calls += 1;
    }
    assert!(calls > CALLS_MIN);
}

#[tokio::test(start_paused = true)]
async fn nothing_is_changed_by_a_plan() {
    let fake = furnished().await;
    let bucket = fake.with(|world| own_bucket(world));
    let spec = teardown(everything(bucket));
    let (_, plan) = fake.prepare_for(REGION, &spec).await.unwrap();
    fake.with(|world| assert!(!world.calls.iter().any(|(action, _)| is_write(action))));
    insta::assert_snapshot!("plan_of_everything", lines(&plan));
    let (_, plan) = fake.prepare_for(REGION, &teardown(|_| {})).await.unwrap();
    insta::assert_snapshot!("plan_without_options", lines(&plan));
}
