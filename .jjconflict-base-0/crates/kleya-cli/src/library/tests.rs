use super::*;
use crate::exit_code::code_for;
use node_core::library::limits::{LIBRARY_ENTRIES_MAX, LIBRARY_FILES_MAX};
use std::{
    fs::{self, Permissions},
    os::unix::{fs::symlink, fs::PermissionsExt as _, net::UnixListener},
    path::Path,
};
use tempfile::TempDir;

const MANIFEST: &str = "version = 1\nname = \"team\"\n[skills.s]\npath = \"s\"\n";
const SKILL: &str = "---\nname: review\ndescription: d\n---\n";

fn write(root: &Path, path: &str, text: &str) {
    let path = root.join(path);
    let parent = path.parent().unwrap();
    fs::create_dir_all(parent).unwrap();
    fs::write(&path, text).unwrap();
    fs::set_permissions(&path, Permissions::from_mode(0o600)).unwrap();
    // The umask of the test must not matter.
    for directory in parent.ancestors().take_while(|at| at.starts_with(root)) {
        fs::set_permissions(directory, Permissions::from_mode(0o700)).unwrap();
    }
}

fn library() -> TempDir {
    let root = tempfile::tempdir().unwrap();
    write(root.path(), "library.toml", MANIFEST);
    write(root.path(), "s/SKILL.md", SKILL);
    root
}

fn check(root: &Path) -> Result<(Library, Vec<Note>)> {
    load(&format!("{}/", root.display()))
}

/// The reason why a Library is refused, which must end `kleya` with code 2.
fn refused(root: &Path) -> String {
    let error = check(root).unwrap_err();
    assert_eq!(code_for(&error), 2, "{error}");
    error.to_string()
}

#[test]
fn a_directory_is_read_with_its_modes() {
    let root = library();
    write(root.path(), "s/run.sh", "x");
    fs::set_permissions(root.path().join("s/run.sh"), Permissions::from_mode(0o755)).unwrap();
    let (library, _) = check(root.path()).unwrap();
    let files: Vec<_> = library.index().files.iter().collect();
    assert_eq!(files.len(), 2);
    let program = library.index().file("skills/review/run.sh").unwrap();
    assert!(program.executable && !files[0].executable);
    // Files that the manifest does not name are not read.
    write(root.path(), "other/x", "y");
    symlink("/etc", root.path().join("other/link")).unwrap();
    let digest = library.digest().clone();
    assert_eq!(*check(root.path()).unwrap().0.digest(), digest);
}

#[test]
fn links_are_followed_only_to_the_library() {
    let root = library();
    let outside = tempfile::tempdir().unwrap();
    write(outside.path(), "SKILL.md", SKILL);
    let link = outside.path().join("link");
    symlink(root.path(), &link).unwrap();
    check(&link).unwrap();

    symlink("/etc/passwd", root.path().join("s/a")).unwrap();
    assert!(refused(root.path()).contains("'s/a' is a symlink"));
    fs::remove_dir_all(root.path().join("s")).unwrap();
    symlink(outside.path(), root.path().join("s")).unwrap();
    assert!(refused(root.path()).contains("'s' is not a directory"));
    fs::remove_file(root.path().join("library.toml")).unwrap();
    symlink("/etc/passwd", root.path().join("library.toml")).unwrap();
    assert!(refused(root.path()).contains("not a regular file"));
}

#[test]
fn special_files_are_refused_and_not_opened() {
    let root = library();
    let _socket = UnixListener::bind(root.path().join("s/socket")).unwrap();
    assert!(refused(root.path()).contains("special file"));
    fs::remove_file(root.path().join("s/socket")).unwrap();
    // Opening a pipe without a writer would block.
    let made = std::process::Command::new("mkfifo")
        .arg(root.path().join("s/pipe"))
        .status();
    assert!(made.unwrap().success());
    assert!(refused(root.path()).contains("special file"));
}

