use super::*;
use std::{os::unix::fs::symlink, time::Duration};

fn repository(root: &Path) -> Option<JjRepository> {
    let workspace = WorkspaceName::new("dev").unwrap();
    repository_of(&Reader::Disk(root), root, &workspace).unwrap()
}

#[test]
fn a_pointer_is_followed_inside_the_space_only() {
    let root = Path::new("/mnt/work");
    for (pointer, path) in [
        ("../../../repo/.jj/repo", Some("repo/.jj/repo")),
        ("../../other/./.jj/repo", Some("ws/other/.jj/repo")),
        ("/mnt/work/repo/.jj/repo", Some("repo/.jj/repo")),
        ("../../..", None),
        ("../../../../x/.jj/repo", None),
        ("../../../../work/repo/.jj/repo", None),
        ("/mnt/works/repo/.jj/repo", None),
        ("/mnt/work/../x/.jj/repo", None),
        ("/mnt/work", None),
        ("/", None),
    ] {
        let found = resolve(root, "ws/dev/.jj", pointer.as_bytes());
        assert_eq!(found.as_deref(), path, "{pointer}");
    }
    assert_eq!(resolve(root, "ws/dev/.jj", b"\xff"), None);
}

#[test]
fn a_repository_is_found_with_its_id() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let jj = root.join("ws/dev/.jj");
    assert_eq!(repository(root), None);
    fs::create_dir_all(&jj).unwrap();
    assert_eq!(repository(root), None);
    fs::write(jj.join("repo"), "../../../repo/.jj/repo").unwrap();
    assert_eq!(repository(root), None, "it is not there yet");
    let shared = root.join("repo/.jj/repo");
    fs::create_dir_all(&shared).unwrap();
    let mut expected = JjRepository {
        path: "repo/.jj/repo".into(),
        config_id: None,
        old_settings: None,
    };
    assert_eq!(repository(root).as_ref(), Some(&expected));
    fs::write(shared.join("config-id"), "ab12").unwrap();
    expected.config_id = Some(b"ab12".to_vec());
    assert_eq!(repository(root).as_ref(), Some(&expected));

    fs::remove_file(jj.join("repo")).unwrap();
    fs::create_dir(jj.join("repo")).unwrap();
    expected = JjRepository {
        path: "ws/dev/.jj/repo".into(),
        config_id: None,
        old_settings: None,
    };
    assert_eq!(repository(root), Some(expected));
    // A link can lead anywhere.
    fs::remove_dir(jj.join("repo")).unwrap();
    symlink(&shared, jj.join("repo")).unwrap();
    assert_eq!(repository(root), None);
}

#[test]
fn a_file_that_is_too_large_is_no_pointer() {
    let dir = tempfile::tempdir().unwrap();
    for (len, is_read) in [
        (JJ_POINTER_BYTES_MAX - 1, true),
        (JJ_POINTER_BYTES_MAX, true),
        (JJ_POINTER_BYTES_MAX + 1, false),
    ] {
        let file = fs::File::create(dir.path().join("file")).unwrap();
        file.set_len(len).unwrap();
        let entry = entry_on_disk(dir.path(), "file").unwrap();
        match entry {
            Some(Entry::File(content)) => assert!(is_read && content.len() as u64 == len),
            Some(Entry::Large) => assert!(!is_read, "{len}"),
            Some(Entry::Dir) | None => panic!("{len}"),
        }
    }
}

#[test]
fn what_cannot_be_looked_at_is_an_error_and_not_missing() {
    let dir = tempfile::tempdir().unwrap();
    assert!(matches!(entry_on_disk(dir.path(), "missing"), Ok(None)));
    // No file system has names of this length.
    let name = "x".repeat(4_096);
    assert!(entry_on_disk(dir.path(), &name).is_err());
}

#[test]
fn the_repository_of_the_space_counts_also_if_no_workspace_uses_it() {
    let (none, shared) = (BTreeSet::new(), BTreeSet::from([SHARED.to_owned()]));
    let own = BTreeSet::from(["ws/a/.jj/repo".to_owned()]);
    assert!(!is_unknown(&none, None) && !is_unknown(&own, None));
    let store = Entry::File(b"git".to_vec());
    assert!(is_unknown(&none, Some(&store)));
    assert!(is_unknown(&own, Some(&store)));
    assert!(!is_unknown(&shared, Some(&store)));
    assert!(!is_unknown(&none, Some(&Entry::Dir)));
}

