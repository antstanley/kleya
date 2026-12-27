//! The planner: from what was read, the step for each resource. It asks AWS nothing.

use super::{
    space::{self, BucketReading, Elsewhere, Wanted},
    Place,
};
use crate::{AwsPluginError, Result};
use node_core::{SetupAction, SetupStep, SpaceAccess};
use serde_json::{json, Value};
use std::collections::BTreeMap;

/// Alias of the key that seals enrollment secrets.
pub const KEY_ALIAS: &str = "alias/kleya-enroll";
/// Name of the inline policy with which a Node opens what was sealed for it.
pub const ENROLL_POLICY: &str = "kleya-enroll";
/// Length of the ID of a KMS key.
const KEY_ID_CHARS: usize = 36;
/// Version of the graph of resources, in the tag `kleya:setup`.
const SETUP_VERSION: u32 = 1;

/// Tags of a resource.
pub type Tags = BTreeMap<String, String>;

/// The three tags that say that a resource is kleya's, for the Nodes of `region`.
#[must_use]
pub fn ownership_tags(region: &str) -> [(&'static str, String); 3] {
    assert_ne!(region, "", "a setup is for one region");
    [
        ("kleya:managed", "true".into()),
        ("kleya:setup", format!("v{SETUP_VERSION}")),
        ("kleya:region", region.into()),
    ]
}

/// The state of a KMS key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyState {
    Enabled,
    Disabled,
    PendingDeletion,
    /// Any other, in which kleya can do nothing about it.
    Other(String),
}

/// A KMS key, as it was read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Key {
    pub id: String,
    pub arn: String,
    pub tags: Tags,
    pub state: KeyState,
    /// Whether it is a symmetric key of the account that KMS itself made.
    pub seals: bool,
    /// Whether KMS renews its material each year. `None` if that was not read.
    pub rotates: Option<bool>,
}

/// What was found for the enrollment key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyReading {
    /// No alias, and no key with the tags among those that could be read.
    Absent { unreadable: usize },
    /// The key that the alias names.
    Aliased(Key),
    /// A key with the tags to which no alias leads.
    Unaliased(Key),
}

/// The role of the Nodes, as it was read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Role {
    pub tags: Tags,
    pub trust: Value,
    /// Its inline policies by name, also those of others. Empty if they were not read.
    pub policies: BTreeMap<String, Value>,
}

/// The instance profile of the Nodes, as it was read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Profile {
    pub arn: String,
    pub tags: Tags,
    pub roles: Vec<String>,
}

/// Everything that was read for one plan.
#[derive(Debug, Clone, PartialEq)]
pub struct Readings {
    pub key: KeyReading,
    pub role: Option<Role>,
    pub profile: Option<Profile>,
    /// The bucket of the setup, if a Space needs it.
    pub bucket: Option<BucketReading>,
    /// The other buckets that Nodes get access to.
    pub elsewhere: BTreeMap<String, Elsewhere>,
}

/// A resource of the setup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Component {
    EnrollmentKey,
    NodeRole,
    EnrollmentPolicy,
    NodeProfile,
    SpaceBucket,
    /// The policy that gives access to one Space.
    SpaceAccess(SpaceAccess),
}

impl Component {
    /// Every one that Nodes on EC2 need, each after those that it refers to.
    pub const EC2: [Self; 4] = [
        Self::EnrollmentKey,
        Self::NodeRole,
        Self::EnrollmentPolicy,
        Self::NodeProfile,
    ];

    /// ID of its step.
    #[must_use]
    pub fn id(&self) -> String {
        match self {
            Self::EnrollmentKey => "enrollment-key".into(),
            Self::NodeRole => "node-role".into(),
            Self::EnrollmentPolicy => "enrollment-policy".into(),
            Self::NodeProfile => "node-profile".into(),
            Self::SpaceBucket => "space-bucket".into(),
            Self::SpaceAccess(access) => space::policy_name(access),
        }
    }

