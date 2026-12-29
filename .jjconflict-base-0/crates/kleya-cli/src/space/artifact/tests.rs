use super::*;
use std::os::{
    fd::OwnedFd,
    unix::fs::{symlink, PermissionsExt as _},
};

/// A directory for the artifacts, and one for everything else.
struct Dirs {
    tmp: tempfile::TempDir,
}

impl Dirs {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir(tmp.path().join("artifacts")).unwrap();
        fs::create_dir(tmp.path().join("home")).unwrap();
        Self { tmp }
    }

    fn artifacts(&self) -> PathBuf {
        self.tmp.path().join("artifacts")
    }

    fn home(&self, name: &str) -> PathBuf {
        self.tmp.path().join("home").join(name)
    }

    fn source(&self, content: &[u8]) -> PathBuf {
        let path = self.home("source");
        fs::write(&path, content).unwrap();
        path
    }

    fn publish(&self, source: &Path, key: &str) -> Result<Copied> {
        publish(&self.artifacts(), source, key, &CancellationToken::new())
    }

    fn get(&self, key: &str, dest: &Path) -> Result<Copied> {
        get(&self.artifacts(), key, dest, &CancellationToken::new())
    }
}

/// Every path below `dir`, without that of `dir`.
fn paths(dir: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut waiting = vec![dir.to_owned()];
    while let Some(at) = waiting.pop() {
        for entry in fs::read_dir(at).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            found.push(path.strip_prefix(dir).unwrap().display().to_string());
            if entry.file_type().unwrap().is_dir() {
                waiting.push(path);
            }
        }
    }
    found.sort_unstable();
    found
}

#[test]
fn a_published_file_is_a_whole_copy_at_its_key() {
    let dirs = Dirs::new();
    for len in [
        0,
        1,
        STREAM_COPY_BUF_BYTES - 1,
        STREAM_COPY_BUF_BYTES,
        STREAM_COPY_BUF_BYTES + 1,
    ] {
        let content: Vec<u8> = (0..251).cycle().take(len).collect();
        let source = dirs.source(&content);
        fs::set_permissions(&source, fs::Permissions::from_mode(0o750)).unwrap();
        // The second time replaces the first one.
        for _ in 0..2 {
            let published = dirs.publish(&source, "ci/pr 42/\u{fc}\nx");
            assert_eq!(published.unwrap(), Copied::Whole);
        }
        let stored = dirs.artifacts().join("ci/pr 42/\u{fc}\nx");
        assert_eq!(fs::read(&stored).unwrap(), content);
        let mode = stored.metadata().unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o750);
        let all = ["ci", "ci/pr 42", "ci/pr 42/\u{fc}\nx"];
        assert_eq!(paths(&dirs.artifacts()), all);
    }
}

#[test]
fn a_file_that_cannot_be_published_leaves_nothing() {
    let dirs = Dirs::new();
    let source = dirs.source(b"new");
    fs::create_dir(dirs.artifacts().join("dir")).unwrap();
    fs::write(dirs.artifacts().join("file"), b"old").unwrap();
    let before = paths(&dirs.artifacts());
    let refused = dirs.publish(&source, "file/below");
    assert!(matches!(refused, Err(Error::Io(_))), "{refused:?}");
    let refused = dirs.publish(&source, "dir");
    assert!(
        matches!(refused, Err(Error::ConfigInvalid { .. })),
        "{refused:?}"
    );
    // Also if it is created after the check.
    let staged = dirs.home("staged");
    fs::write(&staged, b"new").unwrap();
    let root = Root::new(&dirs.artifacts()).unwrap();
    assert!(matches!(root.rename_to(&staged, "dir"), Err(Error::Io(_))));
    assert_eq!(paths(&dirs.artifacts()), before);
    let missing = dirs.publish(&dirs.home("missing"), "x").unwrap_err();
    assert!(missing.to_string().contains("home/missing"), "{missing}");
    let home = dirs.tmp.path().join("home");
    let refused = dirs.publish(&home, "x");
    assert!(matches!(refused, Err(Error::ConfigInvalid { .. })));
    assert_eq!(paths(&dirs.artifacts()), before);
    assert_eq!(fs::read(dirs.artifacts().join("file")).unwrap(), b"old");
}

#[test]
fn an_interrupt_leaves_what_was_there() {
    let dirs = Dirs::new();
    let source = dirs.source(b"new");
    fs::write(dirs.artifacts().join("key"), b"old").unwrap();
    let cancel = CancellationToken::new();
    cancel.cancel();
    let published = publish(&dirs.artifacts(), &source, "key", &cancel);
    assert_eq!(published.unwrap(), Copied::Interrupted);
    let fetched = get(&dirs.artifacts(), "key", &source, &cancel);
    assert_eq!(fetched.unwrap(), Copied::Interrupted);
    assert_eq!(paths(&dirs.artifacts()), ["key"]);
    assert_eq!(paths(&dirs.tmp.path().join("home")), ["source"]);
    assert_eq!(fs::read(dirs.artifacts().join("key")).unwrap(), b"old");
    assert_eq!(fs::read(&source).unwrap(), b"new");
}

