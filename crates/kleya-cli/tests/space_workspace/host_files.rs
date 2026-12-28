//! Packages and build files that programs in `kleya space exec` keep outside the mount.

use crate::{
    host::{ended, Host, Out},
    nfs_client::kernel::can_mount,
};
use space_core::model::AuthorIdentity;
use std::{
    fs,
    io::ErrorKind,
    os::unix::fs::{symlink, PermissionsExt as _},
    path::PathBuf,
};

/// Prints what `exec` has set.
const PRINT: &str = "env | grep -E '^(CARGO|KLEYA_HOST|PNPM|XDG)' | sort";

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
    let text = format!("#!/bin/sh\necho uv {version}\n");
    // Another program can be starting it.
    if fs::read_to_string(bin.join("uv")).ok().as_ref() != Some(&text) {
        fs::create_dir_all(&bin).unwrap();
        fs::write(bin.join("uv"), text).unwrap();
        fs::set_permissions(bin.join("uv"), fs::Permissions::from_mode(0o755)).unwrap();
    }
    // That of the system can be too old for a Space, as on macOS 15.
    let paths = std::env::var_os("PATH").unwrap();
    let mut gits = std::env::split_paths(&paths).map(|dir| dir.join("git"));
    let git = gits.find(|git| git.is_file()).expect("git is in PATH");
    if let Err(error) = symlink(git, bin.join("git")) {
        assert_eq!(error.kind(), ErrorKind::AlreadyExists, "{error}");
    }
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
        format!("CARGO_BUILD_BUILD_DIR={dir}/cargo/{{workspace-path-hash}}"),
        format!("KLEYA_HOST_DIR={dir}"),
        "KLEYA_HOST_VARIABLES=CARGO_BUILD_BUILD_DIR PNPM_CONFIG_CACHE_DIR PNPM_CONFIG_STORE_DIR \
         PNPM_CONFIG_VIRTUAL_STORE_TYPE XDG_CONFIG_DIRS"
            .into(),
        format!("PNPM_CONFIG_CACHE_DIR={dir}/pnpm/cache"),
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_programs_that_start_at_once_get_the_same_directory() {
    if !can_mount() {
        return;
    }
    let host = Host::start(Some(author())).await;
    // Makes the `uv` that both find.
    exec(&host, "0.14.0", &["--no-host-files"], "true").await;
    let start = || exec(&host, "0.14.0", &[], PRINT);
    let (one, other) = tokio::join!(start(), start());
    assert_eq!((one.code, other.code), (Some(0), Some(0)));
    assert!(one.stdout.contains("KLEYA_HOST_DIR="), "{one:?}");
    assert_eq!(one.stdout, other.stdout);
    let told = |out: &Out| out.stderr.matches("which is not encrypted").count();
    assert_eq!(told(&one) + told(&other), 1, "{one:?} {other:?}");
    host.end().await;
}

const NEW_CRATE: &str = r#"
    mkdir src tests
    printf '[package]\nname="p"\nversion="0.1.0"\nedition="2021"\n' > Cargo.toml
    echo 'fn main() { println!("runs"); }' > src/main.rs
    echo '#[test] fn t() { std::fs::metadata(env!("CARGO_BIN_EXE_p")).unwrap(); }' > tests/t.rs"#;
/// Builds, and prints how many files are in `target/`, and how many Cargo has outside.
/// macOS keeps attributes of files in a mount in further files, `._<name>`, which do not count.
const BUILD: &str = "cargo build --quiet --offline
    target/debug/p
    find target -type f ! -name '._*' | grep -c / || true
    find \"${KLEYA_HOST_DIR:-/nowhere}/cargo\" -type f 2>/dev/null | grep -c / || true";

/// `cargo clean` ends at a file `._<name>` that macOS has removed with `<name>` in between.
const CLEAN: &str = if cfg!(target_os = "macos") {
    "for _ in 1 2 3 4 5; do cargo clean --quiet && break; done"
} else {
    "cargo clean --quiet"
};

/// A `PATH` with the Cargo that runs these tests.
fn cargo_path() -> std::ffi::OsString {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| env!("CARGO").into());
    let bin = PathBuf::from(cargo).parent().unwrap().to_path_buf();
    std::env::join_paths([bin, "/usr/bin".into(), "/bin".into()]).unwrap()
}

