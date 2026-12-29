//! What a project cannot have, and what its repository has already.

use super::*;
use nix::{
    sys::signal::{kill, Signal},
    unistd::Pid,
};
use std::time::{Duration, Instant};

const SKILL: &str = ".agents/skills/team";

fn tracked(rows: &str, path: &str) -> bool {
    rows.lines()
        .any(|row| row.contains(&format!("\tconflict\t{path}\tis or was in the repository")))
}

#[test]
fn a_path_that_git_has_or_had_is_refused() {
    let machine = Machine::new();
    let indexed = machine.repository("indexed");
    put(&indexed, ".agents/skills/team/other.md", "a");
    machine.git(&indexed, &["add", "-f", ".agents"]);
    fs::remove_dir_all(indexed.join(".agents")).unwrap();
    let (rows, said) = machine.refused(&indexed);
    assert!(tracked(&rows, SKILL), "{rows}");
    assert!(said.contains("a commit of the repository"), "{said}");

    let branch = machine.repository("branch");
    machine.git(&branch, &["switch", "-q", "-c", "side"]);
    machine.commit(&branch, ".codex/config.toml", "a = 1\n");
    machine.git(&branch, &["switch", "-q", "main"]);
    assert!(!branch.join(".codex").exists());
    assert!(tracked(&machine.refused(&branch).0, ".codex/config.toml"));
    // Another harness is not concerned.
    let library = machine.path("team");
    let args = [
        "use",
        library.to_str().unwrap(),
        "--project",
        "--harness",
        "kiro",
    ];
    assert_eq!(machine.run(&branch, &args).0, 0);
    assert!(!machine.home().join(".agents").exists());
}

#[test]
fn a_path_that_only_jj_keeps_is_refused() {
    let machine = Machine::new();
    for (name, option) in [("both", "--colocate"), ("alone", "--no-colocate")] {
        let root = machine.home().join(name);
        fs::create_dir(&root).unwrap();
        machine.jj(&root, &["git", "init", "--quiet", option]);
        put(&root, ".kiro/settings/mcp.json", "{}");
        let (rows, _) = machine.refused(&root);
        assert!(
            rows.contains("\tconflict\t.kiro/settings/mcp.json\t"),
            "{rows}"
        );
        machine.jj(&root, &["status"]);
        assert!(tracked(
            &machine.refused(&root).0,
            ".kiro/settings/mcp.json"
        ));
        machine.jj(&root, &["new", "--quiet", "root()"]);
        assert!(!root.join(".kiro").exists());
        assert!(tracked(
            &machine.refused(&root).0,
            ".kiro/settings/mcp.json"
        ));
        machine.jj(&root, &["abandon", "--quiet", "all() ~ @ ~ root()"]);
        assert!(tracked(
            &machine.refused(&root).0,
            ".kiro/settings/mcp.json"
        ));
    }
    assert!(!machine.state().exists());
}

#[test]
fn a_submodule_gets_no_files() {
    let machine = Machine::new();
    let other = machine.repository("other");
    let root = machine.repository("project");
    let add = ["-c", "protocol.file.allow=always", "submodule", "--quiet"];
    let url = other.to_str().unwrap();
    machine.git(&root, &[&add[..], &["add", url, ".agents"]].concat());
    machine.git(&root, &["commit", "-q", "-m", "submodule"]);
    let library = machine.path("team");
    let args = ["use", library.to_str().unwrap(), "--project"];
    let (code, out, err) = machine.run(&root, &args);
    assert_eq!((code, out.as_str()), (2, ""), "{err}");
    assert!(err.contains(".agents is a repository of its own"), "{err}");
    // One that is not checked out is an empty directory, which has to stay empty.
    machine.git(&root, &["submodule", "--quiet", "deinit", ".agents"]);
    let (rows, _) = machine.refused(&root);
    assert!(tracked(&rows, SKILL), "{rows}");
    let (code, _, err) = machine.run(&root, &[&args[..], &["--harness", "kiro"]].concat());
    assert_eq!(code, 0, "{err}");
    assert_eq!(fs::read_dir(root.join(".agents")).unwrap().count(), 0);
}

#[test]
fn a_set_goes_after_a_link_has_taken_the_place_of_its_directory() {
    let machine = Machine::new();
    let root = machine.repository("project");
    let outside = machine.path("outside");
    fs::create_dir(&outside).unwrap();
    machine.git(&root, &["switch", "-q", "-c", "side"]);
    std::os::unix::fs::symlink(&outside, root.join(".agents")).unwrap();
    machine.git(&root, &["add", ".agents"]);
    machine.git(&root, &["commit", "-q", "-m", "link"]);
    machine.git(&root, &["switch", "-q", "main"]);
    machine.install(&root, "team");
    // Git deletes the ignored files for it.
    machine.git(&root, &["switch", "-q", "side"]);
    let (code, out, _) = machine.run(&root, &["status"]);
    assert!(code == 1 && tracked(&out, SKILL), "{out}");
    machine.remove(&root);
    git_is_clean(&machine, &root, "after --none");
    assert_eq!(files(&outside), Files::new());
    assert!(root.join(".agents").is_symlink() && !machine.state().exists());
}

