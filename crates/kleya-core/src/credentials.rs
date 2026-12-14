//! Session policy only. Credential values never enter core.
#![allow(missing_docs)]
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Delivery {
    #[default]
    EnvOnly,
    EnvFile,
}

impl Delivery {
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::EnvOnly => "env-only",
            Self::EnvFile => "env-file",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
#[serde(default, deny_unknown_fields)]
pub struct SshCredentialsCfg {
    pub git: bool,
    pub github: bool,
    pub agent: bool,
    pub aws: bool,
    pub gcp: bool,
    pub azure: bool,
    pub cloudflare: bool,
    pub delivery: Delivery,
}

impl SshCredentialsCfg {
    fn fields(&mut self) -> [(&'static str, &mut bool); 7] {
        [
            ("git", &mut self.git),
            ("github", &mut self.github),
            ("agent", &mut self.agent),
            ("aws", &mut self.aws),
            ("gcp", &mut self.gcp),
            ("azure", &mut self.azure),
            ("cloudflare", &mut self.cloudflare),
        ]
    }

    #[must_use]
    pub fn names(mut self) -> Vec<&'static str> {
        self.fields()
            .into_iter()
            .filter_map(|(name, on)| (*on).then_some(name))
            .collect()
    }

    pub fn select(&mut self, enable: &[String], disable: &[String]) -> Result<()> {
        fn names(args: &[String]) -> BTreeSet<&str> {
            args.iter().flat_map(|s| s.split(',')).collect()
        }
        let mut yes = names(enable);
        let mut no = names(disable);
        if !yes.is_disjoint(&no) {
            return Err(Error::ConfigInvalid {
                reason: "conflicting credential selections".into(),
            });
        }
        for (name, on) in self.fields() {
            if yes.remove(name) {
                *on = true;
            }
            if no.remove(name) {
                *on = false;
            }
        }
        if !yes.is_empty() || !no.is_empty() {
            return Err(Error::ConfigInvalid {
                reason: "empty or unknown credential preset".into(),
            });
        }
        Ok(())
    }

    pub fn validate(self, ssh: &crate::config::SshCfg) -> Result<()> {
        if self.names().is_empty() {
            return Ok(());
        }
        // Raw SSH options could change the endpoint, log environment values,
        // or turn on a second forwarding channel outside this policy.
        if !ssh.extra_args.is_empty()
            || ssh.user.is_empty()
            || ssh.user.starts_with('-')
            || !ssh
                .user
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_-.".contains(&c))
            || ssh.term.chars().any(char::is_whitespace)
        {
            return Err(Error::ConfigInvalid {
                reason:
                    "credential presets require a plain login user, terminal and no raw SSH options"
                        .into(),
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn strict_overrides() {
        let mut cfg = SshCredentialsCfg {
            aws: true,
            ..Default::default()
        };
        cfg.select(&["git,github".into(), "git".into()], &["aws".into()])
            .unwrap();
        assert_eq!(cfg.names(), ["git", "github"]);
        for bad in ["git,", "", ",aws", "other"] {
            assert!(cfg.select(&[bad.into()], &[]).is_err());
        }
        assert!(cfg.select(&["git".into()], &["git".into()]).is_err());
    }
}
