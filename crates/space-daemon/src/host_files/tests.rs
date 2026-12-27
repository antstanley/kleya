use super::*;
use crate::{limits::HOST_FILES_OPEN_DIRS_MAX, local_copy::disk::COPY_ID_FILE};
use space_core::model::SpaceName;
use std::{
    fs,
    os::unix::fs::{symlink, MetadataExt as _, PermissionsExt as _},
};

fn id(seed: u8) -> SpaceId {
    SpaceId::from_raw_pubkeys(&[seed; 1_952], &[seed; 32])
}

fn ws(name: &str) -> WorkspaceName {
    WorkspaceName::new(name).unwrap()
}

fn mode(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().mode() & 0o7777
}

/// A host with a directory for caches.
struct Host {
    dir: tempfile::TempDir,
}

impl Host {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
        }
    }

    fn cache(&self) -> PathBuf {
        self.dir.path().canonicalize().unwrap().join("cache")
    }

    fn state(&self) -> PathBuf {
        self.dir.path().join("state")
    }

    fn of(&self, space: SpaceId) -> PathBuf {
        self.cache().join("kleya/workspaces").join(space.to_hex())
    }

    fn files(&self) -> HostFiles {
        let store = StoreDir::new(&self.state(), &SpaceName::new("demo").unwrap());
        HostFiles::new(Some(self.cache()), store)
    }

    /// Entries in the directory of a Space.
    fn names(&self, space: SpaceId) -> Vec<String> {
        let Ok(entries) = fs::read_dir(self.of(space)) else {
            return Vec::new();
        };
        let mut names: Vec<_> = entries
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }
}

#[test]
fn a_directory_is_created_once_and_closed_to_others() {
    let host = Host::new();
    let files = host.files();
    let (path, created) = files.create(id(1), &ws("main")).unwrap();
    assert!(created);
    assert_eq!(path, host.of(id(1)).join("main"));
    let mut above = path.as_path();
    while above != host.cache() {
        assert_eq!(mode(above), 0o700, "{}", above.display());
        above = above.parent().unwrap();
    }
    // A program can have opened them.
    for dir in [&path, &host.cache().join("kleya")] {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).unwrap();
    }
    fs::write(path.join("kept"), "x").unwrap();
    let again = files.create(id(1), &ws("main")).unwrap();
    assert_eq!(again, (path.clone(), false));
    assert!(path.join("kept").exists());
    assert_eq!(mode(&path), 0o700);
}

#[test]
fn workspaces_and_spaces_of_the_same_name_are_apart() {
    let host = Host::new();
    let files = host.files();
    let one = files.create(id(1), &ws("main")).unwrap().0;
    let other = files.create(id(1), &ws("other")).unwrap().0;
    let elsewhere = host.files().create(id(2), &ws("main")).unwrap().0;
    files.doom(id(1), Some(&ws("main")));
    assert_eq!(files.delete(), vec![]);
    assert!(!one.exists() && other.exists() && elsewhere.exists());
    files.doom(id(1), None);
    assert_eq!(files.delete(), vec![]);
    assert!(!host.of(id(1)).exists() && elsewhere.exists());
    assert!(host.cache().join("kleya/workspaces").exists());
}

#[test]
fn a_new_directory_is_never_one_that_is_about_to_go() {
    let host = Host::new();
    let files = host.files();
    let (path, _) = files.create(id(1), &ws("main")).unwrap();
    fs::write(path.join("old"), "x").unwrap();
    files.doom(id(1), Some(&ws("main")));
    let (again, created) = files.create(id(1), &ws("main")).unwrap();
    assert!(created && again == path && !path.join("old").exists());
    fs::write(path.join("new"), "x").unwrap();
    assert_eq!(host.names(id(1)).len(), 2);
    assert_eq!(files.delete(), vec![]);
    assert_eq!(host.names(id(1)), ["main"]);
    assert!(path.join("new").exists());
}

