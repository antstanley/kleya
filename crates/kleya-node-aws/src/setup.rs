//! `kleya node provider setup aws`: the resources that Nodes need in an account and region.
//!
//! [`plan`] decides what has to happen, from what was read alone. [`Setup`] reads, and carries
//! out one step at a time, after it has read everything again. [`teardown`] removes them.

mod ec2;
mod iam;
mod kms;
pub(crate) mod plan;
mod removal;
mod s3;
mod space;
mod teardown;

use crate::{
    config::AwsProviderConfig,
    identity::{self, Identity},
    limits::{IAM_PROPAGATION_SECONDS_MAX, VERSIONING_PROPAGATION_MINUTES},
    patience::Patience,
    AwsPluginError, Result,
};
use aws_config::SdkConfig;
use kleya_core::{model::region::Region, util::shell_word};
use kms::Depth;
use node_core::{SetupAction, SetupDirection, SetupPlan, SetupSpec, SpaceAccess, SETUP_NEXT_MAX};
use plan::{check_owner, compare, KeyReading, KeyState, NotOwn, Now, Planned, Readings};
use space::{BucketReading, Wanted};
use std::collections::BTreeMap;
use tokio_util::sync::CancellationToken;

/// The backend that this version can set up.
pub const BACKEND_EC2: &str = "ec2";

/// The account and region that a setup is for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    /// Account ID of 12 digits.
    pub account: String,
    /// Partition of the account.
    pub partition: String,
    /// Region of the Nodes.
    pub region: String,
    /// Name of the profile of the operator, for the commands that messages name.
    pub profile: Option<String>,
}

impl Place {
    /// The place of `region` in the account of `identity`, reached with the credentials of
    /// `profile`.
    ///
    /// # Panics
    ///
    /// Panics if `region` is empty, which no checked configuration has.
    #[must_use]
    pub fn of(identity: &Identity, region: &str, profile: Option<&str>) -> Self {
        assert_ne!(region, "", "a Node has a region");
        Self {
            account: identity.account.clone(),
            partition: identity.partition.clone(),
            region: region.to_owned(),
            profile: profile.map(ToOwned::to_owned),
        }
    }

    /// The option of `aws` and of `kleya` for the profile, with a space before it. Without it a
    /// command would work in the account of the default profile.
    #[must_use]
    pub fn profile_option(&self) -> String {
        let option = |profile: &String| format!(" --profile {}", shell_word(profile));
        self.profile.as_ref().map_or_default(option)
    }

    /// Account and region, as `kleya` shows them.
    #[must_use]
    pub fn scope(&self) -> String {
        format!("{}/{}", self.account, self.region)
    }

    /// Name of the role of the Nodes, and of its instance profile. IAM knows no regions.
    #[must_use]
    pub fn node_role(&self) -> String {
        format!("kleya-node-{}", self.region)
    }

    /// ARN of that instance profile, as EC2 shows it for an instance.
    #[must_use]
    pub fn node_profile_arn(&self) -> String {
        let (partition, account) = (&self.partition, &self.account);
        format!(
            "arn:{partition}:iam::{account}:instance-profile/{}",
            self.node_role()
        )
    }

    /// Name of the bucket for the Spaces of these Nodes. The names of buckets are global, so it
    /// has a hash of the account, which says nothing to somebody who does not know the account.
    #[must_use]
    pub fn space_bucket(&self) -> String {
        let hash = space::short_hash(&format!("kleya setup v1{}{}", self.account, self.region));
        format!("kleya-spaces-{}-{hash}", self.region)
    }

    /// ARN of a bucket, which names neither its account nor its region.
    #[must_use]
    pub fn bucket_arn(&self, bucket: &str) -> String {
        format!("arn:{}:s3:::{bucket}", self.partition)
    }

    /// EC2, as a trust policy of this partition names it.
    #[must_use]
    pub fn ec2_principal(&self) -> &'static str {
        if self.partition == "aws-cn" {
            "ec2.amazonaws.com.cn"
        } else {
            "ec2.amazonaws.com"
        }
    }
}

/// Whether a call did what the step is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Acted {
    Done,
    /// The resource is made, and what else the step does needs a reading of it.
    Partly,
    /// Another operator was faster. A new reading shows what is left.
    LookAgain,
}

