//! `kleya node provider teardown aws`: read what a setup made, plan what goes, and remove it.
//!
//! [`removal`] decides. Before each step, the Nodes of the region and the resource are read again.

use super::{
    changed, ec2, iam, kms,
    plan::check_owner,
    removal::{self, access_of, Asked, Fate, Found, Judged, Piece, Running, RunningKind, Store},
    Acted, Place, Setup, Stepped, BUSY,
};
use crate::{limits::IAM_PROPAGATION_SECONDS_MAX, patience::Patience, AwsPluginError, Result};
use aws_config::SdkConfig;
use kleya_core::limits::SETUP_STEPS_MAX;
use node_core::{SetupPlan, SetupSpec, SpaceAccess, SETUP_DETAIL_CHARS_MAX, SETUP_NEXT_MAX};
use std::collections::BTreeSet;
use tokio_util::sync::CancellationToken;

/// A teardown that was shown, with what it takes to carry it out.
#[derive(Debug, Clone)]
pub(super) struct Teardown {
    setup: Setup,
    ec2: aws_sdk_ec2::Client,
    asked: Asked,
    judged: Vec<Judged>,
}

/// What `spec` asks for at `place`.
fn asked(place: &Place, spec: &SetupSpec) -> Result<Asked> {
    let own = place.space_bucket();
    if let Some(other) = spec.delete_space_bucket.as_ref().filter(|b| **b != own) {
        return Err(AwsPluginError::ConfigInvalid(format!(
            "{other} is not the bucket that a setup of {} makes, which is {own}. Kleya deletes \
             no other",
            place.scope()
        )));
    }
    let mut access = Vec::new();
    for one in &spec.space_access {
        if !access.contains(one) {
            access.push(one.clone());
        }
    }
    Ok(Asked {
        access,
        bucket: spec.delete_space_bucket.is_some(),
        keys: spec.delete_enrollment_key,
    })
}

/// Whether `--space` takes this name.
fn is_space_name(name: &str) -> bool {
    let mut spec = SetupSpec::setup(None, Vec::new());
    spec.spaces = vec![name.to_owned()];
    spec.validate().is_ok()
}

/// What a setup has to be told, so that it brings back what the plan removes.
#[derive(Debug, Default, PartialEq, Eq)]
struct Back {
    options: Vec<String>,
    /// What to add for the bucket and the access to it, once the operator has a Space for it.
    bucket: Vec<String>,
    /// Access to buckets that do not exist, which a setup refuses.
    lost: Vec<String>,
}

fn is_deleted(judged: &[Judged], piece: &Piece) -> bool {
    let mut all = judged.iter();
    all.any(|(other, fate)| other == piece && matches!(fate, Fate::Delete(_)))
}

/// Every access that the plan takes.
fn taken_access(judged: &[Judged], found: &Found) -> Vec<SpaceAccess> {
    let policies = found.holder.iter().flat_map(|holder| &holder.role.policies);
    policies
        .filter(|(name, _)| is_deleted(judged, &Piece::Policy((*name).clone())))
        .filter_map(|(name, policy)| access_of(name, policy))
        .collect()
}

fn back(place: &Place, judged: &[Judged], found: &Found) -> Back {
    let own = place.space_bucket();
    let bucket_goes = is_deleted(judged, &Piece::Bucket);
    let no_own = bucket_goes || found.no_bucket.contains(&own);
    let option = |access: &SpaceAccess| format!("--space-access {}", said(access));
    let mut back = Back::default();
    // Only `--space` makes the bucket, and next to it a setup takes any access to it.
    let (mut makes, mut beside) = (Vec::new(), Vec::new());
    for access in taken_access(judged, found) {
        if access.bucket == own && no_own {
            if is_space_name(&access.prefix) {
                makes.push(format!("--space {}", access.prefix));
            } else {
                beside.push(option(&access));
            }
        } else if found.no_bucket.contains(&access.bucket) {
            back.lost.push(said(&access));
        } else {
            back.options.push(option(&access));
        }
    }
    let mut region = Vec::new();
    if let (true, Some(Store::Found { region: lies, .. })) = (bucket_goes, &found.store) {
        if *lies != place.region {
            region.push(format!("--space-region {lies}"));
        }
    }
    if !makes.is_empty() {
        back.options.extend([makes, region, beside].concat());
    } else if bucket_goes || !beside.is_empty() {
        back.bucket = [vec!["--space NAME".to_owned()], region, beside].concat();
    }
    back
}

