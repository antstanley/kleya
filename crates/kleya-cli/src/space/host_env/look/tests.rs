use super::*;
use std::{fs, os::unix::fs::symlink};

/// A host with a mounted Space, in which the workspace `main` has a Git worktree.
struct Host {
    _dir: tempfile::TempDir,
    home: PathBuf,
    root: PathBuf,
    look: Look,
}

const LIMIT_BYTES: usize = HOST_FILES_SETTINGS_BYTES_MAX;

fn git(root: &Path, args: &[&str]) {
    let mut git = std::process::Command::new("git");
    for (name, _) in std::env::vars_os() {
        if name.as_encoded_bytes().starts_with(b"GIT_") {
            git.env_remove(name);
        }
    }
    let identity = ["-c", "user.name=a", "-c", "user.email=a@example.com"];
    let git = git.current_dir(root).args(identity).args(args);
    let done = git.output().unwrap();
    assert!(done.status.success(), "{args:?}: {done:?}");
}

fn script(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, format!("#!/bin/sh\n{text}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn put(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

impl Host {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let (home, mountpoint) = (base.join("home"), base.join("mnt"));
        let (repo, root) = (mountpoint.join("repo"), mountpoint.join("ws/main"));
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "x"]);
        let path = root.display().to_string();
        git(&repo, &["worktree", "add", "-q", &path, "-b", "main-ws"]);
        script(&home.join("bin/uv"), "echo uv 0.11.25");
        put(&home.join("cache/config/uv/uv.toml"), "");
        let path =
            std::env::join_paths([&home.join("bin"), Path::new("/usr/bin"), Path::new("/bin")]);
        let variables = [
            ("PATH", path.unwrap()),
            ("HOME", home.clone().into()),
            ("XDG_CONFIG_DIRS", home.join("xdg").into()),
        ];
        let variables = variables.map(|(name, value)| (name.into(), value));
        let look = Look {
            mountpoint,
            workspace: WorkspaceName::new("main").unwrap(),
            start: root.clone(),
            variables: variables.into(),
            uv_of_host: home.join("etc-uv.toml"),
        };
        Self {
            _dir: dir,
            home,
            root,
            look,
        }
    }

    fn track(&self, file: &str, text: &str) {
        put(&self.root.join(file), text);
        git(&self.root, &["add", "--", file]);
    }

    async fn look(&self) -> Seen {
        let host = self.home.join("cache").display().to_string();
        let wanted = [HostFilesTool::Pnpm, HostFilesTool::Uv];
        self.look.clone().start(wanted.into(), &host).await
    }

    async fn cargo(&self) -> Finding {
        let host = self.home.join("cache").display().to_string();
        let look = self.look.clone();
        look.start([HostFilesTool::Cargo].into(), &host).await.cargo
    }

    async fn both(&self) -> (Finding, Finding) {
        let seen = self.look().await;
        (seen.pnpm, seen.uv)
    }
}

fn is_doubt(finding: &Finding, why: &str) -> bool {
    matches!(finding, Finding::Doubt(told) if told.contains(why))
}

#[tokio::test]
async fn a_project_without_settings_leaves_both_tools_free() {
    let host = Host::new();
    host.track("pyproject.toml", "[project]\nname = 'a'");
    host.track("web/pnpm-workspace.yaml", "packages: [a]");
    assert_eq!(host.both().await, (Finding::Free, Finding::Free));
}

#[tokio::test]
async fn a_choice_counts_wherever_the_tool_or_the_project_has_it() {
    let pnpm = "storeDir: /x";
    let uv = "cache-dir = '/x'";
    let host = Host::new();
    host.track("a/b/pnpm-workspace.yaml", pnpm);
    host.track("c/pyproject.toml", "[tool.uv]\ncache-dir = '/x'");
    assert_eq!(host.both().await, (Finding::Choice, Finding::Choice));

    // Not tracked, and above the start directory, also outside the mount.
    let mut host = Host::new();
    host.look.start = host.root.join("deep/er");
    fs::create_dir_all(&host.look.start).unwrap();
    put(&host.root.join("deep/pnpm-workspace.yaml"), pnpm);
    let above = host.look.mountpoint.parent().unwrap().join("uv.toml");
    put(&above, uv);
    assert_eq!(host.both().await, (Finding::Choice, Finding::Choice));

    // Not tracked, and below the start directory: the look does not see it.
    let host = Host::new();
    put(&host.root.join("deep/pnpm-workspace.yaml"), pnpm);
    assert_eq!(host.both().await.0, Finding::Free);
}

const CHOICE: &str = "[build]\nbuild-dir = 'target'";

