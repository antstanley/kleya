use super::*;
use std::os::unix::fs::symlink;

struct Project {
    _dir: tempfile::TempDir,
    root: PathBuf,
    host: PathBuf,
}

impl Project {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let (root, host) = (dir.path().join("ws"), dir.path().join("host"));
        fs::create_dir_all(root.join("web")).unwrap();
        fs::create_dir(&host).unwrap();
        Self {
            _dir: dir,
            root,
            host,
        }
    }

    /// What is told if pnpm and uv install outside, in two projects that uv manages.
    fn all(&self) -> Moves {
        Moves {
            pnpm: true,
            uv: true,
            projects: [self.root.clone(), self.root.join("web")].into(),
            ..Moves::default()
        }
    }

    fn environment(&self, place: &str) {
        let venv = self.root.join(place).join(".venv");
        fs::create_dir_all(&venv).unwrap();
        fs::write(venv.join("pyvenv.cfg"), "").unwrap();
    }

    fn modules(&self, place: &str, record: &str) {
        let modules = self.root.join(place).join("node_modules");
        fs::create_dir_all(&modules).unwrap();
        fs::write(modules.join(".modules.yaml"), record).unwrap();
    }

    fn notes(&self, moves: &Moves) -> Vec<String> {
        let places = [self.root.clone(), self.root.join("web")];
        notes(&self.root, &places.into(), &self.host, moves)
    }
}

#[test]
fn packages_in_the_mount_are_told_before_a_tool_deletes_them() {
    let project = Project::new();
    assert_eq!(project.notes(&project.all()), [""; 0]);
    project.modules(
        "",
        r#"{"storeDir": "/home/me/.local/share/pnpm/store/v11"}"#,
    );
    project.modules("web", "storeDir: /x # as older versions write it");
    fs::create_dir(project.root.join("web/.venv")).unwrap();
    // Not an environment, so uv does not delete it.
    assert_eq!(project.notes(&project.all()).len(), 1);
    fs::write(project.root.join("web/.venv/pyvenv.cfg"), "").unwrap();

    let told = project.notes(&project.all());
    assert_eq!(told.len(), 2, "{told:?}");
    assert!(told[0].starts_with("'node_modules', 'web/node_modules' is in the mount"));
    assert!(told[1].starts_with("'web/.venv' is in the mount"));
    assert!(told.iter().all(|line| line.contains("--no-host-files")));
    // Nothing is told of a tool that goes on as before.
    assert_eq!(project.notes(&Moves::default()), [""; 0]);
}