fn said(access: &SpaceAccess) -> String {
    format!("{}/{}", access.bucket, access.prefix)
}

/// `start` with the options behind it, over as many lines as a shell needs to join.
fn joined(start: String, options: &[String]) -> Vec<String> {
    let (mut line, mut lines) = (start, Vec::new());
    for option in options {
        // Room for the space and backslash at the end of a line.
        if line.len() + option.len() + 3 > SETUP_DETAIL_CHARS_MAX {
            lines.push(format!("{line} \\"));
            line = String::from("   ");
        }
        line = format!("{line} {option}");
    }
    lines.push(line);
    lines
}

/// The command that brings back what the plan removes, and what it cannot bring back.
fn way_back(place: &Place, back: &Back) -> Vec<String> {
    let start = format!(
        "  kleya node provider setup aws --region {}{}",
        place.region,
        place.profile_option()
    );
    let mut lines = vec!["to bring back what was removed, run:".to_owned()];
    lines.extend(joined(start, &back.options));
    if !back.bucket.is_empty() {
        let start = "for the bucket of the setup, which is gone, add:".to_owned();
        lines.extend(joined(start, &back.bucket));
    }
    if !back.lost.is_empty() {
        let mut line = format!(
            "without access to a bucket that does not exist: {}",
            back.lost.join(", ")
        );
        line.truncate(SETUP_DETAIL_CHARS_MAX);
        lines.push(line);
    }
    lines
}

fn next_lines(place: &Place, judged: &[Judged], found: &Found) -> Vec<String> {
    let mut lines = Vec::new();
    let goes = |(_, fate): &Judged| matches!(fate, Fate::Delete(_));
    if judged.iter().any(goes) {
        lines = way_back(place, &back(place, judged, found));
    }
    let unreadable = found.keys.unreadable;
    if unreadable > 0 {
        lines.push(format!(
            "the tags of {unreadable} KMS keys of the account cannot be read. If one of them is \
             kleya's, it still costs about 1 US dollar a month"
        ));
    }
    lines
}

/// Read what exists, and plan what goes. Changes nothing.
pub(super) async fn prepare(
    sdk: &SdkConfig,
    place: Place,
    caller: String,
    spec: &SetupSpec,
) -> Result<(Teardown, SetupPlan)> {
    let mut teardown = Teardown {
        asked: asked(&place, spec)?,
        setup: Setup::new(sdk, place),
        ec2: aws_sdk_ec2::Client::new(sdk),
        judged: Vec::new(),
    };
    let place = &teardown.setup.place;
    if let Some(why) = teardown.nodes_left().await? {
        return Err(AwsPluginError::ConfigInvalid(why));
    }
    let mut found = teardown.read(None).await?;
    let judged = removal::judge(place, &teardown.asked, &found);
    found.no_bucket = Box::pin(teardown.no_bucket(&judged, &found)).await?;
    if judged.len() > SETUP_STEPS_MAX {
        return Err(AwsPluginError::ConfigInvalid(format!(
            "{} has {} resources of kleya, and a plan holds {SETUP_STEPS_MAX}. Delete some of the \
             {} security groups or {} KMS keys by other means first",
            place.scope(),
            judged.len(),
            found.groups.len(),
            found.keys.all.len()
        )));
    }
    let next = next_lines(place, &judged, &found);
    assert!(
        next.len() <= SETUP_NEXT_MAX,
        "the policies of a role are short"
    );
    let shown = SetupPlan {
        scope: place.scope(),
        caller,
        steps: judged
            .iter()
            .map(|one| removal::shown(one, place))
            .collect(),
        next,
    };
    let shown = shown.fitted();
    shown.validate()?;
    teardown.judged = judged;
    Ok((teardown, shown))
}

