use super::*;
use std::os::unix::fs::symlink;

fn chmod(at: &Path, mode: u32) {
    fs::set_permissions(at, fs::Permissions::from_mode(mode)).unwrap();
}

/// A program `git` in the new directory `dir`.
fn put(dir: &Path) -> PathBuf {
    fs::create_dir_all(dir).unwrap();
    chmod(dir, 0o755);
    let program = dir.join("git");
    fs::write(&program, "").unwrap();
    chmod(&program, 0o755);
    program
}

fn mark(root: &Path, mark: &str) {
    let mark = root.join(mark);
    fs::create_dir_all(mark.parent().unwrap()).unwrap();
    fs::write(mark, "").unwrap();
}

/// A home directory in a temporary one.
struct Home {
    _dir: tempfile::TempDir,
    at: PathBuf,
    place: ProgramPlace,
}

impl Home {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let at = dir.path().canonicalize().unwrap().join("home");
        fs::create_dir(&at).unwrap();
        let place = ProgramPlace {
            home: Some(at.clone()),
            mountpoint: Some(at.join("space/work")),
        };
        Self {
            _dir: dir,
            at,
            place,
        }
    }

    fn judge(&self, program: &Path) -> Result<(), Refusal> {
        judge(program, &self.place)
    }
}

#[test]
fn a_program_that_others_can_replace_does_not_count() {
    let home = Home::new();
    let local = home.at.join(".local/bin");
    let git = put(&local);
    assert_eq!(home.judge(&git), Ok(()));
    for (dir_mode, file_mode) in [(0o757, 0o755), (0o755, 0o757), (0o777, 0o777)] {
        chmod(&local, dir_mode);
        chmod(&git, file_mode);
        assert_eq!(home.judge(&git), Err(Refusal::Replaceable));
    }
    chmod(&local, 0o755);
    chmod(&git, 0o755);
    // Whoever can replace a link on the way chooses the program.
    let cellar = put(&home.at.join("cellar"));
    let between = home.at.join("between");
    fs::create_dir(&between).unwrap();
    chmod(&between, 0o755);
    symlink("../cellar/git", between.join("git")).unwrap();
    fs::remove_file(&git).unwrap();
    symlink("../../between/git", &git).unwrap();
    assert_eq!(home.judge(&git), Ok(()));
    chmod(&between, 0o777);
    assert_eq!(home.judge(&git), Err(Refusal::Replaceable));
    chmod(&between, 0o755);
    chmod(&cellar, 0o757);
    assert_eq!(home.judge(&git), Err(Refusal::Replaceable));
}

#[test]
fn a_program_in_a_project_does_not_count() {
    let home = Home::new();
    for (number, marked) in PROJECT_MARKS.into_iter().enumerate() {
        let root = home.at.join(format!("code/{number}"));
        let git = put(&root.join("tools/bin"));
        assert_eq!(home.judge(&git), Ok(()));
        mark(&root, marked);
        let refused = home.judge(&git).unwrap_err();
        assert_eq!(refused, Refusal::InProject(root), "{marked}");
    }
    // A Space of another daemon, also if it is mounted at a hidden directory.
    for dir in ["space/other", ".other"] {
        let root = home.at.join(dir);
        let git = put(&root.join("shared/bin"));
        mark(&root, "repo/.git");
        assert_eq!(home.judge(&git), Ok(()), "a clone with the name `repo`");
        fs::create_dir(root.join("ws")).unwrap();
        assert_eq!(home.judge(&git), Err(Refusal::InProject(root)));
    }
    // What a project in a Space has installed on this host.
    let workspaces = home.at.join(".cache/kleya/workspaces");
    for (id, is_space) in [("a".repeat(64), true), ("a".repeat(63), false)] {
        let git = put(&workspaces.join(&id).join("agent-1/venv/bin"));
        assert_eq!(home.judge(&git).is_err(), is_space, "{id}");
    }
    // What npm puts on the `PATH`, also for a project above it.
    let git = put(&home.at.join("site/node_modules/a/node_modules/.bin"));
    let refused = home.judge(&git).unwrap_err();
    assert_eq!(refused, Refusal::InProject(home.at.join("site")));
    // A link to a program elsewhere, as nix makes it in a project.
    let own = put(&home.at.join("own"));
    let linked = home.at.join("code/0/bin/git");
    fs::create_dir(linked.parent().unwrap()).unwrap();
    symlink(own, &linked).unwrap();
    assert!(matches!(home.judge(&linked), Err(Refusal::InProject(_))));
}