/// They are files in the mount again after the next install, which deletes them all the same.
#[test]
fn hoisted_packages_that_will_be_deleted_are_not_said_to_go_outside() {
    let project = Project::new();
    let own = project.host.join("pnpm/v11").display().to_string();
    let record = |store: &str| format!(r#"{{"storeDir": "{store}", "nodeLinker": "hoisted"}}"#);
    project.modules("", &record("/x"));
    let told = project.notes(&project.all());
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(told[0].contains("deletes it with everything in it, and installs again;"));
    assert!(!told[0].contains("outside"), "{told:?}");
    project.modules("", &record(&own));
    assert_eq!(project.notes(&project.all()), [""; 0]);
}

#[test]
fn what_is_outside_is_only_told_when_it_is_gone() {
    let project = Project::new();
    let store = project.host.join("pnpm/v11");
    project.modules("", &format!(r#"{{"storeDir": "{}"}}"#, store.display()));
    let environment = project.host.join("uv/environments-v2/x");
    symlink(&environment, project.root.join(".venv")).unwrap();
    let told = project.notes(&project.all());
    assert_eq!(told.len(), 2, "{told:?}");
    assert!(told[0].starts_with("the packages of 'node_modules' are gone"));
    assert!(told[1].starts_with("the environment of '.venv' is gone"));

    fs::create_dir_all(&store).unwrap();
    fs::create_dir_all(&environment).unwrap();
    assert_eq!(project.notes(&project.all()), [""; 0]);
}

#[test]
fn what_pnpm_has_not_made_or_what_is_a_link_is_not_looked_at() {
    let project = Project::new();
    fs::create_dir(project.root.join("node_modules")).unwrap();
    project.modules("web/broken", "{ broken");
    assert_eq!(
        state_of_pnpm(&project.root.join("web/broken"), &project.host),
        State::Fine
    );
    project.modules("web/real", r#"{"storeDir": "/x"}"#);
    symlink("real/node_modules", project.root.join("web/node_modules")).unwrap();
    symlink("/dev/zero", project.root.join("node_modules/.modules.yaml")).unwrap();
    assert_eq!(project.notes(&project.all()), [""; 0]);
}

#[test]
fn a_line_names_a_few_directories() {
    let root = Path::new("/ws");
    let places: Vec<PathBuf> = (0..=NAMED_MAX).map(|n| root.join(n.to_string())).collect();
    let line = |count: usize| {
        let places: Vec<&PathBuf> = places.iter().take(count).collect();
        named(root, &places, ".venv")
    };
    assert_eq!(line(NAMED_MAX - 1), "'0/.venv', '1/.venv'");
    assert_eq!(line(NAMED_MAX), "'0/.venv', '1/.venv', '2/.venv'");
    let more = "'0/.venv', '1/.venv', '2/.venv' and 1 more";
    assert_eq!(line(NAMED_MAX + 1), more);
}

const OUTSIDE: Environment = Environment {
    is_outside: Some(true),
    is_without_cache: None,
};
const INSIDE: Environment = Environment {
    is_outside: Some(false),
    is_without_cache: None,
};
const WITHOUT_CACHE: Environment = Environment {
    is_outside: None,
    is_without_cache: Some(true),
};

/// Tried with uv 0.11.25 and 0.14.0.
#[test]
fn an_environment_is_told_of_only_if_uv_will_delete_it() {
    let project = Project::new();
    project.environment("web");
    let is_told = |moves: &Moves| !project.notes(moves).is_empty();
    assert!(is_told(&project.all()));
    // One that `python -m venv` has made for something else.
    assert!(!is_told(&Moves {
        projects: [project.root.clone()].into(),
        ..project.all()
    }));
    assert!(!is_told(&Moves {
        keeps_all: true,
        ..project.all()
    }));
    let (root, web) = (project.root.clone(), project.root.join("web"));
    let nothing = Environment::default();
    for (of_dirs, of_user, expected) in [
        (vec![(&web, INSIDE)], nothing, false),
        (vec![(&web, WITHOUT_CACHE)], nothing, false),
        (vec![(&root, INSIDE)], nothing, false),
        // The nearest directory with settings counts alone, and before the user.
        (vec![(&root, INSIDE), (&web, nothing)], nothing, true),
        (vec![], INSIDE, false),
        (vec![], WITHOUT_CACHE, false),
        (vec![(&web, nothing)], INSIDE, false),
        (vec![(&web, OUTSIDE)], INSIDE, true),
        (vec![(&web, INSIDE)], OUTSIDE, false),
    ] {
        let of_dirs = of_dirs.into_iter();
        let moves = Moves {
            of_dirs: of_dirs.map(|(dir, said)| (dir.clone(), said)).collect(),
            of_user,
            ..project.all()
        };
        assert_eq!(is_told(&moves), expected, "{moves:?}");
    }
}

/// pnpm 11.0 to 11.22 use only the variable for the store, and later ones then make everything
/// anew.
#[test]
fn packages_in_the_mount_are_told_also_if_their_store_is_outside() {
    let project = Project::new();
    let store = project.host.join("pnpm/v11");
    fs::create_dir_all(&store).unwrap();
    let record = |packages: &str| {
        let store = store.display();
        project.modules(
            "",
            &format!(r#"{{"storeDir": "{store}", "virtualStoreDir": "{packages}"}}"#),
        );
        project.notes(&project.all())
    };
    assert!(record(".pnpm")[0].starts_with("'node_modules' is in the mount"));
    assert_eq!(record("../../host/pnpm/v11/links"), [""; 0]);
    let links = store.join("links").display().to_string();
    assert_eq!(record(&links), [""; 0]);
}

#[test]
fn a_store_that_another_project_has_filled_again_does_not_hide_dead_links() {
    let project = Project::new();
    let store = project.host.join("kleya/workspaces/ab/main/pnpm/v11");
    let host = project.host.join("kleya/workspaces/ab/main");
    let package = store.join("links/x/node_modules/x");
    fs::create_dir_all(&package).unwrap();
    project.modules("", &format!(r#"{{"storeDir": "{}"}}"#, store.display()));
    let modules = project.root.join("node_modules");
    // A link of the project itself, which can lead nowhere.
    symlink("../gone", modules.join("own")).unwrap();
    let relative = "../../host/kleya/workspaces/ab/main/pnpm/v11/links/x/node_modules/x";
    symlink(relative, modules.join("x")).unwrap();
    let state = || state_of_pnpm(&project.root, &host);
    assert_eq!(state(), State::Fine);
    fs::remove_dir_all(&package).unwrap();
    assert_eq!(state(), State::Dead);
}

/// The packages of a scope have a directory of their own.
#[test]
fn a_dead_link_is_also_found_in_a_scope() {
    let project = Project::new();
    let host = project.host.join("kleya/workspaces/ab/main");
    let store = host.join("pnpm/v11");
    fs::create_dir_all(&store).unwrap();
    project.modules("", &format!(r#"{{"storeDir": "{}"}}"#, store.display()));
    let scope = project.root.join("node_modules/@scope");
    fs::create_dir(&scope).unwrap();
    symlink(store.join("links/@scope/x"), scope.join("x")).unwrap();
    assert_eq!(state_of_pnpm(&project.root, &host), State::Dead);
    fs::create_dir_all(store.join("links/@scope/x")).unwrap();
    assert_eq!(state_of_pnpm(&project.root, &host), State::Fine);
}

/// With `nodeLinker: hoisted` they are files in the mount, and work without the store.
#[test]
fn packages_that_are_no_links_are_not_gone_with_the_store() {
    let project = Project::new();
    let store = project.host.join("pnpm/v11");
    let record = |linker: &str, store: &Path| {
        let store = store.display();
        let text = format!(
            r#"{{"nodeLinker": "{linker}", "storeDir": "{store}",
                "virtualStoreDir": "../../host/pnpm/v11/links"}}"#
        );
        project.modules("", &text);
        state_of_pnpm(&project.root, &project.host)
    };
    assert_eq!(record("isolated", &store), State::Dead);
    assert_eq!(record("hoisted", &store), State::Fine);
    assert_eq!(record("hoisted", Path::new("/x")), State::InMount);
}

#[test]
fn the_record_of_a_large_project_is_read() {
    let project = Project::new();
    let store = project.host.join("pnpm/v11");
    fs::create_dir_all(&store).unwrap();
    let many: Vec<String> = (0..100_000)
        .map(|n| format!(r#""/package-{n}@1.0.0": {{"package-{n}": "private"}}"#))
        .collect();
    let many = many.join(",");
    let store = store.display();
    let record = format!(r#"{{"hoistedDependencies": {{{many}}}, "storeDir": "{store}"}}"#);
    assert!((record.len() as u64) < RECORD_BYTES_MAX);
    project.modules("", &record);
    assert_eq!(project.notes(&project.all()), [""; 0]);
}

#[test]
fn a_path_that_leaves_the_directory_again_is_not_followed() {
    let project = Project::new();
    let outside = project.host.join("uv/../../outside");
    symlink(&outside, project.root.join(".venv")).unwrap();
    assert_eq!(state_of_uv(&project.root, &project.host), State::Fine);
    assert!(!is_plainly_below(&outside, &project.host));
}
