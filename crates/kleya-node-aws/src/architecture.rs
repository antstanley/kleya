//! The CPU architecture of an instance type, and the image of Amazon Linux 2023 that fits it.
//!
//! `ec2:DescribeInstanceTypes` would say it as well, but the documented policy of an operator does
//! not allow that call. AWS documents what the letters in the name of a type mean, so the name is
//! read, and a name that does not say it is left to EC2.

use crate::{config::AwsProviderConfig, AwsPluginError, Result};

/// The CPU architecture of an instance type or an image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Architecture {
    /// 64-bit Arm, such as AWS Graviton.
    Arm64,
    /// 64-bit Intel and AMD.
    X86_64,
}

impl Architecture {
    /// Both, the one of the default instance type first.
    pub const ALL: [Self; 2] = [Self::Arm64, Self::X86_64];

    /// The name that EC2 uses.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Arm64 => "arm64",
            Self::X86_64 => "x86_64",
        }
    }

    /// The value of `ami_alias` for its image.
    #[must_use]
    pub const fn ami_alias(self) -> &'static str {
        match self {
            Self::Arm64 => "amazon-linux-2023-arm64",
            Self::X86_64 => "amazon-linux-2023-x86_64",
        }
    }

    /// The public SSM parameter with the ID of its image.
    #[must_use]
    pub const fn ami_parameter(self) -> &'static str {
        match self {
            Self::Arm64 => "/aws/service/ami-amazon-linux-latest/al2023-ami-kernel-default-arm64",
            Self::X86_64 => "/aws/service/ami-amazon-linux-latest/al2023-ami-kernel-default-x86_64",
        }
    }

    /// The architecture that an `ami_alias` names, if it is a known one.
    #[must_use]
    pub fn of_alias(alias: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|one| one.ami_alias() == alias)
    }

    /// The architecture of an instance type such as `m8g.xlarge`. `None` if its name does not
    /// follow the rules that AWS documents, or if it is a Mac, which runs no Linux.
    #[must_use]
    pub fn of_instance_type(instance_type: &str) -> Option<Self> {
        let (family, size) = instance_type.split_once('.')?;
        if size.is_empty() {
            return None;
        }
        // Types with much memory, such as `u-6tb1.metal`. Later ones are named like the others.
        if family.starts_with("u-") {
            return Some(Self::X86_64);
        }
        let series = family.trim_start_matches(|c: char| c.is_ascii_lowercase());
        let options = series.trim_start_matches(|c: char| c.is_ascii_digit());
        let has_generation = options.len() < series.len();
        if series.len() == family.len() || !has_generation || family.starts_with("mac") {
            return None;
        }
        let (letters, suffix) = options.split_once('-').unwrap_or((options, ""));
        if !letters.chars().all(|c| c.is_ascii_lowercase()) {
            return None;
        }
        // After the generation, `g` stands for Graviton. `a1` is older than that rule.
        if letters.contains('g') || family == "a1" {
            return Some(Self::Arm64);
        }
        Self::of_suffix(suffix)
    }

    /// The architecture of a type whose name ends with `suffix` and has no `g` for Graviton. A new
    /// suffix can stand for a CPU of any kind, so only known ones count.
    fn of_suffix(suffix: &str) -> Option<Self> {
        let is_number = |text: &str| text.bytes().all(|b| b.is_ascii_digit());
        // NVIDIA Grace and Vera are Arm CPUs beside a GPU.
        if suffix == "verarubin" || suffix.strip_prefix("gb").is_some_and(is_number) {
            return Some(Self::Arm64);
        }
        let is_x86 = matches!(suffix, "" | "flex" | "rubin")
            || suffix.strip_prefix('b').is_some_and(is_number)
            || suffix.strip_suffix("tb").is_some_and(is_number);
        is_x86.then_some(Self::X86_64)
    }
}

/// Refuse an instance type that cannot run the image that `setting` names.
fn check(instance_type: &str, image: &str, setting: &str, way_on: &str) -> Result<()> {
    let Some(wanted) = Architecture::of_instance_type(instance_type) else {
        return Ok(());
    };
    if wanted.name() == image {
        return Ok(());
    }
    Err(AwsPluginError::ConfigInvalid(format!(
        "the instance type {instance_type} is {}, but {setting} in [providers.aws] is an image \
         for {image}: {way_on}, or choose an --instance-type for {image}",
        wanted.name()
    )))
}

