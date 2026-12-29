//! What Spaces need, as decided from what was read alone: the bucket, and the access of the Nodes
//! to it. It asks AWS nothing.

use super::{
    plan::{check_owner, foreign, ownership_tags, Readings, Role, Tags, Verdict, ENROLL_POLICY},
    Place,
};
use crate::limits::{MULTIPART_ABORT_DAYS, ROLE_INLINE_POLICY_CHARS_MAX, SPACE_VERSION_DAYS};
use aws_sdk_s3::{
    error::BuildError,
    types::{
        AbortIncompleteMultipartUpload, ExpirationStatus, LifecycleExpiration, LifecycleRule,
        LifecycleRuleFilter, NoncurrentVersionExpiration, ServerSideEncryptionRule,
        TransitionDefaultMinimumObjectSize, TransitionStorageClass,
    },
};
use kleya_core::limits::SPACE_GRANTS_MAX;
use node_core::{SetupAction, SpaceAccess};
use serde_json::{json, Value};
use std::collections::BTreeMap;

/// Start of the name of each inline policy that gives access to a Space.
pub const SPACE_POLICY_PREFIX: &str = "kleya-space-";
/// The statement of the bucket policy that is kleya's.
const TLS_STATEMENT: &str = "KleyaTlsOnly";
/// The lifecycle rules that are kleya's.
const UPLOADS_RULE: &str = "kleya-unfinished-uploads";
const VERSIONS_RULE: &str = "kleya-replaced-and-deleted";
/// Length of the hashes in names, in hexadecimal digits.
const HASH_DIGITS: usize = 12;

/// The start of the hash of `text`, for a name.
pub(super) fn short_hash(text: &str) -> String {
    let mut digits = blake3::hash(text.as_bytes()).to_hex().to_string();
    digits.truncate(HASH_DIGITS);
    assert_eq!(digits.len(), HASH_DIGITS, "BLAKE3 has 64 digits");
    digits
}

/// Name of the inline policy for `access`.
pub(super) fn policy_name(access: &SpaceAccess) -> String {
    let hash = short_hash(&format!("{}/{}", access.bucket, access.prefix));
    format!("{SPACE_POLICY_PREFIX}{hash}")
}

/// Whether an inline policy of this name can be one of kleya's for a Space.
pub(super) fn is_policy_name(name: &str) -> bool {
    let hash = name.strip_prefix(SPACE_POLICY_PREFIX);
    let digit = |c: u8| c.is_ascii_digit() || (b'a'..=b'f').contains(&c);
    hash.is_some_and(|hash| hash.len() == HASH_DIGITS && hash.bytes().all(digit))
}

/// What an operator wants for Spaces.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Wanted {
    /// Whether the bucket of the setup has to be there.
    pub bucket: bool,
    /// Region that the operator named for that bucket.
    pub region: Option<String>,
    /// What the Nodes get access to, each once.
    pub access: Vec<SpaceAccess>,
}

/// A bucket of this account, as it was read.
#[derive(Debug, Clone, PartialEq)]
pub struct Bucket {
    pub region: String,
    pub tags: Tags,
    /// Whether all four blocks of public access are on.
    pub private: bool,
    /// Whether the account owns every object, and access control lists count for nothing.
    pub owner_enforced: bool,
    pub encryption: Vec<ServerSideEncryptionRule>,
    pub versioned: bool,
    pub policy: Option<Value>,
    pub lifecycle: Vec<LifecycleRule>,
    /// A setting that belongs to the lifecycle as a whole, and is written with it.
    pub transition_minimum: Option<TransitionDefaultMinimumObjectSize>,
}

/// What was found under the name of the bucket of the setup.
#[derive(Debug, Clone, PartialEq)]
pub enum BucketReading {
    Absent,
    /// S3 answers `403`: the bucket is another account's, or the operator may not read it.
    Refused,
    Found(Box<Bucket>),
}

/// What was found out about a bucket from elsewhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Elsewhere {
    Absent,
    Versioned,
    Unversioned,
    /// S3 does not say, because the bucket is another account's or the operator lacks the right.
    Unreadable,
}

/// A setting of the bucket that setup owns, in the order in which they are written: first what
/// keeps others out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Setting {
    PublicAccess,
    Ownership,
    TlsOnly,
    Encryption,
    Versioning,
    Lifecycle,
}

