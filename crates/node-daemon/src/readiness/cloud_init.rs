//! The status record of `cloud-init`, which the `cloud-init` readiness probe judges.

use kleya_core::limits::CLOUD_INIT_STATUS_BYTES_MAX;
use serde_json::{Map, Value};
use std::{fs, io::Read, path::Path};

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

/// Read a status record, and return `false` if it is missing, too large or not done.
pub(super) fn done(path: &Path) -> bool {
    let Ok(file) = fs::File::open(path) else {
        return false;
    };
    let mut record = Vec::new();
    let read = file
        .take(CLOUD_INIT_STATUS_BYTES_MAX + 1)
        .read_to_end(&mut record);
    read.is_ok_and(|bytes| bytes as u64 <= CLOUD_INIT_STATUS_BYTES_MAX) && parse_done(&record)
}

/// Return `true` only when a status record shows that the last stage has ended, no stage is
/// running and none reported an error.
fn parse_done(record: &[u8]) -> bool {
    let Ok(document) = serde_json::from_slice::<Value>(record) else {
        return false;
    };
    let Some(status) = document.get("v1").and_then(Value::as_object) else {
        return false;
    };
    // `stage` names the running stage. A record without it is not one that we know.
    let idle = status.get("stage").is_some_and(Value::is_null);
    let ended = status
        .get(FINAL_STAGE)
        .and_then(Value::as_object)
        .is_some_and(|stage| has_time(stage, "finished"));
    let clean = status
        .values()
        .filter_map(Value::as_object)
        .all(|stage| !unfinished(stage) && !failed(stage));
    idle && ended && clean
}

/// Times are seconds since 1970 or since boot, depending on the version of `cloud-init`.
fn has_time(stage: &Stage, key: &str) -> bool {
    stage.get(key).is_some_and(Value::is_number)
}

fn unfinished(stage: &Stage) -> bool {
    has_time(stage, "start") && !has_time(stage, "finished")
}

/// `cloud-init` itself reads a stage without `errors` as one without an error.
fn failed(stage: &Stage) -> bool {
    stage
        .get("errors")
        .is_some_and(|errors| !errors.as_array().is_some_and(Vec::is_empty))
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

    #[test]
    fn a_clean_last_stage_is_done() {
        assert!(parse_done(FIRST_BOOT_DONE.as_bytes()));
        assert!(parse_done(NEWER_DONE.as_bytes()));

        for (what, to) in [
            ("an object without errors", r#""stage": null, "later": {}"#),
            ("an added value", r#""stage": null, "later": "x""#),
        ] {
            let record = replaced(FIRST_BOOT_DONE, what, r#""stage": null"#, to);
            assert!(parse_done(record.as_bytes()), "{what}");
        }
    }

    #[test]
    fn a_record_that_breaks_one_condition_is_not_done() {
        let errors = r#""errors": [], "finished": 1798293771"#;
        for (what, from, to) in [
            (
                "a running stage",
                r#""stage": null"#,
                r#""stage": "modules-final""#,
            ),
            ("no stage field", r#""stage": null"#, r#""other": null"#),
            ("an unfinished last stage", "1798293771.697241", "null"),
            ("an unfinished earlier stage", "1798293652.821751", "null"),
            (
                "a last stage that never ran",
                r#""finished": 1798293771.697241, "start": 1798293653.28"#,
                r#""finished": null, "start": null"#,
            ),
            (
                "an error in the last stage",
                errors,
                r#""errors": ["x"], "finished": 1798293771"#,
            ),
            (
                "an error in an earlier stage",
                r#""errors": []"#,
                r#""errors": ["x"]"#,
            ),
            (
                "errors as text",
                errors,
                r#""errors": "", "finished": 1798293771"#,
            ),
            (
                "errors as null",
                errors,
                r#""errors": null, "finished": 1798293771"#,
            ),
            ("no last stage", "modules-final", "modules-other"),
            ("another version", r#""v1""#, r#""v2""#),
        ] {
            let record = replaced(FIRST_BOOT_DONE, what, from, to);
            assert!(!parse_done(record.as_bytes()), "{what}");
        }
        let (cut, _) = FIRST_BOOT_DONE.split_at(FIRST_BOOT_DONE.len() - 1);
        for record in ["", cut, "status: done\n", "[]", r#"{ "v1": null }"#] {
            assert!(!parse_done(record.as_bytes()), "{record:?}");
        }
    }

    #[test]
    fn a_record_is_read_up_to_its_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("status.json");
        assert!(!done(&path), "a missing record");
        assert!(!done(dir.path()), "a record that cannot be read");

        let limit = usize::try_from(CLOUD_INIT_STATUS_BYTES_MAX).unwrap();
        for (length, expected) in [(limit - 1, true), (limit, true), (limit + 1, false)] {
            let mut record = FIRST_BOOT_DONE.as_bytes().to_vec();
            record.resize(length, b' ');
            fs::write(&path, &record).unwrap();
            assert_eq!(done(&path), expected, "{length} bytes");
        }
    }
}