    const fn resource(&self) -> &'static str {
        match self {
            Self::EnrollmentKey => "kms-key",
            Self::NodeRole => "iam-role",
            Self::EnrollmentPolicy | Self::SpaceAccess(_) => "iam-role-policy",
            Self::NodeProfile => "iam-instance-profile",
            Self::SpaceBucket => "s3-bucket",
        }
    }

    fn name(&self, place: &Place) -> String {
        match self {
            Self::EnrollmentKey => KEY_ALIAS.into(),
            Self::NodeRole | Self::NodeProfile => place.node_role(),
            Self::EnrollmentPolicy => format!("{}/{ENROLL_POLICY}", place.node_role()),
            Self::SpaceBucket => place.space_bucket(),
            Self::SpaceAccess(access) => {
                format!("{}/{}", place.node_role(), space::policy_name(access))
            }
        }
    }

    /// What it refers to, which has to be in place before it. A bucket from elsewhere has no step.
    const fn needs(&self) -> &'static [Self] {
        match self {
            Self::EnrollmentKey | Self::NodeRole | Self::SpaceBucket => &[],
            Self::EnrollmentPolicy => &[Self::EnrollmentKey, Self::NodeRole],
            Self::NodeProfile => &[Self::NodeRole],
            Self::SpaceAccess(_) => &[Self::NodeRole, Self::SpaceBucket],
        }
    }
}

/// What has to happen to one resource.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    pub action: SetupAction,
    pub detail: String,
}

impl Verdict {
    pub(super) fn new(action: SetupAction, detail: impl Into<String>) -> Self {
        let detail = detail.into();
        Self { action, detail }
    }

    pub(super) fn conflict(detail: impl Into<String>) -> Self {
        Self::new(SetupAction::Conflict, detail)
    }

    /// Nothing to do, or the `changes` to a resource.
    pub(super) fn of_changes(kept: &str, changes: &[&str]) -> Self {
        if changes.is_empty() {
            Self::new(SetupAction::Keep, kept)
        } else {
            Self::new(SetupAction::Update, changes.join(", "))
        }
    }
}

/// A component with its verdict.
pub type Planned = (Component, Verdict);

/// The policy that lets only EC2 give the role to an instance.
#[must_use]
pub fn trust_policy(place: &Place) -> Value {
    json!({
        "Version": "2012-10-17",
        "Statement": [{
            "Effect": "Allow",
            "Principal": { "Service": place.ec2_principal() },
            "Action": "sts:AssumeRole",
        }],
    })
}

/// The policy that lets an instance open only what was sealed for itself.
#[must_use]
pub fn enroll_policy(key_arn: &str) -> Value {
    json!({
        "Version": "2012-10-17",
        "Statement": [{
            "Effect": "Allow",
            "Action": "kms:Decrypt",
            "Resource": key_arn,
            "Condition": {
                "Null": { "ec2:SourceInstanceArn": "false" },
                "StringEquals": {
                    "kms:EncryptionContext:instance": "${ec2:SourceInstanceArn}",
                    "kms:EncryptionContext:purpose": "kleya/enroll/1",
                },
            },
        }],
    })
}

/// Why the tags of a resource do not make it kleya's for a region.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotOwn {
    /// It has the tags of a later version of the setup.
    Newer,
    /// It is kleya's for this other region.
    Region(String),
    Untagged,
}

impl std::fmt::Display for NotOwn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Newer => {
                f.write_str("a newer kleya made it: update this one with `kleya update`")
            }
            Self::Region(other) => {
                write!(f, "its tags say that it is for the region {other}")
            }
            Self::Untagged => f.write_str("it does not have kleya's tags"),
        }
    }
}