#[tokio::test]
async fn a_choice_for_cargo_counts_wherever_cargo_or_the_project_has_it() {
    for file in [
        ".cargo/config.toml",
        ".cargo/config",
        "a/b/.cargo/config.toml",
    ] {
        let host = Host::new();
        host.track(".cargo/config.toml", "[build]\nrustc-wrapper = 'sccache'");
        host.track("a/Cargo.toml", "[package]");
        assert_eq!(host.cargo().await, Finding::Free);
        host.track(file, CHOICE);
        assert_eq!(host.cargo().await, Finding::Choice, "{file}");
        assert_eq!(host.both().await.0, Finding::Free);
    }
    // Not tracked, but beside a lock file or above the start directory.
    let mut host = Host::new();
    put(&host.root.join("deep/er/.cargo/config.toml"), CHOICE);
    assert_eq!(host.cargo().await, Finding::Free);
    host.track("deep/er/Cargo.lock", "");
    assert_eq!(host.cargo().await, Finding::Choice);
    git(&host.root, &["rm", "-q", "--cached", "deep/er/Cargo.lock"]);
    assert_eq!(host.cargo().await, Finding::Free);
    host.look.start = host.root.join("deep/er/src");
    fs::create_dir(&host.look.start).unwrap();
    assert_eq!(host.cargo().await, Finding::Choice);
    // Also outside the mount.
    let host = Host::new();
    let above = host.look.mountpoint.parent().unwrap();
    put(&above.join(".cargo/config.toml"), CHOICE);
    assert_eq!(host.cargo().await, Finding::Choice);
}

#[tokio::test]
async fn the_settings_of_the_user_for_cargo_may_be_links() {
    let mut host = Host::new();
    let files = host.home.join("dotfiles/cargo.toml");
    put(&files, "[build]\njobs = 2");
    let own = host.home.join(".cargo/config.toml");
    fs::create_dir(own.parent().unwrap()).unwrap();
    symlink(&files, &own).unwrap();
    assert_eq!(host.cargo().await, Finding::Free);
    // The home directory is often above the mount, and Cargo then finds the file twice.
    let base = host.look.mountpoint.parent().unwrap().to_path_buf();
    fs::create_dir(base.join(".cargo")).unwrap();
    symlink(&files, base.join(".cargo/config.toml")).unwrap();
    assert_eq!(host.cargo().await, Finding::Free);
    put(&files, CHOICE);
    assert_eq!(host.cargo().await, Finding::Choice);
    fs::remove_file(base.join(".cargo/config.toml")).unwrap();
    assert_eq!(host.cargo().await, Finding::Choice);

    let mut set = |value: &Path| {
        let value = value.to_path_buf().into_os_string();
        host.look.variables.insert("CARGO_HOME".into(), value);
        host.look.clone()
    };
    let cache = host.home.join("cache").display().to_string();
    let elsewhere = set(&host.home.join("other"));
    let seen = elsewhere.start([HostFilesTool::Cargo].into(), &cache);
    assert_eq!(seen.await.cargo, Finding::Free);
    // A relative one is below the start directory.
    put(&host.root.join("home/config"), CHOICE);
    let relative = set(Path::new("home"));
    let seen = relative.start([HostFilesTool::Cargo].into(), &cache);
    assert_eq!(seen.await.cargo, Finding::Choice);
}

#[tokio::test]
async fn settings_of_cargo_that_cannot_be_read_are_a_doubt() {
    let host = Host::new();
    let file = host.root.join(".cargo/config.toml");
    put(&file, "[build");
    assert!(is_doubt(&host.cargo().await, "cannot be parsed"));
    fs::remove_file(&file).unwrap();
    symlink("/dev/zero", &file).unwrap();
    assert!(is_doubt(&host.cargo().await, "config.toml' is a link"));
    fs::remove_file(&file).unwrap();
    nix::unistd::mkfifo(&file, nix::sys::stat::Mode::S_IRWXU).unwrap();
    assert!(is_doubt(&host.cargo().await, "is not a regular file"));
    fs::remove_file(&file).unwrap();
    // Another name for the same file is no doubt, and a link that leads elsewhere is.
    put(&file, "");
    symlink("config.toml", host.root.join(".cargo/config")).unwrap();
    assert_eq!(host.cargo().await, Finding::Free);
    put(&file, CHOICE);
    assert_eq!(host.cargo().await, Finding::Choice);
    fs::remove_file(host.root.join(".cargo/config")).unwrap();
    put(&file, "");
    symlink("../config.toml", host.root.join(".cargo/config")).unwrap();
    assert!(is_doubt(&host.cargo().await, ".cargo/config' is a link"));
    // As is the whole directory.
    fs::remove_dir_all(host.root.join(".cargo")).unwrap();
    put(&host.home.join("cargo/config.toml"), "");
    symlink(host.home.join("cargo"), host.root.join(".cargo")).unwrap();
    assert!(is_doubt(&host.cargo().await, "is behind a link"));
}

