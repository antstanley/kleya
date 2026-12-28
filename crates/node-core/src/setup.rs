//! What `setup-plan` and `setup-step` of `node-provider/v1` exchange: the resources that a
//! provider makes in the account of an operator, as a plan that is shown before it is applied.

use crate::{
    config_invalid, is_valid_node_name, is_valid_slug,
    provider::{validate_release_artifacts, ReleaseArtifact},
    FRAME_MAX,
};
use kleya_core::{
    limits::{SETUP_STEPS_MAX, SPACE_GRANTS_MAX},
    Result,
};
use serde::{Deserialize, Serialize};
use std::str::FromStr;

/// Most backends that one plan is made for.
pub const SETUP_BACKENDS_MAX: usize = 8;
/// Shortest and longest name of a bucket, in bytes.
pub const BUCKET_NAME_BYTES_MIN: usize = 3;
/// See [`BUCKET_NAME_BYTES_MIN`].
pub const BUCKET_NAME_BYTES_MAX: usize = 63;
/// Longest prefix of a Space in a bucket, in bytes.
pub const SPACE_PREFIX_BYTES_MAX: usize = 256;
/// Longest ID of a step and longest name of a kind of resource, in characters.
pub const SETUP_ID_CHARS_MAX: usize = 64;
/// Longest name of a resource, in characters.
pub const SETUP_NAME_CHARS_MAX: usize = 256;
/// Longest text on a step or on what to do next, in characters.
pub const SETUP_DETAIL_CHARS_MAX: usize = 512;
/// Longest name of the caller, in characters.
pub const SETUP_CALLER_CHARS_MAX: usize = 2_048;
/// Most lines on what to do next.
pub const SETUP_NEXT_MAX: usize = 16;

const _: () = assert!(BUCKET_NAME_BYTES_MIN < BUCKET_NAME_BYTES_MAX);
const _: () = assert!(SETUP_NAME_CHARS_MAX <= SETUP_DETAIL_CHARS_MAX);

/// Whether resources are made or removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SetupDirection {
    /// Make what is missing.
    Setup,
    /// Remove what a setup made.
    Teardown,
}

/// The part of a bucket that a Space uses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpaceAccess {
    /// Name of the bucket (`^[a-z0-9][a-z0-9.-]{1,61}[a-z0-9]$`).
    pub bucket: String,
    /// Prefix without a slash at either end (`^[A-Za-z0-9._-]+(/[A-Za-z0-9._-]+)*$`).
    pub prefix: String,
}

fn is_bucket_name(name: &str) -> bool {
    let alphanumeric = |b: &u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    let bytes = name.as_bytes();
    (BUCKET_NAME_BYTES_MIN..=BUCKET_NAME_BYTES_MAX).contains(&bytes.len())
        && bytes
            .iter()
            .all(|b| alphanumeric(b) || matches!(b, b'.' | b'-'))
        && bytes.first().is_some_and(alphanumeric)
        && bytes.last().is_some_and(alphanumeric)
}

impl SpaceAccess {
    /// Check that neither name can hold a wildcard or a variable of a policy.
    ///
    /// # Errors
    ///
    /// Returns [`kleya_core::Error::ConfigInvalid`] if the bucket or the prefix is malformed.
    pub fn validate(&self) -> Result<()> {
        if !is_bucket_name(&self.bucket) {
            return Err(config_invalid(
                "a bucket name has 3 to 63 lowercase letters, digits, dots and hyphens",
            ));
        }
        let part = |part: &str| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        };
        if self.prefix.len() > SPACE_PREFIX_BYTES_MAX || !self.prefix.split('/').all(part) {
            return Err(config_invalid(
                "a Space prefix has at most 256 letters, digits, dots, underscores and hyphens, \
                 in parts separated by single slashes",
            ));
        }
        Ok(())
    }
}

impl FromStr for SpaceAccess {
    type Err = kleya_core::Error;

    /// Read `BUCKET/PREFIX`. No bucket has a slash in its name.
    fn from_str(text: &str) -> Result<Self> {
        let (bucket, prefix) = text.split_once('/').ok_or_else(|| {
            config_invalid("name a bucket and a prefix in it, as in my-bucket/team/work")
        })?;
        let access = Self {
            bucket: bucket.to_owned(),
            prefix: prefix.to_owned(),
        };
        access.validate()?;
        Ok(access)
    }
}

/// What a plan is asked for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetupSpec {
    /// Whether resources are made or removed.
    pub direction: SetupDirection,
    /// The only provider account in which this may happen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// Backends to set up. Empty selects the default of the provider.
    pub backends: Vec<String>,
    /// Spaces that get storage and access to it.
    pub spaces: Vec<String>,
    /// Region of that storage, if it is not the one of the Nodes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub space_region: Option<String>,
    /// Storage from elsewhere that Nodes get access to.
    pub space_access: Vec<SpaceAccess>,
    /// Binaries of the release of `kleya`, for a backend that builds something from them.
    /// Empty if none of `backends` does.
    pub release_artifacts: Vec<ReleaseArtifact>,
    /// The empty bucket that a teardown deletes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delete_space_bucket: Option<String>,
    /// Whether a teardown deletes the enrollment key.
    pub delete_enrollment_key: bool,
}