/// How far a step of a plan has come.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stepped {
    /// The resource is as the plan says.
    Done,
    /// AWS refuses it for now, for this reason. It can be asked for again.
    Pending(String),
}

/// The resources that a launch with `--enrollment secret` uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Enrollment {
    /// ARN of the key that seals the secret.
    pub key_arn: String,
    /// ARN of the instance profile for the instance.
    pub profile_arn: String,
}

/// The resources of one account and region.
#[derive(Debug, Clone)]
pub struct Setup {
    place: Place,
    kms: aws_sdk_kms::Client,
    iam: aws_sdk_iam::Client,
    s3: s3::Storage,
}

/// A plan that was shown, with what it takes to carry it out.
#[derive(Debug, Clone)]
pub struct Prepared(Way);

#[derive(Debug, Clone)]
enum Way {
    Make(Box<Making>),
    Remove(Box<teardown::Teardown>),
}

/// A setup that was shown.
#[derive(Debug, Clone)]
struct Making {
    setup: Setup,
    wanted: Wanted,
    planned: Vec<Planned>,
}

/// Refuse what this version cannot set up, and two pins that differ, before any call.
fn check_spec(spec: &SetupSpec, cfg: &AwsProviderConfig) -> Result<()> {
    let refused = |what: &str| Err(AwsPluginError::ConfigInvalid(what.into()));
    if let Some(region) = &spec.space_region {
        if spec.spaces.is_empty() {
            return refused(
                "--space-region is for the bucket that --space makes: add --space NAME",
            );
        }
        Region::new(region.as_str())?;
    }
    let directory = |access: &&SpaceAccess| {
        let name = access.bucket.as_str();
        name.ends_with("--x-s3") || name.ends_with("--xa-s3")
    };
    if spec.space_access.iter().any(|access| directory(&access)) {
        return refused("Spaces cannot use an S3 directory bucket");
    }
    if let Some(other) = spec.backends.iter().find(|name| *name != BACKEND_EC2) {
        return Err(AwsPluginError::ConfigInvalid(format!(
            "this kleya-node-aws does not know the backend '{other}', only '{BACKEND_EC2}'"
        )));
    }
    match (&spec.account, &cfg.account_id) {
        (Some(asked), Some(configured)) if asked != configured => {
            Err(AwsPluginError::ConfigInvalid(format!(
                "--account {asked} is not the account_id {configured} of [providers.aws]"
            )))
        }
        _ => Ok(()),
    }
}

/// What `spec` asks for Spaces at `place`.
fn wanted(place: &Place, spec: &SetupSpec) -> Wanted {
    let own = spec.spaces.iter().map(|name| SpaceAccess {
        bucket: place.space_bucket(),
        prefix: name.clone(),
    });
    let mut access = Vec::new();
    for one in own.chain(spec.space_access.iter().cloned()) {
        if !access.contains(&one) {
            access.push(one);
        }
    }
    Wanted {
        bucket: !spec.spaces.is_empty(),
        region: spec.space_region.clone(),
        access,
    }
}

/// The commands that make the Spaces, in at most `room` lines.
fn space_lines(
    place: &Place,
    bucket: Option<&BucketReading>,
    spec: &SetupSpec,
    room: usize,
) -> Vec<String> {
    assert!(room >= 3, "a line for each kind of advice");
    let (region, versioned) = match bucket {
        Some(BucketReading::Found(bucket)) => (&bucket.region, bucket.versioned),
        _ => (spec.space_region.as_ref().unwrap_or(&place.region), false),
    };
    let bucket = place.space_bucket();
    let init = |name: &str| {
        format!("  kleya space init {name} --bucket {bucket} --prefix {name} --region {region}")
    };
    let mut lines = Vec::new();
    if spec.spaces.is_empty() {
        return lines;
    }
    if let Some(profile) = &place.profile {
        // `kleya space` has no use for --profile.
        let profile = shell_word(profile);
        lines.push(format!(
            "commands for Spaces take the profile from the shell: export AWS_PROFILE={profile}"
        ));
    }
    lines.push(if versioned {
        "to make each new Space, run:".to_owned()
    } else {
        format!(
            "S3 can take {VERSIONING_PROPAGATION_MINUTES} minutes to turn versioning on \
             everywhere. Wait that long, and then make each new Space with:"
        )
    });
    if spec.spaces.len() + lines.len() <= room {
        lines.extend(spec.spaces.iter().map(|name| init(name)));
    } else {
        lines.push(init("NAME"));
    }
    lines
}

