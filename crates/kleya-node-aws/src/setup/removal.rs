//! What a teardown removes and what it keeps, as decided from what was read alone. It asks AWS
//! nothing.

use super::{
    plan::{check_owner, Key, KeyState, NotOwn, Profile, Role, Tags, ENROLL_POLICY, KEY_ALIAS},
    space, Place,
};
use crate::{
    ec2::SERVICE_SECURITY_GROUP_NAME,
    limits::{KMS_DELETION_WINDOW_DAYS, NODES_NAMED_MAX, SPACE_VERSION_DAYS},
};
use kleya_core::util::shell_word;
use node_core::{SetupAction, SetupStep, SpaceAccess};
use serde_json::Value;
use std::collections::BTreeSet;

/// What an operator asks a teardown for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Asked {
    /// The only access that goes. Empty for everything.
    pub access: Vec<SpaceAccess>,
    /// Whether the bucket goes too, if it is empty.
    pub bucket: bool,
    /// Whether the keys go too.
    pub keys: bool,
}

impl Asked {
    /// Whether nothing but some access goes, which Nodes may survive.
    pub fn access_only(&self) -> bool {
        !self.access.is_empty()
    }
}

/// The role of the Nodes, with everything that keeps IAM from deleting it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Holder {
    pub role: Role,
    /// ARNs of the managed policies that somebody attached.
    pub attached: Vec<String>,
    /// Names of the instance profiles that hold it.
    pub profiles: Vec<String>,
}

/// A security group with the name that a launch uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Group {
    pub id: String,
    pub vpc: String,
    pub tags: Tags,
}

/// The bucket for Spaces, as far as a teardown reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Store {
    Absent,
    /// S3 answers `403`: the bucket is another account's, or the operator may not read it.
    Refused,
    Found {
        region: String,
        tags: Tags,
        /// What the first page of it holds, in words. `None` if it is empty or was not read.
        holds: Option<String>,
    },
}

/// The keys that are kleya's, and the one that the alias names.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Keys {
    /// ID of the key that the alias names.
    pub aliased: Option<String>,
    /// The oldest first.
    pub all: Vec<Key>,
    /// How many keys of the account have tags that cannot be read.
    pub unreadable: usize,
}

/// Whose something is that needs what a teardown removes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunningKind {
    /// An instance with kleya's tag.
    Node,
    /// A spot request with kleya's tag, and not an instance.
    Request,
    /// An instance without the tag, but with the instance profile of the Nodes.
    Foreign,
}

/// Something that runs or can start by itself, and needs what a teardown removes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Running {
    /// Name of the Node, or empty.
    pub name: String,
    pub id: String,
    pub state: String,
    pub kind: RunningKind,
}

/// What was read for a teardown, or for one step of it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Found {
    pub holder: Option<Holder>,
    pub profile: Option<Profile>,
    pub groups: Vec<Group>,
    pub store: Option<Store>,
    pub keys: Keys,
    /// Buckets that do not exist, of those to which the access goes. Read only for the plan.
    pub no_bucket: BTreeSet<String>,
}

/// A resource that a teardown looks at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Piece {
    /// An inline policy of the role, by its name.
    Policy(String),
    Profile,
    Role,
    /// A security group, by its ID.
    Group(String),
    Bucket,
    /// A key, by its ID, and whether the alias names it.
    Key(String, bool),
}

/// What becomes of a resource, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fate {
    /// There is nothing to remove, although the operator named it.
    Gone(String),
    Keep(String),
    Delete(String),
    Conflict(String),
}

/// A resource with its fate.
pub type Judged = (Piece, Fate);

impl Piece {
    /// ID of its step.
    pub fn id(&self) -> String {
        match self {
            Self::Policy(name) if name == ENROLL_POLICY => "enrollment-policy".into(),
            Self::Policy(name) => name.clone(),
            Self::Profile => "node-profile".into(),
            Self::Role => "node-role".into(),
            Self::Group(id) => format!("security-group-{id}"),
            Self::Bucket => "space-bucket".into(),
            Self::Key(id, _) => format!("enrollment-key-{id}"),
        }
    }