#[test]
fn a_link_at_any_part_of_the_path_is_refused_and_not_followed() {
    let host = Host::new();
    let space = host.of(id(1));
    let main = space.join("main");
    let parts = [
        host.cache().join("kleya"),
        host.cache().join("kleya/workspaces"),
        space.clone(),
        main.clone(),
    ];
    for part in &parts {
        let outside = tempfile::tempdir().unwrap();
        // What is wanted below the link exists there.
        let below = outside.path().join(main.strip_prefix(part).unwrap());
        fs::create_dir_all(&below).unwrap();
        fs::write(below.join("kept"), "x").unwrap();
        let _ = fs::remove_dir_all(host.cache());
        fs::create_dir_all(part.parent().unwrap()).unwrap();
        symlink(outside.path(), part).unwrap();
        let files = host.files();
        let refused = files.create(id(1), &ws("main")).unwrap_err().to_string();
        assert!(refused.contains("is a link or a file"), "{refused}");
        files.doom(id(1), None);
        files.delete();
        assert!(below.join("kept").exists(), "{}", part.display());
        assert_eq!(part.is_symlink(), *part != main, "{}", part.display());
    }
}

#[test]
fn a_file_or_an_unsafe_directory_for_caches_is_refused() {
    let host = Host::new();
    fs::create_dir(host.cache()).unwrap();
    fs::set_permissions(host.cache(), fs::Permissions::from_mode(0o777)).unwrap();
    let refused = || {
        let created = host.files().create(id(1), &ws("main"));
        created.unwrap_err().to_string()
    };
    assert!(refused().contains("can be changed by every user"));
    fs::set_permissions(host.cache(), fs::Permissions::from_mode(0o1777)).unwrap();
    host.files().create(id(1), &ws("main")).unwrap();
    fs::remove_dir_all(host.cache()).unwrap();
    fs::write(host.cache(), "x").unwrap();
    refused();
    let store = StoreDir::new(&host.state(), &SpaceName::new("demo").unwrap());
    for home in [None, Some(PathBuf::from("relative/cache"))] {
        let files = HostFiles::new(home, store.clone());
        let refused = files.create(id(1), &ws("main")).unwrap_err().to_string();
        assert!(refused.contains("XDG_CACHE_HOME"), "{refused}");
        files.doom(id(1), None);
        assert_eq!(files.delete(), vec![]);
    }
}

/// Its passes would store the packages for everybody who reads that Space.
#[test]
fn a_directory_for_caches_in_a_local_copy_is_refused() {
    let host = Host::new();
    let copy = host.dir.path().canonicalize().unwrap();
    let mark = copy.join(COPY_ID_FILE);
    fs::create_dir(mark.parent().unwrap()).unwrap();
    fs::write(&mark, "1").unwrap();
    let created = host.files().create(id(1), &ws("main"));
    let refused = created.unwrap_err().to_string();
    assert!(refused.contains("inside the local copy"), "{refused}");
    assert_eq!(host.names(id(1)), Vec::<String>::new());
    fs::remove_file(&mark).unwrap();
    host.files().create(id(1), &ws("main")).unwrap();
}

#[test]
fn the_directory_for_caches_may_be_a_link() {
    let host = Host::new();
    let real = host.dir.path().canonicalize().unwrap().join("disk");
    fs::create_dir(&real).unwrap();
    symlink(&real, host.cache()).unwrap();
    let files = host.files();
    let (path, _) = files.create(id(1), &ws("main")).unwrap();
    assert!(path.starts_with(&real));
    files.doom(id(1), None);
    assert_eq!(files.delete(), vec![]);
    assert!(!path.exists());
}

#[test]
fn two_daemons_leave_each_other_alone() {
    let host = Host::new();
    let (first, second) = (host.files(), host.files());
    let (path, _) = first.create(id(1), &ws("main")).unwrap();
    let refused = second.create(id(1), &ws("main")).unwrap_err();
    assert_eq!(refused.kind(), io::ErrorKind::WouldBlock);
    second.doom(id(1), None);
    let left = second.delete();
    assert!(left.len() == 1 && left[0].is_in_use, "{left:?}");
    assert!(path.exists());
    // The next daemon deletes what the first one has let go.
    first.release();
    assert!(path.exists(), "nothing was to be deleted");
    assert_eq!(second.delete(), vec![]);
    assert!(!host.of(id(1)).exists());
}

#[test]
fn a_release_renames_what_is_to_go() {
    let host = Host::new();
    let files = host.files();
    let (path, _) = files.create(id(1), &ws("main")).unwrap();
    fs::write(path.join("old"), "x").unwrap();
    files.doom_known();
    files.release();
    let names = host.names(id(1));
    assert!(names.len() == 1 && names[0].starts_with(".deleted-main-"));
    let next = host.files();
    next.create(id(1), &ws("main")).unwrap();
    assert!(!path.join("old").exists());
    // Both may delete it, and the ended daemon does not wait for the lock.
    drop(next);
    assert_eq!(files.delete(), vec![]);
    assert_eq!(host.names(id(1)), ["main"]);
}