/// Whether the tags make a resource kleya's for `region`, and if not, why.
///
/// # Errors
///
/// Says what is wrong with them.
pub fn check_owner(tags: &Tags, region: &str) -> Result<(), NotOwn> {
    let wanted = ownership_tags(region);
    let version = tags
        .get("kleya:setup")
        .and_then(|tag| tag.strip_prefix('v'))
        .and_then(|number| number.parse::<u32>().ok());
    let managed = tags.get(wanted[0].0) == Some(&wanted[0].1);
    if managed && version.is_some_and(|version| version > SETUP_VERSION) {
        return Err(NotOwn::Newer);
    }
    let has = |(key, value): &(&str, String)| tags.get(*key) == Some(value);
    if wanted.iter().all(has) {
        return Ok(());
    }
    match tags.get("kleya:region") {
        Some(other) if managed && other != region => Err(NotOwn::Region(other.clone())),
        _ => Err(NotOwn::Untagged),
    }
}

/// The verdict on a resource that is not kleya's, with the command that hands it over. What a
/// newer kleya made is not handed to this one.
pub(super) fn foreign(subject: &str, why: &NotOwn, command: &str) -> Verdict {
    if *why == NotOwn::Newer {
        return Verdict::conflict(format!("{subject}{why}"));
    }
    Verdict::conflict(format!(
        "{subject}{why}. If kleya may change it from now on, run: {command}"
    ))
}

/// The tags as the AWS CLI takes them.
fn cli_tags(region: &str, key: &str, value: &str) -> String {
    ownership_tags(region)
        .map(|(tag, text)| format!("{key}={tag},{value}={text}"))
        .join(" ")
}

const KEY_PURPOSE: &str = "a symmetric key with yearly rotation, for the secrets that pair new \
     Nodes. It costs about 1 US dollar a month, also while no Node runs";

fn judge_key(place: &Place, reading: &KeyReading) -> Verdict {
    let (key, aliased) = match reading {
        KeyReading::Absent { unreadable: 0 } => {
            return Verdict::new(SetupAction::Create, KEY_PURPOSE);
        }
        KeyReading::Absent { unreadable } => {
            let note = format!(
                "{KEY_PURPOSE}. The tags of {unreadable} keys of the account cannot be read: \
                 they are taken for keys of others"
            );
            return Verdict::new(SetupAction::Create, note);
        }
        KeyReading::Aliased(key) => (key, true),
        KeyReading::Unaliased(key) => (key, false),
    };
    let (region, id, profile) = (&place.region, &key.id, place.profile_option());
    if let Err(why) = check_owner(&key.tags, region) {
        let tags = cli_tags(region, "TagKey", "TagValue");
        let command =
            format!("aws kms tag-resource{profile} --region {region} --key-id {id} --tags {tags}");
        return foreign(&format!("it names the key {id}, and "), &why, &command);
    }
    if !key.seals {
        return Verdict::conflict(format!(
            "the key {id} is not a symmetric encryption key made by KMS, and cannot be changed \
             into one. Remove the alias with: aws kms delete-alias{profile} --region {region} \
             --alias-name {KEY_ALIAS}"
        ));
    }
    let mut changes = Vec::new();
    match &key.state {
        KeyState::Enabled => {}
        KeyState::Disabled => changes.push("enable it"),
        KeyState::PendingDeletion => {
            changes.extend(["cancel its deletion", "enable it"]);
        }
        KeyState::Other(state) => {
            return Verdict::conflict(format!(
                "the key {id} is in the state {state}, in which it cannot be used or changed"
            ));
        }
    }
    // KMS reports no rotation for a key that waits for its deletion.
    if key.rotates == Some(false) || key.state == KeyState::PendingDeletion {
        changes.push("rotate it each year");
    }
    if !aliased {
        changes.push("give it the alias");
    }
    let mut verdict = Verdict::of_changes("", &changes);
    verdict.detail = match verdict.action {
        SetupAction::Keep => format!("the key {id}"),
        _ => format!("the key {id}: {}", verdict.detail),
    };
    verdict
}

fn judge_role(place: &Place, role: Option<&Role>) -> Verdict {
    let Some(role) = role else {
        return Verdict::new(SetupAction::Create, "the role of every Node, for EC2 alone");
    };
    if let Err(why) = check_owner(&role.tags, &place.region) {
        let command = format!(
            "aws iam tag-role{} --role-name {} --tags {}",
            place.profile_option(),
            place.node_role(),
            cli_tags(&place.region, "Key", "Value")
        );
        return foreign("", &why, &command);
    }
    let mut changes = Vec::new();
    if role.trust != trust_policy(place) {
        changes.push("replace its trust policy with one for EC2 alone");
    }
    Verdict::of_changes("as specified", &changes)
}

