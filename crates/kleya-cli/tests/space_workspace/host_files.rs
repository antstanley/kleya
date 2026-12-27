//! Packages that programs in `kleya space exec` keep outside the mount.

use crate::{
    host::{ended, Host, Out},
    nfs_client::kernel::can_mount,
};
use space_core::model::AuthorIdentity;
use std::{fs, os::unix::fs::PermissionsExt as _, path::PathBuf};

/// Prints what `exec` has set.
const PRINT: &str = "env | grep -E '^(KLEYA_HOST|PNPM|XDG)' | sort";

/// Without one, each `exec` has a line about that.
fn author() -> AuthorIdentity {
    AuthorIdentity::new("A B", "a@example.com").unwrap()
}

fn root(host: &Host) -> PathBuf {
    host.mountpoint.join("ws/agent-1")
}

/// Run `script` with host files, and a `uv` in `PATH` that says it is `version`.
async fn exec(host: &Host, version: &str, options: &[&str], script: &str) -> Out {
    let bin = host.home.path().join("bin");
    fs::create_dir_all(&bin).unwrap();
    fs::write(bin.join("uv"), format!("#!/bin/sh\necho uv {version}\n")).unwrap();
    fs::set_permissions(bin.join("uv"), fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::join_paths([bin, "/usr/bin".into(), "/bin".into()]).unwrap();
    let mut command = host.exec_with(options, script);
    // The host can have settings for uv of its own.
    let none = host.home.path().join("no-xdg");
    command.env("PATH", path).env("XDG_CONFIG_DIRS", none);
    ended(command).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tools_get_a_directory_that_is_named_once_and_goes_with_the_mount() {
    if !can_mount() {
        return;
    }
    let host = Host::start(Some(author())).await;
    let first = exec(&host, "0.14.0", &[], PRINT).await;
    assert_eq!(first.code, Some(0), "{first:?}");
    let dir = first
        .stdout
        .lines()
        .find_map(|line| line.strip_prefix("KLEYA_HOST_DIR="));
    let dir = dir.unwrap().to_owned();
    assert!(dir.contains("/cache/kleya/workspaces/") && dir.ends_with("/agent-1"));
    let xdg = host.home.path().join("no-xdg").display().to_string();
    let expected = [
        format!("KLEYA_HOST_DIR={dir}"),
        "KLEYA_HOST_VARIABLES=PNPM_CONFIG_STORE_DIR PNPM_CONFIG_VIRTUAL_STORE_TYPE \
         XDG_CONFIG_DIRS"
            .into(),
        format!("PNPM_CONFIG_STORE_DIR={dir}/pnpm"),
        "PNPM_CONFIG_VIRTUAL_STORE_TYPE=global".into(),
        format!("XDG_CONFIG_DIRS={xdg}:{dir}/config"),
    ];
    assert_eq!(first.stdout.lines().collect::<Vec<_>>(), expected);
    let told = format!("'{dir}', which is not encrypted");
    assert_eq!(first.stderr.matches(&told).count(), 1, "{first:?}");
    let settings = fs::read_to_string(format!("{dir}/config/uv/uv.toml")).unwrap();
    assert!(settings.contains(&format!("cache-dir = \"{dir}/uv\"")));

    // Once is enough, and one inside another is like a single one.
    let kleya = env!("CARGO_BIN_EXE_kleya");
    let nested = format!("{kleya} space exec demo --ws agent-1 -- /bin/sh -ec \"{PRINT}\"");
    let nested = exec(&host, "0.14.0", &[], &nested).await;
    assert_eq!(nested.stdout, first.stdout);
    assert!(!nested.stderr.contains(&told), "{nested:?}");
    let without =
        format!("{kleya} space exec demo --ws agent-1 --no-host-files -- /bin/sh -ec \"{PRINT}\"");
    let without = exec(&host, "0.14.0", &[], &without).await;
    assert_eq!(without.stdout, format!("XDG_CONFIG_DIRS={xdg}\n"));
    host.end().await;
    assert!(!PathBuf::from(dir).exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_user_hears_of_what_is_installed_already_and_of_an_old_uv() {
    if !can_mount() {
        return;
    }
    let host = Host::start(Some(author())).await;
    let modules = root(&host).join("web/node_modules");
    fs::create_dir_all(&modules).unwrap();
    fs::write(modules.join(".modules.yaml"), r#"{"storeDir": "/x"}"#).unwrap();
    fs::create_dir(root(&host).join("web/.venv")).unwrap();
    fs::write(root(&host).join("web/.venv/pyvenv.cfg"), "").unwrap();
    let there = |version: &'static str, options: &'static [&'static str]| {
        let (host, web) = (&host, root(&host).join("web"));
        async move {
            let project = "touch pyproject.toml; exec";
            let kleya = env!("CARGO_BIN_EXE_kleya");
            let options = options.join(" ");
            let inner = format!("{kleya} space exec demo --ws agent-1 {options} -- true");
            let script = format!("cd {}; {project} {inner}", web.display());
            exec(host, version, &["--no-host-files"], &script).await
        }
    };
    let out = there("0.14.0", &[]).await;
    assert_eq!(out.code, Some(0), "{out:?}");
    assert!(out.stderr.contains("'web/node_modules' is in the mount"));
    assert!(out.stderr.contains("'web/.venv' is in the mount"));

    let out = there("0.11.24", &[]).await;
    assert!(out.stderr.contains("'web/node_modules' is in the mount"));
    assert!(!out.stderr.contains("'web/.venv' is in the mount"));
    let old = "uv keeps its files in the mount: '";
    assert!(out.stderr.contains(old), "{out:?}");
    assert!(out
        .stderr
        .contains("is version 0.11.24, and 0.11.25 is needed"));

    let out = there("0.14.0", &["--no-host-files"]).await;
    assert_eq!((out.code, &*out.stderr), (Some(0), ""));
    assert!(modules.join(".modules.yaml").exists());
    host.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn git_does_not_show_the_link_that_uv_makes() {
    if !can_mount() {
        return;
    }
    let host = Host::start(Some(author())).await;
    let script = "cd ../../repo
         git rev-parse --git-dir >/dev/null 2>&1 || git init --quiet .
         git worktree add --quiet --orphan -b agent-1 ../ws/agent-1
         cd ../ws/agent-1
         ln -s /nowhere .venv
         echo .venv/ > .gitignore; echo > shown; git status --porcelain";
    let out = exec(&host, "0.14.0", &[], script).await;
    assert_eq!(out.stdout, "?? .gitignore\n?? shown\n", "{out:?}");
    host.end().await;
}
