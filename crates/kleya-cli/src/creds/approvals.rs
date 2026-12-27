//! Approvals in advance: until when a stored secret may be sent without a question. No file here
//! has the value of a secret.

use super::{
    files::{self, at, invalid, read_private},
    store::FileVersion,
    SecretFingerprint, SecretInfo, SecretStore,
};
use crate::bindings::write_private_atomic;
use kleya_core::{limits::APPROVAL_HOURS_MAX, model::primitives::SecretName, Error, Result};
use serde::{Deserialize, Serialize};
use std::{
    fs, io,
    path::{Path, PathBuf},
};

const HOUR_SECONDS: u64 = 60 * 60;
/// Longest file of an approval.
const FILE_BYTES_MAX: usize = 1_024;

/// `creds/approvals/<name>.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecretApproval {
    version: FileVersion,
    /// The value that the operator has approved. Each `store` gives another one.
    fingerprint: SecretFingerprint,
    /// Unix time.
    given: u64,
    /// Unix time from which the approval does not count any more.
    pub expires: u64,
}

/// What an approval is worth at some time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Standing {
    InForce,
    /// The secret has been stored again or removed since.
    OtherValue,
    /// The clock shows a time before the approval was given.
    NotYet,
    Ended,
}

impl SecretApproval {
    /// Approve the value that `info` describes, from `now` on.
    pub(super) fn new(info: &SecretInfo, hours: u64, now: u64) -> Result<Self> {
        if !(1..=APPROVAL_HOURS_MAX).contains(&hours) {
            return Err(invalid(format!(
                "--hours takes 1 to {APPROVAL_HOURS_MAX} hours"
            )));
        }
        let approval = Self {
            version: FileVersion::V1,
            fingerprint: info.fingerprint.clone(),
            given: now,
            expires: now.saturating_add(hours * HOUR_SECONDS),
        };
        assert!(approval.is_valid());
        Ok(approval)
    }

    /// Whether its length is one that the operator can have agreed to.
    fn is_valid(&self) -> bool {
        let length = self.expires.checked_sub(self.given);
        length.is_some_and(|it| (HOUR_SECONDS..=APPROVAL_HOURS_MAX * HOUR_SECONDS).contains(&it))
    }

    /// What the approval is worth at `now` for the secret that is stored as `current`.
    #[must_use]
    pub fn standing(&self, current: Option<&SecretFingerprint>, now: u64) -> Standing {
        assert!(self.is_valid());
        if current != Some(&self.fingerprint) {
            Standing::OtherValue
        } else if now < self.given {
            Standing::NotYet
        } else if now >= self.expires {
            Standing::Ended
        } else {
            Standing::InForce
        }
    }
}

fn dir_of(root: &Path) -> PathBuf {
    root.join("approvals")
}

fn path_of(root: &Path, name: &SecretName) -> PathBuf {
    dir_of(root).join(format!("{name}.json"))
}

fn has_dirs(root: &Path) -> Result<bool> {
    Ok(files::has_dir(root)? && files::has_dir(&dir_of(root))?)
}

impl SecretStore {
    /// The approval of a secret, whether it still counts or not. `None` if there is none.
    pub fn approval(&self, name: &SecretName) -> Result<Option<SecretApproval>> {
        let root = self.root();
        if !has_dirs(root)? {
            return Ok(None);
        }
        let path = path_of(root, name);
        let Some(content) = read_private(&path, FILE_BYTES_MAX)? else {
            return Ok(None);
        };
        let approval: Option<SecretApproval> = serde_json::from_slice(&content).ok();
        let approval = approval.filter(SecretApproval::is_valid);
        approval.map(Some).ok_or_else(|| {
            invalid(format!(
                "'{}' is not used, because it is not a valid approval",
                path.display()
            ))
        })
    }

    /// Put `approval` in force, in place of the one that is there, which is not read.
    pub(super) fn approve(&self, name: &SecretName, approval: &SecretApproval) -> Result<()> {
        assert!(approval.is_valid());
        let root = self.root();
        files::make_dir(root)?;
        let dir = dir_of(root);
        files::make_dir(&dir)?;
        let content = serde_json::to_vec(approval).map_err(io::Error::other)?;
        assert!(content.len() <= FILE_BYTES_MAX);
        let path = path_of(root, name);
        write_private_atomic(&dir, &path, &content).map_err(|error| match error {
            Error::Io(error) => at(&path, "store", &error),
            other => other,
        })
    }