fn judge_policy(place: &Place, readings: &Readings) -> Verdict {
    let Some(role) = &readings.role else {
        return new_policy();
    };
    if check_owner(&role.tags, &place.region).is_err() {
        return Verdict::conflict("the role that it belongs to is not kleya's");
    }
    let Some(found) = role.policies.get(ENROLL_POLICY) else {
        return new_policy();
    };
    let wanted = match &readings.key {
        KeyReading::Absent { .. } => None,
        KeyReading::Aliased(key) | KeyReading::Unaliased(key) => Some(enroll_policy(&key.arn)),
    };
    let mut changes = Vec::new();
    if wanted.as_ref() != Some(found) {
        changes.push("replace it with one that allows kms:Decrypt with the enrollment key alone");
    }
    Verdict::of_changes("as specified", &changes)
}

fn new_policy() -> Verdict {
    let detail = "allows kms:Decrypt with the enrollment key, for what was sealed for the \
                  calling instance";
    Verdict::new(SetupAction::Create, detail)
}

fn judge_profile(place: &Place, profile: Option<&Profile>) -> Verdict {
    let (name, option) = (place.node_role(), place.profile_option());
    let Some(profile) = profile else {
        let detail = format!("gives the role {name} to an instance");
        return Verdict::new(SetupAction::Create, detail);
    };
    if let Err(why) = check_owner(&profile.tags, &place.region) {
        let command = format!(
            "aws iam tag-instance-profile{option} --instance-profile-name {name} --tags {}",
            cli_tags(&place.region, "Key", "Value")
        );
        return foreign("", &why, &command);
    }
    let mut changes = Vec::new();
    match profile.roles.as_slice() {
        [role] if *role == name => {}
        [] => changes.push("add the role to it"),
        [other, ..] => {
            return Verdict::conflict(format!(
                "it holds another role, {other}. Remove it with: aws iam \
                 remove-role-from-instance-profile{option} --instance-profile-name {name} \
                 --role-name {other}"
            ));
        }
    }
    Verdict::of_changes("as specified", &changes)
}

/// The step for each resource, in the order in which they are carried out.
///
/// # Errors
///
/// Returns [`AwsPluginError::Sdk`] only if the SDK refuses a lifecycle rule of this program.
pub fn plan(place: &Place, wanted: &Wanted, readings: &Readings) -> Result<Vec<Planned>> {
    let judge = |component: &Component| match component {
        Component::EnrollmentKey => Ok(judge_key(place, &readings.key)),
        Component::NodeRole => Ok(judge_role(place, readings.role.as_ref())),
        Component::EnrollmentPolicy => Ok(judge_policy(place, readings)),
        Component::NodeProfile => Ok(judge_profile(place, readings.profile.as_ref())),
        Component::SpaceBucket => space::judge_bucket(place, wanted, readings.bucket.as_ref()),
        Component::SpaceAccess(access) => Ok(space::judge_access(place, readings, access)),
    };
    let mut components = Vec::from(Component::EC2);
    components.extend(wanted.bucket.then_some(Component::SpaceBucket));
    components.extend(wanted.access.iter().cloned().map(Component::SpaceAccess));
    let verdicts = components.into_iter().map(|c| judge(&c).map(|v| (c, v)));
    verdicts
        .collect::<Result<_, _>>()
        .map_err(AwsPluginError::sdk)
}