#[test]
fn nobody_else_can_change_what_is_read() {
    let root = library();
    for path in ["", "library.toml", "s", "s/SKILL.md"] {
        let path = root.path().join(path);
        let before = fs::metadata(&path).unwrap().permissions();
        for bits in [0o020, 0o002] {
            let mode = Permissions::from_mode(before.mode() | bits);
            fs::set_permissions(&path, mode).unwrap();
            let reason = refused(root.path());
            assert!(reason.contains("chmod go-w"), "{reason}");
        }
        fs::set_permissions(&path, Permissions::from_mode(before.mode() | 0o044)).unwrap();
        check(root.path()).unwrap();
    }
}

#[test]
fn files_of_git_and_finder_are_left_out_first() {
    let root = library();
    let digest = check(root.path()).unwrap().0.digest().clone();
    write(root.path(), "s/x/.DS_Store", "");
    write(root.path(), "s/.git", "gitdir: elsewhere");
    fs::remove_dir_all(root.path().join("s/x")).unwrap();
    symlink("/etc", root.path().join("s/.DS_Store")).unwrap();
    assert_eq!(*check(root.path()).unwrap().0.digest(), digest);
    write(root.path(), "s/.gitignore", "");
    assert!(refused(root.path()).contains("'.gitignore'"));
}

#[test]
fn names_of_files_are_ascii() {
    let root = library();
    for name in ["ä", "a\\b", "a\nb"] {
        write(root.path(), &format!("s/{name}"), "");
        refused(root.path());
        fs::remove_file(root.path().join("s").join(name)).unwrap();
    }
    check(root.path()).unwrap();
}

#[test]
fn files_and_entries_are_bounded() {
    let root = library();
    let fill = |directory: &str, from: usize, to: usize| {
        write(root.path(), &format!("{directory}/x"), "");
        for at in from..to {
            fs::write(root.path().join(format!("{directory}/{at}")), "").unwrap();
        }
    };
    // With `SKILL.md` and `x`.
    fill("s", 0, LIBRARY_FILES_MAX - 3);
    check(root.path()).unwrap();
    fill("s", LIBRARY_FILES_MAX - 3, LIBRARY_FILES_MAX - 2);
    check(root.path()).unwrap();
    fill("s", LIBRARY_FILES_MAX - 2, LIBRARY_FILES_MAX - 1);
    assert!(refused(root.path()).contains("more than 4096 files"));

    fs::remove_dir_all(root.path().join("s")).unwrap();
    write(root.path(), "s/SKILL.md", SKILL);
    // Empty directories are entries as well, and files would reach their own limit first.
    for at in 0..LIBRARY_ENTRIES_MAX - 2 {
        fs::create_dir(root.path().join(format!("s/{at}"))).unwrap();
    }
    check(root.path()).unwrap();
    fs::create_dir(root.path().join("s/last")).unwrap();
    check(root.path()).unwrap();
    fs::create_dir(root.path().join("s/more")).unwrap();
    assert!(refused(root.path()).contains("more than 16384"));
}

#[test]
fn a_huge_file_is_not_read_to_its_end() {
    let root = library();
    let huge = fs::File::create(root.path().join("s/huge")).unwrap();
    huge.set_permissions(Permissions::from_mode(0o600)).unwrap();
    huge.set_len(1 << 40).unwrap();
    assert!(refused(root.path()).contains("more than 16777216 bytes"));
}

#[test]
fn the_manifest_is_bounded() {
    let root = library();
    for (length, good) in [(262_143, true), (262_144, true), (262_145, false)] {
        let text = format!("{MANIFEST}#{}", "x".repeat(length - MANIFEST.len() - 1));
        write(root.path(), "library.toml", &text);
        assert_eq!(check(root.path()).is_ok(), good, "{length}");
    }
}