impl Setting {
    const ALL: [Self; 6] = [
        Self::PublicAccess,
        Self::Ownership,
        Self::TlsOnly,
        Self::Encryption,
        Self::Versioning,
        Self::Lifecycle,
    ];

    const fn change(self) -> &'static str {
        match self {
            Self::PublicAccess => "block all public access",
            Self::Ownership => "disable access control lists",
            Self::TlsOnly => "refuse requests without TLS",
            Self::Encryption => "encrypt with SSE-S3 by default",
            Self::Versioning => "turn versioning on",
            Self::Lifecycle => "set the lifecycle rules of kleya",
        }
    }
}

impl Bucket {
    /// The settings that are not as setup wants them.
    pub fn wrong(&self, arn: &str) -> Result<Vec<Setting>, BuildError> {
        let tls = |statement: &&Value| normal(statement) == normal(&tls_statement(arn));
        let tls_only = statements(self.policy.as_ref()).iter().find(tls).is_some();
        let own = own_rules()?;
        let has = |rule: &LifecycleRule| {
            let mut found = self.lifecycle.iter().filter(|other| other.id == rule.id);
            found.next().is_some_and(|other| same_rule(other, rule))
        };
        let settings = [
            (Setting::PublicAccess, self.private),
            (Setting::Ownership, self.owner_enforced),
            (Setting::TlsOnly, tls_only),
            (Setting::Encryption, self.encrypts()),
            (Setting::Versioning, self.versioned),
            (Setting::Lifecycle, own.iter().all(has)),
        ];
        let wrong = settings.into_iter().filter(|(_, right)| !right);
        Ok(wrong.map(|(setting, _)| setting).collect())
    }

    fn encrypts(&self) -> bool {
        let algorithm = |rule: &ServerSideEncryptionRule| {
            let default = rule.apply_server_side_encryption_by_default();
            default.map(|default| default.sse_algorithm().as_str().to_owned())
        };
        self.encryption.iter().find_map(algorithm).as_deref() == Some("AES256")
    }

    /// The rules with which kleya's are in place and those of others stay.
    pub fn lifecycle_with_own(&self) -> Result<Vec<LifecycleRule>, BuildError> {
        let others = self.lifecycle.iter().filter(|rule| !is_own_rule(rule));
        let mut rules: Vec<_> = others.cloned().collect();
        rules.extend(own_rules()?);
        Ok(rules)
    }

    /// The policy with which kleya's statement is in place and those of others stay.
    pub fn policy_with_own(&self, arn: &str) -> Value {
        let mut policy = self
            .policy
            .clone()
            .unwrap_or_else(|| json!({"Version": "2012-10-17"}));
        let others = statements(self.policy.as_ref()).into_iter();
        let mut all: Vec<_> = others.filter(|other| !is_own_statement(other)).collect();
        all.push(tls_statement(arn));
        policy["Statement"] = all.into();
        policy
    }
}

fn is_own_rule(rule: &LifecycleRule) -> bool {
    matches!(rule.id(), Some(UPLOADS_RULE | VERSIONS_RULE))
}

fn is_own_statement(statement: &Value) -> bool {
    statement["Sid"] == TLS_STATEMENT
}

/// The statements of a policy, which may hold one without a list.
fn statements(policy: Option<&Value>) -> Vec<Value> {
    match policy.map(|policy| &policy["Statement"]) {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(all)) => all.clone(),
        Some(one) => vec![one.clone()],
    }
}

/// A part of a policy in one of the forms that mean the same: AWS may answer with another order
/// of a list, or without the list around a single value.
fn normal(value: &Value) -> Value {
    match value {
        Value::Array(items) => {
            let mut items: Vec<_> = items.iter().map(normal).collect();
            items.sort_by_key(ToString::to_string);
            match items.as_mut_slice() {
                [one] => one.take(),
                _ => items.into(),
            }
        }
        Value::Object(fields) => {
            let fields = fields.iter().map(|(name, v)| (name.clone(), normal(v)));
            Value::Object(fields.collect())
        }
        Value::Bool(flag) => flag.to_string().into(),
        other => other.clone(),
    }
}