/// Check that the role of the Nodes can hold every policy of the plan.
///
/// # Errors
///
/// Returns [`AwsPluginError::ConfigInvalid`] if IAM or kleya allows no more.
pub fn check_role_limits(place: &Place, wanted: &Wanted, readings: &Readings) -> Result<()> {
    let arn = match &readings.key {
        // Every ARN of a key is as long as this one.
        KeyReading::Absent { .. } => format!(
            "arn:{}:kms:{}:{}:key/{}",
            place.partition,
            place.region,
            place.account,
            "0".repeat(KEY_ID_CHARS)
        ),
        KeyReading::Aliased(key) | KeyReading::Unaliased(key) => key.arn.clone(),
    };
    space::check_role_limits(place, readings, wanted, &enroll_policy(&arn))
        .map_err(AwsPluginError::ConfigInvalid)
}

/// The step as it is shown.
#[must_use]
pub fn shown((component, verdict): &Planned, place: &Place) -> SetupStep {
    SetupStep {
        id: component.id(),
        action: verdict.action,
        resource: component.resource().into(),
        name: component.name(place),
        detail: verdict.detail.clone(),
    }
}

/// What a fresh reading says about a step of the plan that was shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Now {
    /// The resource is already as the step would leave it.
    Done,
    /// The step is still what is needed.
    Act,
    /// Something that it refers to is not visible yet.
    Wait(String),
    /// Another change would be needed than the one that was shown, for this reason.
    Changed(String),
    /// It cannot be carried out any more.
    Conflict(String),
}

fn verdict_on<'a>(plan: &'a [Planned], component: &Component) -> Option<&'a Verdict> {
    let found = plan.iter().find(|(other, _)| other == component);
    found.map(|(_, verdict)| verdict)
}

/// Whether the key that is there now is the one that was shown. A new one can be any.
fn same_key(shown: &Verdict, now: &Verdict) -> bool {
    let rest = shown.detail.strip_prefix(&now.detail);
    shown.action == SetupAction::Create || rest.is_some_and(|rest| rest.starts_with(':'))
}

/// Compare the step that was shown with a plan from a fresh reading.
#[must_use]
pub fn compare((component, shown): &Planned, fresh: &[Planned]) -> Now {
    assert!(shown.action.changes(), "only such a step is carried out");
    let mut waits = None;
    for needed in component.needs() {
        match verdict_on(fresh, needed) {
            Some(verdict) if verdict.action == SetupAction::Keep => {}
            // Only the bucket can be missing from a plan: this access is to another one.
            None => {}
            Some(verdict) if verdict.action == SetupAction::Conflict => {
                return Now::Conflict(format!("{}: {}", needed.id(), verdict.detail));
            }
            _ => waits = Some(format!("{} is not in place", needed.id())),
        }
    }
    let Some(now) = verdict_on(fresh, component) else {
        return Now::Conflict("it is not part of the setup any more".into());
    };
    match now.action {
        SetupAction::Conflict => Now::Conflict(now.detail.clone()),
        // An unfinished resource below it could still change what is right for this one.
        _ if waits.is_some() => Now::Wait(waits.unwrap_or_default()),
        // Another key has the alias by now, and the policy may name the one that was shown.
        SetupAction::Keep if *component == Component::EnrollmentKey && !same_key(shown, now) => {
            Now::Changed(format!("the alias is on {}", now.detail))
        }
        SetupAction::Keep => Now::Done,
        // What a new resource will be does not depend on what was read. Only the bucket from
        // elsewhere that an access is to can have changed, or even its owner.
        SetupAction::Create
            if shown.action == SetupAction::Create
                && !matches!(component, Component::SpaceAccess(_)) =>
        {
            Now::Act
        }
        // To make the profile was to add its role as well, and to make the bucket was to
        // configure it. That is all that is left.
        SetupAction::Update
            if shown.action == SetupAction::Create
                && matches!(component, Component::NodeProfile | Component::SpaceBucket) =>
        {
            Now::Act
        }
        SetupAction::Update
            if shown.action == SetupAction::Update
                && *component == Component::SpaceBucket
                && space::is_rest(shown, now) =>
        {
            Now::Act
        }
        _ if now == shown => Now::Act,
        action => Now::Changed(format!(
            "it now needs: {} ({})",
            action.as_str(),
            now.detail
        )),
    }
}

#[cfg(test)]
#[path = "plan_tests.rs"]
mod tests;