#[tokio::test(start_paused = true)]
async fn a_repository_is_looked_at_again_when_it_is_another_or_after_a_while() {
    let now = Instant::now();
    let known = |id: Option<&str>, again_at| Known {
        id: id.map(|id| id.as_bytes().to_vec()),
        problem: None,
        hides_commits: false,
        again_at,
    };
    let repository = |path: &str, id: Option<&str>| JjRepository {
        path: path.into(),
        config_id: id.map(|id| id.as_bytes().to_vec()),
        old_settings: None,
    };
    let mut settings = JjSettings::default();
    settings.known.insert("done".into(), known(Some("1"), None));
    let failed = known(None, Some(now + JJ_SETTING_RETRY));
    settings.known.insert("failed".into(), failed);
    assert!(settings.is_done(&repository("done", Some("1"))));
    for other in [("done", Some("2")), ("done", None), ("new", Some("1"))] {
        assert!(!settings.is_done(&repository(other.0, other.1)));
    }
    let failed = repository("failed", None);
    let step = Duration::from_millis(1);
    tokio::time::advance(JJ_SETTING_RETRY.checked_sub(step).unwrap()).await;
    assert!(settings.is_done(&failed));
    tokio::time::advance(step).await;
    assert!(!settings.is_done(&failed));
    let mut with_old = repository("done", Some("1"));
    with_old.old_settings = Some("ws/dev/.jj/workspace-config.toml".into());
    assert!(!settings.is_done(&with_old));
    settings.try_again();
    assert!(!settings.is_done(&repository("done", Some("1"))));
}

#[test]
fn old_settings_are_found_until_jj_has_moved_them() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let (workspace, shared) = (root.join("ws/dev/.jj"), root.join("repo/.jj/repo"));
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&shared).unwrap();
    fs::write(workspace.join("repo"), "../../../repo/.jj/repo").unwrap();
    let old = || repository(root).unwrap().old_settings;
    assert_eq!(old(), None);
    let of_workspace = (&workspace, "workspace-config.toml", "workspace-config-id");
    let of_repository = (&shared, "config.toml", "config-id");
    for ((dir, name, id), below) in [
        (of_workspace, "ws/dev/.jj"),
        (of_repository, "repo/.jj/repo"),
    ] {
        // Settings can be of any size.
        let large = usize::try_from(JJ_POINTER_BYTES_MAX).unwrap() + 1;
        for content in ["a = 1".to_owned(), "#".repeat(large)] {
            fs::write(dir.join(name), content).unwrap();
            assert_eq!(old(), Some(format!("{below}/{name}")));
        }
        fs::write(dir.join(id), "ab12").unwrap();
        assert_eq!(old(), None);
        fs::remove_file(dir.join(id)).unwrap();
        // `jj` leaves a link where they were.
        fs::remove_file(dir.join(name)).unwrap();
        symlink("/nonexistent", dir.join(name)).unwrap();
        assert_eq!(old(), None);
    }
}

#[tokio::test]
async fn only_the_repository_of_the_space_is_asked() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let dev = WorkspaceName::new("dev").unwrap();
    let jj = root.join("ws/dev/.jj");
    let elsewhere = |asked| matches!(asked, Err(Unasked::Elsewhere(_)));
    assert!(elsewhere(may_ask(root, &dev).await.unwrap()));
    fs::create_dir_all(jj.join("repo")).unwrap();
    assert!(elsewhere(may_ask(root, &dev).await.unwrap()));
    fs::remove_dir(jj.join("repo")).unwrap();
    fs::create_dir_all(root.join("repo/.jj/repo")).unwrap();
    fs::write(jj.join("repo"), "../../../repo/.jj/repo").unwrap();
    assert_eq!(may_ask(root, &dev).await.unwrap(), Ok(()));
    fs::write(root.join("repo/.jj/repo/config.toml"), "a = 1").unwrap();
    let asked = may_ask(root, &dev).await.unwrap();
    assert!(matches!(asked, Err(Unasked::OldSettings(why)) if why.contains("config.toml")));
}