#[test]
fn a_symbolic_link_leads_nowhere_else() {
    let dirs = Dirs::new();
    let source = dirs.source(b"secret");
    let home = dirs.tmp.path().join("home");
    symlink(&home, dirs.artifacts().join("out")).unwrap();
    symlink(dirs.home("new"), dirs.artifacts().join("dangling")).unwrap();
    for key in ["out/x", "out/new/x", "dangling/x"] {
        assert!(dirs.publish(&source, key).is_err(), "{key}");
    }
    let dest = dirs.home("dest");
    for key in ["out/source", "out"] {
        let refused = dirs.get(key, &dest);
        assert!(matches!(refused, Err(Error::ConfigInvalid { .. })), "{key}");
    }
    assert_eq!(paths(&home), ["source"]);
    // A link that is itself the key is replaced, and its target is not written.
    fs::remove_file(dirs.artifacts().join("out")).unwrap();
    symlink(&source, dirs.artifacts().join("out")).unwrap();
    let other = dirs.home("other");
    fs::write(&other, b"content").unwrap();
    dirs.publish(&other, "out").unwrap();
    assert_eq!(fs::read(&source).unwrap(), b"secret");
    assert_eq!(fs::read(dirs.artifacts().join("out")).unwrap(), b"content");
}

#[test]
fn a_file_that_changes_while_it_is_copied_is_not_published() {
    let dirs = Dirs::new();
    fs::write(dirs.artifacts().join("key"), b"old").unwrap();
    let source = dirs.source(b"new");
    let (dir, cancel) = (dirs.artifacts(), CancellationToken::new());
    let writer = File::options().write(true).open(&source).unwrap();
    writer.set_modified(SystemTime::UNIX_EPOCH).unwrap();
    for change in [
        |file: &File| file.set_len(200),
        |file: &File| file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_nanos(1_000)),
    ] {
        let from = Source::open(&source).unwrap();
        change(&writer).unwrap();
        let refused = stage(from, &dir, STAGED_ARTIFACT_PREFIX, &cancel);
        let text = refused.err().unwrap().to_string();
        assert!(text.contains("source': it has changed meanwhile"), "{text}");
        assert_eq!(paths(&dir), ["key"]);
    }
    dirs.publish(&source, "key").unwrap();
    assert_eq!(fs::read(dir.join("key")).unwrap().len(), 200);
}

#[test]
fn a_pipe_is_not_published_or_waited_for() {
    let dirs = Dirs::new();
    let pipe = dirs.home("pipe");
    let made = std::process::Command::new("mkfifo").arg(&pipe).status();
    assert!(made.unwrap().success());
    let refused = dirs.publish(&pipe, "key");
    assert!(matches!(refused, Err(Error::ConfigInvalid { .. })));
    // Nor if it takes the place of the file after the check.
    let refused = Source::new(open_at_once(&pipe).unwrap(), &pipe);
    assert!(matches!(refused, Err(Error::ConfigInvalid { .. })));
    fs::rename(&pipe, dirs.artifacts().join("pipe")).unwrap();
    let refused = dirs.get("pipe", &dirs.home("dest"));
    assert!(matches!(refused, Err(Error::ConfigInvalid { .. })));
    assert_eq!(paths(&dirs.artifacts()), ["pipe"]);
}

#[test]
fn only_old_files_of_publish_are_removed() {
    let dirs = Dirs::new();
    let now = SystemTime::now();
    let limit = Duration::from_secs(ARTIFACT_STAGED_AGE_MAX_SECONDS);
    let second = Duration::from_secs(1);
    let staged = |name: &str| format!("{STAGED_ARTIFACT_PREFIX}{name}");
    let mut files = Vec::new();
    for (name, written) in [
        (staged("Older1"), now - limit - second),
        (staged("Old001"), now - limit),
        (staged("Recent"), now - limit + second),
        (staged("Later1"), now + limit),
        // What programs have named so.
        ("direct".to_owned(), now - limit - limit),
        (staged("notes"), now - limit - limit),
        (staged("a.file"), now - limit - limit),
        (staged("backups"), now - limit - limit),
    ] {
        let file = File::create(dirs.artifacts().join(name)).unwrap();
        file.set_modified(written).unwrap();
        files.push(file);
    }
    fs::create_dir(dirs.artifacts().join(staged("folder"))).unwrap();
    remove_abandoned(&dirs.artifacts(), now + second);
    let left = [
        staged("Later1"),
        staged("a.file"),
        staged("backups"),
        staged("folder"),
        staged("notes"),
        "direct".to_owned(),
    ];
    assert_eq!(paths(&dirs.artifacts()), left);
}