    const fn resource(&self) -> &'static str {
        match self {
            Self::Policy(_) => "iam-role-policy",
            Self::Profile => "iam-instance-profile",
            Self::Role => "iam-role",
            Self::Group(_) => "security-group",
            Self::Bucket => "s3-bucket",
            Self::Key(..) => "kms-key",
        }
    }

    fn name(&self, place: &Place) -> String {
        match self {
            Self::Policy(name) => format!("{}/{name}", place.node_role()),
            Self::Profile | Self::Role => place.node_role(),
            Self::Group(id) => format!("{SERVICE_SECURITY_GROUP_NAME} ({id})"),
            Self::Bucket => place.space_bucket(),
            Self::Key(id, true) => format!("{KEY_ALIAS} ({id})"),
            Self::Key(id, false) => id.clone(),
        }
    }
}

/// The step as it is shown.
pub fn shown((piece, fate): &Judged, place: &Place) -> SetupStep {
    let (action, detail) = match fate {
        Fate::Gone(why) | Fate::Keep(why) => (SetupAction::Keep, why),
        Fate::Delete(why) => (SetupAction::Delete, why),
        Fate::Conflict(why) => (SetupAction::Conflict, why),
    };
    SetupStep {
        id: piece.id(),
        action,
        resource: piece.resource().into(),
        name: piece.name(place),
        detail: detail.clone(),
    }
}

/// What a teardown does with something that has kleya's name and not its tags.
///
/// It stays. An older kleya does not know what else belongs to the graph of a newer one.
fn not_own(why: &NotOwn) -> Fate {
    match why {
        NotOwn::Newer => Fate::Conflict(why.to_string()),
        _ => Fate::Keep(format!("{why}, so kleya leaves it alone")),
    }
}

/// The access that a policy of kleya gives, if its text still says so.
///
/// The name of the policy is a hash of bucket and prefix, so no other pair passes for it.
pub fn access_of(name: &str, policy: &Value) -> Option<SpaceAccess> {
    let statements = policy.get("Statement")?.as_array()?;
    let resources = statements.iter().filter_map(|one| one["Resource"].as_str());
    let mut found = resources.filter_map(|arn| {
        let (_, path) = arn.split_once(":s3:::")?;
        path.strip_suffix("/*")?.parse::<SpaceAccess>().ok()
    });
    found.find(|access| space::policy_name(access) == name)
}

fn judge_policy(place: &Place, name: &str, policy: &Value) -> Option<Fate> {
    if name == ENROLL_POLICY {
        let detail = "Nodes can then no longer open an enrollment secret";
        return Some(Fate::Delete(detail.into()));
    }
    if !space::is_policy_name(name) {
        return None;
    }
    let Some(access) = access_of(name, policy) else {
        return Some(Fate::Conflict(format!(
            "its text is no longer that of kleya, so kleya cannot say what it allows. Look at it, \
             and if nobody needs it, run: {}",
            delete_policy_command(place, name)
        )));
    };
    Some(Fate::Delete(format!(
        "takes the access to {}/{} from every Node. What is stored there stays",
        access.bucket, access.prefix
    )))
}

fn delete_policy_command(place: &Place, name: &str) -> String {
    format!(
        "aws iam delete-role-policy{} --role-name {} --policy-name {name}",
        place.profile_option(),
        place.node_role()
    )
}

/// The fate of each inline policy that is kleya's. Those for its own bucket go first, so that no
/// Node keeps rights to a name that somebody else could take.
fn judge_policies(place: &Place, holder: &Holder) -> Vec<Judged> {
    let own = place.space_bucket();
    let mut judged: Vec<_> = holder
        .role
        .policies
        .iter()
        .filter_map(|(name, policy)| {
            let fate = judge_policy(place, name, policy)?;
            let first = access_of(name, policy).is_some_and(|access| access.bucket == own);
            let rank = if first {
                0
            } else {
                1 + u8::from(name == ENROLL_POLICY)
            };
            Some((rank, (Piece::Policy(name.clone()), fate)))
        })
        .collect();
    judged.sort_by_key(|(rank, _)| *rank);
    judged.into_iter().map(|(_, judged)| judged).collect()
}