/// Git still lists the lock files in it, and what is there now can belong to another project.
#[tokio::test]
async fn a_project_that_has_become_a_link_is_a_doubt_for_cargo_alone() {
    let host = Host::new();
    host.track("web/Cargo.lock", "");
    host.track("web/pnpm-lock.yaml", "");
    host.track("web/uv.lock", "");
    let other = host.home.join("other");
    put(&other.join(".cargo/config.toml"), "");
    put(&other.join("pnpm-workspace.yaml"), "storeDir: /x");
    put(&other.join("uv.toml"), "cache-dir = '/x'");
    fs::remove_dir_all(host.root.join("web")).unwrap();
    symlink(&other, host.root.join("web")).unwrap();
    assert!(is_doubt(&host.cargo().await, "is behind a link"));
    assert_eq!(host.both().await, (Finding::Free, Finding::Free));
}

/// Cargo would end each build with an error.
#[tokio::test]
async fn a_directory_with_a_brace_is_a_doubt_for_cargo_alone() {
    let host = Host::new();
    for name in ["a{b", "a}b", "{workspace-root}"] {
        let cache = host.home.join(name);
        put(&cache.join("config/uv/uv.toml"), "");
        let look = host.look.clone();
        let seen = look.start(HostFilesTool::ALL.into(), cache.to_str().unwrap());
        let seen = seen.await;
        assert!(is_doubt(&seen.cargo, "has a brace"), "{seen:?}");
        assert_eq!((seen.pnpm, seen.uv), (Finding::Free, Finding::Free));
    }
}

#[tokio::test]
async fn many_crates_are_no_reason_to_leave_cargo_alone_and_many_settings_are() {
    let host = Host::new();
    let add = |file: String, text: &str| put(&host.root.join(file), text);
    let settings = |number: usize| add(format!("p{number}/.cargo/config.toml"), "");
    for number in 0..=2 * HOST_FILES_PROJECT_FILES_MAX {
        add(format!("p{number}/Cargo.toml"), "[package]");
    }
    (1..HOST_FILES_PROJECT_FILES_MAX).for_each(settings);
    git(&host.root, &["add", "."]);
    assert_eq!(host.cargo().await, Finding::Free);
    settings(HOST_FILES_PROJECT_FILES_MAX);
    git(&host.root, &["add", "."]);
    assert_eq!(host.cargo().await, Finding::Free);
    settings(HOST_FILES_PROJECT_FILES_MAX + 1);
    git(&host.root, &["add", "."]);
    let found = host.cargo().await;
    assert!(
        is_doubt(&found, "more than 256 settings files"),
        "{found:?}"
    );
}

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

    // Not tracked, and only above the start directory.
    put(&host.root.join("new/build.rs"), NESTED);
    put(&host.root.join("new/Cargo.toml"), "");
    assert_eq!(host.cargo().await, Finding::Free);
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

/// Nothing of the project is started, and Cargo itself is not either.
#[tokio::test]
async fn a_look_for_cargo_starts_neither_cargo_nor_a_compiler() {
    let host = Host::new();
    let started = host.home.join("started");
    let text = format!("touch '{}'", started.display());
    for name in ["cargo", "rustc", "rustup", "hook"] {
        script(&host.home.join("bin").join(name), &text);
    }
    let hook = host.home.join("bin/hook").display().to_string();
    let settings = format!("[build]\nrustc = '{hook}'\nrustc-wrapper = '{hook}'");
    host.track(".cargo/config.toml", &settings);
    host.track("rust-toolchain.toml", "[toolchain]\nchannel = 'x'");
    host.track("Cargo.toml", "[package]");
    assert_eq!(host.cargo().await, Finding::Free);
    assert!(!started.exists());
}

/// Settings beside a lock file count although Git does not know them, so none may be left out
/// without a word.
#[tokio::test]
async fn more_projects_than_are_looked_at_are_a_reason_to_leave_a_tool_alone() {
    for (tool, lock, settings, choice) in [
        (
            HostFilesTool::Pnpm,
            PNPM_LOCK,
            PNPM_SETTINGS,
            "storeDir: /x",
        ),
        (HostFilesTool::Uv, UV_LOCK, UV_SETTINGS, "cache-dir = '/x'"),
        (
            HostFilesTool::Cargo,
            CARGO_LOCK,
            CARGO_SETTINGS[1],
            "build.build-dir = 'x'",
        ),
    ] {
        let host = Host::new();
        let add = |number: usize| put(&host.root.join(format!("p{number:04}/{lock}")), "");
        let cache = host.home.join("cache").display().to_string();
        let found = || async {
            let look = host.look.clone();
            let seen = look.start(HostFilesTool::ALL.into(), &cache).await;
            let others = HostFilesTool::ALL
                .into_iter()
                .filter(|other| *other != tool);
            let mut others = others.map(|other| seen.of(other));
            assert!(others.all(|other| other == Finding::Free), "{seen:?}");
            seen.of(tool)
        };
        (1..PLACES_MAX).for_each(add);
        git(&host.root, &["add", "."]);
        assert_eq!(found().await, Finding::Free);
        add(PLACES_MAX);
        git(&host.root, &["add", "."]);
        assert_eq!(found().await, Finding::Free);
        // The last one is looked at too, though Git does not know its settings.
        let last = host.root.join(format!("p{PLACES_MAX:04}/{settings}"));
        put(&last, choice);
        assert_eq!(found().await, Finding::Choice);
        fs::remove_file(last).unwrap();
        add(PLACES_MAX + 1);
        git(&host.root, &["add", "."]);
        let found = found().await;
        assert!(is_doubt(&found, "more than 512 directories"), "{found:?}");
    }
}