/// Run `script` with the Cargo that runs these tests, which must succeed. Returns the numbers of
/// `BUILD`.
async fn with_cargo(host: &Host, options: &[&str], script: &str) -> Vec<u32> {
    let mut command = host.exec_with(options, script);
    command
        .env("PATH", cargo_path())
        .env("CARGO_BUILD_JOBS", "2");
    let out = ended(command).await;
    assert_eq!(out.code, Some(0), "{script:?}: {out:?}");
    out.stdout
        .lines()
        .filter_map(|line| line.parse().ok())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cargo_builds_outside_and_leaves_what_was_asked_for_in_the_mount() {
    if !can_mount() {
        return;
    }
    let host = Host::start(Some(author())).await;
    let new = format!("{NEW_CRATE}\n{BUILD}");
    let inside = with_cargo(&host, &["--no-host-files"], &new).await;
    assert_eq!(inside[1], 0, "{inside:?}");
    let build = with_cargo(&host, &[], &format!("rm -rf target\n{BUILD}")).await;
    // The program, what it depends on, the locks and a mark for backups.
    assert!(build[0] <= 5 && build[0] < inside[0], "{build:?}");
    assert!(build[1] > 5, "{build:?}");
    with_cargo(&host, &[], "cargo test --quiet --offline").await;

    // Both come back after a deletion, also in a shell that was open before.
    let kleya = env!("CARGO_BIN_EXE_kleya");
    let clean = format!("{kleya} space scratch clean demo --host-files >&2\n{BUILD}");
    assert_eq!(with_cargo(&host, &[], &clean).await, build);
    let clean = format!(
        "{CLEAN}\n! find target \"$KLEYA_HOST_DIR/cargo\" -type f 2>/dev/null | grep .
        {BUILD}"
    );
    assert_eq!(with_cargo(&host, &[], &clean).await, build);

    // A choice of the project wins, and that of a program inside as far as Cargo lets it.
    let option = "rm -rf target \"$KLEYA_HOST_DIR/cargo\"
        cargo --config 'build.build-dir=\"target\"' build --quiet --offline
        test ! -e \"$KLEYA_HOST_DIR/cargo\"";
    with_cargo(&host, &[], option).await;
    let choose = "mkdir .cargo
        printf '[build]\\nbuild-dir = \"target\"\\n' > .cargo/config.toml";
    with_cargo(&host, &[], choose).await;
    assert_eq!(with_cargo(&host, &[], BUILD).await, inside);
    host.end().await;
}

/// A crate whose build script builds it once more, as some do to embed the result.
const NESTED_CRATE: &str = r#"
    mkdir src
    printf '[package]\nname="p"\nversion="0.1.0"\nedition="2021"\n[features]\ninner=[]\n' \
        > Cargo.toml
    echo 'fn main() { println!("runs"); }' > src/main.rs
    cat > build.rs <<'END'
        use std::{env, process::Command};
        fn main() {
            if env::var_os("CARGO_FEATURE_INNER").is_some() { return; }
            let out = env::var("OUT_DIR").unwrap();
            let mut cargo = Command::new(env::var("CARGO").unwrap());
            cargo.args(["build", "--offline", "--features", "inner", "--target-dir"]);
            // more
            assert!(cargo.arg(out + "/inner").status().unwrap().success());
        }
END"#;

/// With one build directory for both, the inner Cargo would wait for the outer one for ever.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_build_script_that_starts_cargo_comes_to_its_end() {
    if !can_mount() {
        return;
    }
    let host = Host::start(Some(author())).await;
    with_cargo(&host, &["--no-host-files"], NESTED_CRATE).await;
    let inside = with_cargo(&host, &[], BUILD).await;
    assert_eq!(inside[1], 0, "{inside:?}");

    let handle = "sed -i.old 's|// more|cargo.env_remove(\"CARGO_BUILD_BUILD_DIR\");|' build.rs
        rm -rf target";
    with_cargo(&host, &[], handle).await;
    let outside = with_cargo(&host, &[], BUILD).await;
    assert!(outside[1] > 5 && outside[0] < inside[0], "{outside:?}");
    host.end().await;
}

/// The look of `exec` is over when this script is written, so only the kernel can tell.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_build_that_waits_for_itself_is_named() {
    if !can_mount() {
        return;
    }
    let host = Host::start(Some(author())).await;
    // The inner Cargo goes on when the outer one has gone, and then ends.
    let script =
        format!("{NESTED_CRATE}\ntimeout 40 cargo build --quiet --offline || echo stopped >&2");
    let mut command = host.exec_with(&[], &script);
    command.env("PATH", cargo_path());
    let out = ended(command).await;
    assert_eq!(
        out.stderr.matches("a build waits for ever").count(),
        1,
        "{out:?}"
    );
    assert!(out.stderr.contains("stopped"), "{out:?}");
    host.end().await;
}

/// Directories with `pnpm`, `node` and `uv` for the test below, as in `PATH`.
const TOOLS: &str = "KLEYA_TEST_TOOLS";

struct Tools<'a> {
    host: &'a Host,
    path: std::ffi::OsString,
}

impl Tools<'_> {
    /// Run `script` in the workspace `ws`, which must succeed. Returns what it printed.
    async fn run(&self, ws: &str, options: &[&str], script: &str) -> Out {
        let exec = ["space", "exec", "demo", "--ws", ws];
        let script = ["--", "/bin/sh", "-ec", script];
        let args = [&exec[..], options, &script].concat();
        let mut command = self.host.kleya(&args);
        command.env("PATH", &self.path);
        let out = ended(command).await;
        assert_eq!(out.code, Some(0), "{script:?}: {out:?}");
        out
    }
}