/// Package managers and users keep repositories in such places too.
#[test]
fn what_a_user_has_installed_is_in_no_project() {
    let home = Home::new();
    let dirs = [
        ".local/bin",
        ".cargo/bin",
        ".nix-profile/bin",
        ".local/share/mise/installs/git/2.55.0/bin",
        ".asdf/shims",
        "bin",
    ];
    let programs = dirs.map(|dir| put(&home.at.join(dir)));
    // The home directory with its dotfiles, and `asdf` as it is cloned.
    for root in [home.at.clone(), home.at.join(".asdf")] {
        for marked in PROJECT_MARKS {
            mark(&root, marked);
        }
    }
    for git in &programs {
        assert_eq!(home.judge(git), Ok(()), "{}", git.display());
    }
    // The `PATH` names the home directory by another path than `HOME`.
    let link = home.at.with_file_name("link");
    symlink(&home.at, &link).unwrap();
    let linked = ProgramPlace {
        home: Some(link.clone()),
        mountpoint: None,
    };
    for git in &programs {
        assert_eq!(judge(git, &linked), Ok(()), "{}", git.display());
        let git = link.join(git.strip_prefix(&home.at).unwrap());
        assert_eq!(home.judge(&git), Ok(()), "{}", git.display());
    }
    // `~/.local/bin` that is a link into a repository of dotfiles.
    let dotfiles = home.at.join("dotfiles");
    let git = put(&dotfiles.join("bin"));
    mark(&dotfiles, ".git");
    symlink(&dotfiles, home.at.join("linked")).unwrap();
    assert!(home.judge(&git).is_err());
    fs::remove_dir_all(home.at.join(".cargo/bin")).unwrap();
    symlink(dotfiles.join("bin"), home.at.join(".cargo/bin")).unwrap();
    assert_eq!(home.judge(&home.at.join(".cargo/bin/git")), Ok(()));
    // Homebrew on a Mac is a repository.
    for known in NO_PROJECTS {
        assert_eq!(project_of(Path::new(known), None), None, "{known}");
    }
}

#[test]
fn a_link_into_the_space_does_not_count() {
    let home = Home::new();
    let shared = home.at.join("space/work/shared/bin");
    put(&shared);
    let local = home.at.join(".local/bin");
    fs::create_dir_all(&local).unwrap();
    chmod(&local, 0o755);
    symlink(shared.join("git"), local.join("git")).unwrap();
    let refused = home.judge(&local.join("git"));
    assert_eq!(refused, Err(Refusal::InSpace));
    symlink(&shared, home.at.join("tools")).unwrap();
    let refused = home.judge(&home.at.join("tools/git"));
    assert_eq!(refused, Err(Refusal::InSpace));
}

#[test]
fn files_that_are_nowhere_yet_hide_no_program() {
    let home = Home::new();
    let git = put(&home.at.join(".local/bin"));
    let find = |mountpoint: Option<PathBuf>| {
        let home = Some(home.at.clone());
        std::env::set_var("PATH", git.parent().unwrap());
        find_program("git", &[], &ProgramPlace { home, mountpoint })
    };
    assert_eq!(find(None), Ok(git.clone()));
    assert_eq!(find(Some(PathBuf::new())), Ok(git.clone()));
    let around = home.at.clone();
    assert_eq!(find(Some(around)), Err(NotUsed::NotInstalled("git".into())));
}