    /// End the approvals of `names`, or all if there are none. No file is read.
    ///
    /// Goes on after a failure, and returns the first one.
    pub(super) fn end_approvals(&self, names: &[SecretName]) -> Result<()> {
        let root = self.root();
        if !has_dirs(root)? {
            return Ok(());
        }
        let paths = if names.is_empty() {
            every_file(&dir_of(root))?
        } else {
            names.iter().map(|name| path_of(root, name)).collect()
        };
        let mut outcome = Ok(());
        for path in paths {
            let deleted = match fs::remove_file(&path) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => {
                    Err(at(&path, "delete", &error))
                }
                _ => Ok(()),
            };
            outcome = outcome.and(deleted);
        }
        // Also after a failure: a power failure must not bring the others back.
        outcome.and(files::sync_dir(&dir_of(root)))
    }
}

/// Every file of an approval, whether it can be used or not.
fn every_file(dir: &Path) -> Result<Vec<PathBuf>> {
    let entries = fs::read_dir(dir).and_then(|entries| {
        entries
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<io::Result<Vec<_>>>()
    });
    let mut paths = entries.map_err(|error| at(dir, "read", &error))?;
    paths.retain(|path| path.extension().is_some_and(|kind| kind == "json"));
    Ok(paths)
}

#[cfg(test)]
mod tests {
    use super::{
        super::{
            files::tests::set_mode,
            store::tests::{name, value, variable},
        },
        *,
    };
    use std::os::unix::fs::symlink;

    const NOW: u64 = 1_000_000;

    struct Lab {
        _tmp: tempfile::TempDir,
        root: PathBuf,
        store: SecretStore,
    }

    impl Lab {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path().join("creds");
            Self {
                store: SecretStore::at(root.clone(), None),
                root,
                _tmp: tmp,
            }
        }

        fn put(&self, raw: &str) -> SecretInfo {
            let stored = self
                .store
                .store(&name(raw), variable("NPM_TOKEN"), value("marker"), 7);
            stored.unwrap()
        }

        fn approve(&self, raw: &str) -> SecretInfo {
            let info = self.put(raw);
            let approval = SecretApproval::new(&info, 12, NOW).unwrap();
            self.store.approve(&name(raw), &approval).unwrap();
            info
        }

        fn standing(&self, raw: &str) -> Option<Standing> {
            let current = self.store.info(&name(raw)).unwrap();
            let approval = self.store.approval(&name(raw)).unwrap()?;
            Some(approval.standing(current.map(|it| it.fingerprint).as_ref(), NOW))
        }