const NEW_PROJECT: &str = r#"
    cd ../../repo
    git rev-parse --git-dir >/dev/null 2>&1 || git init --quiet .
    git worktree add --quiet --orphan -b "$KLEYA_SPACE_WS" "../ws/$KLEYA_SPACE_WS"
    cd "../ws/$KLEYA_SPACE_WS"
    printf 'node_modules/\n.venv/\n' > .gitignore
    echo '{"name":"x","version":"1.0.0","dependencies":{"is-odd":"3.0.1"}}' > package.json
    printf '[project]\nname="x"\nversion="1.0.0"\nrequires-python=">=3.9"\n' > pyproject.toml
    echo 'dependencies=["idna==3.7"]' >> pyproject.toml
    git add .gitignore package.json pyproject.toml"#;
const INSTALL: &str = "pnpm install 2>&1; uv sync 2>&1";
/// Fails unless the packages can be used. Prints where they are.
const USE: &str = "node -e 'require(\"is-odd\")'
    uv run --offline python -c 'import idna'
    readlink -f node_modules/is-odd .venv";

/// Whether `USE` found the packages in the directory for host files.
fn are_outside(used: &Out) -> [bool; 2] {
    let mut lines = used.stdout.lines();
    let mut is_outside = || lines.next().unwrap().contains("/cache/kleya/workspaces/");
    [is_outside(), is_outside()]
}

/// Needs a network, and pnpm from 11.23 and uv from 0.11.25 on:
/// `KLEYA_TEST_TOOLS=<dirs> cargo nextest run -p kleya-cli --run-ignored only real_tools`
#[ignore = "installs packages from the network with tools of the host"]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn real_tools_install_outside_the_mount_and_repair_what_was_deleted() {
    let tools = std::env::var_os(TOOLS).expect("KLEYA_TEST_TOOLS names the tools");
    assert!(can_mount());
    let dirs = std::env::split_paths(&tools).chain(["/usr/bin".into(), "/bin".into()]);
    let path = std::env::join_paths(dirs).unwrap();
    let host = Host::start(Some(author())).await;
    let tools = Tools { host: &host, path };
    let ws = "agent-1";
    tools.run(ws, &["--no-host-files"], NEW_PROJECT).await;

    // As before, and then told of what is there.
    tools.run(ws, &["--no-host-files"], INSTALL).await;
    let used = tools.run(ws, &["--no-host-files"], USE).await;
    assert_eq!(are_outside(&used), [false; 2], "{used:?}");
    let told = tools.run(ws, &[], "true").await.stderr;
    assert!(told.contains("'node_modules' is in the mount"), "{told}");
    assert!(told.contains("'.venv' is in the mount"), "{told}");
    tools
        .run(ws, &[], &format!("rm -rf node_modules\n{INSTALL}"))
        .await;
    let used = tools.run(ws, &[], USE).await;
    assert_eq!(are_outside(&used), [true; 2], "{used:?}");
    assert_eq!(used.stderr, "");
    let shown = tools
        .run(ws, &[], "git status --porcelain -- .venv node_modules")
        .await;
    assert_eq!(shown.stdout, "");

    // Another workspace has its own packages.
    let attach = host.kleya(&["space", "ws", "attach", "demo", "agent-2"]);
    let attached = ended(attach).await;
    assert_eq!(attached.code, Some(0), "{attached:?}");
    tools
        .run("agent-2", &[], &format!("{NEW_PROJECT}\n{INSTALL}"))
        .await;
    let other = tools.run("agent-2", &[], USE).await;
    assert_eq!(are_outside(&other), [true; 2], "{other:?}");
    assert!(other.stdout.lines().all(|line| line.contains("/agent-2/")));

    // `pnpm dlx` keeps links into the store for a day, which must go with it.
    let dlx = "pnpm dlx mkdirp@3.0.1 --version";
    tools.run(ws, &[], dlx).await;

    // What was deleted is told, and comes back with an install.
    let clean = host.kleya(&["space", "scratch", "clean", "demo", "--host-files"]);
    let cleaned = ended(clean).await;
    assert_eq!(cleaned.code, Some(0), "{cleaned:?}");
    let told = tools.run(ws, &[], "true").await.stderr;
    assert!(
        told.contains("the packages of 'node_modules' are gone"),
        "{told}"
    );
    assert!(
        told.contains("the environment of '.venv' is gone"),
        "{told}"
    );
    tools.run(ws, &[], dlx).await;
    tools.run(ws, &["--no-host-files"], dlx).await;
    // It has filled the store again, and the links of the project are as dead as before.
    let told = tools.run(ws, &[], "true").await.stderr;
    assert!(
        told.contains("the packages of 'node_modules' are gone"),
        "{told}"
    );
    tools
        .run(ws, &[], &format!("rm -rf node_modules\n{INSTALL}"))
        .await;
    assert_eq!(are_outside(&tools.run(ws, &[], USE).await), [true; 2]);

    // A choice of the project wins.
    let choose = "echo 'virtualStoreType: project' > pnpm-workspace.yaml
        printf '[tool.uv]\\npreview-features = []\\n' >> pyproject.toml
        rm -rf node_modules .venv";
    tools.run(ws, &[], choose).await;
    let quiet = tools.run(ws, &[], INSTALL).await;
    assert_eq!(quiet.stderr, "");
    assert_eq!(are_outside(&tools.run(ws, &[], USE).await), [false; 2]);
    host.end().await;
}