#[test]
fn what_an_earlier_daemon_has_left_is_deleted_unless_it_is_in_use_again() {
    let host = Host::new();
    let deep = host.of(id(1)).join("main/pnpm");
    fs::create_dir_all(&deep).unwrap();
    fs::create_dir_all(host.of(id(1)).join(".deleted-main-00ff/uv")).unwrap();
    let files = host.files();
    files.doom_earlier();
    assert_eq!(files.delete(), vec![], "no record names the Space");
    assert!(deep.exists());
    files.doom(id(1), None);
    let (path, created) = files.create(id(1), &ws("main")).unwrap();
    assert!(created);
    files.doom_earlier();
    assert_eq!(files.delete(), vec![]);
    assert_eq!(host.names(id(1)), ["main"]);
    assert!(path.exists());
}

#[test]
fn a_tree_of_any_depth_and_strange_names_are_deleted() {
    let host = Host::new();
    let files = host.files();
    let (path, _) = files.create(id(1), &ws("main")).unwrap();
    let mut deep = path;
    for _ in 0..3 * HOST_FILES_OPEN_DIRS_MAX {
        deep.push("d");
        fs::create_dir(&deep).unwrap();
    }
    fs::write(host.of(id(1)).join("Not A Workspace"), "x").unwrap();
    files.doom(id(1), None);
    assert_eq!(files.delete(), vec![]);
    assert!(!host.of(id(1)).exists());
}

#[test]
fn a_directory_that_was_removed_by_hand_is_made_again() {
    let host = Host::new();
    let files = host.files();
    files.create(id(1), &ws("main")).unwrap();
    fs::remove_dir_all(host.cache()).unwrap();
    let (path, created) = files.create(id(1), &ws("main")).unwrap();
    assert!(created && path.is_dir());
}

#[test]
fn the_local_store_is_never_among_what_is_deleted() {
    let host = Host::new();
    // The state of the Space lies where its host files would.
    let store = StoreDir::new(&host.of(id(1)), &SpaceName::new("demo").unwrap());
    let place = host.of(id(1)).join("demo");
    fs::create_dir_all(&place).unwrap();
    let files = HostFiles::new(Some(host.cache()), store);
    let refused = files.create(id(1), &ws("main")).unwrap_err().to_string();
    assert!(refused.contains("local store"), "{refused}");
    files.doom(id(1), None);
    assert_eq!(files.delete().len(), 1);
    assert!(place.exists());
}

#[test]
fn a_status_has_the_sizes_of_each_tool() {
    let host = Host::new();
    let files = host.files();
    assert_eq!(files.status(id(1), &mut || true).unwrap(), vec![]);
    let (path, _) = files.create(id(1), &ws("main")).unwrap();
    let (other, _) = files.create(id(1), &ws("other")).unwrap();
    fs::create_dir(path.join("pnpm")).unwrap();
    fs::write(path.join("pnpm/file"), vec![1; 100_000]).unwrap();
    symlink(&path, path.join("uv")).unwrap();
    let shown = files.status(id(1), &mut || true).unwrap();
    assert_eq!(shown.len(), 2);
    assert_eq!(shown[0].path, path.display().to_string());
    assert!(shown[0].complete && !shown[0].left);
    assert_eq!(shown[0].bytes.len(), 1, "a link is not counted");
    assert!(shown[0].bytes[&HostFilesTool::Pnpm] >= 100_000);
    assert_eq!(shown[1].path, other.display().to_string());
    let bound = files.status(id(1), &mut || false).unwrap();
    assert!(!bound[0].complete);
    files.doom(id(1), Some(&ws("main")));
    assert_eq!(files.status(id(1), &mut || true).unwrap().len(), 1);
    assert_eq!(files.status(id(2), &mut || true).unwrap(), vec![]);
}