/// What an operator does after the setup.
fn next_lines(place: &Place, cfg: &AwsProviderConfig) -> Vec<String> {
    let mut lines = vec![
        "to launch into this account and region from now on, put this in the configuration file \
         of kleya (here as TOML):"
            .to_owned(),
        "  default_provider = \"aws\"".to_owned(),
        "  [providers.aws]".to_owned(),
        format!("  region = \"{}\"", place.region),
        format!("  account_id = \"{}\"", place.account),
    ];
    if let Some(profile) = &cfg.profile {
        lines.push(format!("  profile = {}", serde_json::json!(profile)));
    }
    if cfg.enrollment_key_arn.is_some() {
        lines.push(
            "and remove enrollment_key_arn and instance_profile_arn there: while they are set, \
             a launch uses them and not what this setup made"
                .to_owned(),
        );
    }
    lines.push("then run: kleya launch --name dev".to_owned());
    lines
}

/// Read what exists, and plan what is missing, or for a teardown what goes. Changes nothing.
///
/// The account is compared with the pinned one before anything else is asked.
///
/// # Errors
///
/// Returns [`AwsPluginError::ConfigInvalid`] for a `spec` that this version cannot carry out, for
/// another account than the pinned one, and for a teardown while the region has Nodes, and
/// [`AwsPluginError::Sdk`] if anything cannot be read.
pub async fn prepare(
    sdk: &SdkConfig,
    spec: &SetupSpec,
    cfg: &AwsProviderConfig,
) -> Result<(Prepared, SetupPlan)> {
    check_spec(spec, cfg)?;
    let pin = spec.account.as_deref().or(cfg.account_id.as_deref());
    let identity = identity::resolve(sdk, pin).await?;
    let place = Place::of(&identity, &cfg.region, cfg.profile.as_deref());
    if spec.direction == SetupDirection::Teardown {
        let teardown = teardown::prepare(sdk, place, identity.arn, spec);
        let (teardown, shown) = Box::pin(teardown).await?;
        return Ok((Prepared(Way::Remove(Box::new(teardown))), shown));
    }
    let setup = Setup::new(sdk, place);
    let wanted = wanted(&setup.place, spec);
    let readings = setup.read(&wanted).await?;
    let planned = plan::plan(&setup.place, &wanted, &readings)?;
    if !wanted.access.is_empty() {
        plan::check_role_limits(&setup.place, &wanted, &readings)?;
    }
    let steps = planned.iter().map(|step| plan::shown(step, &setup.place));
    let mut next = next_lines(&setup.place, cfg);
    let room = SETUP_NEXT_MAX - next.len();
    let bucket = readings.bucket.as_ref();
    next.extend(space_lines(&setup.place, bucket, spec, room));
    let shown = SetupPlan {
        scope: setup.place.scope(),
        caller: identity.arn,
        steps: steps.collect(),
        next,
    };
    let shown = shown.fitted();
    shown.validate()?;
    let making = Making {
        setup,
        wanted,
        planned,
    };
    Ok((Prepared(Way::Make(Box::new(making))), shown))
}

impl Setup {
    /// The resources of `place`, with the credentials of `sdk`.
    #[must_use]
    pub fn new(sdk: &SdkConfig, place: Place) -> Self {
        Self {
            s3: s3::Storage::new(sdk, &place),
            place,
            kms: aws_sdk_kms::Client::new(sdk),
            iam: aws_sdk_iam::Client::new(sdk),
        }
    }

    /// The account and region.
    #[must_use]
    pub fn place(&self) -> &Place {
        &self.place
    }