#[test]
fn the_path_comes_before_the_usual_places_and_a_refusal_is_told() {
    let home = Home::new();
    let rename = |git: PathBuf| {
        let renamed = git.with_file_name("git-of-test");
        fs::rename(git, &renamed).unwrap();
        renamed
    };
    let find = || find_program("git-of-test", &[".local/bin"], &home.place);
    let set = |dirs: &[&Path]| std::env::set_var("PATH", std::env::join_paths(dirs).unwrap());
    // Nextest runs each test in a process of its own.
    std::env::set_var("PATH", "");
    let missing = find().unwrap_err();
    assert_eq!(missing.to_string(), "git-of-test is not installed");

    let project = home.at.join("site");
    let bad = rename(put(&project.join("node_modules/.bin")));
    let in_space = rename(put(&home.at.join("space/work/shared/bin")));
    let (bad_dir, space_dir) = (bad.parent().unwrap(), in_space.parent().unwrap());
    set(&[Path::new("relative"), space_dir, bad_dir]);
    let refused = find().unwrap_err();
    let expected = Refusal::InProject(project.clone());
    assert_eq!(refused, NotUsed::Refused(bad.clone(), expected));
    let told = refused.to_string();
    let (bad_name, root) = (bad.display(), project.display());
    let expected = format!(
        "{bad_name} is not used, because it is in the project {root}. Install git-of-test outside \
         of projects, where only you can change it"
    );
    assert_eq!(told, expected);
    set(&[space_dir]);
    assert_eq!(find().unwrap_err(), missing, "nothing is read in the Space");

    let usual = rename(put(&home.at.join(".local/bin")));
    set(&[bad_dir]);
    assert_eq!(find(), Ok(usual));
    let own = rename(put(&home.at.join("own")));
    set(&[bad_dir, own.parent().unwrap()]);
    assert_eq!(find(), Ok(own.clone()));
    // One that cannot be run is none.
    chmod(&own, 0o644);
    assert_ne!(find(), Ok(own));
}

#[test]
fn a_daemon_keeps_only_directories_that_count_and_tells_what_it_left_out() {
    let home = Home::new();
    let project = put(&home.at.join("site/node_modules/.bin"));
    let own = put(&home.at.join("own"));
    let open = put(&home.at.join("open"));
    chmod(open.parent().unwrap(), 0o777);
    let dirs = [&project, &open, &own].map(|git| git.parent().unwrap().to_owned());
    let missing = home.at.join("missing");
    let path = [
        &dirs[0],
        &dirs[1],
        &missing,
        Path::new("relative"),
        &dirs[2],
    ];
    std::env::set_var("PATH", std::env::join_paths(path).unwrap());
    keep_own_search_path(home.place.home.clone());
    assert_eq!(std::env::var_os("PATH").unwrap(), dirs[2].as_os_str());
    // `git` is found where it counts, and then nobody is told of the others.
    assert_eq!(find_program("git", &[], &home.place), Ok(own));
    fs::rename(&project, project.with_file_name("git-of-test")).unwrap();
    let refused = find_program("git-of-test", &[], &home.place).unwrap_err();
    assert!(refused.to_string().contains("in the project"), "{refused}");
}

#[test]
fn a_path_without_any_directory_that_counts_is_that_of_the_system() {
    for path in ["", "relative", "/nonexistent"] {
        std::env::set_var("PATH", path);
        keep_own_search_path(None);
        assert_eq!(std::env::var("PATH").unwrap(), SYSTEM_PATH, "{path}");
    }
}

