//! The status record of `cloud-init`, which the `cloud-init` readiness probe judges.

use super::NotReady;
use kleya_core::limits::CLOUD_INIT_STATUS_BYTES_MAX;
use serde_json::{Map, Value};
use std::{
    fmt::Display,
    fs,
    io::{self, Read as _},
    path::Path,
};

/// Status record of `cloud-init`.
///
/// `cloud-init status` reads the same record below `/run/cloud-init`. Amazon Linux 2023 closes that
/// directory to other users than root while the bootstrap installs its packages, so the command
/// fails for this daemon.
///
/// The record can come from an earlier boot: Amazon Linux 2023 does not run the stage that deletes
/// it, and it then looks finished between two stages. This daemon never reads it at that moment,
/// because `kleyad.service` starts after `cloud-final.service`, and `kleya-noded.service` after
/// `kleyad.service`.
pub(super) const STATUS_FILE: &str = "/var/lib/cloud/data/status.json";
const FINAL_STAGE: &str = "modules-final";

type Stage = Map<String, Value>;

/// Read a status record, and check that every stage has ended without an error.
pub(super) fn check(path: &Path) -> Result<(), NotReady> {
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err(NotReady::yet("cloud-init has written no record yet"));
        }
        Err(e) => return Err(unusable(e)),
    };
    let mut record = Vec::new();
    file.take(CLOUD_INIT_STATUS_BYTES_MAX + 1)
        .read_to_end(&mut record)
        .map_err(unusable)?;
    if record.len() as u64 > CLOUD_INIT_STATUS_BYTES_MAX {
        let limit = format!("it has more than {CLOUD_INIT_STATUS_BYTES_MAX} bytes");
        return Err(unusable(limit));
    }
    check_record(&record)
}

fn unusable(why: impl Display) -> NotReady {
    NotReady::yet(format!("the cloud-init record cannot be read: {why}"))
}

/// Succeed only when a status record shows that the last stage has ended, no stage is running and
/// none reported an error.
fn check_record(record: &[u8]) -> Result<(), NotReady> {
    let document = serde_json::from_slice::<Value>(record);
    let document = document.map_err(|_| unusable("it is not JSON"))?;
    let status = document.get("v1").and_then(Value::as_object);
    let status = status.ok_or_else(|| unusable("it has no object 'v1'"))?;
    check_ended(status)?;
    // An error of an earlier stage does not keep the later ones from running, so it counts only now.
    for (name, stage) in stages(status) {
        match stage.get("errors").map(Value::as_array) {
            // `cloud-init` itself reads a stage without `errors` as one without an error.
            None => {}
            Some(None) => return Err(unusable(format!("'errors' of '{name}' is no list"))),
            Some(Some(errors)) => {
                if let Some(first) = errors.first() {
                    return Err(stage_failed(name, first));
                }
            }
        }
    }
    Ok(())
}

fn stages(status: &Stage) -> impl Iterator<Item = (&String, &Stage)> {
    let stages = status.iter();
    stages.filter_map(|(name, stage)| Some((name, stage.as_object()?)))
}

fn stage_failed(name: &str, error: &Value) -> NotReady {
    let error = error
        .as_str()
        .map_or_else(|| error.to_string(), str::to_owned);
    NotReady::for_good(format!("cloud-init failed in stage '{name}': {error}"))
}

/// Check that no stage runs or is still to come.
fn check_ended(status: &Stage) -> Result<(), NotReady> {
    // `stage` names the running stage. A record without it is not one that we know.
    match status.get("stage") {
        Some(Value::Null) => {}
        Some(Value::String(name)) => {
            let reason = format!("cloud-init is running: stage '{name}'");
            return Err(NotReady::yet(reason));
        }
        _ => return Err(unusable("it does not say which stage runs")),
    }
    let last = status.get(FINAL_STAGE).and_then(Value::as_object);
    let ended = last.is_some_and(|stage| has_time(stage, "finished"));
    if !ended || stages(status).any(|(_, stage)| unfinished(stage)) {
        return Err(NotReady::yet("cloud-init is between two stages"));
    }
    Ok(())
}

/// Times are seconds since 1970 or since boot, depending on the version of `cloud-init`.
fn has_time(stage: &Stage, key: &str) -> bool {
    stage.get(key).is_some_and(Value::is_number)
}