fn tls_statement(arn: &str) -> Value {
    json!({
        "Sid": TLS_STATEMENT,
        "Effect": "Deny",
        "Principal": "*",
        "Action": "s3:*",
        "Resource": [arn, format!("{arn}/*")],
        "Condition": { "Bool": { "aws:SecureTransport": "false" } },
    })
}

/// The rules that end forgotten uploads and old versions. None ends a current object, because a
/// Space uses old objects for as long as its files do not change.
fn own_rules() -> Result<[LifecycleRule; 2], BuildError> {
    let rule = |id: &str| {
        LifecycleRule::builder()
            .id(id)
            .status(ExpirationStatus::Enabled)
            .filter(LifecycleRuleFilter::builder().prefix("").build())
    };
    let uploads = AbortIncompleteMultipartUpload::builder()
        .days_after_initiation(MULTIPART_ABORT_DAYS)
        .build();
    let versions = NoncurrentVersionExpiration::builder()
        .noncurrent_days(SPACE_VERSION_DAYS)
        .build();
    let markers = LifecycleExpiration::builder()
        .expired_object_delete_marker(true)
        .build();
    let versions = rule(VERSIONS_RULE)
        .noncurrent_version_expiration(versions)
        .expiration(markers);
    Ok([
        rule(UPLOADS_RULE)
            .abort_incomplete_multipart_upload(uploads)
            .build()?,
        versions.build()?,
    ])
}

/// Whether S3 answers with the rule `own`. A filter for everything has several forms.
#[allow(deprecated)] // Rules from before filters still have a prefix of their own.
fn same_rule(found: &LifecycleRule, own: &LifecycleRule) -> bool {
    let mut found = found.clone();
    let everything = LifecycleRuleFilter::builder().build();
    let filter = found.filter.as_ref();
    let all = filter.is_none_or(|filter| *filter == everything);
    if all && found.prefix.as_deref().unwrap_or_default().is_empty() {
        found.prefix = None;
        found.filter.clone_from(&own.filter);
    }
    // An empty list says the same as none.
    found.transitions = found.transitions.filter(|all| !all.is_empty());
    let versions = found.noncurrent_version_transitions.take();
    found.noncurrent_version_transitions = versions.filter(|all| !all.is_empty());
    found == *own
}

/// Start of the names of the objects to which a rule applies.
#[allow(deprecated)] // Rules from before filters still have a prefix of their own.
fn rule_prefix(rule: &LifecycleRule) -> &str {
    let filter = rule.filter();
    let both = filter.and_then(LifecycleRuleFilter::and);
    let nested = both.and_then(aws_sdk_s3::types::LifecycleRuleAndOperator::prefix);
    let old = rule.prefix();
    let own = filter.and_then(LifecycleRuleFilter::prefix);
    own.or(nested).or(old).unwrap_or_default()
}

/// What a rule of others does to objects that a Space needs, or an administrator to restore it.
fn harm(rule: &LifecycleRule) -> Option<&'static str> {
    if *rule.status() != ExpirationStatus::Enabled {
        return None;
    }
    let expiration = rule.expiration();
    if expiration.is_some_and(|end| end.days().is_some() || end.date().is_some()) {
        return Some("deletes objects by their age");
    }
    let archives = |class: Option<&TransitionStorageClass>| {
        let archive = [
            TransitionStorageClass::Glacier,
            TransitionStorageClass::DeepArchive,
        ];
        class.is_some_and(|class| archive.contains(class))
    };
    if rule
        .transitions()
        .iter()
        .any(|to| archives(to.storage_class()))
    {
        return Some("moves objects to an archive, where a Node cannot read them");
    }
    let versions = rule.noncurrent_version_expiration();
    let days = versions.map(|end| end.noncurrent_days().unwrap_or_default());
    if days.is_some_and(|days| days < SPACE_VERSION_DAYS) {
        return Some("deletes replaced objects too early to restore them");
    }
    None
}