pub(crate) fn repeats<T: PartialEq>(all: &[T]) -> bool {
    all.iter()
        .enumerate()
        .any(|(index, item)| all[..index].contains(item))
}

impl SetupSpec {
    /// A setup of `backends` in `account`, without anything for Spaces.
    #[must_use]
    pub fn setup(account: Option<String>, backends: Vec<String>) -> Self {
        Self {
            direction: SetupDirection::Setup,
            account,
            backends,
            spaces: Vec::new(),
            space_region: None,
            space_access: Vec::new(),
            release_artifacts: Vec::new(),
            delete_space_bucket: None,
            delete_enrollment_key: false,
        }
    }

    /// Validate names, counts, and that no field belongs to the other direction.
    ///
    /// # Errors
    ///
    /// Returns [`kleya_core::Error::ConfigInvalid`] if any of them is wrong.
    pub fn validate(&self) -> Result<()> {
        let empty = |text: &Option<String>| text.as_deref().is_some_and(str::is_empty);
        if empty(&self.account) || empty(&self.space_region) {
            return Err(config_invalid("account and space_region must be nonempty"));
        }
        if self.backends.len() > SETUP_BACKENDS_MAX || repeats(&self.backends) {
            return Err(config_invalid("name at most 8 backends, and each once"));
        }
        if !self.backends.iter().all(|name| is_valid_slug(name)) {
            return Err(config_invalid(
                "a backend name must match ^[a-z][a-z0-9-]{0,31}$",
            ));
        }
        if self.spaces.len() > SPACE_GRANTS_MAX || repeats(&self.spaces) {
            return Err(config_invalid("name at most 16 Spaces, and each once"));
        }
        if !self.spaces.iter().all(|name| is_valid_node_name(name)) {
            return Err(config_invalid(
                "a Space name must match ^[a-z0-9][a-z0-9-]{0,62}$",
            ));
        }
        if self.space_access.len() > SPACE_GRANTS_MAX {
            return Err(config_invalid("space_access has more than 16 items"));
        }
        self.space_access
            .iter()
            .try_for_each(SpaceAccess::validate)?;
        validate_release_artifacts(&self.release_artifacts)?;
        self.validate_direction()
    }

    fn validate_direction(&self) -> Result<()> {
        let deletes = self.delete_space_bucket.is_some() || self.delete_enrollment_key;
        let makes = !self.spaces.is_empty() || self.space_region.is_some();
        match self.direction {
            SetupDirection::Setup if deletes => Err(config_invalid("a setup deletes nothing")),
            SetupDirection::Teardown if makes => {
                Err(config_invalid("a teardown makes no storage for Spaces"))
            }
            SetupDirection::Teardown if deletes && !self.space_access.is_empty() => Err(
                config_invalid("a teardown with space_access removes that access and nothing else"),
            ),
            _ => match &self.delete_space_bucket {
                Some(name) if !is_bucket_name(name) => {
                    Err(config_invalid("delete_space_bucket is not a bucket name"))
                }
                _ => Ok(()),
            },
        }
    }
}

/// What a step does to its resource.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SetupAction {
    /// It does not exist and is made.
    Create,
    /// It is kleya's and is changed.
    Update,
    /// It is as it should be, or stays for another reason.
    Keep,
    /// It is kleya's and is removed.
    Delete,
    /// It is not kleya's, or cannot be changed. The plan is not applied.
    Conflict,
}

impl SetupAction {
    /// Whether the step changes something.
    #[must_use]
    pub const fn changes(self) -> bool {
        matches!(self, Self::Create | Self::Update | Self::Delete)
    }

    /// Its name on the wire and in a plan that is shown.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Update => "update",
            Self::Keep => "keep",
            Self::Delete => "delete",
            Self::Conflict => "conflict",
        }
    }
}

/// One resource in a plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetupStep {
    /// Names the step in `setup-step` (`^[a-z][a-z0-9-]{0,63}$`).
    pub id: String,
    /// What happens to the resource.
    pub action: SetupAction,
    /// Kind of the resource, for example `iam-role`.
    pub resource: String,
    /// Its name with the provider.
    pub name: String,
    /// What changes, why it conflicts, or what keeping it costs.
    pub detail: String,
}

pub(crate) fn has_chars(text: &str, min: usize, max: usize) -> bool {
    (min..=max).contains(&text.chars().count())
}