#[tokio::test]
async fn projects_of_one_tool_do_not_hide_those_of_another() {
    let host = Host::new();
    for number in 0..=PLACES_MAX {
        put(&host.root.join(format!("p{number:04}/uv.lock")), "");
    }
    put(&host.root.join("web/pnpm-lock.yaml"), "");
    git(&host.root, &["add", "."]);
    let record = "web/node_modules/.modules.yaml";
    put(&host.root.join(record), r#"{"storeDir": "/x"}"#);
    let seen = host.look().await;
    assert!(is_doubt(&seen.uv, "more than 512 directories"), "{seen:?}");
    assert_eq!(seen.pnpm, Finding::Free);
    assert_eq!(seen.installed.len(), 1, "{seen:?}");
    assert!(seen.installed[0].contains("'web/node_modules'"));
    put(&host.root.join("web/pnpm-workspace.yaml"), "storeDir: /x");
    assert_eq!(host.both().await.0, Finding::Choice);
}

#[tokio::test]
async fn the_settings_of_the_user_count_where_the_tool_looks_for_them() {
    let of_system = if cfg!(target_os = "macos") {
        "Library/Preferences/pnpm/config.yaml"
    } else {
        ".config/pnpm/config.yaml"
    };
    let mut host = Host::new();
    // A program that manages such files makes links.
    put(
        &host.home.join("dotfiles/pnpm"),
        "virtualStoreType: project",
    );
    fs::create_dir_all(host.home.join(of_system).parent().unwrap()).unwrap();
    symlink(host.home.join("dotfiles/pnpm"), host.home.join(of_system)).unwrap();
    put(&host.home.join(".config/uv/uv.toml"), "cache-dir = '/x'");
    assert_eq!(host.both().await, (Finding::Choice, Finding::Choice));

    let other = host.home.join("other");
    host.look
        .variables
        .insert("XDG_CONFIG_HOME".into(), other.clone().into());
    assert_eq!(host.both().await, (Finding::Free, Finding::Free));
    put(&other.join("pnpm/config.yaml"), "storeDir: /x");
    assert_eq!(host.both().await, (Finding::Choice, Finding::Free));
    let own = host.home.join("own");
    host.look
        .variables
        .insert("PNPM_CONFIG_HOME".into(), own.clone().into());
    // pnpm 11 and 12.0 still read the other one.
    assert_eq!(host.both().await, (Finding::Choice, Finding::Free));
    fs::remove_file(other.join("pnpm/config.yaml")).unwrap();
    assert_eq!(host.both().await, (Finding::Free, Finding::Free));
    put(&own.join("config.yaml"), "storeDir: /x");
    assert_eq!(host.both().await, (Finding::Choice, Finding::Free));
}

/// Then `exec` sets nothing for uv, which so deletes nothing.
#[tokio::test]
async fn a_directory_with_a_colon_is_a_doubt_and_no_deletion_is_told() {
    let host = Host::new();
    host.track("pyproject.toml", "[project]");
    put(&host.root.join(".venv/pyvenv.cfg"), "");
    assert_eq!(host.look().await.installed.len(), 1);
    let cache = host.home.join("a:b");
    put(&cache.join("config/uv/uv.toml"), "");
    let look = host.look.clone();
    let seen = look.start([HostFilesTool::Uv].into(), cache.to_str().unwrap());
    let seen = seen.await;
    assert!(is_doubt(&seen.uv, "has a colon"), "{seen:?}");
    assert_eq!(seen.installed, [""; 0]);
}

#[tokio::test]
async fn an_environment_of_a_member_is_not_told_as_uv_uses_that_of_the_root() {
    let host = Host::new();
    for dir in ["", "web/", "own/"] {
        put(&host.root.join(dir).join(".venv/pyvenv.cfg"), "");
    }
    let root = "[tool.uv.workspace]\nmembers = ['web', 'own']";
    host.track("pyproject.toml", root);
    host.track("web/pyproject.toml", "[project]");
    host.track("own/pyproject.toml", "[tool.uv.workspace]");
    let told = host.look().await.installed;
    assert_eq!(told.len(), 1, "{told:?}");
    let named = "'.venv', 'own/.venv' is in the mount";
    assert!(told[0].starts_with(named), "{told:?}");
}

#[tokio::test]
async fn settings_of_the_host_leave_uv_alone() {
    for place in ["xdg/uv/uv.toml", "etc-uv.toml"] {
        let host = Host::new();
        put(&host.home.join(place), "");
        assert_eq!(
            host.both().await,
            (Finding::Free, Finding::Choice),
            "{place}"
        );
    }
}

#[tokio::test]
async fn a_file_that_cannot_be_read_as_settings_is_a_doubt() {
    let host = Host::new();
    let (yaml, toml) = (
        host.root.join("pnpm-workspace.yaml"),
        host.root.join("uv.toml"),
    );
    symlink("/dev/zero", &yaml).unwrap();
    nix::unistd::mkfifo(&toml, nix::sys::stat::Mode::S_IRWXU).unwrap();
    let (pnpm, uv) = host.both().await;
    assert!(
        is_doubt(&pnpm, "pnpm-workspace.yaml' is a link"),
        "{pnpm:?}"
    );
    assert!(is_doubt(&uv, "uv.toml' is not a regular file"), "{uv:?}");

    fs::remove_file(&yaml).unwrap();
    fs::remove_file(&toml).unwrap();
    put(&yaml, "a: [");
    fs::write(&toml, [0xff, 0xfe]).unwrap();
    let (pnpm, uv) = host.both().await;
    assert!(is_doubt(&pnpm, "cannot be parsed"), "{pnpm:?}");
    assert!(is_doubt(&uv, "cannot be read"), "{uv:?}");
    // A choice elsewhere is one all the same.
    host.track("web/pnpm-workspace.yaml", "storeDir: /x");
    assert_eq!(host.both().await.0, Finding::Choice);
}

#[tokio::test]
async fn a_settings_file_is_read_up_to_its_limit() {
    let host = Host::new();
    let file = host.root.join("pnpm-workspace.yaml");
    for (bytes, is_read) in [
        (LIMIT_BYTES - 1, true),
        (LIMIT_BYTES, true),
        (LIMIT_BYTES + 1, false),
    ] {
        fs::write(&file, format!("#{}", " ".repeat(bytes - 1))).unwrap();
        let found = host.both().await.0;
        assert_eq!(found == Finding::Free, is_read, "{bytes}");
        assert_eq!(is_doubt(&found, "has more than"), !is_read);
    }
}

#[tokio::test]
async fn a_project_has_a_limited_number_of_settings_files() {
    let host = Host::new();
    let add = |number: usize| host.track(&format!("p{number}/uv.toml"), "");
    (1..HOST_FILES_PROJECT_FILES_MAX).for_each(add);
    assert_eq!(host.both().await.1, Finding::Free);
    add(HOST_FILES_PROJECT_FILES_MAX);
    assert_eq!(host.both().await.1, Finding::Free);
    add(HOST_FILES_PROJECT_FILES_MAX + 1);
    let (pnpm, uv) = host.both().await;
    assert_eq!(pnpm, Finding::Free);
    assert!(is_doubt(&uv, "more than 256 settings files"), "{uv:?}");
}

#[tokio::test]
async fn versions_of_uv_decide_and_matter_only_where_uv_is_used() {
    let host = Host::new();
    let uv = host.home.join("bin/uv");
    script(&uv, "echo uv 0.11.24");
    assert_eq!(host.both().await.1, Finding::Choice);
    host.track("pyproject.toml", "");
    for (answer, why) in [
        ("echo uv 0.11.21", "version 0.11.21, and 0.11.25 is needed"),
        ("echo 'uv 0.11.24 (abc 2026-01-01)'", "version 0.11.24"),
        ("echo uv 0.11.25-rc.1", "version 0.11.25-rc.1"),
        ("true", "does not say"),
        ("echo uv 0.11.25; exit 1", "does not say"),
        ("echo ub 0.11.25", "does not say"),
        ("echo uv 0.11.25; head -c 1025 /dev/zero", "does not say"),
    ] {
        script(&uv, answer);
        let found = host.both().await.1;
        assert!(is_doubt(&found, why), "{answer}: {found:?}");
    }
    script(&uv, "echo 'uv 0.11.25 (abc 2026-01-01)'");
    assert_eq!(host.both().await.1, Finding::Free);
    fs::remove_file(&uv).unwrap();
    assert_eq!(host.both().await.1, Finding::Choice);
}

#[tokio::test]
async fn every_uv_in_path_must_be_new_enough() {
    let mut host = Host::new();
    host.track("uv.lock", "");
    host.track("uv.toml", "");
    script(&host.home.join("second/uv"), "echo uv 0.9.0");
    let path = host.look.variables[OsStr::new("PATH")].clone();
    let dirs = std::env::split_paths(&path).chain([host.home.join("second")]);
    let path = std::env::join_paths(dirs).unwrap();
    host.look.variables.insert("PATH".into(), path);
    assert!(is_doubt(&host.both().await.1, "version 0.9.0"));
}

#[test]
fn no_program_comes_from_a_place_that_another_host_can_write() {
    let host = Host::new();
    let mount = &host.look.mountpoint;
    let spaces = [mount.clone()];
    let find = |dirs: &[&Path]| {
        let path = std::env::join_paths(dirs).unwrap();
        programs("uv", &path, &host.root, &spaces)
    };
    let trusted = |dir: &Path| Programs {
        trusted: vec![dir.join("uv")],
        refused: None,
    };
    let bin = host.home.join("bin");
    let hostile = [Path::new("."), Path::new("bin"), &host.root.join("bin")];
    // Without a program in it, no directory matters.
    for dir in hostile {
        assert_eq!(find(&[dir, &bin, Path::new("/none")]), trusted(&bin));
    }
    script(&host.root.join("bin/uv"), "echo uv 9.0.0");
    script(&host.root.join("uv"), "echo uv 9.0.0");
    // An empty one is the current directory.
    for dir in hostile.into_iter().chain([Path::new("")]) {
        let found = find(&[dir, &bin]);
        assert_eq!(found.trusted, [bin.join("uv")]);
        assert!(found.refused.is_some_and(|uv| uv.starts_with(&host.root)));
    }
    // A link that leads there.
    let linked = host.home.join("linked");
    fs::create_dir(&linked).unwrap();
    symlink(host.root.join("bin/uv"), linked.join("uv")).unwrap();
    assert_eq!(find(&[&linked]).refused, Some(linked.join("uv")));
    // One that leads out again, which another host can lead elsewhere.
    fs::remove_file(host.root.join("bin/uv")).unwrap();
    symlink(bin.join("uv"), host.root.join("bin/uv")).unwrap();
    for dir in [&host.root.join("bin"), &linked] {
        let found = find(&[dir]);
        assert_eq!(found.trusted, [""; 0].map(PathBuf::from), "{dir:?}");
        assert_eq!(found.refused, Some(dir.join("uv")));
    }
    // Links of the host itself are as good as a program.
    let chain = host.home.join("chain");
    fs::create_dir(&chain).unwrap();
    symlink("../bin/uv", chain.join("next")).unwrap();
    symlink("next", chain.join("uv")).unwrap();
    assert_eq!(find(&[&chain]), trusted(&chain));
    // What cannot be started is no program.
    put(&host.home.join("plain/uv"), "");
    assert_eq!(find(&[&host.home.join("plain")]), Programs::default());
}

/// As with an activated environment of the project.
#[tokio::test]
async fn a_program_of_the_project_leaves_only_uv_alone() {
    let mut host = Host::new();
    host.track("pyproject.toml", "");
    let bin = host.look.mountpoint.join("bin");
    let path = host.look.variables[OsStr::new("PATH")].clone();
    let dirs = [bin.clone()]
        .into_iter()
        .chain(std::env::split_paths(&path));
    let path = std::env::join_paths(dirs).unwrap();
    host.look.variables.insert("PATH".into(), path);
    script(&bin.join("git"), "exit 1");
    assert_eq!(host.both().await, (Finding::Free, Finding::Free));
    script(&bin.join("uv"), "echo uv 0.14.0");
    let (pnpm, uv) = host.both().await;
    assert_eq!(pnpm, Finding::Free);
    assert!(
        is_doubt(&uv, "which another host or the project can have put there"),
        "{uv:?}"
    );
}

/// An environment that uv has made outside the mount has what the project names.
#[tokio::test]
async fn a_program_that_a_project_has_installed_outside_is_not_started() {
    let mut host = Host::new();
    host.track("pyproject.toml", "");
    let files = host.home.join("kleya/workspaces/ab");
    let started = host.home.join("started");
    let bin = files.join("other/uv/environments-v2/x/bin");
    let text = format!("touch '{}'; echo uv 0.14.0", started.display());
    script(&bin.join("uv"), &text);
    script(&bin.join("git"), &text);
    let path = host.look.variables[OsStr::new("PATH")].clone();
    let dirs = [bin].into_iter().chain(std::env::split_paths(&path));
    let path = std::env::join_paths(dirs).unwrap();
    host.look.variables.insert("PATH".into(), path);
    let own = files.join("main");
    put(&own.join("config/uv/uv.toml"), "");
    let wanted = [HostFilesTool::Pnpm, HostFilesTool::Uv];
    let look = host.look.clone();
    let seen = look.start(wanted.into(), own.to_str().unwrap()).await;
    assert_eq!(seen.pnpm, Finding::Free);
    assert!(is_doubt(&seen.uv, "or the project can have put there"));
    assert!(!started.exists());
}

#[tokio::test]
async fn a_repository_named_by_the_workspace_is_not_used() {
    let mut host = Host::new();
    let started = host.home.join("started");
    let hostile = host.home.join("hostile");
    fs::create_dir(&hostile).unwrap();
    git(&hostile, &["init", "-q"]);
    let monitor = format!("touch {}; false", started.display());
    git(&hostile, &["config", "core.fsmonitor", &monitor]);
    let named = format!("gitdir: {}/.git\n", hostile.display());
    fs::write(host.root.join(".git"), named).unwrap();
    let dir = hostile.join(".git").into_os_string();
    host.look.variables.insert("GIT_DIR".into(), dir);
    // So does one of the Space itself start nothing.
    let repo = host.look.mountpoint.join("repo");
    git(&repo, &["config", "core.fsmonitor", &monitor]);
    assert_eq!(host.both().await, (Finding::Free, Finding::Free));
    assert!(!started.exists());
}

#[tokio::test]
async fn a_list_that_cannot_be_had_is_a_doubt_and_no_repository_is_none() {
    let host = Host::new();
    let worktree = host.look.mountpoint.join("repo/.git/worktrees/main");
    fs::write(worktree.join("index"), "broken").unwrap();
    let (pnpm, uv) = host.both().await;
    assert!(is_doubt(&pnpm, "git does not list the files"), "{pnpm:?}");
    assert!(is_doubt(&uv, "git does not list the files"), "{uv:?}");
    fs::remove_dir_all(&worktree).unwrap();
    assert_eq!(host.both().await.0, Finding::Free);
    // Only `jj` can list these, and it is not in `PATH`.
    fs::create_dir(host.root.join(".jj")).unwrap();
    assert!(is_doubt(&host.both().await.0, "jj does not list the files"));
}

#[tokio::test]
async fn jj_is_asked_without_a_snapshot_of_the_files() {
    let host = Host::new();
    let worktree = host.look.mountpoint.join("repo/.git/worktrees/main");
    fs::remove_dir_all(&worktree).unwrap();
    fs::create_dir(host.root.join(".jj")).unwrap();
    let asked = host.home.join("asked");
    let answer = format!(
        "pwd > {0}; echo \"$@\" >> {0}; printf 'web/pnpm-workspace.yaml\\0'",
        asked.display()
    );
    script(&host.home.join("bin/jj"), &answer);
    put(&host.root.join("web/pnpm-workspace.yaml"), "storeDir: /x");
    assert_eq!(host.both().await.0, Finding::Choice);
    let asked = fs::read_to_string(asked).unwrap();
    // Not in the project, which could name a program that is started in the place of `jj`.
    assert!(asked.starts_with("/\n-R "), "{asked}");
    assert!(asked.contains(" --ignore-working-copy "), "{asked}");
}

#[tokio::test(start_paused = true)]
async fn a_look_ends_at_its_limit() {
    let limit = HOST_FILES_LOOK_TIMEOUT_MS;
    for (takes, is_done) in [(limit - 1, true), (limit + 1, false)] {
        let looking = async {
            tokio::time::sleep(Duration::from_millis(takes)).await;
            true
        };
        assert_eq!(in_time(looking, || false).await, is_done, "{takes}");
    }
    let begun = tokio::time::Instant::now();
    assert!(!in_time(std::future::pending(), || false).await);
    assert_eq!(begun.elapsed(), LOOK_TIMEOUT);
}

#[tokio::test]
async fn a_program_that_prints_too_much_is_not_read_to_the_end() {
    let limit = 100;
    for (bytes, is_read) in [(limit - 1, true), (limit, true), (limit + 1, false)] {
        let mut command = Command::new("head");
        command.args(["-c", &bytes.to_string(), "/dev/zero"]);
        let read = output_of(&mut command, limit).await;
        assert_eq!(read.is_ok_and(|read| read.len() == bytes), is_read);
    }
    let endless = output_of(&mut Command::new("yes"), limit).await;
    assert!(endless.is_err());
}

#[tokio::test]
async fn nothing_is_looked_at_without_a_tool_to_set_up() {
    let mut host = Host::new();
    // Without one that lists the files, a look has a doubt.
    host.look.variables.insert("PATH".into(), "/none".into());
    let seen = host.look.clone().start(BTreeSet::new(), "/x").await;
    assert_eq!((seen.pnpm, seen.uv), (Finding::Choice, Finding::Choice));
    assert_eq!(seen.cargo, Finding::Choice);
    assert!(is_doubt(
        &host.both().await.0,
        "git does not list the files"
    ));
}

/// Git fetches objects that a partial clone lacks, with a program that the repository names.
#[tokio::test]
async fn a_repository_that_lacks_objects_starts_no_program_to_fetch_them() {
    let host = Host::new();
    let repo = host.look.mountpoint.join("repo");
    // Not the same, or Git would make the object again itself.
    host.track("away/uv.toml", "# away");
    host.track("kept/uv.toml", "");
    git(&host.root, &["commit", "-q", "-m", "x"]);
    git(
        &host.root,
        &["sparse-checkout", "init", "--cone", "--sparse-index"],
    );
    git(&host.root, &["sparse-checkout", "set", "kept"]);
    let origin = host.home.join("origin");
    let copy = ["clone", "-q", "--bare", ".", origin.to_str().unwrap()];
    git(&repo, &copy);
    let started = host.home.join("started");
    let fetch = format!("touch '{}'; git-upload-pack", started.display());
    for (name, value) in [
        ("core.repositoryformatversion", "1"),
        ("extensions.partialClone", "origin"),
        ("remote.origin.promisor", "true"),
        ("remote.origin.url", origin.to_str().unwrap()),
        ("remote.origin.uploadpack", &fetch),
    ] {
        git(&repo, &["config", name, value]);
    }
    let tree = std::process::Command::new("git")
        .args(["-C", origin.to_str().unwrap(), "rev-parse", "main-ws:away"])
        .output()
        .unwrap();
    let tree = String::from_utf8(tree.stdout).unwrap();
    let (dir, name) = tree.trim().split_at(2);
    fs::remove_file(repo.join(".git/objects").join(dir).join(name)).unwrap();

    let _ = host.both().await;
    assert!(!started.exists());
    // Without the variables it would.
    let git_dir = format!("--git-dir={}", repo.join(".git/worktrees/main").display());
    git(&host.root, &[&git_dir, "ls-files"]);
    assert!(started.exists());
}

#[tokio::test]
async fn a_directory_that_was_replaced_by_a_link_is_not_followed() {
    let host = Host::new();
    host.track("web/pnpm-workspace.yaml", "");
    host.track("web/uv.lock", "");
    fs::remove_dir_all(host.root.join("web")).unwrap();
    let outside = host.home.join("outside");
    put(&outside.join("pnpm-workspace.yaml"), "storeDir: /x");
    put(&outside.join("node_modules/.modules.yaml"), "{}");
    symlink(&outside, host.root.join("web")).unwrap();
    let seen = host.look().await;
    assert!(is_doubt(&seen.pnpm, "is behind a link"), "{seen:?}");
    fs::remove_file(outside.join("pnpm-workspace.yaml")).unwrap();
    git(
        &host.root,
        &["rm", "-q", "--cached", "web/pnpm-workspace.yaml"],
    );
    let seen = host.look().await;
    assert_eq!((seen.pnpm, seen.installed), (Finding::Free, vec![]));
}

#[tokio::test]
async fn what_uv_will_delete_follows_from_all_its_settings() {
    let mut host = Host::new();
    let is_told = |seen: Seen| {
        seen.installed
            .iter()
            .any(|line| line.contains("'web/.venv'"))
    };
    put(&host.root.join("web/.venv/pyvenv.cfg"), "");
    host.look.start = host.root.join("web");
    // `uv sync` has nothing to do without a project.
    assert!(!is_told(host.look().await));
    host.track("web/pyproject.toml", "[tool.ruff]");
    assert!(is_told(host.look().await));
    for (name, value, expected) in [
        ("UV_NO_CONFIG", "1", false),
        ("UV_NO_CONFIG", "0", true),
        ("UV_NO_CACHE", "true", false),
        ("UV_NO_CACHE", "false", true),
        ("UV_PROJECT_ENVIRONMENT", "x", false),
        ("UV_PROJECT_ENVIRONMENT", "", true),
    ] {
        let mut look = host.look.clone();
        look.variables.insert(name.into(), value.into());
        let cache = host.home.join("cache").display().to_string();
        let seen = look.start([HostFilesTool::Uv].into(), &cache).await;
        assert_eq!(is_told(seen), expected, "{name}={value}");
    }
    let settings = "[tool.uv]\npreview-features = []";
    host.track("web/pyproject.toml", settings);
    assert!(!is_told(host.look().await));
    // uv then ignores what `pyproject.toml` says.
    put(&host.root.join("web/uv.toml"), "");
    assert!(is_told(host.look().await));
    host.track("web/pyproject.toml", "[tool.uv]\nmanaged = false");
    assert!(!is_told(host.look().await));
    fs::remove_file(host.root.join("web/uv.toml")).unwrap();
    // The user, whom the project can overrule.
    host.track("web/pyproject.toml", "[project]");
    put(&host.home.join(".config/uv/uv.toml"), "preview = false");
    assert!(!is_told(host.look().await));
    host.track("web/pyproject.toml", "[tool.uv]\npreview = true");
    assert!(is_told(host.look().await));
}

#[tokio::test]
async fn without_the_file_for_uv_a_daemon_is_too_old() {
    let host = Host::new();
    fs::remove_file(host.home.join("cache/config/uv/uv.toml")).unwrap();
    let (pnpm, uv) = host.both().await;
    assert_eq!(pnpm, Finding::Free);
    assert!(is_doubt(&uv, "config/uv/uv.toml' is missing"), "{uv:?}");
}

/// Another host can have written the list, which belongs to the repository.
#[tokio::test]
async fn a_listed_path_outside_the_workspace_is_not_read() {
    let host = Host::new();
    let worktree = host.look.mountpoint.join("repo/.git/worktrees/main");
    fs::remove_dir_all(&worktree).unwrap();
    fs::create_dir(host.root.join(".jj")).unwrap();
    let outside = host.home.join("outside/pnpm-workspace.yaml");
    put(&outside, "storeDir: /x");
    let relative = "../../../home/outside/pnpm-workspace.yaml";
    assert!(host.root.join(relative).is_file());
    for listed in [outside.to_str().unwrap(), relative] {
        let answer = format!("printf '{listed}\\0'");
        script(&host.home.join("bin/jj"), &answer);
        assert_eq!(host.both().await.0, Finding::Free, "{listed}");
    }
}