/// The conflict with a lifecycle rule of others that would destroy one of the wanted Spaces.
fn judge_rules(bucket: &Bucket, name: &str, wanted: &Wanted) -> Option<Verdict> {
    let here = wanted.access.iter().filter(|access| access.bucket == name);
    let prefixes: Vec<_> = here.map(|access| format!("{}/", access.prefix)).collect();
    let others = bucket.lifecycle.iter().filter(|rule| !is_own_rule(rule));
    others.into_iter().find_map(|rule| {
        let reach = rule_prefix(rule);
        let meets = |space: &&String| space.starts_with(reach) || reach.starts_with(*space);
        let (why, space) = (harm(rule)?, prefixes.iter().find(meets)?);
        Some(Verdict::conflict(format!(
            "its lifecycle rule '{}' {why}, also under {space}. Spaces need old objects for as \
             long as their files do not change. Remove or disable that rule",
            rule.id().unwrap_or_default()
        )))
    })
}

/// The step for the bucket of the setup.
pub(super) fn judge_bucket(
    place: &Place,
    wanted: &Wanted,
    reading: Option<&BucketReading>,
) -> Result<Verdict, BuildError> {
    let name = place.space_bucket();
    let bucket = match reading {
        None | Some(BucketReading::Absent) => {
            let region = wanted.region.as_ref().unwrap_or(&place.region);
            return Ok(Verdict::new(
                SetupAction::Create,
                format!(
                    "in {region}: private, encrypted, for TLS alone. It costs what it stores. What \
                     is replaced or deleted stays, and costs, for {SPACE_VERSION_DAYS} more days"
                ),
            ));
        }
        Some(BucketReading::Refused) => {
            return Ok(Verdict::conflict(format!(
                "S3 refuses it to account {}. Either another account has a bucket of this name, \
                 or you lack s3:ListBucket on it. For a bucket of your own, use --space-access \
                 BUCKET/PREFIX instead of --space",
                place.account
            )));
        }
        Some(BucketReading::Found(bucket)) => bucket,
    };
    if let Err(why) = check_owner(&bucket.tags, &place.region) {
        return Ok(foreign(
            "",
            &why,
            &tag_command(place, &name, &bucket.region),
        ));
    }
    if let Some(other) = wanted
        .region
        .as_ref()
        .filter(|other| **other != bucket.region)
    {
        return Ok(Verdict::conflict(format!(
            "it exists in {}, and --space-region names {other}. A bucket cannot move: leave the \
             option out",
            bucket.region
        )));
    }
    if let Some(conflict) = judge_rules(bucket, &name, wanted) {
        return Ok(conflict);
    }
    let wrong = bucket.wrong(&place.bucket_arn(&name))?;
    let changes: Vec<_> = wrong.into_iter().map(Setting::change).collect();
    let mut verdict = Verdict::of_changes("as specified", &changes);
    let others = statements(bucket.policy.as_ref()).into_iter();
    let others = others.filter(|one| !is_own_statement(one)).count();
    let note = match others {
        0 => String::new(),
        _ => format!(
            ". Its policy also has statements of others ({others}), which stay: look at them"
        ),
    };
    verdict.detail = format!("in {}: {}{note}", bucket.region, verdict.detail);
    Ok(verdict)
}

/// Whether the update `now` of a bucket is all or a part of the update `shown`. Another setup, or
/// this one before S3 was busy, may have written the other settings.
pub(super) fn is_rest(shown: &Verdict, now: &Verdict) -> bool {
    let changes =
        |verdict: &Verdict| Setting::ALL.map(|setting| verdict.detail.contains(setting.change()));
    // What is left without the changes: the region, and the note on statements of others.
    let around = |verdict: &Verdict| {
        let all = Setting::ALL.iter();
        let text = all.fold(verdict.detail.clone(), |text, setting| {
            text.replace(setting.change(), "")
        });
        text.replace(", ", "")
    };
    let mut both = changes(shown).into_iter().zip(changes(now));
    both.all(|(shown, now)| shown || !now) && around(shown) == around(now)
}

/// The command that hands a bucket over. It adds the tags and leaves others in place.
fn tag_command(place: &Place, bucket: &str, region: &str) -> String {
    let tags = ownership_tags(&place.region)
        .map(|(key, value)| format!("Key={key},Value={value}"))
        .join(" ");
    format!(
        "aws s3control tag-resource{} --region {region} --account-id {} --resource-arn {} \
         --tags {tags}",
        place.profile_option(),
        place.account,
        place.bucket_arn(bucket)
    )
}

