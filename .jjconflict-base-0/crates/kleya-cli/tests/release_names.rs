#![allow(missing_docs, clippy::unwrap_used)]
//! `RELEASE_BINARIES` is the only source of archive names in `kleya`. These
//! tests compare it with what `dist` would publish.

use kleya_cli::update::release::{ReleaseBinary, RELEASE_BINARIES, TARGETS};
use serde_json::{json, Value};
use std::collections::BTreeMap;

/// Names the output of `dist manifest --artifacts=all`. CI sets it.
const MANIFEST: &str = "KLEYA_DIST_MANIFEST";

/// Archive name to target and the paths of the executables in it.
type Archives = BTreeMap<String, (String, Vec<String>)>;

fn strings(value: &Value) -> Vec<String> {
    let all = value.as_array().into_iter().flatten();
    all.filter_map(Value::as_str).map(str::to_owned).collect()
}

/// The archives with an executable that a `dist` manifest lists.
fn published(manifest: &Value) -> Archives {
    let artifacts = manifest["artifacts"].as_object().unwrap();
    artifacts
        .values()
        .filter(|artifact| artifact["kind"] == "executable-zip")
        .map(|artifact| {
            let assets = artifact["assets"].as_array().unwrap();
            let paths = assets
                .iter()
                .filter(|asset| asset["kind"] == "executable")
                .map(|asset| asset["path"].as_str().unwrap().to_owned())
                .collect();
            let target = strings(&artifact["target_triples"]).join(" ");
            let name = artifact["name"].as_str().unwrap().to_owned();
            (name, (target, paths))
        })
        .collect()
}

/// The archives `kleya` looks for.
fn expected(table: &[ReleaseBinary]) -> Archives {
    let pairs = table.iter().flat_map(|b| TARGETS.map(|t| (b, t)));
    pairs
        .map(|(b, target)| {
            let archive = b.archive(target);
            // The directory in an archive is the archive's name.
            let root = archive.strip_suffix(".tar.xz").unwrap();
            let member = b.member(target);
            let path = member.strip_prefix(&format!("{root}/")).unwrap();
            let contents = (target.to_owned(), vec![path.to_owned()]);
            (archive, contents)
        })
        .collect()
}

/// Every difference between the two, or nothing.
fn differences(manifest: &Value, table: &[ReleaseBinary]) -> Vec<String> {
    let (published, expected) = (published(manifest), expected(table));
    let mut found = Vec::new();
    for (name, contents) in &expected {
        match published.get(name) {
            None => found.push(format!("dist does not publish {name}")),
            Some(other) if other != contents => {
                found.push(format!("{name} holds {other:?}, not {contents:?}"));
            }
            Some(_) => (),
        }
    }
    for name in published.keys().filter(|n| !expected.contains_key(*n)) {
        found.push(format!("RELEASE_BINARIES lacks {name}"));
    }
    found
}

#[test]
fn the_table_holds_the_archives_dist_publishes() {
    let Some(path) = std::env::var_os(MANIFEST) else {
        assert!(
            std::env::var_os("CI").is_none(),
            "{MANIFEST} is not set, so the release binary table is not checked"
        );
        eprintln!("{MANIFEST} is not set: the table was not compared with dist");
        return;
    };
    let manifest = std::fs::read(path).unwrap();
    let manifest: Value = serde_json::from_slice(&manifest).unwrap();
    let found = differences(&manifest, &RELEASE_BINARIES);
    assert!(found.is_empty(), "{}", found.join("\n"));
    assert_eq!(published(&manifest).len(), 18);
}

fn artifact(package: &str, target: &str, binary: &str) -> Value {
    json!({
        "name": format!("{package}-{target}.tar.xz"),
        "kind": "executable-zip",
        "target_triples": [target],
        "assets": [
            {"name": "README.md", "path": "README.md", "kind": "readme"},
            {"name": binary, "path": binary, "kind": "executable"},
        ],
    })
}

/// A manifest of two of the binaries, with an artifact that is no archive.
fn small() -> (Value, Vec<ReleaseBinary>) {
    let table = RELEASE_BINARIES[..2].to_vec();
    let mut artifacts = serde_json::Map::new();
    for binary in &table {
        for target in TARGETS {
            let one = artifact(binary.package, target, binary.binary);
            artifacts.insert(binary.archive(target), one);
        }
    }
    let installer = json!({"name": "kleya-cli-installer.sh", "kind": "installer"});
    artifacts.insert("kleya-cli-installer.sh".into(), installer);
    (json!({ "artifacts": artifacts }), table)
}

#[test]
fn each_kind_of_difference_is_reported() {
    let (manifest, table) = small();
    assert_eq!(differences(&manifest, &table), [""; 0]);
    let target = TARGETS[0];
    let daemon = format!("kleya-daemon-{target}.tar.xz");
    let altered = |change: &dyn Fn(&mut serde_json::Map<String, Value>)| {
        let mut manifest = manifest.clone();
        change(manifest["artifacts"].as_object_mut().unwrap());
        differences(&manifest, &table)
    };

    let missing = format!("dist does not publish {daemon}");
    let removed = altered(&|all| {
        all.remove(&daemon);
    });
    assert_eq!(removed, std::slice::from_ref(&missing));

    let renamed = altered(&|all| {
        all.remove(&daemon);
        all.insert("x".into(), artifact("kleyad", target, "kleyad"));
    });
    let extra = format!("RELEASE_BINARIES lacks kleyad-{target}.tar.xz");
    assert_eq!(renamed, [missing, extra]);

    let another = altered(&|all| {
        all.insert("x".into(), artifact("queue-daemon", target, "kleya-queued"));
    });
    let extra = format!("RELEASE_BINARIES lacks queue-daemon-{target}.tar.xz");
    assert_eq!(another, [extra]);

    let without_target = altered(&|all| all.retain(|name, _| !name.contains(target)));
    assert_eq!(without_target.len(), table.len());

    let other_binary = altered(&|all| {
        all.insert(daemon.clone(), artifact("kleya-daemon", target, "kleya-d"));
    });
    assert_eq!(other_binary.len(), 1);
    assert!(other_binary[0].starts_with(&daemon), "{other_binary:?}");
}
