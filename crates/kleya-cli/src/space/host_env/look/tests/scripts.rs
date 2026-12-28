//! Build scripts that start another Cargo, which could wait for ever.

use super::*;
use crate::space::host_env::look::scripts::{CARGO_MANIFESTS_MAX, CARGO_SCRIPTS_MAX};

const NESTED: &str = r#"Command::new(env!("CARGO")).args(["build", "--target-dir", "x"])"#;

/// Both would use one build directory, and the script would never end.
#[tokio::test]
async fn a_build_script_that_starts_cargo_is_a_reason_to_leave_cargo_alone() {
    let mut host = Host::new();
    host.track("build.rs", r#"println!("cargo:rerun-if-changed=x");"#);
    host.track("src/rebuild.rs", NESTED);
    assert_eq!(host.cargo().await, Finding::Free);
    // A module of a program that has a command with this name.
    host.track("web/build.rs", NESTED);
    assert_eq!(host.cargo().await, Finding::Free);
    put(&host.root.join("web/Cargo.toml"), "");
    let found = host.cargo().await;
    assert!(
        is_doubt(&found, "'web/build.rs' seems to start"),
        "{found:?}"
    );
    assert!(is_doubt(&found, "removes CARGO_BUILD_BUILD_DIR from"));
    assert_eq!(host.both().await, (Finding::Free, Finding::Free));
    // A choice needs no word about it, and a script that knows of the variable neither.
    host.track(".cargo/config.toml", CHOICE);
    assert_eq!(host.cargo().await, Finding::Choice);
    host.track(".cargo/config.toml", "");
    let handled = format!("{NESTED}.env_remove(\"CARGO_BUILD_BUILD_DIR\")");
    host.track("web/build.rs", &handled);
    assert_eq!(host.cargo().await, Finding::Free);

    // Not tracked, and above the start directory.
    put(&host.root.join("new/build.rs"), NESTED);
    put(&host.root.join("new/Cargo.toml"), "");
    host.look.start = host.root.join("new/src");
    fs::create_dir(&host.look.start).unwrap();
    assert!(is_doubt(&host.cargo().await, "'new/build.rs' seems"));
    // One that cannot be read is a doubt.
    fs::remove_file(host.root.join("new/build.rs")).unwrap();
    symlink("/dev/zero", host.root.join("new/build.rs")).unwrap();
    assert!(is_doubt(&host.cargo().await, "build.rs' is a link"));
}

#[tokio::test]
async fn more_build_scripts_than_are_read_are_a_reason_to_leave_cargo_alone() {
    let host = Host::new();
    let add = |number: usize| {
        put(&host.root.join(format!("p{number:04}/build.rs")), "");
        put(&host.root.join(format!("p{number:04}/Cargo.toml")), "");
    };
    (1..CARGO_SCRIPTS_MAX).for_each(add);
    git(&host.root, &["add", "."]);
    assert_eq!(host.cargo().await, Finding::Free);
    add(CARGO_SCRIPTS_MAX);
    let last = format!("p{CARGO_SCRIPTS_MAX:04}/build.rs");
    host.track(&last, NESTED);
    assert!(is_doubt(&host.cargo().await, "seems to start another"));
    host.track(&last, "");
    assert_eq!(host.cargo().await, Finding::Free);
    add(CARGO_SCRIPTS_MAX + 1);
    git(&host.root, &["add", "."]);
    let found = host.cargo().await;
    assert!(is_doubt(&found, "more than 512 build scripts"), "{found:?}");
}

const CRATE: &str = "[package]\nname = 'a'\n";

/// Cargo runs whatever `Cargo.toml` names, and nothing beside it then.
#[tokio::test]
async fn a_build_script_counts_under_the_name_that_the_manifest_gives_it() {
    let host = Host::new();
    host.track("a/make/own.rs", NESTED);
    host.track("shared.rs", NESTED);
    host.track("a/Cargo.toml", CRATE);
    assert_eq!(host.cargo().await, Finding::Free);
    for (build, script) in [
        ("'make/own.rs'", "'a/make/own.rs' seems"),
        ("'./make/../make/own.rs'", "'a/make/own.rs' seems"),
        ("'../shared.rs'", "'shared.rs' seems"),
        ("['none.rs', 'make/own.rs']", "'a/make/own.rs' seems"),
    ] {
        host.track("a/Cargo.toml", &format!("{CRATE}build = {build}"));
        let found = host.cargo().await;
        assert!(is_doubt(&found, script), "{build}: {found:?}");
    }
    // One that is not there is an error of Cargo, and one that is switched off does not run.
    host.track("a/build.rs", NESTED);
    for build in ["'none.rs'", "false", "[]"] {
        host.track("a/Cargo.toml", &format!("{CRATE}build = {build}"));
        assert_eq!(host.cargo().await, Finding::Free, "{build}");
    }
    host.track("a/Cargo.toml", "[package]\nname = {{name}}");
    assert!(is_doubt(&host.cargo().await, "'a/build.rs' seems"));
}

/// Another host can have written the name, and nothing outside may be read for it.
#[tokio::test]
async fn a_build_script_outside_the_workspace_is_a_doubt_and_is_not_read() {
    let host = Host::new();
    let outside = host.home.join("x.rs");
    put(&outside, "");
    let up = "../".repeat(40);
    for build in ["../x.rs", outside.to_str().unwrap(), &format!("{up}x.rs")] {
        host.track("Cargo.toml", &format!("{CRATE}build = '{build}'"));
        let found = host.cargo().await;
        let why = "the build script of 'Cargo.toml' is outside the workspace";
        assert!(is_doubt(&found, why), "{build}: {found:?}");
    }
    symlink(&host.home, host.root.join("dir")).unwrap();
    host.track("Cargo.toml", &format!("{CRATE}build = 'dir/x.rs'"));
    assert!(is_doubt(&host.cargo().await, "is behind a link"));
    let inside = host.root.join("x.rs").display().to_string();
    put(&host.root.join("x.rs"), "");
    host.track("Cargo.toml", &format!("{CRATE}build = '{inside}'"));
    assert_eq!(host.cargo().await, Finding::Free);
}

#[tokio::test]
async fn a_new_build_script_counts_below_the_start_directory_and_not_beside_it() {
    let mut host = Host::new();
    host.track(".gitignore", "ignored/\n");
    put(&host.root.join("ignored/build.rs"), NESTED);
    put(&host.root.join("ignored/Cargo.toml"), CRATE);
    assert_eq!(host.cargo().await, Finding::Free);
    // Git takes this for a pattern unless it is told where to start.
    let new = host.root.join("web[1]/deep/new");
    put(&new.join("own.rs"), NESTED);
    put(&new.join("Cargo.toml"), &format!("{CRATE}build = 'own.rs'"));
    let told = "'web[1]/deep/new/own.rs' seems";
    assert!(is_doubt(&host.cargo().await, told));
    host.look.start = host.root.join("web[1]");
    let found = host.cargo().await;
    assert!(is_doubt(&found, told), "{found:?}");
    host.look.start = host.root.join("other");
    fs::create_dir(&host.look.start).unwrap();
    assert_eq!(host.cargo().await, Finding::Free);
    // A new script of a crate that Git knows counts everywhere.
    host.track("known/Cargo.toml", CRATE);
    put(&host.root.join("known/build.rs"), NESTED);
    assert!(is_doubt(&host.cargo().await, "'known/build.rs' seems"));
}

/// Only Cargo needs the list, and only it may lose by it.
#[tokio::test]
async fn a_list_of_new_files_that_cannot_be_had_is_a_doubt_for_cargo_alone() {
    let host = Host::new();
    host.track("Cargo.toml", CRATE);
    let git = "case \"$*\" in *--others*) exit 1;; esac; exec /usr/bin/git \"$@\"";
    script(&host.home.join("bin/git"), git);
    let found = host.cargo().await;
    assert!(is_doubt(&found, "list the files that are new"), "{found:?}");
    assert_eq!(host.both().await, (Finding::Free, Finding::Free));
    let git = "case \"$*\" in *--others*) sleep 60;; esac; exec /usr/bin/git \"$@\"";
    script(&host.home.join("bin/git"), git);
    let look = host.look.clone();
    let cache = host.home.join("cache").display().to_string();
    let seen = look.start(HostFilesTool::ALL.into(), &cache).await;
    assert!(is_doubt(&seen.cargo, "it takes too long"), "{seen:?}");
    assert_eq!((seen.pnpm, seen.uv), (Finding::Free, Finding::Free));
}

#[tokio::test]
async fn a_crate_that_starts_cargo_for_a_build_script_is_a_doubt() {
    let host = Host::new();
    let uses = |name: &str| format!("{CRATE}[build-dependencies]\n{name}");
    host.track("a/Cargo.toml", &uses("escargot = '1'"));
    // Without a script nobody uses it.
    assert_eq!(host.cargo().await, Finding::Free);
    host.track("a/build.rs", "escargot::CargoBuild::new().run()");
    let found = host.cargo().await;
    let why = "'a/Cargo.toml' uses 'escargot' in a build script, and that starts another Cargo";
    assert!(is_doubt(&found, why), "{found:?}");
    assert!(is_doubt(
        &found,
        "if 'a/build.rs' removes CARGO_BUILD_BUILD_DIR"
    ));
    let aware = "CargoBuild::new().env_remove(\"CARGO_BUILD_BUILD_DIR\").run()";
    host.track("a/build.rs", aware);
    assert_eq!(host.cargo().await, Finding::Free);

    // Inherited from a root without a script, under another name.
    host.track("a/build.rs", "helper::run()");
    host.track("a/Cargo.toml", &uses("helper.workspace = true"));
    assert_eq!(host.cargo().await, Finding::Free);
    let root =
        "[workspace]\n[workspace.dependencies]\nhelper = {package = 'aya-build', version = '1'}";
    host.track("Cargo.toml", root);
    assert!(is_doubt(&host.cargo().await, "'aya-build'"));
    host.track("a/Cargo.toml", &uses("cc = '1'\ncargo_metadata = '0.23'"));
    assert_eq!(host.cargo().await, Finding::Free);
}

#[tokio::test]
async fn cbindgen_is_a_doubt_only_if_it_expands_macros() {
    let host = Host::new();
    let manifest = format!("{CRATE}[build-dependencies]\ncbindgen = '0.29'");
    host.track("Cargo.toml", &manifest);
    host.track("build.rs", "cbindgen::generate(dir)");
    assert_eq!(host.cargo().await, Finding::Free);
    host.track("cbindgen.toml", "language = 'C'");
    assert_eq!(host.cargo().await, Finding::Free);
    host.track("cbindgen.toml", "[parse.expand]\ncrates = ['a']");
    let found = host.cargo().await;
    let why = "'cbindgen' in a build script, and that expands macros with another Cargo";
    assert!(is_doubt(&found, why), "{found:?}");
    fs::remove_file(host.root.join("cbindgen.toml")).unwrap();
    symlink("/dev/zero", host.root.join("cbindgen.toml")).unwrap();
    assert!(is_doubt(&host.cargo().await, "cbindgen.toml' is a link"));
}

#[tokio::test]
async fn more_crates_than_are_read_are_a_reason_to_leave_cargo_alone() {
    let host = Host::new();
    let add = |number: usize| put(&host.root.join(format!("p{number}/Cargo.toml")), CRATE);
    (1..CARGO_MANIFESTS_MAX).for_each(add);
    assert_eq!(host.cargo().await, Finding::Free);
    add(CARGO_MANIFESTS_MAX);
    assert_eq!(host.cargo().await, Finding::Free);
    add(CARGO_MANIFESTS_MAX + 1);
    let found = host.cargo().await;
    assert!(is_doubt(&found, "more than 2048 crates"), "{found:?}");
}

#[test]
fn a_look_for_scripts_ends_in_time() {
    let host = Host::new();
    host.track("Cargo.toml", CRATE);
    let listed = [PathBuf::from("Cargo.toml")];
    let now = Instant::now();
    assert!(is_doubt(
        &host.look.judge_scripts(&listed, now),
        "took too long"
    ));
    let later = now + SCRIPTS_TIMEOUT;
    assert_eq!(host.look.judge_scripts(&listed, later), Finding::Free);
}

/// Another host can have written a list of any length, and each name costs a question to the disk.
#[test]
fn names_that_only_have_to_be_looked_up_end_in_time_too() {
    let host = Host::new();
    let is_late = |listed: &[PathBuf]| {
        let found = host.look.judge_scripts(listed, Instant::now());
        is_doubt(&found, "took too long")
    };
    // None of these is there, so nothing is read.
    assert!(is_late(&["a/Cargo.toml".into(), "b/Cargo.toml".into()]));
    let names = "'none.rs',".repeat(HOST_FILES_SETTINGS_BYTES_MAX / 20);
    host.track("Cargo.toml", &format!("{CRATE}build = [{names}]"));
    let begin = Instant::now();
    let found = host
        .look
        .judge_scripts(&["Cargo.toml".into()], begin + Duration::from_millis(5));
    assert!(is_doubt(&found, "took too long"), "{found:?}");
}

/// Who has no crate wants to hear nothing about Cargo.
#[tokio::test]
async fn a_missing_list_of_new_files_is_told_only_to_a_project_with_cargo() {
    let mut host = Host::new();
    let git = "case \"$*\" in *--others*) exit 1;; esac; exec /usr/bin/git \"$@\"";
    script(&host.home.join("bin/git"), git);
    host.track("web/package.json", "{}");
    assert_eq!(host.cargo().await, Finding::Choice);
    // One above the start directory counts, whether or not Git knows it.
    host.look.start = host.root.join("web/new/src");
    fs::create_dir_all(&host.look.start).unwrap();
    put(&host.root.join("web/new/Cargo.toml"), CRATE);
    assert!(is_doubt(&host.cargo().await, "list the files that are new"));
    fs::remove_file(host.root.join("web/new/Cargo.toml")).unwrap();
    assert_eq!(host.cargo().await, Finding::Choice);
    host.track("other/Cargo.toml", CRATE);
    assert!(is_doubt(&host.cargo().await, "list the files that are new"));
}

/// What Git and uv have taken goes off the time for the scripts, and only Cargo loses by it.
#[test]
fn scripts_are_not_read_after_the_time_that_the_whole_look_leaves_them() {
    let host = Host::new();
    host.track("Cargo.toml", CRATE);
    let wanted = [HostFilesTool::Pnpm, HostFilesTool::Cargo].into();
    let listed = Listed {
        tracked: vec!["Cargo.toml".into()],
        untracked: Ok(Vec::new()),
    };
    let look = |end| {
        let look = &host.look;
        look.judge(&wanted, Finding::Choice, &listed, &host.home, end)
    };
    let seen = look(Instant::now());
    assert!(is_doubt(&seen.cargo, "took too long"), "{seen:?}");
    assert_eq!(seen.pnpm, Finding::Free);
    assert_eq!(look(Instant::now() + SCRIPTS_END).cargo, Finding::Free);
}