/// The policy that lets a Node use one prefix of one bucket.
#[must_use]
pub fn space_policy(place: &Place, access: &SpaceAccess) -> Value {
    assert!(access.validate().is_ok(), "no wildcard gets into a policy");
    let (arn, prefix) = (place.bucket_arn(&access.bucket), &access.prefix);
    json!({
        "Version": "2012-10-17",
        "Statement": [
            {
                "Effect": "Allow",
                "Action": ["s3:GetObject", "s3:PutObject", "s3:DeleteObject"],
                "Resource": format!("{arn}/{prefix}/*"),
            },
            {
                "Effect": "Allow",
                "Action": "s3:ListBucket",
                "Resource": arn,
                "Condition": { "StringLike": { "s3:prefix": [format!("{prefix}/*")] } },
            },
        ],
    })
}

/// What an operator has to know about a bucket that setup did not make.
fn note_on(elsewhere: Elsewhere) -> &'static str {
    match elsewhere {
        Elsewhere::Absent | Elsewhere::Versioned => "",
        Elsewhere::Unversioned => {
            ". Versioning is off there: what a Node deletes or replaces is lost"
        }
        Elsewhere::Unreadable => {
            ". S3 shows nothing about this bucket: check that it is yours and has versioning on"
        }
    }
}

/// The step for the access to one Space.
pub(super) fn judge_access(place: &Place, readings: &Readings, access: &SpaceAccess) -> Verdict {
    let found = readings.elsewhere.get(&access.bucket).copied();
    if found == Some(Elsewhere::Absent) {
        return Verdict::conflict(format!(
            "there is no bucket {}. Whoever makes one of that name would get what the Nodes write",
            access.bucket
        ));
    }
    let owned = |role: &Role| check_owner(&role.tags, &place.region).is_ok();
    if readings.role.as_ref().is_some_and(|role| !owned(role)) {
        return Verdict::conflict("the role that it belongs to is not kleya's");
    }
    let name = policy_name(access);
    let role = readings.role.as_ref();
    let (action, how) = match role.and_then(|role| role.policies.get(&name)) {
        None => (SetupAction::Create, "lets"),
        Some(policy) if *policy == space_policy(place, access) => (SetupAction::Keep, "lets"),
        Some(_) => (SetupAction::Update, "replace it with one that lets"),
    };
    let detail = format!(
        "{how} each Node of the region read, write and delete {}/{}/{}",
        access.bucket,
        access.prefix,
        found.map_or("", note_on)
    );
    Verdict::new(action, detail)
}

/// Length of a policy as IAM counts it, without white space.
fn policy_chars(policy: &Value) -> usize {
    let text = policy.to_string();
    text.chars().filter(|c| !c.is_whitespace()).count()
}

/// Check that the role can hold the policies of the plan beside those that it has.
///
/// # Errors
///
/// Says which limit would be passed.
pub(super) fn check_role_limits(
    place: &Place,
    readings: &Readings,
    wanted: &Wanted,
    enroll: &Value,
) -> Result<(), String> {
    let role = readings.role.as_ref();
    let mut all: BTreeMap<String, Value> = role.map_or_default(|role| role.policies.clone());
    all.insert(ENROLL_POLICY.to_owned(), enroll.clone());
    let new = wanted.access.iter();
    all.extend(new.map(|access| (policy_name(access), space_policy(place, access))));
    let grants = all
        .keys()
        .filter(|name| name.starts_with(SPACE_POLICY_PREFIX))
        .count();
    let role = place.node_role();
    if grants > SPACE_GRANTS_MAX {
        return Err(format!(
            "the role {role} would reach {grants} Spaces, and at most {SPACE_GRANTS_MAX} are \
             allowed. Remove its policies {SPACE_POLICY_PREFIX}* for Spaces that no Node uses"
        ));
    }
    let chars: usize = all.values().map(policy_chars).sum();
    if chars > ROLE_INLINE_POLICY_CHARS_MAX {
        return Err(format!(
            "the inline policies of the role {role} would have {chars} characters, and IAM \
             allows {ROLE_INLINE_POLICY_CHARS_MAX}. Use shorter prefixes, or remove policies \
             that no Node needs"
        ));
    }
    Ok(())
}

#[cfg(test)]
#[path = "space_tests.rs"]
mod tests;