fn judge_role(place: &Place, holder: &Holder, profile: Option<&Profile>) -> Fate {
    let (name, option) = (place.node_role(), place.profile_option());
    let foreign_policy = holder
        .role
        .policies
        .keys()
        .find(|policy| *policy != ENROLL_POLICY && !space::is_policy_name(policy));
    if let Some(policy) = foreign_policy {
        return Fate::Conflict(format!(
            "somebody added the policy {policy} to it. If nobody needs that, run: {}",
            delete_policy_command(place, policy)
        ));
    }
    if let Some(arn) = holder.attached.first() {
        return Fate::Conflict(format!(
            "somebody attached a managed policy to it. If nobody needs that, run: aws iam \
             detach-role-policy{option} --role-name {name} --policy-arn {}",
            shell_word(arn)
        ));
    }
    // One of the name of kleya's that is no longer there was deleted a moment ago.
    let own_profile = profile.is_none_or(|own| check_owner(&own.tags, &place.region).is_ok());
    let mut others = holder.profiles.iter();
    if let Some(other) = others.find(|other| **other != name || !own_profile) {
        return Fate::Conflict(format!(
            "the instance profile {other}, which is not kleya's, holds it too. If nobody needs \
             that, run: aws iam remove-role-from-instance-profile{option} \
             --instance-profile-name {other} --role-name {name}"
        ));
    }
    Fate::Delete("the role of every Node".into())
}

fn judge_profile(place: &Place, profile: &Profile) -> Fate {
    let (name, option) = (place.node_role(), place.profile_option());
    if let Err(why) = check_owner(&profile.tags, &place.region) {
        return not_own(&why);
    }
    if let Some(other) = profile.roles.iter().find(|role| **role != name) {
        return Fate::Conflict(format!(
            "it holds another role, {other}. Remove that with: aws iam \
             remove-role-from-instance-profile{option} --instance-profile-name {name} \
             --role-name {other}"
        ));
    }
    Fate::Delete("gives the role to an instance".into())
}

fn judge_group(place: &Place, group: &Group) -> Fate {
    match check_owner(&group.tags, &place.region) {
        Ok(()) => Fate::Delete(format!("in {}. The next launch makes a new one", group.vpc)),
        Err(NotOwn::Untagged) => Fate::Keep(format!(
            "in {}. It does not have kleya's tags, as those that an earlier kleya made. It costs \
             nothing. If nobody needs it, run: aws ec2 delete-security-group{} --region {} \
             --group-id {}",
            group.vpc,
            place.profile_option(),
            place.region,
            group.id
        )),
        Err(why) => not_own(&why),
    }
}

fn judge_bucket(place: &Place, asked: bool, store: &Store) -> Option<Fate> {
    let (region, tags, holds) = match store {
        Store::Absent if asked => return Some(Fate::Gone("there is no such bucket".into())),
        Store::Absent => return None,
        Store::Refused => {
            let why = format!(
                "S3 refuses it to account {}. Either another account has a bucket of this name, \
                 or you lack s3:ListBucket on it, and then it costs what it stores",
                place.account
            );
            return Some(if asked {
                Fate::Conflict(why)
            } else {
                Fate::Keep(why)
            });
        }
        Store::Found {
            region,
            tags,
            holds,
        } => (region, tags, holds),
    };
    if let Err(why) = check_owner(tags, &place.region) {
        return Some(if asked {
            Fate::Conflict(format!("{why}. Kleya deletes only what it made"))
        } else {
            not_own(&why)
        });
    }
    if !asked {
        return Some(Fate::Keep(format!(
            "in {region}. It can hold Spaces, and costs what it stores. If you need nothing in \
             it, empty it with other tools and add --delete-space-bucket {}",
            place.space_bucket()
        )));
    }
    Some(match holds {
        Some(what) => Fate::Conflict(format!(
            "it holds {what}, and kleya never empties a bucket. If you need nothing in it, empty \
             it with other tools. What was deleted there stays for {SPACE_VERSION_DAYS} days as \
             an old version"
        )),
        None => Fate::Delete(format!(
            "in {region}, and empty. Anybody can then take its name: first remove the access of \
             Nodes in other regions to it"
        )),
    })
}

