//! The role of the Nodes, its policy for the enrollment, and the instance profile.

use super::{
    plan::{ownership_tags, trust_policy, Profile, Role, Tags},
    removal::Holder,
    Acted, Place,
};
use crate::{ec2::has_code, patience::Patience, AwsPluginError, Result};
use aws_sdk_iam::{
    error::{ProvideErrorMetadata, SdkError},
    types::Tag,
    Client,
};
use serde_json::Value;
use std::collections::BTreeMap;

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

/// Read the role of the Nodes. Its inline policies are read only on `with_policies`.
pub async fn read_role(iam: &Client, place: &Place, with_policies: bool) -> Result<Option<Role>> {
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
    let policies = if with_policies {
        read_policies(iam, &name).await?
    } else {
        BTreeMap::new()
    };
    Ok(Some(Role {
        tags: tags_of(role.tags()),
        trust: document(role.assume_role_policy_document().unwrap_or_default()),
        policies,
    }))
}

/// Read every inline policy of the role, also those that others added.
async fn read_policies(iam: &Client, role: &str) -> Result<BTreeMap<String, Value>> {
    let mut policies = BTreeMap::new();
    let request = iam.list_role_policies().role_name(role);
    let mut pages = request.into_paginator().send();
    while let Some(page) = pages.next().await {
        let page = match page {
            Ok(page) => page,
            // The role is not known everywhere yet, or was deleted since it was read.
            Err(err) if has_code(&err, UNSEEN) => break,
            Err(err) => {
                let what = format!("cannot list the policies of the IAM role {role}");
                return Err(AwsPluginError::sdk(err).leaving(what));
            }
        };
        for name in page.policy_names() {
            let request = iam.get_role_policy().role_name(role);
            match request.policy_name(name).send().await {
                Ok(out) => {
                    policies.insert(name.clone(), document(out.policy_document()));
                }
                Err(err) if has_code(&err, UNSEEN) => {}
                Err(err) => {
                    let what = format!("cannot read the policy {name} of the IAM role {role}");
                    return Err(AwsPluginError::sdk(err).leaving(what));
                }
            }
        }
    }
    Ok(policies)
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

/// Write the inline policy `name` of the role.
pub async fn put_policy(
    iam: &Client,
    place: &Place,
    name: &str,
    policy: &Value,
    patience: Patience<'_>,
) -> Result<Acted> {
    assert!(name.starts_with("kleya-"), "other policies are not kleya's");
    let policy = policy.to_string();
    let call = || {
        let request = iam.put_role_policy().role_name(place.node_role());
        request.policy_name(name).policy_document(&policy).send()
    };
    match patience.persist(&[UNSEEN], call).await? {
        Ok(_) => Ok(Acted::Done),
        Err(err) if has_code(&err, AT_ONCE) => Ok(Acted::LookAgain),
        Err(err) => Err(AwsPluginError::sdk(err)),
    }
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

/// Read the role of the Nodes with everything that others may have tied to it.
pub async fn read_holder(iam: &Client, place: &Place) -> Result<Option<Holder>> {
    let name = place.node_role();
    let Some(role) = read_role(iam, place, true).await? else {
        return Ok(None);
    };
    let unread = |err: AwsPluginError, what: &str| {
        err.leaving(format!("cannot list the {what} of the IAM role {name}"))
    };
    let (mut attached, mut profiles) = (Vec::new(), Vec::new());
    let request = iam.list_attached_role_policies().role_name(&name);
    let mut pages = request.into_paginator().send();
    while let Some(page) = pages.next().await {
        match page {
            Ok(page) => {
                let policies = page.attached_policies().iter();
                attached.extend(policies.filter_map(|p| p.policy_arn().map(ToOwned::to_owned)));
            }
            Err(err) if has_code(&err, UNSEEN) => return Ok(None),
            Err(err) => return Err(unread(AwsPluginError::sdk(err), "attached policies")),
        }
    }
    let request = iam.list_instance_profiles_for_role().role_name(&name);
    let mut pages = request.into_paginator().send();
    while let Some(page) = pages.next().await {
        match page {
            Ok(page) => {
                let found = page.instance_profiles().iter();
                profiles.extend(found.map(|p| p.instance_profile_name().to_owned()));
            }
            Err(err) if has_code(&err, UNSEEN) => return Ok(None),
            Err(err) => return Err(unread(AwsPluginError::sdk(err), "instance profiles")),
        }
    }
    Ok(Some(Holder {
        role,
        attached,
        profiles,
    }))
}

/// Whether a deletion is done, or something is in its way that a new reading can show.
fn deleted<T, E>(answer: Result<T, SdkError<E>>) -> Result<Acted>
where
    E: ProvideErrorMetadata + std::error::Error + Send + Sync + 'static,
{
    match answer {
        Ok(_) => Ok(Acted::Done),
        Err(err) if has_code(&err, UNSEEN) => Ok(Acted::Done),
        Err(err) if has_code(&err, AT_ONCE) || has_code(&err, "DeleteConflict") => {
            Ok(Acted::LookAgain)
        }
        Err(err) => Err(AwsPluginError::sdk(err)),
    }
}

/// Delete the inline policy `name` of the role.
pub async fn delete_policy(iam: &Client, place: &Place, name: &str) -> Result<Acted> {
    assert!(name.starts_with("kleya-"), "other policies are not kleya's");
    let request = iam.delete_role_policy().role_name(place.node_role());
    deleted(request.policy_name(name).send().await)
}

/// Take the role out of the instance profile, which holds no other, and delete the profile.
pub async fn delete_profile(iam: &Client, place: &Place, profile: &Profile) -> Result<Acted> {
    let name = place.node_role();
    assert!(profile.roles.iter().all(|role| *role == name));
    if !profile.roles.is_empty() {
        let request = iam.remove_role_from_instance_profile();
        let request = request.instance_profile_name(&name).role_name(&name);
        if deleted(request.send().await)? != Acted::Done {
            return Ok(Acted::LookAgain);
        }
    }
    let request = iam.delete_instance_profile();
    let answer = request.instance_profile_name(&name).send().await;
    deleted(answer).map_err(|err| {
        err.leaving(format!(
            "the IAM instance profile {name} exists, but without its role"
        ))
    })
}

/// Delete the role, which IAM refuses while anything is left on it.
pub async fn delete_role(iam: &Client, place: &Place) -> Result<Acted> {
    let request = iam.delete_role().role_name(place.node_role());
    deleted(request.send().await)
}