    async fn read(&self, wanted: &Wanted) -> Result<Readings> {
        let own = self.place.space_bucket();
        let bucket = if wanted.bucket {
            Some(Box::pin(self.s3.read(&own)).await?)
        } else {
            None
        };
        let mut elsewhere = BTreeMap::new();
        for access in &wanted.access {
            let name = &access.bucket;
            if (wanted.bucket && *name == own) || elsewhere.contains_key(name) {
                continue;
            }
            elsewhere.insert(name.clone(), Box::pin(self.s3.look_elsewhere(name)).await?);
        }
        Ok(Readings {
            bucket,
            elsewhere,
            key: kms::read(&self.kms, &self.place, Depth::Setup).await?,
            role: iam::read_role(&self.iam, &self.place, true).await?,
            profile: iam::read_profile(&self.iam, &self.place).await?,
        })
    }

    /// Find the resources that a launch uses, and check that they are kleya's.
    ///
    /// # Errors
    ///
    /// Returns [`AwsPluginError::ConfigInvalid`] with the command that sets them up if one is
    /// missing or cannot be used, and [`AwsPluginError::Sdk`] if one cannot be read.
    pub async fn enrollment(&self) -> Result<Enrollment> {
        let (place, region) = (&self.place, &self.place.region);
        let key = kms::read(&self.kms, place, Depth::Launch).await?;
        let role = iam::read_role(&self.iam, place, false).await?;
        let profile = iam::read_profile(&self.iam, place).await?;
        let not_ready = |what: &str, why: &str| {
            AwsPluginError::ConfigInvalid(format!(
                "secret enrollment needs {what} in {}, but {why}. Run: kleya node provider setup \
                 aws --region {region}{}. Or launch with --enrollment fingerprint",
                place.scope(),
                place.profile_option()
            ))
        };
        let not_own = |what: &str, why: &NotOwn| match why {
            // A setup by this version could do nothing about it.
            NotOwn::Newer => AwsPluginError::ConfigInvalid(format!(
                "secret enrollment needs {what} in {}, but {why}. Or launch with --enrollment \
                 fingerprint",
                place.scope()
            )),
            _ => not_ready(what, &why.to_string()),
        };
        let missing = "it does not exist";
        let name = place.node_role();
        let what = format!("the KMS key {}", plan::KEY_ALIAS);
        let KeyReading::Aliased(key) = key else {
            return Err(not_ready(&what, missing));
        };
        check_owner(&key.tags, region).map_err(|why| not_own(&what, &why))?;
        if !key.seals || key.state != KeyState::Enabled {
            return Err(not_ready(&what, "it is not an enabled symmetric key"));
        }
        let what = format!("the IAM role {name}");
        let role = role.ok_or_else(|| not_ready(&what, missing))?;
        check_owner(&role.tags, region).map_err(|why| not_own(&what, &why))?;
        let what = format!("the IAM instance profile {name}");
        let profile = profile.ok_or_else(|| not_ready(&what, missing))?;
        check_owner(&profile.tags, region).map_err(|why| not_own(&what, &why))?;
        if profile.roles != [name] {
            return Err(not_ready(
                &what,
                "it does not hold the role of that name alone",
            ));
        }
        Ok(Enrollment {
            key_arn: key.arn,
            profile_arn: profile.arn,
        })
    }

    /// Do what a step needs by the reading, once that was compared with what was shown.
    async fn act(
        &self,
        (component, verdict): &Planned,
        wanted: &Wanted,
        readings: &Readings,
        patience: Patience<'_>,
    ) -> Result<Acted> {
        use plan::Component as C;
        let (kms, iam, place) = (&self.kms, &self.iam, &self.place);
        let creates = verdict.action == SetupAction::Create;
        match component {
            C::EnrollmentKey if creates => kms::create(kms, place, patience).await,
            C::EnrollmentKey => kms::repair(kms, &readings.key, patience).await,
            C::NodeRole if creates => iam::create_role(iam, place).await,
            C::NodeRole => iam::update_role(iam, place, patience).await,
            C::EnrollmentPolicy => match &readings.key {
                KeyReading::Aliased(key) => {
                    let policy = plan::enroll_policy(&key.arn);
                    iam::put_policy(iam, place, plan::ENROLL_POLICY, &policy, patience).await
                }
                _ => Ok(Acted::LookAgain),
            },
            C::NodeProfile if creates => iam::create_profile(iam, place, patience).await,
            C::NodeProfile => iam::add_role(iam, place, patience).await,
            C::SpaceBucket => {
                let name = place.space_bucket();
                if let Some(BucketReading::Found(bucket)) = &readings.bucket {
                    self.s3.configure(place, &name, bucket, patience).await
                } else {
                    let region = wanted.region.as_ref().unwrap_or(&place.region);
                    self.s3.create(place, &name, region).await
                }
            }
            C::SpaceAccess(access) => {
                let policy = space::space_policy(place, access);
                iam::put_policy(iam, place, &component.id(), &policy, patience).await
            }
        }
    }
}