const KEY_COST: &str = "It costs about 1 US dollar a month";

fn judge_key(place: &Place, asked: bool, keys: &Keys, key: &Key) -> Fate {
    let aliased = keys.aliased.as_ref() == Some(&key.id);
    match check_owner(&key.tags, &place.region) {
        Ok(()) => {}
        Err(why) if asked => return not_own(&why),
        Err(why) => return Fate::Keep(format!("{why}, so kleya leaves it alone. {KEY_COST}")),
    }
    if !key.seals {
        return Fate::Keep(format!(
            "it has kleya's tags, but no setup makes a key of this kind. {KEY_COST}"
        ));
    }
    let returns = taken(place, asked, keys).is_some_and(|other| other.id == key.id);
    let back = if returns {
        "Until then, a setup brings it back".to_owned()
    } else {
        format!(
            "A setup does not bring this one back. Until then, this does: aws kms \
             cancel-key-deletion{} --region {} --key-id {}",
            place.profile_option(),
            place.region,
            key.id
        )
    };
    let waits = format!("it waits for its deletion and costs nothing. {back}");
    match (&key.state, asked) {
        (KeyState::PendingDeletion, true) if aliased => {
            Fate::Delete(format!("{waits}. Its alias goes now"))
        }
        (KeyState::PendingDeletion, _) => Fate::Gone(waits),
        (_, false) if !returns => Fate::Keep(format!(
            "{KEY_COST}, and no setup uses it. To delete it too, add --delete-enrollment-key"
        )),
        (_, false) => Fate::Keep(format!(
            "{KEY_COST}. The next setup uses it. To delete it too, add --delete-enrollment-key"
        )),
        (KeyState::Other(state), true) => Fate::Conflict(format!(
            "it is in the state {state}, in which kleya does not delete it. Try again later"
        )),
        (KeyState::Enabled | KeyState::Disabled, true) => Fate::Delete(format!(
            "in {KMS_DELETION_WINDOW_DAYS} days{}. It costs nothing from now on. {back}",
            if aliased { ", and its alias now" } else { "" }
        )),
    }
}

/// The key that the next setup takes, after a teardown that deletes the keys if they are `asked`.
fn taken<'a>(place: &Place, asked: bool, keys: &'a Keys) -> Option<&'a Key> {
    let usable = |key: &&Key| {
        let own = check_owner(&key.tags, &place.region).is_ok();
        own && key.seals && !matches!(key.state, KeyState::Other(_))
    };
    if let Some(id) = &keys.aliased {
        let named = keys.all.iter().find(|key| key.id == *id).filter(usable);
        // An alias that stays decides, also if a setup can do nothing with its key.
        if !asked || named.is_none() {
            return named;
        }
    }
    let mut all = keys.all.iter().filter(usable);
    let enabled = |key: &&Key| !asked && key.state == KeyState::Enabled;
    all.clone().find(enabled).or_else(|| all.next())
}

/// The fate of each access that the operator named, and of nothing else.
fn judge_access(place: &Place, asked: &Asked, holder: Option<&Holder>) -> Vec<Judged> {
    assert!(asked.access_only());
    let one = |access: &SpaceAccess| {
        let name = space::policy_name(access);
        let found = holder.and_then(|holder| {
            let policy = holder.role.policies.get(&name)?;
            Some((&holder.role.tags, policy))
        });
        let fate = match found {
            None => Fate::Gone(format!(
                "the Nodes have no access to {}/{} from kleya",
                access.bucket, access.prefix
            )),
            Some((tags, policy)) => match check_owner(tags, &place.region) {
                Err(why) => Fate::Conflict(format!("the role that it belongs to: {why}")),
                Ok(()) => judge_policy(place, &name, policy)
                    .unwrap_or_else(|| Fate::Conflict("it is not a policy of kleya".into())),
            },
        };
        (Piece::Policy(name), fate)
    };
    asked.access.iter().map(one).collect()
}

