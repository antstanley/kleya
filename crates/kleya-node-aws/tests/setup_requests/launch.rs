//! What a launch with a secret takes from a setup.

use crate::{
    fake::REGION,
    runs::complete,
    world::{key_arn, own_tags, World, ACCOUNT},
};
use kleya_node_aws::{config::AwsProviderConfig, enrollment::preflight};
use node_core::ProviderErrorCode;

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