#[test]
fn only_so_many_directories_are_looked_at() {
    let home = Home::new();
    let dirs: Vec<PathBuf> = (0..=SEARCH_PATH_DIRS_MAX)
        .map(|number| home.at.join(number.to_string()))
        .collect();
    for dir in &dirs {
        fs::create_dir(dir).unwrap();
        chmod(dir, 0o755);
    }
    for (count, kept) in [
        (SEARCH_PATH_DIRS_MAX - 1, SEARCH_PATH_DIRS_MAX - 1),
        (SEARCH_PATH_DIRS_MAX, SEARCH_PATH_DIRS_MAX),
        (SEARCH_PATH_DIRS_MAX + 1, SEARCH_PATH_DIRS_MAX),
    ] {
        let path = std::env::join_paths(&dirs[..count]).unwrap();
        let limit = Duration::from_secs(60);
        let (found, left_out) = judge_all(&path, &home.place, limit);
        assert_eq!((found.len(), left_out.refused.len()), (kept, 0));
        assert_eq!(left_out.silent.len(), 0);
        assert_eq!(found, dirs[..kept]);
    }
}

#[test]
fn a_chain_of_links_is_followed_up_to_the_limit() {
    let home = Home::new();
    let at = |number: usize| home.at.join(number.to_string());
    chmod(&home.at, 0o755);
    fs::write(at(0), "").unwrap();
    chmod(&at(0), 0o755);
    for number in 0..=PROGRAM_LINKS_MAX {
        symlink(at(number), at(number + 1)).unwrap();
    }
    for (links, is_ours) in [
        (0, true),
        (PROGRAM_LINKS_MAX - 1, true),
        (PROGRAM_LINKS_MAX, true),
        (PROGRAM_LINKS_MAX + 1, false),
    ] {
        assert_eq!(home.judge(&at(links)).is_ok(), is_ours, "{links}");
    }
    assert!(home.judge(&home.at).is_err() && home.judge(&home.at.join("none")).is_err());
}

/// It may have the program that is missing, but looking into it could take forever.
#[test]
fn a_directory_that_has_not_answered_is_told_if_nothing_else_is_found() {
    let home = Home::new();
    let own = put(&home.at.join("own"));
    let dir = own.parent().unwrap().to_owned();
    let (kept, left_out) = judge_all(dir.as_os_str(), &home.place, Duration::ZERO);
    // The answer can be there already.
    assert_eq!(kept.len() + left_out.silent.len(), 1);
    let silent = vec![dir.clone()];
    let refused = Vec::new();
    LEFT_OUT.set(LeftOut { refused, silent }).unwrap();
    // Nextest runs each test in a process of its own.
    std::env::set_var("PATH", home.at.join("none"));
    let missing = find_program("git", &[], &home.place).unwrap_err();
    assert_eq!(missing, NotUsed::NoAnswer("git".to_owned(), dir.clone()));
    let told = missing.to_string();
    assert!(told.contains(dir.to_str().unwrap()) && told.contains("did not answer"));
    std::env::set_var("PATH", &dir);
    assert_eq!(find_program("git", &[], &home.place), Ok(own));
}

#[test]
fn only_the_user_root_and_on_a_mac_the_administrators_may_write() {
    let (admin, staff) = (80, 20);
    for (group, mode, is_macos, is_own, expected) in [
        (staff, 0o755, false, false, true),
        (staff, 0o775, false, false, false),
        (staff, 0o775, true, false, false),
        // `/opt/homebrew/bin` as Homebrew makes it.
        (admin, 0o775, true, false, true),
        (admin, 0o775, false, false, false),
        (admin, 0o777, true, false, false),
        // `~/.local/bin` where each user has a group of their own.
        (staff, 0o775, false, true, true),
        (staff, 0o777, false, true, false),
    ] {
        let trusted = may_be_trusted(group, mode, is_macos, |_| is_own);
        assert_eq!(trusted, expected, "{group} {mode:o} {is_macos} {is_own}");
    }
    assert!(!is_own_group(u32::MAX - 1));
    // Not the user `nobody`, nor one that there is not.
    assert!(!is_administrator(u32::MAX - 1) && !is_administrator(4_000_000_000));
    // `root` is a member on every Mac.
    assert!(!cfg!(target_os = "macos") || is_administrator(0));
}