impl Teardown {
    /// Why nothing may be removed now. Access to a Space may go while Nodes run.
    async fn nodes_left(&self) -> Result<Option<String>> {
        if self.asked.access_only() {
            return Ok(None);
        }
        let place = &self.setup.place;
        let mut running = ec2::read_running(&self.ec2, place).await?;
        let foreign = |one: &Running| one.kind == RunningKind::Foreign;
        if running.iter().any(foreign) {
            // A profile that only has the name stays, and so does what its instances get from it.
            let profile = iam::read_profile(&self.setup.iam, place).await?;
            if profile.is_some_and(|found| check_owner(&found.tags, &place.region).is_err()) {
                running.retain(|one| !foreign(one));
            }
        }
        Ok(removal::nodes_left(place, &running))
    }

    /// The buckets that do not exist, of those to which the plan takes the access.
    async fn no_bucket(&self, judged: &[Judged], found: &Found) -> Result<BTreeSet<String>> {
        let access = taken_access(judged, found).into_iter();
        let names: BTreeSet<_> = access.map(|access| access.bucket).collect();
        let mut missing = BTreeSet::new();
        for name in names {
            if !self.setup.s3.exists(&name).await? {
                missing.insert(name);
            }
        }
        Ok(missing)
    }

    /// Read everything, or what decides about one `piece`.
    async fn read(&self, piece: Option<&Piece>) -> Result<Found> {
        let (setup, place) = (&self.setup, &self.setup.place);
        let everything = piece.is_none() && !self.asked.access_only();
        let mut found = Found::default();
        if piece.is_none() || matches!(piece, Some(Piece::Policy(_) | Piece::Role)) {
            found.holder = iam::read_holder(&setup.iam, place).await?;
        }
        if everything || matches!(piece, Some(Piece::Profile | Piece::Role)) {
            found.profile = iam::read_profile(&setup.iam, place).await?;
        }
        if everything || matches!(piece, Some(Piece::Group(_))) {
            found.groups = ec2::read_groups(&self.ec2).await?;
        }
        if everything || matches!(piece, Some(Piece::Bucket)) {
            let name = place.space_bucket();
            let store = setup.s3.read_store(place, &name, self.asked.bucket);
            found.store = Some(Box::pin(store).await?);
        }
        if let Some(Piece::Key(id, _)) = piece {
            found.keys = kms::read_all(&setup.kms, place, Some(id)).await?;
        } else if everything {
            found.keys = kms::read_all(&setup.kms, place, None).await?;
        }
        Ok(found)
    }

    /// Carry out the step `id` of the plan, unless it is done already.
    pub async fn step(&self, id: &str, cancel: &CancellationToken) -> Result<Stepped> {
        let mut planned = self.judged.iter().filter(|(piece, _)| piece.id() == id);
        let step = planned
            .next()
            .filter(|(_, fate)| matches!(fate, Fate::Delete(_)));
        let (piece, _) = step.ok_or_else(|| {
            AwsPluginError::ConfigInvalid(format!("the plan has no step '{id}' to carry out"))
        })?;
        let conflict = |(_, fate): &Judged| matches!(fate, Fate::Conflict(_));
        if self.judged.iter().any(conflict) {
            let refused = "a plan with a conflict is not carried out";
            return Err(AwsPluginError::ConfigInvalid(refused.into()));
        }
        let patience = Patience::of(IAM_PROPAGATION_SECONDS_MAX, cancel);
        loop {
            if let Some(why) = self.nodes_left().await? {
                return Err(AwsPluginError::Conflict(why));
            }
            let why = match self.look_and_remove(piece).await {
                Ok(Some(stepped)) => return Ok(stepped),
                Ok(None) => BUSY.to_owned(),
                // Something is being deleted, and one service or place knows it before another.
                Err(AwsPluginError::Timeout(why)) => why,
                Err(err) => return Err(err),
            };
            if !patience.again().await? {
                return Err(changed(&why));
            }
        }
    }

    /// Read `piece` again and remove it if it is still what goes. `None` if something was in the
    /// way that a new reading can show.
    async fn look_and_remove(&self, piece: &Piece) -> Result<Option<Stepped>> {
        let found = self.read(Some(piece)).await?;
        let fresh = removal::judge(&self.setup.place, &self.asked, &found);
        let now = fresh
            .into_iter()
            .find(|(other, _)| other.id() == piece.id());
        let policies = found.holder.as_ref().map(|holder| &holder.role.policies);
        let left = |name| policies.is_some_and(|all| all.contains_key(name));
        let now = match now {
            None if matches!(piece, Piece::Policy(name) if left(name)) => {
                return Err(changed("the role that it belongs to is no longer kleya's"));
            }
            // Another operator was faster.
            None | Some((_, Fate::Gone(_))) => return Ok(Some(Stepped::Done)),
            Some((_, Fate::Keep(why) | Fate::Conflict(why))) => return Err(changed(&why)),
            Some((now, Fate::Delete(_))) => now,
        };
        self.remove(&now, &found).await
    }

