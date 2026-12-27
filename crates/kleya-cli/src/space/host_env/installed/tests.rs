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

fn all() -> Moves {
    Moves {
        pnpm: true,
        uv: true,
        ..Moves::default()
    }
}

#[test]
fn packages_in_the_mount_are_told_before_a_tool_deletes_them() {
    let project = Project::new();
    assert_eq!(project.notes(&all()), [""; 0]);
    project.modules(
        "",
        r#"{"storeDir": "/home/me/.local/share/pnpm/store/v11"}"#,
    );
    project.modules("web", "not: [a record");
    fs::create_dir(project.root.join("web/.venv")).unwrap();
    // Not an environment, so uv does not delete it.
    assert_eq!(project.notes(&all()).len(), 1);
    fs::write(project.root.join("web/.venv/pyvenv.cfg"), "").unwrap();

    let told = project.notes(&all());
    assert_eq!(told.len(), 2, "{told:?}");
    assert!(told[0].starts_with("'node_modules', 'web/node_modules' is in the mount"));
    assert!(told[1].starts_with("'web/.venv' is in the mount"));
    assert!(told.iter().all(|line| line.contains("--no-host-files")));
    // Nothing is told of a tool that goes on as before.
    assert_eq!(project.notes(&Moves::default()), [""; 0]);
    let kept = Moves {
        kept: [project.root.join("web")].into(),
        ..all()
    };
    assert_eq!(project.notes(&kept).len(), 1);
    let kept = Moves {
        keeps_all: true,
        ..all()
    };
    assert_eq!(project.notes(&kept).len(), 1);
}

#[test]
fn what_is_outside_is_only_told_when_it_is_gone() {
    let project = Project::new();
    let store = project.host.join("pnpm/v11");
    project.modules("", &format!(r#"{{"storeDir": "{}"}}"#, store.display()));
    let environment = project.host.join("uv/environments-v2/x");
    symlink(&environment, project.root.join(".venv")).unwrap();
    let told = project.notes(&all());
    assert_eq!(told.len(), 2, "{told:?}");
    assert!(told[0].starts_with("the packages of 'node_modules' are gone"));
    assert!(told[1].starts_with("the environment of '.venv' is gone"));

    fs::create_dir_all(&store).unwrap();
    fs::create_dir_all(&environment).unwrap();
    assert_eq!(project.notes(&all()), [""; 0]);
}

#[test]
fn what_pnpm_has_not_made_or_what_is_a_link_is_not_looked_at() {
    let project = Project::new();
    fs::create_dir(project.root.join("node_modules")).unwrap();
    project.modules("web/real", r#"{"storeDir": "/x"}"#);
    symlink("real/node_modules", project.root.join("web/node_modules")).unwrap();
    symlink("/dev/zero", project.root.join("node_modules/.modules.yaml")).unwrap();
    assert_eq!(project.notes(&all()), [""; 0]);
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
