//! What a launch with a secret takes from a setup.

use crate::{
    fake::{FakeAws, REGION},
    runs::complete,
    world::{key_arn, own_tags, Fault, World, ACCOUNT},
};
use kleya_core::remote::Enrollment;
use kleya_node_aws::{
    backend::{ComputeBackend, LaunchOutcome, Verified},
    config::{ArchArtifacts, ArtifactPin, AwsProviderConfig, ReleaseArtifacts},
    ec2::Ec2Backend,
    enrollment::preflight,
    AwsPluginError,
};
use node_core::{NodeLaunchSpec, ProviderErrorCode, ProviderNodeId};
use serde_json::json;
use tokio_util::sync::CancellationToken;

const NODE: &str = "kleya-node-eu-west-1";

#[tokio::test(start_paused = true)]
async fn a_launch_finds_the_key_that_a_setup_made_and_changes_nothing() {
    let fake = complete().await;
    let cfg = AwsProviderConfig::default();
    let (scope, key) = preflight(&fake.sdk(REGION), &cfg).await.unwrap();
    assert_eq!(scope, format!("{ACCOUNT}/{REGION}"));
    assert_eq!(key, key_arn(REGION, "key-1"));
    assert_eq!(fake.with(|world| world.writes()), [] as [String; 0]);
}

#[tokio::test(start_paused = true)]
async fn a_launch_without_a_whole_setup_names_the_command() {
    let damages: [fn(&mut World); 10] = [
        |w| w.aliases.clear(),
        |w| w.key("key-1").state = "Disabled",
        |w| w.key("key-1").tags.clear(),
        |w| w.key("key-1").spec = "RSA_2048",
        |w| w.roles.clear(),
        |w| w.roles.get_mut(NODE).unwrap().tags.clear(),
        |w| w.profiles.clear(),
        |w| w.profiles.get_mut(NODE).unwrap().tags = own_tags("us-east-1"),
        |w| w.profiles.get_mut(NODE).unwrap().roles.clear(),
        |w| w.profiles.get_mut(NODE).unwrap().roles = vec!["other".into()],
    ];
    for (at, damage) in damages.into_iter().enumerate() {
        let fake = complete().await;
        fake.with(damage);
        let cfg = AwsProviderConfig::default();
        let err = preflight(&fake.sdk(REGION), &cfg).await.unwrap_err();
        assert_eq!(err.code(), ProviderErrorCode::ConfigInvalid, "{at}");
        let text = err.sanitized_message();
        let command = "kleya node provider setup aws --region eu-west-1";
        assert!(text.contains(command), "{at}: {text}");
        assert!(text.contains("--enrollment fingerprint"), "{at}: {text}");
        assert_eq!(fake.with(|world| world.writes()), [] as [String; 0]);
    }
}

#[tokio::test(start_paused = true)]
async fn the_configured_resources_come_before_those_of_a_setup() {
    let fake = complete().await;
    let own = fake.with(|world| {
        let role = vec!["own-role".to_owned()];
        let tags = crate::world::Tags::new();
        let profile = crate::world::Profile { tags, roles: role };
        world.profiles.insert("own".into(), profile);
        world.add_key(REGION, crate::world::Tags::new())
    });
    let cfg = AwsProviderConfig {
        enrollment_key_arn: Some(key_arn(REGION, &own)),
        instance_profile_arn: Some(format!("arn:aws:iam::{ACCOUNT}:instance-profile/own")),
        ..AwsProviderConfig::default()
    };
    let (_, key) = preflight(&fake.sdk(REGION), &cfg).await.unwrap();
    assert_eq!(key, key_arn(REGION, &own));

    fake.with(|world| world.key(&own).state = "Disabled");
    let err = preflight(&fake.sdk(REGION), &cfg).await.unwrap_err();
    assert_eq!(err.code(), ProviderErrorCode::ConfigInvalid);
    let pinned = AwsProviderConfig {
        account_id: Some("444455556666".into()),
        ..cfg
    };
    fake.with(|world| world.calls.clear());
    let err = preflight(&fake.sdk(REGION), &pinned).await.unwrap_err();
    assert_eq!(err.code(), ProviderErrorCode::ConfigInvalid);
    fake.with(|world| assert_eq!(world.calls.len(), 1));
}

#[tokio::test(start_paused = true)]
async fn what_a_newer_kleya_made_needs_an_update_and_no_setup() {
    let fake = complete().await;
    fake.with(|w| {
        let tags = &mut w.roles.get_mut(NODE).unwrap().tags;
        tags.insert("kleya:setup".into(), "v2".into());
    });
    let cfg = AwsProviderConfig::default();
    let err = preflight(&fake.sdk(REGION), &cfg).await.unwrap_err();
    assert_eq!(err.code(), ProviderErrorCode::ConfigInvalid);
    let text = err.sanitized_message();
    assert!(text.contains("`kleya update`"), "{text}");
    assert!(!text.contains("setup aws"), "{text}");
}