impl Prepared {
    /// Carry out the step `id` of the plan, unless it is done already.
    ///
    /// # Errors
    ///
    /// Returns [`AwsPluginError::ConfigInvalid`] for a step that the plan does not have,
    /// [`AwsPluginError::Conflict`] if the resource has changed since the plan, so that nothing
    /// is changed, [`AwsPluginError::Timeout`] if AWS does not show in time what earlier steps
    /// made, and the failure of a call with what it leaves behind.
    pub async fn step(&self, id: &str, cancel: &CancellationToken) -> Result<Stepped> {
        match &self.0 {
            Way::Make(making) => making.step(id, cancel).await.map(|()| Stepped::Done),
            Way::Remove(teardown) => Box::pin(teardown.step(id, cancel)).await,
        }
    }
}

impl Making {
    async fn step(&self, id: &str, cancel: &CancellationToken) -> Result<()> {
        let changes = |(_, verdict): &&Planned| verdict.action.changes();
        let conflict = |(_, verdict): &Planned| verdict.action == SetupAction::Conflict;
        let mut found = self.planned.iter().filter(|(c, _)| c.id() == id);
        let step = found.next().filter(changes).ok_or_else(|| {
            AwsPluginError::ConfigInvalid(format!("the plan has no step '{id}' to carry out"))
        })?;
        if self.planned.iter().any(conflict) {
            let refused = "a plan with a conflict is not carried out";
            return Err(AwsPluginError::ConfigInvalid(refused.into()));
        }
        self.carry_out(step, cancel).await
    }

    async fn carry_out(&self, step: &Planned, cancel: &CancellationToken) -> Result<()> {
        let patience = Patience::of(IAM_PROPAGATION_SECONDS_MAX, cancel);
        let is_key = step.0 == plan::Component::EnrollmentKey;
        // Set once another operator is known to work on the same resource.
        let mut raced = false;
        loop {
            let readings = match self.setup.read(&self.wanted).await {
                Ok(readings) => readings,
                // A new key is not known everywhere yet.
                Err(AwsPluginError::Timeout(why)) => {
                    if patience.again().await? {
                        continue;
                    }
                    return Err(late(&why));
                }
                Err(err) => return Err(err),
            };
            let fresh = plan::plan(&self.setup.place, &self.wanted, &readings)?;
            let why = match compare(step, &fresh) {
                Now::Done => return Ok(()),
                Now::Conflict(why) => return Err(changed(&why)),
                Now::Changed(why) if !raced => return Err(changed(&why)),
                // The other operator goes on, and a second try could make a second key.
                Now::Act if raced && is_key => BUSY.to_owned(),
                Now::Act => {
                    let now = fresh.iter().find(|(component, _)| *component == step.0);
                    let now = now.unwrap_or(step);
                    let acted = Box::pin(self.setup.act(now, &self.wanted, &readings, patience));
                    match acted.await? {
                        Acted::Done => return Ok(()),
                        Acted::Partly => "it is made, and does not show yet".to_owned(),
                        Acted::LookAgain => {
                            raced = true;
                            BUSY.to_owned()
                        }
                    }
                }
                Now::Wait(why) | Now::Changed(why) => why,
            };
            if !patience.again().await? {
                return Err(if raced { changed(&why) } else { late(&why) });
            }
        }
    }
}

/// S3 also says so for up to an hour after a bucket of the same name was deleted.
const BUSY: &str = "another setup works on it, or AWS has not finished an earlier change to it";

fn changed(why: &str) -> AwsPluginError {
    AwsPluginError::Conflict(format!(
        "it has changed since the plan was shown, so this step was not finished: {why}"
    ))
}

fn late(why: &str) -> AwsPluginError {
    AwsPluginError::Timeout(format!(
        "AWS did not show the result of an earlier step within {IAM_PROPAGATION_SECONDS_MAX} s: \
         {why}"
    ))
}