/// The fate of every resource, each before those that it refers to.
pub fn judge(place: &Place, asked: &Asked, found: &Found) -> Vec<Judged> {
    if asked.access_only() {
        return judge_access(place, asked, found.holder.as_ref());
    }
    let mut all = Vec::new();
    let owner = found.holder.as_ref().map(|holder| {
        let owner = check_owner(&holder.role.tags, &place.region);
        (holder, owner)
    });
    if let Some((holder, Ok(()))) = &owner {
        all.extend(judge_policies(place, holder));
    }
    if let Some(profile) = &found.profile {
        all.push((Piece::Profile, judge_profile(place, profile)));
    }
    all.extend(owner.map(|(holder, owner)| match owner {
        Ok(()) => (
            Piece::Role,
            judge_role(place, holder, found.profile.as_ref()),
        ),
        Err(why) => (Piece::Role, not_own(&why)),
    }));
    let groups = found.groups.iter();
    all.extend(groups.map(|group| (Piece::Group(group.id.clone()), judge_group(place, group))));
    let bucket = found.store.as_ref();
    let bucket = bucket.and_then(|store| judge_bucket(place, asked.bucket, store));
    all.extend(bucket.map(|fate| (Piece::Bucket, fate)));
    all.extend(found.keys.all.iter().map(|key| {
        let aliased = found.keys.aliased.as_ref() == Some(&key.id);
        let fate = judge_key(place, asked.keys, &found.keys, key);
        (Piece::Key(key.id.clone(), aliased), fate)
    }));
    all
}

/// What the first of `all` are, and how many more there are.
fn named(all: &[&Running], most: usize, name: impl Fn(&Running) -> String) -> String {
    assert!(!all.is_empty() && most > 0, "there is something to name");
    let shown: Vec<_> = all.iter().take(most).map(|one| name(one)).collect();
    let rest = all.len() - shown.len();
    let shown = shown.join(", ");
    if rest > 0 {
        format!("{shown} and {rest} more")
    } else {
        shown
    }
}

/// An instance of others. Its name can be long and says nothing about kleya.
fn foreign_name(one: &Running) -> String {
    format!("{} ({})", one.id, one.state)
}

/// Why nothing may be removed while the instances `foreign` use the profile of the Nodes.
fn foreign_left(place: &Place, foreign: &[&Running]) -> String {
    format!(
        "{} has instances that Kleya did not start and that use the instance profile {}. They \
         would lose its role, so nothing more is removed. Give each another instance profile or \
         none, or terminate it: {}",
        place.scope(),
        place.node_role(),
        named(foreign, NODES_NAMED_MAX, foreign_name)
    )
}

/// Why nothing may be removed while `running` is there, or `None` if there is nothing.
///
/// The end of a long message is cut, so the names of Nodes come last.
pub fn nodes_left(place: &Place, running: &[Running]) -> Option<String> {
    let is_foreign = |one: &&Running| one.kind == RunningKind::Foreign;
    let (foreign, nodes): (Vec<_>, Vec<_>) = running.iter().partition(is_foreign);
    if nodes.is_empty() {
        return (!foreign.is_empty()).then(|| foreign_left(place, &foreign));
    }
    let names = named(&nodes, NODES_NAMED_MAX, |one| {
        let name = if one.name.is_empty() {
            "without a name"
        } else {
            &one.name
        };
        format!("{name} ({}, {})", one.id, one.state)
    });
    let (region, profile) = (&place.region, place.profile_option());
    let requests = if nodes.iter().any(|one| one.kind == RunningKind::Request) {
        format!(
            ". For a spot request: aws ec2 cancel-spot-instance-requests{profile} --region \
             {region} --spot-instance-request-ids ID"
        )
    } else {
        String::new()
    };
    let others = if foreign.is_empty() {
        String::new()
    } else {
        let one = named(&foreign, 1, foreign_name);
        format!(". Kleya did not start {one}, but it uses their instance profile")
    };
    Some(format!(
        "{} still has Nodes of kleya. Nothing more is removed before all are terminated: kleya \
         terminate NAME --provider aws --region {region}{profile}{requests}{others}. They are: \
         {names}",
        place.scope()
    ))
}

#[cfg(test)]
#[path = "removal_tests.rs"]
mod tests;