        fn refusal(&self, raw: &str) -> String {
            match self.store.approval(&name(raw)) {
                Err(Error::ConfigInvalid { reason }) => reason,
                other => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn an_approval_lasts_1_to_168_hours() {
        let lab = Lab::new();
        let info = lab.put("npm");
        for (hours, is_allowed) in [
            (0, false),
            (1, true),
            (2, true),
            (167, true),
            (168, true),
            (169, false),
            (u64::MAX, false),
        ] {
            let approval = SecretApproval::new(&info, hours, NOW);
            assert_eq!(approval.is_ok(), is_allowed, "{hours}");
            if let Ok(approval) = approval {
                assert_eq!(approval.expires - NOW, hours * HOUR_SECONDS);
            }
        }
    }

    #[test]
    fn a_file_with_a_time_outside_the_limits_or_any_other_fault_is_not_used() {
        let lab = Lab::new();
        let print = lab.approve("npm").fingerprint;
        let path = path_of(&lab.root, &name("npm"));
        let file = |length: u64| {
            serde_json::json!({
                "version": "1", "fingerprint": print.as_str(), "given": NOW,
                "expires": NOW + length,
            })
        };
        let write = |text: &str| fs::write(&path, text).unwrap();
        for (length, is_used) in [
            (0, false),
            (HOUR_SECONDS - 1, false),
            (HOUR_SECONDS, true),
            (168 * HOUR_SECONDS, true),
            (168 * HOUR_SECONDS + 1, false),
            (169 * HOUR_SECONDS, false),
        ] {
            write(&file(length).to_string());
            assert_eq!(
                lab.store.approval(&name("npm")).is_ok(),
                is_used,
                "{length}"
            );
        }
        let with = |field: &str, value: serde_json::Value| {
            let mut file = file(HOUR_SECONDS);
            file[field] = value;
            file.to_string()
        };
        for bad in [
            String::new(),
            "{}".to_owned(),
            with("version", "2".into()),
            with("fingerprint", "xyz".into()),
            with("given", (NOW + 2 * HOUR_SECONDS).into()),
            with("given", (-1).into()),
            with("nodes", "all".into()),
            format!("{}{}", file(HOUR_SECONDS), " ".repeat(FILE_BYTES_MAX)),
        ] {
            write(&bad);
            let reason = lab.refusal("npm");
            assert!(reason.contains(path.to_str().unwrap()), "{reason}");
            // A new one replaces it without reading it.
            lab.approve("npm");
            assert_eq!(lab.standing("npm"), Some(Standing::InForce));
        }
    }

    #[test]
    fn a_file_that_somebody_else_could_have_made_is_not_used_and_can_be_ended() {
        let lab = Lab::new();
        let path = path_of(&lab.root, &name("npm"));
        let elsewhere = lab.root.join("elsewhere.json");
        for case in ["mode", "link", "damaged"] {
            lab.approve("npm");
            lab.approve("docs");
            match case {
                "mode" => set_mode(&path, 0o644),
                "link" => {
                    fs::rename(&path, &elsewhere).unwrap();
                    symlink(&elsewhere, &path).unwrap();
                }
                _ => fs::write(&path, "{").unwrap(),
            }
            assert!(lab.refusal("npm").contains("npm.json' is not used"));
            assert_eq!(lab.standing("docs"), Some(Standing::InForce), "{case}");
            lab.store.end_approvals(&[name("npm")]).unwrap();
            assert_eq!(lab.standing("npm"), None, "{case}");
            assert!(fs::symlink_metadata(&path).is_err());
            assert_eq!(lab.standing("docs"), Some(Standing::InForce), "{case}");
        }
        assert!(elsewhere.exists(), "only the link was deleted");
        let dir = dir_of(&lab.root);
        set_mode(&dir, 0o755);
        assert!(lab.refusal("docs").contains("approvals' is not used"));
        assert!(
            lab.store.end_approvals(&[]).is_err(),
            "it could not be ended"
        );
    }

    #[test]
    fn a_stored_or_removed_secret_is_not_approved_any_more() {
        let lab = Lab::new();
        lab.approve("npm");
        lab.approve("docs");
        // The same value again.
        lab.put("npm");
        assert_eq!(lab.standing("npm"), Some(Standing::OtherValue));
        assert_eq!(lab.standing("docs"), Some(Standing::InForce));
        lab.approve("npm");
        lab.store.remove(&name("npm")).unwrap();
        assert_eq!(lab.standing("npm"), Some(Standing::OtherValue));
        lab.put("npm");
        assert_eq!(lab.standing("npm"), Some(Standing::OtherValue));
        assert_eq!(lab.standing("docs"), Some(Standing::InForce));
        let file = fs::read_to_string(path_of(&lab.root, &name("docs"))).unwrap();
        assert!(!file.contains("marker"));
    }

    #[test]
    fn all_approvals_end_together_and_ending_none_is_no_error() {
        let lab = Lab::new();
        lab.store.end_approvals(&[]).unwrap();
        lab.store.end_approvals(&[name("npm")]).unwrap();
        assert!(!lab.root.exists(), "nothing is created");
        lab.approve("npm");
        lab.approve("docs");
        // One that cannot be deleted does not keep the others.
        let stuck = dir_of(&lab.root).join("a.json");
        fs::create_dir(&stuck).unwrap();
        assert!(matches!(lab.store.end_approvals(&[]), Err(Error::Io(_))));
        assert_eq!((lab.standing("npm"), lab.standing("docs")), (None, None));
        fs::remove_dir(&stuck).unwrap();
        lab.store.end_approvals(&[]).unwrap();
        assert!(lab.root.join("secrets/npm.json").exists());
    }
}