/// A dry run of a launch with a secret, which finds its instance profile by itself.
async fn dry_run(fake: &FakeAws) -> Result<LaunchOutcome, AwsPluginError> {
    let pin = |name: &str| ArtifactPin {
        url: format!("https://releases.kleya.dev/test/{name}"),
        sha256: "a".repeat(64),
    };
    let binaries = ArchArtifacts {
        kleyad: pin("kleyad"),
        kleya_noded: pin("kleya-noded"),
        kleya: pin("kleya"),
        kleya_enroll_aws: Some(pin("kleya-enroll-aws")),
        kleya_spaced: None,
    };
    let cfg = AwsProviderConfig {
        ami_id: Some("ami-0123456789abcdef0".into()),
        subnet_id: Some("subnet-0123456789abcdef0".into()),
        artifacts: ReleaseArtifacts {
            arm64: Some(binaries.clone()),
            x86_64: Some(binaries),
        },
        ..AwsProviderConfig::default()
    };
    let spec = NodeLaunchSpec {
        name: "devbox".into(),
        launch_nonce: "1".repeat(64),
        controller: "2".repeat(64),
        backend: None,
        enrollment: Enrollment::Secret,
        delivery_key: Some(key_arn(REGION, "key-1")),
        instance_type: None,
        market: None,
        disk_gib: None,
        enabled_capabilities: vec!["nodes".into()],
        release_artifacts: Vec::new(),
        dry_run: true,
        provider_config: json!({}),
    };
    let backend = Ec2Backend::new(fake.sdk(REGION), cfg);
    backend.launch(&spec, &CancellationToken::new()).await
}

#[tokio::test(start_paused = true)]
async fn the_launch_itself_checks_whose_role_it_gives_to_a_node() {
    let fake = complete().await;
    let outcome = dry_run(&fake).await.unwrap();
    assert!(matches!(outcome, LaunchOutcome::DryRun(_)), "{outcome:?}");
    // Somebody has put another role in its place since the preflight.
    fake.with(|w| w.roles.get_mut(NODE).unwrap().tags.clear());
    let err = dry_run(&fake).await.unwrap_err();
    assert_eq!(err.code(), ProviderErrorCode::ConfigInvalid, "{err}");
    assert!(err.to_string().contains("the IAM role"), "{err}");
    fake.with(|world| assert!(world.unexpected.is_empty(), "{:?}", world.unexpected));
}

#[tokio::test(start_paused = true)]
async fn a_backend_verifies_only_what_the_enrollment_mode_needs() {
    let scope = format!("{ACCOUNT}/{REGION}");
    let fake = complete().await;
    let backend = Ec2Backend::new(fake.sdk(REGION), AwsProviderConfig::default());
    let expected = Verified {
        scope: scope.clone(),
        delivery_key: Some(key_arn(REGION, "key-1")),
    };
    assert_eq!(
        backend.preflight(Enrollment::Secret).await.unwrap(),
        expected
    );

    // A fingerprint needs no setup.
    let fake = FakeAws::default();
    let backend = Ec2Backend::new(fake.sdk(REGION), AwsProviderConfig::default());
    let expected = Verified {
        scope,
        delivery_key: None,
    };
    assert_eq!(
        backend.preflight(Enrollment::Fingerprint).await.unwrap(),
        expected
    );
    fake.with(|world| assert_eq!(world.calls.len(), 1, "{:?}", world.calls));
    // But the record of the Node has to say in which account it is.
    for enrollment in [Enrollment::Fingerprint, Enrollment::Secret] {
        let denied = Some(Fault::Refused("AccessDenied"));
        fake.with(|world| world.faults.insert("GetCallerIdentity", [denied].into()));
        let err = backend.preflight(enrollment).await.unwrap_err();
        assert_eq!(err.code(), ProviderErrorCode::Provider, "{err}");
        let told = err.to_string().contains("nothing was started");
        assert_eq!(told, enrollment == Enrollment::Fingerprint, "{err}");
    }

    // It keeps the pin.
    let pinned = AwsProviderConfig {
        account_id: Some("444455556666".into()),
        ..AwsProviderConfig::default()
    };
    let backend = Ec2Backend::new(fake.sdk(REGION), pinned);
    let err = backend
        .preflight(Enrollment::Fingerprint)
        .await
        .unwrap_err();
    assert_eq!(err.code(), ProviderErrorCode::ConfigInvalid);
}

#[tokio::test(start_paused = true)]
async fn a_node_is_not_looked_up_or_ended_in_another_account_than_the_pinned_one() {
    let id = ProviderNodeId::new("i-0123456789abcdef0").unwrap();
    let cfg = |account: &str| AwsProviderConfig {
        account_id: Some(account.into()),
        ..AwsProviderConfig::default()
    };
    let fake = FakeAws::default();
    let backend = Ec2Backend::new(fake.sdk(REGION), cfg("444455556666"));
    let refused = [
        backend.terminate(&id).await.unwrap_err(),
        backend.describe(&id).await.unwrap_err(),
        backend.list(Some("dev")).await.unwrap_err(),
    ];
    for err in refused {
        assert_eq!(err.code(), ProviderErrorCode::ConfigInvalid, "{err}");
    }
    // Only the account was asked for, once for each.
    fake.with(|world| {
        assert_eq!(world.calls.len(), 3, "{:?}", world.calls);
        assert!(world
            .calls
            .iter()
            .all(|call| call.0.contains("GetCallerIdentity")));
    });

    // The same pin with the right account is no obstacle.
    let backend = Ec2Backend::new(fake.sdk(REGION), cfg(ACCOUNT));
    backend.preflight(Enrollment::Fingerprint).await.unwrap();
}