/// The architecture whose image a launch of `instance_type` uses if no `ami_id` is set.
///
/// # Errors
///
/// Returns [`AwsPluginError::ConfigInvalid`] if `ami_alias` is unknown or does not fit the type.
pub fn image_for(instance_type: &str, cfg: &AwsProviderConfig) -> Result<Architecture> {
    let Some(alias) = &cfg.ami_alias else {
        let known = Architecture::of_instance_type(instance_type);
        return Ok(known.unwrap_or(Architecture::Arm64));
    };
    let set = Architecture::of_alias(alias)
        .ok_or_else(|| AwsPluginError::ConfigInvalid(format!("unknown ami_alias '{alias}'")))?;
    let way_on = "remove ami_alias, and kleya chooses the image that fits";
    let setting = format!("ami_alias = \"{alias}\"");
    check(instance_type, set.name(), &setting, way_on)?;
    Ok(set)
}

/// Check the architecture that EC2 gives for the image `ami_id` of the configuration.
///
/// # Errors
///
/// Returns [`AwsPluginError::ConfigInvalid`] if it does not fit the type.
pub fn check_image(instance_type: &str, ami_id: &str, image: &str) -> Result<()> {
    let way_on = "remove ami_id, or set it to an image that fits";
    let setting = format!("ami_id = \"{ami_id}\"");
    check(instance_type, image, &setting, way_on)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_name_of_a_type_tells_its_architecture() {
        for arm in [
            "a1.large",
            "t4g.medium",
            "m8g.xlarge",
            "m8gd.xlarge",
            "c7gn.large",
            "im4gn.large",
            "is4gen.large",
            "x2gd.large",
            "g5g.xlarge",
            "hpc7g.4xlarge",
            "p6e-gb200.36xlarge",
            "p7-verarubin.88xlarge",
            "p7n-verarubin.88xlarge",
        ] {
            let found = Architecture::of_instance_type(arm);
            assert_eq!(found, Some(Architecture::Arm64), "{arm}");
        }
        for x86 in [
            "c7i.large",
            "m7i-flex.large",
            "m7a.xlarge",
            "t3.micro",
            "g4dn.xlarge",
            "g6.xlarge",
            "gr6.4xlarge",
            "p6-b200.48xlarge",
            "p7-rubin.48xlarge",
            "x2iedn.xlarge",
            "trn1.2xlarge",
            "u-6tb1.metal",
            "u7i-12tb.224xlarge",
        ] {
            let found = Architecture::of_instance_type(x86);
            assert_eq!(found, Some(Architecture::X86_64), "{x86}");
        }
        for unknown in [
            "",
            "m8g",
            "m8g.",
            ".large",
            "8g.large",
            "metal.large",
            "m8G.large",
            "mac2.metal",
            "mac2-m2.metal",
            "p9-newcpu.48xlarge",
            "p9-gbx.48xlarge",
            "p9-bx.48xlarge",
            "u9i-xtb.metal",
        ] {
            assert_eq!(Architecture::of_instance_type(unknown), None, "{unknown}");
        }
    }

    #[test]
    fn an_unset_alias_follows_the_type_and_a_set_one_has_to_fit() {
        let mut cfg = AwsProviderConfig::default();
        for (instance_type, expected) in [
            ("c7i.large", Architecture::X86_64),
            ("m8g.xlarge", Architecture::Arm64),
            ("unheard-of", Architecture::Arm64),
        ] {
            assert_eq!(image_for(instance_type, &cfg).unwrap(), expected);
        }
        for (set, other) in [("c7i.large", "m8g.large"), ("m8g.large", "c7i.large")] {
            let fits = Architecture::of_instance_type(set).unwrap();
            cfg.ami_alias = Some(fits.ami_alias().into());
            assert_eq!(image_for(set, &cfg).unwrap(), fits);
            assert_eq!(image_for("unheard-of", &cfg).unwrap(), fits);
            let err = image_for(other, &cfg).unwrap_err().to_string();
            for part in [other, "ami_alias", fits.ami_alias(), "[providers.aws]"] {
                assert!(err.contains(part), "{part}: {err}");
            }
        }
    }
}
