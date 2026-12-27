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
        let read = matches!(entry, Some(Entry::File(content)) if content.len() as u64 == len);
        assert_eq!(read, is_read, "{len}");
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

#[tokio::test(start_paused = true)]
async fn a_repository_is_looked_at_again_when_it_is_another_or_after_a_while() {
    let now = Instant::now();
    let known = |id: Option<&str>, again_at| Known {
        id: id.map(|id| id.as_bytes().to_vec()),
        problem: None,
        again_at,
    };
    let repository = |path: &str, id: Option<&str>| JjRepository {
        path: path.into(),
        config_id: id.map(|id| id.as_bytes().to_vec()),
    };
    let mut settings = JjSettings::default();
    settings.0.insert("done".into(), known(Some("1"), None));
    let failed = known(None, Some(now + JJ_SETTING_RETRY));
    settings.0.insert("failed".into(), failed);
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
    settings.try_again();
    assert!(settings.is_done(&repository("done", Some("1"))));
    assert!(!settings.0.contains_key("failed"));
}