fn unfinished(stage: &Stage) -> bool {
    has_time(stage, "start") && !has_time(stage, "finished")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Record of a first boot of Amazon Linux 2023 with cloud-init 22.2.2.
    const FIRST_BOOT_DONE: &str = r#"{ "v1": { "datasource": "DataSourceEc2",
        "init": { "errors": [], "finished": 1798293652.821751, "start": 1798293652.1804314 },
        "init-local": { "errors": [], "finished": null, "start": null },
        "modules-config": { "errors": [], "finished": 1798293653.113392, "start": 1798293653.04 },
        "modules-final": { "errors": [], "finished": 1798293771.697241, "start": 1798293653.28 },
        "modules-init": { "errors": [], "finished": null, "start": null },
        "stage": null } }"#;

    /// Record in the form of cloud-init 24.4 and later: times since boot and recoverable errors.
    const NEWER_DONE: &str = r#"{ "v1": { "datasource": "DataSourceEc2Local",
        "init": { "errors": [], "finished": 9.41, "recoverable_errors": {}, "start": 8.87 },
        "init-local": { "errors": [], "finished": 6.12, "recoverable_errors": {}, "start": 5.03 },
        "modules-config": { "errors": [], "finished": 11.6,
            "recoverable_errors": { "DEPRECATED": ["a key is deprecated"] }, "start": 11.2 },
        "modules-final": { "errors": [], "finished": 63.5, "recoverable_errors": {}, "start": 12 },
        "stage": null } }"#;

    fn replaced(record: &str, what: &str, from: &str, to: &str) -> String {
        let changed = record.replacen(from, to, 1);
        assert_ne!(changed, record, "{what}: nothing was replaced");
        changed
    }

    /// The reason why `record` is refused and whether that is final, or `None`.
    fn refusal(record: &str) -> Option<(String, bool)> {
        let refused = check_record(record.as_bytes()).err()?;
        Some((refused.reason, refused.is_final))
    }

    #[test]
    fn a_clean_last_stage_is_done() {
        assert_eq!(refusal(FIRST_BOOT_DONE), None);
        assert_eq!(refusal(NEWER_DONE), None);

        for (what, to) in [
            ("an object without errors", r#""stage": null, "later": {}"#),
            ("an added value", r#""stage": null, "later": "x""#),
        ] {
            let record = replaced(FIRST_BOOT_DONE, what, r#""stage": null"#, to);
            assert_eq!(refusal(&record), None, "{what}");
        }
    }

    const NO_STAGE: &str = "the cloud-init record cannot be read: it does not say which stage runs";
    const BETWEEN: &str = "cloud-init is between two stages";

    #[test]
    fn a_stage_that_runs_or_is_to_come_is_no_reason_to_give_up() {
        let (stage, idle) = (r#""stage": null"#, r#""stage": "modules-final""#);
        let running = "cloud-init is running: stage 'modules-final'";
        let never = r#""finished": 1798293771.697241, "start": 1798293653.28"#;
        for (what, from, to, reason) in [
            ("a running stage", stage, idle, running),
            ("no stage field", stage, r#""other": null"#, NO_STAGE),
            ("a stage as number", stage, r#""stage": 1"#, NO_STAGE),
            (
                "an unfinished last stage",
                "1798293771.697241",
                "null",
                BETWEEN,
            ),
            (
                "an unfinished earlier stage",
                "1798293652.821751",
                "null",
                BETWEEN,
            ),
            (
                "a last stage that never ran",
                never,
                r#""finished": null, "start": null"#,
                BETWEEN,
            ),
            ("no last stage", "modules-final", "modules-other", BETWEEN),
        ] {
            let record = replaced(FIRST_BOOT_DONE, what, from, to);
            assert_eq!(refusal(&record), Some((reason.into(), false)), "{what}");
            // Nor is it with an error in an earlier stage: the bootstrap may still run.
            let failed = r#""errors": ["early"]"#;
            let record = replaced(&record, what, r#""errors": []"#, failed);
            assert_eq!(refusal(&record), Some((reason.into(), false)), "{what}");
        }
    }

    #[test]
    fn an_error_is_quoted_and_final_once_every_stage_has_ended() {
        let last = r#""errors": [], "finished": 1798293771"#;
        let early = r#""errors": []"#;
        for (from, errors, reason) in [
            (last, r#"["one", "two"]"#, "'modules-final': one"),
            (last, r#"[{"code": 1}]"#, r#"'modules-final': {"code":1}"#),
            (last, r#"[""]"#, "'modules-final': "),
            (early, r#"["x\ny"]"#, "'init': x\ny"),
        ] {
            let to = from.replacen("[]", errors, 1);
            let record = replaced(FIRST_BOOT_DONE, errors, from, &to);
            let reason = format!("cloud-init failed in stage {reason}");
            assert_eq!(refusal(&record), Some((reason, true)));
        }
    }

    #[test]
    fn a_record_that_cannot_be_used_is_no_reason_to_give_up() {
        let last = r#""errors": [], "finished": 1798293771"#;
        let errors = |value| last.replacen("[]", value, 1);
        let (cut, _) = FIRST_BOOT_DONE.split_at(FIRST_BOOT_DONE.len() - 1);
        for (record, why) in [
            (
                replaced(FIRST_BOOT_DONE, "text", last, &errors(r#""""#)),
                "'errors' of 'modules-final' is no list",
            ),
            (
                replaced(FIRST_BOOT_DONE, "null", last, &errors("null")),
                "'errors' of 'modules-final' is no list",
            ),
            (
                replaced(FIRST_BOOT_DONE, "version", r#""v1""#, r#""v2""#),
                "it has no object 'v1'",
            ),
            (r#"{ "v1": null }"#.into(), "it has no object 'v1'"),
            ("[]".into(), "it has no object 'v1'"),
            (String::new(), "it is not JSON"),
            (cut.into(), "it is not JSON"),
            ("status: done\n".into(), "it is not JSON"),
        ] {
            let reason = format!("the cloud-init record cannot be read: {why}");
            assert_eq!(refusal(&record), Some((reason, false)), "{record:?}");
        }
    }

    #[test]
    fn a_record_is_read_up_to_its_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("status.json");
        let reason = |path: &Path| check(path).err().map(|r| (r.reason, r.is_final));
        let missing = "cloud-init has written no record yet".to_owned();
        assert_eq!(reason(&path), Some((missing, false)));
        let (unreadable, is_final) = reason(dir.path()).unwrap();
        let expected = "the cloud-init record cannot be read: Is a directory";
        assert!(
            unreadable.starts_with(expected) && !is_final,
            "{unreadable}"
        );

        let limit = usize::try_from(CLOUD_INIT_STATUS_BYTES_MAX).unwrap();
        let large = "the cloud-init record cannot be read: it has more than 65536 bytes";
        for (length, expected) in [
            (limit - 1, None),
            (limit, None),
            (limit + 1, Some((large.to_owned(), false))),
        ] {
            let mut record = FIRST_BOOT_DONE.as_bytes().to_vec();
            record.resize(length, b' ');
            fs::write(&path, &record).unwrap();
            assert_eq!(reason(&path), expected, "{length} bytes");
        }
    }
}