#[test]
fn what_is_left_is_shown_until_it_is_deleted() {
    let host = Host::new();
    let files = host.files();
    files.create(id(1), &ws("main")).unwrap();
    let left = Left {
        dir: host.of(id(1)),
        names: [
            ".deleted-my-work-00ff".to_owned(),
            ".deleted-odd".to_owned(),
        ]
        .into(),
        why: "busy".into(),
        is_in_use: false,
    };
    locked(&files.left).insert(id(1), left);
    let shown = files.status(id(1), &mut || true).unwrap();
    let left: Vec<_> = shown.iter().filter(|status| status.left).collect();
    assert_eq!(left.len(), 2);
    assert_eq!(left[0].workspace, ws("my-work"));
    assert!(left[0].path.ends_with("/.deleted-my-work-00ff"));
    assert_eq!(files.delete(), vec![]);
    let shown = files.status(id(1), &mut || true).unwrap();
    assert!(shown.iter().all(|status| !status.left));
}

#[test]
fn the_names_of_deleted_directories_lead_back_to_the_workspace() {
    let name = deleted_name("my-work").unwrap();
    assert!(is_deleted(&name));
    let name = name.into_string().unwrap();
    assert_eq!(workspace_of(&name), Some(ws("my-work")));
    assert_ne!(name, deleted_name("my-work").unwrap().to_str().unwrap());
    assert!(WorkspaceName::new(name).is_err(), "no workspace has it");
    assert_eq!(workspace_of("my-work"), Some(ws("my-work")));
    assert_eq!(workspace_of("Not A Workspace"), None);
    let longest = "w".repeat(space_core::limits::WORKSPACE_NAME_BYTES_MAX);
    let bytes = deleted_name(&longest).unwrap().to_bytes().len();
    assert!(bytes <= space_core::limits::FILE_NAME_BYTES_MAX);
}

#[test]
fn an_ended_daemon_keeps_nothing_from_the_next_one() {
    let host = Host::new();
    let (ended, next) = (host.files(), host.files());
    let (path, _) = ended.create(id(1), &ws("main")).unwrap();
    ended.doom_known();
    ended.release();
    // A program goes on. The last deletion finds its directory, which is not for it to delete.
    fs::create_dir(&path).unwrap();
    assert_eq!(ended.delete(), vec![]);
    next.create(id(1), &ws("main")).unwrap();
}

#[test]
fn a_look_at_another_space_does_not_give_up_the_lock() {
    for (used, other) in [(id(1), id(2)), (id(2), id(1))] {
        let host = Host::new();
        let files = host.files();
        files.create(used, &ws("main")).unwrap();
        files.doom(other, None);
        assert_eq!(files.delete(), vec![]);
        assert_eq!(files.status(used, &mut || true).unwrap().len(), 1);
        let refused = host.files().create(used, &ws("main")).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::WouldBlock);
    }
}

#[test]
fn a_store_that_is_moved_there_later_is_not_deleted() {
    let host = Host::new();
    let files = host.files();
    files.create(id(1), &ws("main")).unwrap();
    let place = host.of(id(1)).join("main/demo");
    fs::create_dir(&place).unwrap();
    fs::write(place.join("edits"), "x").unwrap();
    fs::create_dir(host.state()).unwrap();
    symlink(&place, host.state().join("demo")).unwrap();
    files.doom(id(1), None);
    let left = files.delete();
    assert!(place.join("edits").exists());
    assert!(left.len() == 1 && left[0].why.contains("local store"));
    assert!(files.create(id(1), &ws("other")).is_err());
}

#[test]
fn nothing_is_left_where_nothing_was_made() {
    let host = Host::new();
    fs::create_dir(host.cache()).unwrap();
    fs::set_permissions(host.cache(), fs::Permissions::from_mode(0o777)).unwrap();
    let files = host.files();
    files.create(id(1), &ws("main")).unwrap_err();
    files.doom(id(1), None);
    assert_eq!(files.delete(), vec![]);
}

/// The user hears once that the files are not encrypted, also if a first try had no space left.
#[test]
fn a_directory_whose_settings_could_not_be_written_is_new_the_next_time() {
    let host = Host::new();
    let files = host.files();
    let main = ws("main");
    let config = host.of(id(1)).join("main/config");
    fs::create_dir_all(host.of(id(1)).join("main")).unwrap();
    fs::write(&config, "in the way").unwrap();
    files.create(id(1), &main).unwrap_err();
    fs::remove_file(&config).unwrap();
    assert!(files.create(id(1), &main).unwrap().1);
    assert!(!files.create(id(1), &main).unwrap().1);
}