#[test]
fn an_error_in_the_manifest_names_its_line_and_no_value() {
    let root = library();
    for (line, shown) in [
        ("x = 1", "line 5"),
        ("path = \"t\"", "line 5"),
        ("[mcp.a]\ncommand = \"a\"\nenv = \"hunter2\"", "line"),
        ("[mcp.a]\ncommand = \"a\"\nfloating = \"hunter2\"", "line"),
        ("harnesses = [\"hunter2\"]\n[", "line"),
        ("[mcp.a]\nurl = \"https://a\"\nbearer = \"hunter2\"", "line"),
        ("[mcp.a]\nurl = \"https://a\"\nbearer = hunter2", "line"),
        ("[mcp.a]\nurl = \"https://a\"\nbearer = \"hunter2", "line"),
        (
            "[mcp.a]\ncommand = \"a\"\nharnesses = [\"hunter2\"]",
            "line",
        ),
        ("[mcp.a]\ncommand = \"a\"\nharnesses = \"hunter2\"", "line"),
        (
            "[mcp.a]\nurl = \"https://a\"\nheaders = { Cookie = \"hunter2\" }",
            "Cookie",
        ),
        ("[mcp.a]\nurl = \"https://hunter2@a\"", "user name"),
        (
            "[mcp.a]\ncommand = \"a\"\nenv = { A_TOKEN = \"hunter2\" }",
            "A_TOKEN",
        ),
    ] {
        write(root.path(), "library.toml", &format!("{MANIFEST}{line}\n"));
        let reason = refused(root.path());
        assert!(reason.contains(shown), "{line}: {reason}");
        assert!(!reason.contains("hunter2"), "{reason}");
    }
    fs::write(root.path().join("library.toml"), b"\xff").unwrap();
    assert!(refused(root.path()).contains("UTF-8"));
}

#[test]
fn what_is_missing_is_named() {
    let root = library();
    fs::remove_dir_all(root.path().join("s")).unwrap();
    assert!(refused(root.path()).contains("the Library has no 's'"));
    fs::remove_file(root.path().join("library.toml")).unwrap();
    assert!(refused(root.path()).contains("no 'library.toml'"));
    assert!(refused(&root.path().join("none")).contains("there is no Library"));
    write(root.path(), "file", "");
    let file = load(&root.path().join("file").display().to_string()).unwrap_err();
    assert!(code_for(&file) == 2 && file.to_string().contains("not a directory"));
    assert!(refused(&root.path().join("file")).contains("not a directory"));
}

#[test]
fn a_name_means_a_directory_of_the_operator() {
    let (path, name) = locate("team").unwrap();
    assert!(path.is_absolute() && path.ends_with(".config/kleya/libraries/team"));
    assert_eq!(name.unwrap().as_str(), "team");
    let (path, name) = locate("./team").unwrap();
    assert!(path == Path::new("./team") && name.is_none());
    for bad in ["", "Team", ".", "..", "kleya-library", "a\u{1b}[2J"] {
        assert_eq!(code_for(&locate(bad).unwrap_err()), 2);
    }
}

#[test]
fn the_json_says_what_a_library_contains() {
    let root = library();
    let server = "[mcp.docs]\nurl = \"https://a\"\nharnesses = [\"codex\"]\n\
                  bearer = { credential = \"docs\" }\n";
    write(root.path(), "library.toml", &format!("{MANIFEST}{server}"));
    let (library, notes) = check(root.path()).unwrap();
    let data = serde_json::to_value(show::LibraryCheck::new(&library, notes).unwrap()).unwrap();
    assert_eq!(data["name"], "team");
    assert_eq!(data["digest"], library.digest().as_str());
    assert_eq!(data["size"], library.bundle().len());
    assert_eq!(data["skills"], serde_json::json!(["review"]));
    assert_eq!(
        data["servers"]["docs"]["bearer"],
        serde_json::json!({ "credential": "docs" })
    );
    assert_eq!(
        data["servers"]["docs"]["harnesses"],
        serde_json::json!(["codex"])
    );
    assert_eq!(data["notes"][0]["item"], "~/.agents/skills");
}

#[test]
fn a_manifest_cannot_exhaust_the_stack() {
    let root = library();
    for text in [
        format!("x = {}", "[".repeat(200_000)),
        format!("x = {}", "{a=".repeat(60_000)),
        format!("{}a = 1", "a.".repeat(120_000)),
        format!("[{}a]", "a.".repeat(120_000)),
        format!("[mcp.a.env]\nA = {{ {}a = 1 }}", "a.".repeat(100_000)),
    ] {
        write(root.path(), "library.toml", &format!("{MANIFEST}{text}\n"));
        refused(root.path());
    }
}
