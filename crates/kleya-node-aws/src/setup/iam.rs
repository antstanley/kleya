//! The role of the Nodes, its policy for the enrollment, and the instance profile.

use super::{
    plan::{enroll_policy, ownership_tags, trust_policy, Profile, Role, Tags, ENROLL_POLICY},
    Acted, Place,
};
use crate::{ec2::has_code, patience::Patience, AwsPluginError, Result};
use aws_sdk_iam::{types::Tag, Client};
use serde_json::Value;

/// What IAM answers about a role or instance profile that does not exist, or not yet everywhere.
const UNSEEN: &str = "NoSuchEntity";
const EXISTS: &str = "EntityAlreadyExists";
/// What it answers if two calls would make the same thing at the same moment.
const AT_ONCE: &str = "ConcurrentModification";

fn tags_of(tags: &[Tag]) -> Tags {
    let pairs = tags.iter();
    pairs
        .map(|tag| (tag.key().to_owned(), tag.value().to_owned()))
        .collect()
}

fn own_tags(place: &Place) -> Result<Vec<Tag>> {
    let tags = ownership_tags(&place.region).into_iter();
    tags.map(|(key, value)| Tag::builder().key(key).value(value).build())
        .collect::<Result<_, _>>()
        .map_err(AwsPluginError::sdk)
}

/// Decode a policy document, which IAM returns percent-encoded.
///
/// One that is not JSON is `null`, and so differs from every document that kleya writes.
pub(super) fn document(encoded: &str) -> Value {
    let mut bytes = Vec::with_capacity(encoded.len());
    let mut rest = encoded.as_bytes();
    while let Some((&first, tail)) = rest.split_first() {
        let hex = tail.get(..2).and_then(|hex| std::str::from_utf8(hex).ok());
        let escaped = hex.and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match escaped {
            Some(byte) if first == b'%' => {
                bytes.push(byte);
                rest = &tail[2..];
            }
            _ => {
                bytes.push(first);
                rest = tail;
            }
        }
    }
    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
}

/// Read the role of the Nodes. Its policy is read only on `with_policy`.
pub async fn read_role(iam: &Client, place: &Place, with_policy: bool) -> Result<Option<Role>> {
    let name = place.node_role();
    let out = match iam.get_role().role_name(&name).send().await {
        Ok(out) => out,
        Err(err) if has_code(&err, UNSEEN) => return Ok(None),
        Err(err) => {
            let what = format!("cannot read the IAM role {name}");
            return Err(AwsPluginError::sdk(err).leaving(what));
        }
    };
    let role = out.role().ok_or(AwsPluginError::MissingField("role"))?;
    let enroll_policy = if with_policy {
        read_policy(iam, &name).await?
    } else {
        None
    };
    Ok(Some(Role {
        tags: tags_of(role.tags()),
        trust: document(role.assume_role_policy_document().unwrap_or_default()),
        enroll_policy,
    }))
}

async fn read_policy(iam: &Client, role: &str) -> Result<Option<Value>> {
    let request = iam.get_role_policy().role_name(role);
    match request.policy_name(ENROLL_POLICY).send().await {
        Ok(out) => Ok(Some(document(out.policy_document()))),
        Err(err) if has_code(&err, UNSEEN) => Ok(None),
        Err(err) => {
            let what = format!("cannot read the policy {ENROLL_POLICY} of the IAM role {role}");
            Err(AwsPluginError::sdk(err).leaving(what))
        }
    }
}

/// Read the instance profile of the Nodes.
pub async fn read_profile(iam: &Client, place: &Place) -> Result<Option<Profile>> {
    let name = place.node_role();
    let request = iam.get_instance_profile().instance_profile_name(&name);
    let out = match request.send().await {
        Ok(out) => out,
        Err(err) if has_code(&err, UNSEEN) => return Ok(None),
        Err(err) => {
            let what = format!("cannot read the IAM instance profile {name}");
            return Err(AwsPluginError::sdk(err).leaving(what));
        }
    };
    let profile = out
        .instance_profile()
        .ok_or(AwsPluginError::MissingField("instance_profile"))?;
    let roles = profile.roles().iter();
    Ok(Some(Profile {
        arn: profile.arn().to_owned(),
        tags: tags_of(profile.tags()),
        roles: roles.map(|role| role.role_name().to_owned()).collect(),
    }))
}

/// Make the role with its tags and its trust policy.
pub async fn create_role(iam: &Client, place: &Place) -> Result<Acted> {
    let made = iam
        .create_role()
        .role_name(place.node_role())
        .description("Role of Kleya Nodes")
        .assume_role_policy_document(trust_policy(place).to_string())
        .set_tags(Some(own_tags(place)?))
        .send()
        .await;
    match made {
        Ok(_) => Ok(Acted::Done),
        Err(err) if has_code(&err, EXISTS) || has_code(&err, AT_ONCE) => Ok(Acted::LookAgain),
        Err(err) => Err(AwsPluginError::sdk(err)),
    }
}

/// Replace the trust policy of the role.
pub async fn update_role(iam: &Client, place: &Place, patience: Patience<'_>) -> Result<Acted> {
    let policy = trust_policy(place).to_string();
    let call = || {
        let request = iam.update_assume_role_policy();
        let request = request.role_name(place.node_role());
        request.policy_document(&policy).send()
    };
    let done = patience.persist(&[UNSEEN], call).await?;
    done.map(|_| Acted::Done).map_err(AwsPluginError::sdk)
}

/// Write the policy with which a Node opens its enrollment secret.
pub async fn put_policy(
    iam: &Client,
    place: &Place,
    key_arn: &str,
    patience: Patience<'_>,
) -> Result<Acted> {
    assert!(key_arn.starts_with("arn:"), "a policy for one key alone");
    let policy = enroll_policy(key_arn).to_string();
    let call = || {
        let request = iam.put_role_policy().role_name(place.node_role());
        let request = request.policy_name(ENROLL_POLICY);
        request.policy_document(&policy).send()
    };
    let done = patience.persist(&[UNSEEN], call).await?;
    done.map(|_| Acted::Done).map_err(AwsPluginError::sdk)
}

/// Make the instance profile with its tags, and add the role.
pub async fn create_profile(iam: &Client, place: &Place, patience: Patience<'_>) -> Result<Acted> {
    let name = place.node_role();
    let made = iam
        .create_instance_profile()
        .instance_profile_name(&name)
        .set_tags(Some(own_tags(place)?))
        .send()
        .await;
    match made {
        Ok(_) => {}
        Err(err) if has_code(&err, EXISTS) || has_code(&err, AT_ONCE) => {
            return Ok(Acted::LookAgain);
        }
        Err(err) => return Err(AwsPluginError::sdk(err)),
    }
    add_role(iam, place, patience).await.map_err(|err| {
        err.leaving(format!(
            "the IAM instance profile {name} exists, but without its role"
        ))
    })
}

/// Add the role to the instance profile, which holds none.
pub async fn add_role(iam: &Client, place: &Place, patience: Patience<'_>) -> Result<Acted> {
    let name = place.node_role();
    let call = || {
        let request = iam.add_role_to_instance_profile().role_name(&name);
        request.instance_profile_name(&name).send()
    };
    match patience.persist(&[UNSEEN], call).await? {
        Ok(_) => Ok(Acted::Done),
        // It holds a role by now, and IAM allows only one.
        Err(err) if has_code(&err, "LimitExceeded") || has_code(&err, EXISTS) => {
            Ok(Acted::LookAgain)
        }
        Err(err) => Err(AwsPluginError::sdk(err)),
    }
}