#[test]
fn a_file_that_goes_on_being_published_is_never_removed() {
    let dirs = Dirs::new();
    let staged = Staged::new(&dirs.artifacts(), STAGED_ARTIFACT_PREFIX).unwrap();
    staged.file.set_modified(SystemTime::UNIX_EPOCH).unwrap();
    // The other publisher waits for its source for more than a day.
    dirs.publish(&dirs.source(b"other"), "other").unwrap();
    assert!(staged.path.exists());
    let root = Root::new(&dirs.artifacts()).unwrap();
    root.rename_to(&staged.path, "key").unwrap();
    staged.keep().unwrap();
    assert_eq!(paths(&dirs.artifacts()), ["key", "other"]);

    let killed = Staged::new(&dirs.artifacts(), STAGED_ARTIFACT_PREFIX).unwrap();
    killed.file.set_modified(SystemTime::UNIX_EPOCH).unwrap();
    killed.keep().unwrap();
    assert_eq!(paths(&dirs.artifacts()).len(), 3);
    dirs.publish(&dirs.source(b"other"), "other").unwrap();
    assert_eq!(paths(&dirs.artifacts()), ["key", "other"]);
}

#[test]
fn many_writers_of_one_key_leave_one_whole_file() {
    let dirs = Dirs::new();
    std::thread::scope(|scope| {
        for writer in 0..8_u8 {
            let dirs = &dirs;
            scope.spawn(move || {
                let source = dirs.home(&format!("source-{writer}"));
                fs::write(&source, vec![writer; 3 * STREAM_COPY_BUF_BYTES]).unwrap();
                for _ in 0..10 {
                    dirs.publish(&source, "a/b/c").unwrap();
                    let found = fs::read(dirs.artifacts().join("a/b/c")).unwrap();
                    assert_eq!(found.len(), 3 * STREAM_COPY_BUF_BYTES);
                    assert!(found.iter().all(|byte| *byte == found[0]));
                }
            });
        }
    });
    assert_eq!(paths(&dirs.artifacts()), ["a", "a/b", "a/b/c"]);
}

#[test]
fn get_replaces_a_file_as_a_whole_and_keeps_a_link() {
    let dirs = Dirs::new();
    dirs.publish(&dirs.source(b"content"), ".x/y").unwrap();
    let (dest, link) = (dirs.home("dest"), dirs.home("link"));
    dirs.get(".x/y", &dest).unwrap();
    fs::write(&dest, b"longer than that").unwrap();
    symlink(&dest, &link).unwrap();
    dirs.get(".x/y", &link).unwrap();
    assert_eq!(fs::read(&dest).unwrap(), b"content");
    assert!(link.symlink_metadata().unwrap().is_symlink());
    dirs.get(".x/y", Path::new("/dev/null")).unwrap();
    assert!(!fs::metadata("/dev/null").unwrap().is_file());

    let dir = dirs.tmp.path().join("home");
    let refused = dirs.get(".x/y", &dir);
    assert!(matches!(refused, Err(Error::ConfigInvalid { .. })));
    assert!(matches!(dirs.get("missing", &dest), Err(Error::Io(_))));
    let refused = dirs.get(".x", &dest);
    assert!(matches!(refused, Err(Error::ConfigInvalid { .. })));
    assert_eq!(fs::read(&dest).unwrap(), b"content");
    assert_eq!(paths(&dir), ["dest", "link", "source"]);
}

#[test]
fn a_file_that_is_stored_in_parts_is_copied_whole() {
    let dirs = Dirs::new();
    for len in [
        ARTIFACT_UNSTORED_BYTES_MAX - 1,
        ARTIFACT_UNSTORED_BYTES_MAX,
        2 * ARTIFACT_UNSTORED_BYTES_MAX + 1,
    ] {
        let source = dirs.source(b"start");
        let file = File::options().write(true).open(&source).unwrap();
        file.set_len(len).unwrap();
        dirs.publish(&source, "big").unwrap();
        let stored = dirs.artifacts().join("big");
        assert_eq!(stored.metadata().unwrap().len(), len);
        assert!(fs::read(&stored).unwrap() == fs::read(&source).unwrap());
    }
    // A pipe takes as much, although it cannot store it.
    let (mut reader, writer) = io::pipe().unwrap();
    let source = dirs.home("source");
    let copied = std::thread::spawn(move || {
        let (mut from, mut to) = (
            Source::open(&source).unwrap(),
            File::from(OwnedFd::from(writer)),
        );
        let cancel = CancellationToken::new();
        copy(&mut from, &mut to, &cancel, &source)
    });
    let received = io::copy(&mut reader, &mut io::sink()).unwrap();
    assert_eq!(copied.join().unwrap().unwrap(), Some(received));
    assert_eq!(received, 2 * ARTIFACT_UNSTORED_BYTES_MAX + 1);
}

#[test]
fn a_file_is_its_own_key_if_none_is_given() {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt as _};
    assert_eq!(name_of(Path::new("dist/kleya.tar")).unwrap(), "kleya.tar");
    for path in [
        Path::new(".."),
        Path::new("/"),
        Path::new(OsStr::from_bytes(b"\xff")),
    ] {
        assert!(matches!(name_of(path), Err(Error::ConfigInvalid { .. })));
    }
}