fn is_step_id(id: &str) -> bool {
    let mut bytes = id.bytes();
    id.len() <= SETUP_ID_CHARS_MAX
        && bytes.next().is_some_and(|b| b.is_ascii_lowercase())
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

impl SetupStep {
    fn validate(&self) -> Result<()> {
        if !is_step_id(&self.id)
            || !has_chars(&self.resource, 1, SETUP_ID_CHARS_MAX)
            || !has_chars(&self.name, 1, SETUP_NAME_CHARS_MAX)
            || !has_chars(&self.detail, 0, SETUP_DETAIL_CHARS_MAX)
        {
            return Err(config_invalid("a setup step is out of bounds"));
        }
        Ok(())
    }
}

/// Every resource of a setup or teardown, in the order in which the steps are carried out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetupPlan {
    /// Account and region, as in [`crate::ProviderNode::scope`].
    pub scope: String,
    /// Who the provider takes the operator for.
    pub caller: String,
    /// One step for each resource.
    pub steps: Vec<SetupStep>,
    /// Lines on what to do once the plan is carried out.
    pub next: Vec<String>,
}

/// `text`, cut to at most `max` characters.
fn cut(text: &mut String, max: usize) {
    assert!(max > 0, "nothing would be left");
    if text.chars().count() > max {
        *text = text.chars().take(max - 1).chain(['…']).collect();
    }
}

impl SetupPlan {
    /// Validate counts, lengths, and that no two steps share an ID.
    ///
    /// # Errors
    ///
    /// Returns [`kleya_core::Error::ConfigInvalid`] if any of them is wrong.
    pub fn validate(&self) -> Result<()> {
        if self.scope.is_empty() || !has_chars(&self.caller, 1, SETUP_CALLER_CHARS_MAX) {
            return Err(config_invalid("a setup plan names its scope and caller"));
        }
        if self.steps.len() > SETUP_STEPS_MAX || self.next.len() > SETUP_NEXT_MAX {
            return Err(config_invalid("a setup plan has too many steps or lines"));
        }
        self.steps.iter().try_for_each(SetupStep::validate)?;
        let ids: Vec<_> = self.steps.iter().map(|step| &step.id).collect();
        if repeats(&ids) {
            return Err(config_invalid("two setup steps have the same id"));
        }
        let short = |line: &String| has_chars(line, 0, SETUP_DETAIL_CHARS_MAX);
        if !self.next.iter().all(short) {
            return Err(config_invalid("a line of a setup plan is too long"));
        }
        Ok(())
    }

    /// Shorten the `detail` of each step until the plan fits into one reply. Names stay whole.
    #[must_use]
    pub fn fitted(mut self) -> Self {
        /// What the reply holds besides the plan, in bytes.
        const ENVELOPE_BYTES: usize = 256;
        let mut longest = SETUP_DETAIL_CHARS_MAX;
        loop {
            for step in &mut self.steps {
                cut(&mut step.detail, longest);
            }
            let bytes = serde_json::to_vec(&self).map_or(usize::MAX, |json| json.len());
            if bytes + ENVELOPE_BYTES <= FRAME_MAX || longest == 1 {
                return self;
            }
            longest /= 2;
        }
    }

    /// The steps that change something.
    pub fn changes(&self) -> impl Iterator<Item = &SetupStep> {
        self.steps.iter().filter(|step| step.action.changes())
    }

    /// The steps that keep the plan from being applied.
    pub fn conflicts(&self) -> impl Iterator<Item = &SetupStep> {
        let conflict = |step: &&SetupStep| step.action == SetupAction::Conflict;
        self.steps.iter().filter(conflict)
    }
}

/// How far a step has come.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SetupStepState {
    /// The resource is as the plan says.
    Done,
    /// The provider still works on it, or the command was interrupted before it said so.
    Pending,
    /// It was not carried out, or not to its end.
    Failed,
    /// It was never asked for.
    NotStarted,
}

/// What became of one step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetupStepOutcome {
    /// ID of the step in the plan.
    pub id: String,
    /// How far it has come.
    pub state: SetupStepState,
    /// Why, or what it waits for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl SetupStepOutcome {
    /// The outcome `state` of step `id`, with a reason that is cut to its limit.
    #[must_use]
    pub fn new(id: impl Into<String>, state: SetupStepState, detail: Option<String>) -> Self {
        let detail = detail.map(|mut text| {
            cut(&mut text, SETUP_DETAIL_CHARS_MAX);
            text
        });
        let id = id.into();
        Self { id, state, detail }
    }

    /// Validate the answer to a `setup-step` request.
    ///
    /// # Errors
    ///
    /// Returns [`kleya_core::Error::ConfigInvalid`] if it is malformed, or says that a step
    /// which was asked for has not started.
    pub fn validate_reply(&self) -> Result<()> {
        let long = |text: &String| !has_chars(text, 0, SETUP_DETAIL_CHARS_MAX);
        if !is_step_id(&self.id) || self.detail.as_ref().is_some_and(long) {
            return Err(config_invalid("the outcome of a setup step is malformed"));
        }
        if self.state == SetupStepState::NotStarted {
            return Err(config_invalid("a setup step that was asked for has begun"));
        }
        Ok(())
    }
}

/// Validate the ID in a `setup-step` request.
pub(crate) fn validate_step_id(id: &str) -> Result<()> {
    if is_step_id(id) {
        return Ok(());
    }
    Err(config_invalid(
        "a setup step id must match ^[a-z][a-z0-9-]{0,63}$",
    ))
}

#[cfg(test)]
#[path = "setup_tests.rs"]
mod tests;
