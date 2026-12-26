//! `kleya library check` as a process: names, output, streams and exit codes.
#![allow(clippy::unwrap_used)]

use std::{
    fs::{self, Permissions},
    os::unix::fs::PermissionsExt as _,
    path::Path,
    process::{Command, Output},
};

const SKILL: &str = "---\nname: review\ndescription: d\nmodel: x\n---\n";

/// Write a Library into the home directory that `kleya` looks in.
fn write(home: &Path, directory: &str, name: &str) {
    let root = home.join(".config/kleya/libraries").join(directory);
    fs::create_dir_all(root.join("s")).unwrap();
    let manifest = format!(
        "version = 1\nname = \"{name}\"\n[skills.s]\npath = \"s\"\n\
         [mcp.docs]\nurl = \"https://mcp.example.com\"\nharnesses = [\"codex\"]\n\
         bearer = {{ credential = \"docs\" }}\n\
         [mcp.local]\ncommand = \"serve\"\nargs = [\"a b\"]\nenv = {{ LEVEL = \"warn\", \
         KEY = {{ credential = \"aws\", variable = \"AWS_SESSION_TOKEN\" }} }}\n"
    );
    fs::write(root.join("library.toml"), manifest).unwrap();
    fs::write(root.join("s/SKILL.md"), SKILL).unwrap();
    for (path, mode) in [
        ("", 0o700),
        ("s", 0o700),
        ("library.toml", 0o600),
        ("s/SKILL.md", 0o600),
    ] {
        fs::set_permissions(root.join(path), Permissions::from_mode(mode)).unwrap();
    }
}

fn check(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_kleya"))
        .env_clear()
        .envs(std::env::var_os("LLVM_PROFILE_FILE").map(|path| ("LLVM_PROFILE_FILE", path)))
        .env("HOME", home)
        .args(["library", "check"])
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn a_valid_library_is_shown_as_text_and_as_json() {
    let home = tempfile::tempdir().unwrap();
    write(home.path(), "team", "team");
    let text = check(home.path(), &["team"]);
    assert_eq!(text.status.code(), Some(0), "{text:?}");
    let shown = String::from_utf8(text.stdout).unwrap();
    for row in [
        "library 'team' is valid",
        "skill\treview\tfrom skills/review",
        "server\tdocs\turl\thttps://mcp.example.com",
        "server\tdocs\tcredential\tAuthorization from docs",
        "server\tlocal\tcredential\tKEY from AWS_SESSION_TOKEN of aws",
        "server\tdocs\tharnesses\tcodex",
        "server\tlocal\tcommand\t[\"serve\",\"a b\"]",
        "server\tlocal\tenv\tLEVEL=warn",
        "harness\tcodex\tskills in ~/.agents/skills\tservers in ~/.codex/config.toml",
    ] {
        assert!(shown.lines().any(|line| line == row), "{row}\n{shown}");
    }
    assert!(shown.contains("note\tskill review\t"), "{shown}");

    let json = check(home.path(), &["team", "--json"]);
    assert_eq!(json.status.code(), Some(0));
    let json: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(json["version"], "1");
    assert_eq!(json["data"]["name"], "team");
    let digest = json["data"]["digest"].as_str().unwrap();
    assert!(digest.len() == 64 && shown.contains(digest));
    // A path to the same directory gives the same Library.
    let path = home.path().join(".config/kleya/libraries/team");
    let by_path = check(home.path(), &[path.to_str().unwrap(), "--json"]);
    let by_path: serde_json::Value = serde_json::from_slice(&by_path.stdout).unwrap();
    assert_eq!(by_path, json);
}

#[test]
fn an_invalid_library_prints_no_result_and_exits_2() {
    let home = tempfile::tempdir().unwrap();
    write(home.path(), "team", "other");
    for (argument, reason) in [
        ("team", "must be 'team' like its directory"),
        ("missing", "there is no Library"),
        ("Team", "Write ./Team"),
    ] {
        for args in [&[argument][..], &[argument, "--json"]] {
            let refused = check(home.path(), args);
            assert_eq!(refused.status.code(), Some(2), "{refused:?}");
            assert_eq!(refused.stdout, b"");
            let shown = String::from_utf8(refused.stderr).unwrap();
            assert!(shown.contains(reason), "{argument}: {shown}");
        }
    }
    // Its path does not have to match its name.
    let path = home.path().join(".config/kleya/libraries/team");
    let found = check(home.path(), &[path.to_str().unwrap()]);
    assert_eq!(found.status.code(), Some(0), "{found:?}");
}