#[test]
fn a_file_that_a_later_commit_brings_belongs_to_the_repository() {
    let machine = Machine::new();
    let root = machine.repository("project");
    machine.install(&root, "team");
    machine.git(&root, &["switch", "-q", "-c", "side"]);
    // Somebody else has it in a commit, which is fetched now.
    let theirs = machine.path("theirs");
    machine.git(
        &machine.path(""),
        &["clone", "-q", root.to_str().unwrap(), "theirs"],
    );
    machine.commit(&theirs, ".codex/config.toml", "a = 1\n");
    machine.git(&root, &["pull", "-q", theirs.to_str().unwrap(), "side"]);
    let config = root.join(".codex/config.toml");
    assert_eq!(fs::read_to_string(&config).unwrap(), "a = 1\n");
    let (code, out, _) = machine.run(&root, &["status"]);
    assert!(code == 1 && out.contains("\tdrifted\tteam\t"), "{out}");
    assert!(tracked(&out, ".codex/config.toml"), "{out}");
    assert!(tracked(&machine.refused(&root).0, ".codex/config.toml"));
    let (code, out, err) = machine.run(&root, &["use", "--none", "--project", "--force"]);
    assert_eq!(code, 0, "{out}");
    assert!(err.contains("belongs to the repository now"), "{err}");
    assert_eq!(fs::read_to_string(&config).unwrap(), "a = 1\n");
    git_is_clean(&machine, &root, "after --none");
    assert!(!root.join(".agents").exists() && !machine.state().exists());
}

#[test]
fn a_file_that_jj_did_not_replace_is_named_when_it_goes() {
    let machine = Machine::new();
    let root = machine.home().join("project");
    fs::create_dir(&root).unwrap();
    machine.jj(&root, &["git", "init", "--quiet", "--no-colocate"]);
    machine.install(&root, "team");
    let second = machine.home().join("second");
    let add = ["workspace", "add", "--quiet", second.to_str().unwrap()];
    machine.jj(&root, &add);
    put(&second, ".codex/config.toml", "a = 1\n");
    machine.jj(&second, &["commit", "--quiet", "-m", "theirs"]);
    machine.jj(&root, &["new", "--quiet", "subject('theirs')"]);
    let (_, out, _) = machine.run(&root, &["status"]);
    assert!(tracked(&out, ".codex/config.toml"), "{out}");
    let said = |args: &[&str]| {
        let (code, _, err) = machine.run(&root, args);
        assert_eq!(code, 0, "{err}");
        err.contains("config.toml is in the repository too, and would be deleted")
    };
    assert!(!said(&["use", "--none", "--project", "--dry-run"]));
    assert!(said(&["use", "--none", "--project"]));
    machine.jj(&root, &["restore", "--quiet", ".codex/config.toml"]);
    let config = fs::read_to_string(root.join(".codex/config.toml"));
    assert_eq!(config.unwrap(), "a = 1\n");
    jj_is_clean(&machine, &root, "after jj restore");
}

#[test]
fn a_directory_that_is_no_project_is_refused() {
    let machine = Machine::new();
    let copy = machine.home().join("copy");
    put(&copy, ".kleya/copy-id", "");
    put(&copy, "ws/dev/readme", "");
    put(&machine.home(), "file", "");
    let library = machine.path("team");
    let library = library.to_str().unwrap();
    for (project, why) in [
        (machine.home(), "is your home directory or above it"),
        (machine.path(""), "is your home directory or above it"),
        ("/".into(), "is your home directory or above it"),
        (copy.join("ws/dev"), "is in the local copy"),
        (machine.home().join("file"), "is no directory"),
        (machine.home().join("absent"), "cannot be opened"),
    ] {
        let option = format!("--project={}", project.display());
        let (code, out, err) = machine.run(&machine.home(), &["use", library, &option]);
        assert_eq!((code, out.as_str()), (2, ""), "{project:?}: {err}");
        assert!(err.contains(why), "{err}");
    }
    let project = machine.repository("project");
    for args in [
        &["use", library, "--project", "--follow-links"][..],
        &["use", library, "--project="],
        &["use", library, "--project", "--harness", "vim"],
    ] {
        let (code, out, err) = machine.run(&project, args);
        assert_eq!((code, out.as_str()), (2, ""), "{args:?}: {err}");
    }
    assert!(!machine.state().exists());
}

#[test]
fn a_link_in_a_project_is_never_followed() {
    let machine = Machine::new();
    let root = machine.repository("project");
    let outside = machine.path("outside");
    fs::create_dir(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, root.join(".codex")).unwrap();
    let (rows, said) = machine.refused(&root);
    let row = "\tconflict\t.codex/config.toml\tleads through a symlink";
    assert!(rows.contains(row), "{rows}");
    assert!(!said.contains("--follow-links"), "{said}");
    assert_eq!(files(&outside), Files::new());
}

