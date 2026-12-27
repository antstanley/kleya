//! `kleya node provider setup aws`: the resources that Nodes need in an account and region.
//!
//! [`plan`] decides what has to happen, from what was read alone. [`Setup`] reads, and carries
//! out one step at a time, after it has read everything again.

mod iam;
mod kms;
pub(crate) mod plan;

use crate::{
    config::AwsProviderConfig,
    identity::{self, Identity},
    limits::IAM_PROPAGATION_SECONDS_MAX,
    patience::Patience,
    AwsPluginError, Result,
};
use aws_config::SdkConfig;
use kleya_core::util::shell_word;
use kms::Depth;
use node_core::{SetupAction, SetupDirection, SetupPlan, SetupSpec};
use plan::{check_owner, compare, KeyReading, KeyState, NotOwn, Now, Planned, Readings};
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
    /// Another operator was faster. A new reading shows what is left.
    LookAgain,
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
}

/// A plan that was shown, with what it takes to carry it out.
#[derive(Debug, Clone)]
pub struct Prepared {
    setup: Setup,
    planned: Vec<Planned>,
}

/// Refuse what this version cannot set up, and two pins that differ, before any call.
fn check_spec(spec: &SetupSpec, cfg: &AwsProviderConfig) -> Result<()> {
    let refused = |what: &str| Err(AwsPluginError::ConfigInvalid(what.into()));
    if spec.direction != SetupDirection::Setup {
        return refused("this kleya-node-aws cannot tear down");
    }
    if !spec.spaces.is_empty() || !spec.space_access.is_empty() || spec.space_region.is_some() {
        return refused("this kleya-node-aws cannot set up storage for Spaces");
    }
    if let Some(other) = spec.backends.iter().find(|name| *name != BACKEND_EC2) {
        return Err(AwsPluginError::ConfigInvalid(format!(
            "this kleya-node-aws cannot set up the backend '{other}', only '{BACKEND_EC2}'"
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

/// Read what exists, and plan what is missing. Changes nothing.
///
/// The account is compared with the pinned one before anything else is asked.
///
/// # Errors
///
/// Returns [`AwsPluginError::ConfigInvalid`] for a `spec` that this version cannot carry out and
/// for another account than the pinned one, and [`AwsPluginError::Sdk`] if anything cannot be
/// read.
pub async fn prepare(
    sdk: &SdkConfig,
    spec: &SetupSpec,
    cfg: &AwsProviderConfig,
) -> Result<(Prepared, SetupPlan)> {
    check_spec(spec, cfg)?;
    let pin = spec.account.as_deref().or(cfg.account_id.as_deref());
    let identity = identity::resolve(sdk, pin).await?;
    let setup = Setup::new(
        sdk,
        Place::of(&identity, &cfg.region, cfg.profile.as_deref()),
    );
    let planned = plan::plan(&setup.place, &setup.read().await?);
    let steps = planned.iter().map(|step| plan::shown(step, &setup.place));
    let shown = SetupPlan {
        scope: setup.place.scope(),
        caller: identity.arn,
        steps: steps.collect(),
        next: next_lines(&setup.place, cfg),
    };
    let shown = shown.fitted();
    shown.validate()?;
    Ok((Prepared { setup, planned }, shown))
}

impl Setup {
    /// The resources of `place`, with the credentials of `sdk`.
    #[must_use]
    pub fn new(sdk: &SdkConfig, place: Place) -> Self {
        Self {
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

    async fn read(&self) -> Result<Readings> {
        Ok(Readings {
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
                KeyReading::Aliased(key) => iam::put_policy(iam, place, &key.arn, patience).await,
                _ => Ok(Acted::LookAgain),
            },
            C::NodeProfile if creates => iam::create_profile(iam, place, patience).await,
            C::NodeProfile => iam::add_role(iam, place, patience).await,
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
    pub async fn step(&self, id: &str, cancel: &CancellationToken) -> Result<()> {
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
            let readings = match self.setup.read().await {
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
            let fresh = plan::plan(&self.setup.place, &readings);
            let why = match compare(step, &fresh) {
                Now::Done => return Ok(()),
                Now::Conflict(why) => return Err(changed(&why)),
                Now::Changed(why) if !raced => return Err(changed(&why)),
                // The other operator goes on, and a second try could make a second key.
                Now::Act if raced && is_key => BUSY.to_owned(),
                Now::Act => {
                    let now = fresh.iter().find(|(component, _)| *component == step.0);
                    let now = now.unwrap_or(step);
                    match self.setup.act(now, &readings, patience).await? {
                        Acted::Done => return Ok(()),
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

const BUSY: &str = "another setup works on it";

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
