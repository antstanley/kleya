//! The revision a build announces, as `build.rs` works it out, in
//! repositories made for the purpose. Needs `git` on the path.
use std::{
    fs, io,
    path::{Path, PathBuf},
    process::Command,
};

#[path = "../build/checkout.rs"]
mod checkout;

fn git(dir: &Path, args: &[&str]) -> io::Result<()> {
    let mut command = Command::new("git");
    // Never the repository or the settings of whoever runs the tests.
    for name in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_PREFIX",
    ] {
        command.env_remove(name);
    }
    let status = command
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=kleya",
            "-c",
            "user.email=kleya@example.invalid",
        ])
        .args(args)
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!("git {args:?} failed")))
    }
}

/// A repository holding the sources a build is made from, at one commit.
fn repository(home: &Path) -> io::Result<PathBuf> {
    let root = home.join("kleya");
    for source in checkout::SOURCES {
        let file = if source.contains('.') {
            root.join(source)
        } else {
            root.join(source).join("lib.rs")
        };
        fs::create_dir_all(file.parent().ok_or_else(|| io::Error::other("no parent"))?)?;
        fs::write(file, "one")?;
    }
    git(home, &["init", "-q", "-b", "main", "kleya"])?;
    git(&root, &["add", "-A"])?;
    git(&root, &["commit", "-q", "-m", "first"])?;
    Ok(root)
}

fn revision(root: &Path) -> Option<String> {
    checkout::commit(root).map(|checkout| checkout.revision)
}

#[test]
fn a_checkout_is_its_commit_and_dirty_only_for_changed_sources() -> io::Result<()> {
    let home = tempfile::tempdir()?;
    let root = repository(home.path())?;
    let clean = revision(&root).ok_or_else(|| io::Error::other("no revision"))?;
    assert_eq!(clean.len(), 12, "{clean}");
    assert!(clean.bytes().all(|b| b.is_ascii_hexdigit()), "{clean}");
    // What no binary is built from does not count.
    fs::write(root.join("notes.txt"), "aside")?;
    assert_eq!(revision(&root).as_deref(), Some(clean.as_str()));
    // A changed source does, and so does one git has not been told of.
    fs::write(root.join("crates/lib.rs"), "two")?;
    assert_eq!(revision(&root), Some(format!("{clean}-dirty")));
    fs::write(root.join("crates/lib.rs"), "one")?;
    assert_eq!(revision(&root).as_deref(), Some(clean.as_str()));
    fs::write(root.join("crates/new.rs"), "new")?;
    assert_eq!(revision(&root), Some(format!("{clean}-dirty")));
    // Committed, it is another revision and clean again.
    git(&root, &["add", "-A"])?;
    git(&root, &["commit", "-q", "-m", "second"])?;
    let next = revision(&root).ok_or_else(|| io::Error::other("no revision"))?;
    assert_eq!(next.len(), 12, "{next}");
    assert_ne!(next, clean);
    Ok(())
}

#[test]
fn sources_outside_their_own_checkout_name_no_commit() -> io::Result<()> {
    let home = tempfile::tempdir()?;
    let root = repository(home.path())?;
    // Unpacked inside another repository, as a vendored copy is.
    let inner = root.join("vendor/kleya");
    fs::create_dir_all(inner.join("crates"))?;
    assert!(checkout::commit(&inner).is_none());
    // Unpacked where there is no repository, as from a release archive.
    let bare = tempfile::tempdir()?;
    assert!(checkout::commit(bare.path()).is_none());
    Ok(())
}

/// Cargo runs a build script on every build while a file it was told to
/// watch does not exist. Refs are packed by `git gc`, and are not packed at
/// all in a repository that never ran it.
#[test]
fn every_watched_file_exists_before_and_after_refs_are_packed() -> io::Result<()> {
    let home = tempfile::tempdir()?;
    let root = repository(home.path())?;
    let watched = |root: &Path| {
        let watch = checkout::commit(root).map(|checkout| checkout.watch);
        watch.ok_or_else(|| io::Error::other("no checkout"))
    };
    let named = |watch: &[PathBuf], name: &str| watch.iter().any(|file| file.ends_with(name));
    let loose = watched(&root)?;
    for file in &loose {
        assert!(file.exists(), "{}", file.display());
    }
    for name in ["HEAD", "index", "refs/heads/main", "logs/HEAD"] {
        assert!(named(&loose, name), "{name}");
    }
    git(&root, &["pack-refs", "--all"])?;
    let packed = watched(&root)?;
    for file in &packed {
        assert!(file.exists(), "{}", file.display());
    }
    // The branch has no file now. Its next commit is seen in the log.
    for name in ["HEAD", "index", "packed-refs", "logs/HEAD"] {
        assert!(named(&packed, name), "{name}");
    }
    // A linked worktree keeps its own HEAD, index and log.
    git(&root, &["worktree", "add", "-q", "-b", "side", "../side"])?;
    let side = home.path().join("side");
    assert_eq!(revision(&side), revision(&root));
    let linked = watched(&side)?;
    for file in &linked {
        assert!(file.exists(), "{}", file.display());
    }
    assert!(named(&linked, "worktrees/side/HEAD"));
    assert!(named(&linked, "refs/heads/side"));
    Ok(())
}

/// Put a program in `root` that prints what the build script of this workspace embeds.
fn program(root: &Path) -> io::Result<()> {
    let build = Path::new(env!("CARGO_MANIFEST_DIR")).join("build");
    let package = root.join("crates/demo");
    fs::create_dir_all(package.join("src"))?;
    for name in ["revision.rs", "checkout.rs"] {
        fs::copy(build.join(name), package.join(name))?;
    }
    for (name, text) in [
        (
            "build.rs",
            "mod revision;\nfn main() { revision::embed(); }\n",
        ),
        (
            "src/main.rs",
            "fn main() { print!(\"{}\", env!(\"KLEYA_REVISION\")); }\n",
        ),
        (
            "Cargo.toml",
            "[package]\nname = \"demo\"\nversion = \"1.0.0\"\nedition = \"2021\"\n",
        ),
    ] {
        fs::write(package.join(name), text)?;
    }
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/demo\"]\nresolver = \"2\"\n",
    )?;
    fs::write(
        root.join("Cargo.lock"),
        "# This file is automatically @generated by Cargo.\n\
         # It is not intended for manual editing.\n\
         version = 4\n\n[[package]]\nname = \"demo\"\nversion = \"1.0.0\"\n",
    )
}

/// What the program of the sources in `root` prints.
fn embedded(root: &Path, target: &Path) -> io::Result<String> {
    let mut cargo = Command::new(env!("CARGO"));
    cargo.args(["run", "--quiet", "--offline", "--target-dir"]);
    cargo.arg(target).current_dir(root);
    let out = cargo.output()?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        return Err(io::Error::other(stderr));
    }
    String::from_utf8(out.stdout).map_err(io::Error::other)
}

#[test]
fn a_copy_that_was_built_in_the_same_place_does_not_hide_the_commit() -> io::Result<()> {
    let home = tempfile::tempdir()?;
    let (copy, target) = (home.path().join("copy"), home.path().join("target"));
    let root = repository(home.path())?;
    // `cargo mutants` builds such a copy. Cargo takes its build script for the one of `root`.
    program(&copy)?;
    program(&root)?;
    git(&root, &["add", "-A"])?;
    git(&root, &["commit", "-q", "-m", "program"])?;
    assert_eq!(embedded(&copy, &target)?, "v1.0.0", "it has no repository");
    fs::remove_dir_all(&copy)?;
    assert_eq!(Some(embedded(&root, &target)?), revision(&root));
    Ok(())
}