/// Put a program in the place of Git that never answers a search.
fn with_slow_git(machine: &mut Machine) {
    let programs = machine.path("bin");
    let script = "#!/bin/sh\ncase \"$*\" in *rev-list*) exec sleep 100;; esac\n\
                  exec /usr/bin/git \"$@\"\n";
    put(&programs, "git", script);
    fs::set_permissions(programs.join("git"), Permissions::from_mode(0o700)).unwrap();
    machine.search_path = format!("{}:{}", programs.display(), machine.search_path);
}

#[test]
fn a_search_without_an_end_can_be_interrupted() {
    let mut machine = Machine::new();
    let root = machine.repository("project");
    with_slow_git(&mut machine);
    let library = machine.path("team");
    let args = ["use", library.to_str().unwrap(), "--project"];
    let running = machine.kleya(&root, &args).spawn().unwrap();
    let begun = Instant::now();
    std::thread::sleep(Duration::from_secs(1));
    kill(
        Pid::from_raw(i32::try_from(running.id()).unwrap()),
        Signal::SIGINT,
    )
    .unwrap();
    let (code, out, err) = answer(running.wait_with_output().unwrap());
    assert_eq!((code, out.as_str()), (130, ""), "{err}");
    assert!(begun.elapsed() < Duration::from_secs(20));
    assert!(!machine.state().exists());
}

#[test]
fn without_git_a_repository_is_refused() {
    let mut machine = Machine::new();
    let root = machine.repository("project");
    machine.search_path = machine.path("bin").display().to_string();
    let library = machine.path("team");
    let args = ["use", library.to_str().unwrap(), "--project"];
    let (code, out, err) = machine.run(&root, &args);
    assert_eq!((code, out.as_str()), (2, ""), "{err}");
    assert!(err.contains("git is needed"), "{err}");
}

#[test]
fn variables_of_git_do_not_lead_the_search_elsewhere() {
    let machine = Machine::new();
    let (root, other) = (machine.repository("project"), machine.repository("other"));
    machine.commit(&root, ".codex/config.toml", "a = 1\n");
    machine.git(&root, &["rm", "-q", ".codex/config.toml"]);
    machine.git(&root, &["commit", "-q", "-m", "gone"]);
    let library = machine.path("team");
    let args = ["use", library.to_str().unwrap(), "--project"];
    let mut command = machine.kleya(&root, &args);
    command.env("GIT_DIR", other.join(".git"));
    command.env("GIT_INDEX_FILE", machine.path("absent"));
    let (code, out, err) = answer(command.output().unwrap());
    assert_eq!(code, 2, "{err}");
    assert!(tracked(&out, ".codex/config.toml"), "{out}{err}");
}

#[test]
fn a_taken_lock_of_a_project_ends_a_command_without_a_change() {
    let machine = Machine::new();
    let root = machine.repository("project");
    let before = files(&root);
    let held = library_store::HomeLock::attempt(&root).unwrap();
    assert!(matches!(held, library_store::Locking::Held(_)));
    let library = machine.path("team");
    let args = ["use", library.to_str().unwrap(), "--project"];
    let (code, out, err) = machine.run(&root, &args);
    assert_eq!(code, 74, "{err}");
    let row = format!("{}\tfailed\tio: another program", root.display());
    assert!(out.starts_with(&row), "{out}");
    assert_eq!(files(&root), before);
    drop(held);
    assert!(machine.install(&root, "team").contains("in this project"));
}

#[test]
fn servers_that_omp_starts_too_are_named() {
    let machine = Machine::new();
    let root = machine.repository("project");
    let library = machine.path("team");
    let said = "omp starts the server 'local' too";
    for (harnesses, is_said) in [(&["codex"][..], true), (&["codex", "omp"], false)] {
        let mut args = vec!["use", library.to_str().unwrap(), "--project"];
        args.extend(harnesses.iter().flat_map(|name| ["--harness", *name]));
        let (code, _, err) = machine.run(&root, &args);
        assert_eq!((code, err.contains(said)), (0, is_said), "{err}");
    }
}

#[test]
fn a_dry_run_leaves_even_what_was_only_begun() {
    let machine = Machine::new();
    let root = machine.repository("project");
    let begun = machine.state().join("kleya/in-use/projects/ab");
    fs::create_dir_all(&begun).unwrap();
    for path in begun.ancestors().take(3) {
        fs::set_permissions(path, Permissions::from_mode(0o700)).unwrap();
    }
    let library = machine.path("team");
    let args = ["use", library.to_str().unwrap(), "--project", "--dry-run"];
    assert_eq!(machine.run(&root, &args).0, 0);
    assert!(begun.exists());
    machine.install(&root, "team");
    assert!(!begun.exists());
}