    async fn remove(&self, piece: &Piece, found: &Found) -> Result<Option<Stepped>> {
        let (setup, place) = (&self.setup, &self.setup.place);
        let acted = match piece {
            Piece::Policy(name) => iam::delete_policy(&setup.iam, place, name).await?,
            Piece::Profile => match &found.profile {
                Some(profile) => iam::delete_profile(&setup.iam, place, profile).await?,
                None => Acted::Done,
            },
            Piece::Role => iam::delete_role(&setup.iam, place).await?,
            Piece::Group(id) => return ec2::delete_group(&self.ec2, place, id).await.map(Some),
            Piece::Bucket => match &found.store {
                Some(Store::Found { region, .. }) => {
                    setup.s3.delete(&place.space_bucket(), region).await?
                }
                _ => Acted::Done,
            },
            Piece::Key(id, aliased) => {
                let mut keys = found.keys.all.iter();
                match keys.find(|key| key.id == *id) {
                    Some(key) => kms::delete(&setup.kms, place, key, *aliased).await?,
                    None => Acted::Done,
                }
            }
        };
        Ok((acted == Acted::Done).then_some(Stepped::Done))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{identity::Identity, limits::ROLE_INLINE_POLICY_CHARS_MAX};

    fn place() -> Place {
        let identity = Identity {
            account: "111122223333".into(),
            partition: "aws".into(),
            arn: "arn:aws:iam::111122223333:user/operator".into(),
        };
        Place::of(&identity, "eu-west-1", Some("my admin"))
    }

    #[test]
    fn the_way_back_is_one_command_over_lines_that_a_shell_joins() {
        for length in [1, 200, SETUP_DETAIL_CHARS_MAX - 120] {
            let option = format!("--space-access my-bucket/{}", "p".repeat(length));
            let options = vec![option.clone(); 3];
            let back = Back {
                options: options.clone(),
                ..Back::default()
            };
            let lines = way_back(&place(), &back);
            for line in &lines {
                assert!(
                    line.len() <= SETUP_DETAIL_CHARS_MAX,
                    "{length}: {}",
                    line.len()
                );
            }
            let command = lines[1..].join("\n").replace("\\\n", "");
            let words: Vec<_> = command.split_whitespace().collect();
            let start = "kleya node provider setup aws --region eu-west-1 --profile 'my admin'";
            let expected = format!("{start} {}", options.join(" "));
            assert_eq!(words.join(" "), expected);
        }
    }

    /// IAM bounds the text of all policies of a role, and so what a plan can have to name.
    #[test]
    fn the_longest_way_back_fits_into_a_plan() {
        let place = place();
        let mut most = 0;
        for length in 1..=256 {
            for bucket in ["b".repeat(3), "b".repeat(63)] {
                let prefix = "p".repeat(length);
                let access = SpaceAccess { bucket, prefix };
                let policy = super::super::space::space_policy(&place, &access);
                let count = ROLE_INLINE_POLICY_CHARS_MAX / policy.to_string().len();
                let options = vec![format!("--space-access {}", said(&access)); count];
                let all = Back {
                    options: options.clone(),
                    ..Back::default()
                };
                let mixed = Back {
                    options: options[2..].to_vec(),
                    bucket: vec!["--space NAME".into(), options[0].clone()],
                    lost: vec![said(&access); 1],
                };
                for back in [all, mixed] {
                    let lines = way_back(&place, &back);
                    assert!(lines.iter().all(|l| l.len() <= SETUP_DETAIL_CHARS_MAX));
                    most = most.max(lines.len());
                }
            }
        }
        // One more line can say how many keys cannot be read.
        assert!(most < SETUP_NEXT_MAX, "{most}");
    }
}
