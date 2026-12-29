use super::*;
use std::{ffi::OsStr, sync::Arc};

const NO_PATHS: [PathBuf; 0] = [];
const KEY: &str = "ssh-ed25519 AAAA";

fn signing() -> Signing {
    Signing {
        key: KEY.into(),
        program: "/opt/a \"b\"\\c/kleya".into(),
        allowed_signers: Some("/mnt/repo/.git/kleya-space/allowed_signers".into()),
    }
}

fn of_git(settings: &[(&str, &str)]) -> BTreeMap<String, String> {
    let numbered = settings.iter().enumerate().flat_map(|(at, (key, value))| {
        [
            (format!("GIT_CONFIG_KEY_{at}"), (*key).to_owned()),
            (format!("GIT_CONFIG_VALUE_{at}"), (*value).to_owned()),
        ]
    });
    numbered.collect()
}

#[test]
fn the_settings_of_git_are_found_wherever_they_stand() {
    let program = signing().program;
    let signers = signing().allowed_signers.unwrap();
    let all = [
        ("gpg.format", "ssh"),
        ("gpg.ssh.allowedSignersFile", signers.as_str()),
        ("gpg.ssh.program", program.as_str()),
        ("user.signingkey", "key::ssh-ed25519 AAAA"),
    ];
    assert_eq!(Signing::of(&of_git(&all)), Some(signing()));
    let without_signers = Signing {
        allowed_signers: None,
        ..signing()
    };
    let some = [all[0], all[2], all[3]];
    assert_eq!(Signing::of(&of_git(&some)), Some(without_signers));
    for missing in [&all[..3], &[all[0], all[3]], &[]] {
        assert_eq!(Signing::of(&of_git(missing)), None);
    }
}

#[test]
fn the_file_has_the_settings_that_the_version_knows() {
    for (version, at_push) in [
        ((0, 39, 0), AtPush::Switch),
        ((0, 47, 0), AtPush::Switch),
        ((0, 47, 1), AtPush::Revset),
        ((1, 0, 0), AtPush::Revset),
    ] {
        assert_eq!(AtPush::of(version), at_push, "{version:?}");
    }
    assert_ne!(AtPush::Revset.dir(), AtPush::Switch.dir());
    for at_push in [AtPush::Revset, AtPush::Switch] {
        let file: toml::Table = signing().file(at_push).parse().unwrap();
        let (sign, git) = (&file["signing"], &file["git"]);
        assert_eq!(sign["behavior"].as_str(), Some("drop"));
        assert_eq!(sign["backend"].as_str(), Some("ssh"));
        assert_eq!(sign["key"].as_str(), Some(KEY));
        let ssh = &sign["backends"]["ssh"];
        assert_eq!(ssh["program"].as_str(), Some(signing().program.as_str()));
        assert_eq!(
            ssh["allowed-signers"].as_str(),
            signing().allowed_signers.as_deref()
        );
        assert_eq!(git["abandon-unreachable-commits"].as_bool(), Some(false));
        let is_revset = at_push == AtPush::Revset;
        assert_eq!(git.get("sign-on-push").is_none(), is_revset);
        assert_eq!(file.contains_key("revsets"), is_revset);
    }
}

#[test]
fn only_a_supported_version_is_used() {
    for (printed, version) in [
        ("jj 0.38.9\n", None),
        ("jj 0.39.0-ab12\n", Some((0, 39, 0))),
        ("jj 0.39.1\n", Some((0, 39, 1))),
        ("something else", None),
    ] {
        let found = supported(printed);
        if version.is_none() {
            let reason = found.as_ref().unwrap_err().to_string();
            assert!(reason.contains(printed.trim()), "{reason}");
            assert!(reason.contains("0.39.0 or newer"), "{reason}");
        }
        assert_eq!(found.ok(), version, "{printed}");
    }
}

#[test]
fn the_paths_of_the_caller_stay_and_those_of_an_outer_exec_go() {
    let dir = Path::new("/run/kleya/jj");
    for (set, callers, is_nested) in [
        ("", &[][..], false),
        ("/a:own.toml:", &["/a", "own.toml"], false),
        ("/run/kleya/jjx", &["/run/kleya/jjx"], false),
        ("/a:/run/kleya/jj/work/main/revset", &["/a"], true),
        // The caller of the outer one had chosen that `jj` reads no settings.
        ("/run/kleya/jj/work/main/revset", &[], true),
    ] {
        let callers = callers.iter().map(PathBuf::from).collect();
        assert_eq!(callers_paths(set, dir), (callers, is_nested), "{set:?}");
    }
}

#[test]
fn nothing_of_an_outer_exec_stays_if_the_inner_one_does_not_sign() {
    let given = |callers: &[&str]| {
        let mut program = Command::new("true");
        let callers: Vec<_> = callers.iter().map(PathBuf::from).collect();
        take_back(&mut program, &callers);
        let mut variables = program.as_std().get_envs();
        let (name, value) = variables.next().unwrap();
        assert_eq!((name, variables.count()), (OsStr::new(JJ_CONFIG), 0));
        value.map(OsStr::to_owned)
    };
    assert_eq!(given(&[]), Some("".into()));
    assert_eq!(given(&["/a", "own.toml"]), Some("/a:own.toml".into()));
    // No list can have it.
    assert_eq!(given(&["/a:b"]), None);
}

#[test]
fn the_first_file_and_the_last_word_are_those_of_the_user() {
    let paths = |paths: &[&str]| paths.iter().map(PathBuf::from).collect::<Vec<_>>();
    let (system, users) = (
        paths(&["/etc/jj/conf.d"]),
        paths(&["/u/a.toml", "/u/conf.d"]),
    );
    assert_eq!(around(Vec::new(), users.clone()), users);
    let all = [
        "/u/a.toml",
        "/u/conf.d",
        "/etc/jj/conf.d",
        "/u/a.toml",
        "/u/conf.d",
    ];
    assert_eq!(around(system, users), paths(&all));
}

#[test]
fn only_root_gets_a_settings_file_and_one_that_exists_stays() {
    let home = tempfile::tempdir().unwrap();
    let file = home.path().join("jj/config.toml");
    let users = [file.clone(), home.path().join("jj/conf.d")];
    make_file_of_root(false, &users);
    assert!(!home.path().join("jj").exists());
    make_file_of_root(true, &users);
    assert_eq!(fs::read_to_string(&file).unwrap(), "");
    assert!(!users[1].exists());
    fs::write(&file, "own = 1").unwrap();
    make_file_of_root(true, &users);
    assert_eq!(fs::read_to_string(&file).unwrap(), "own = 1");
    make_file_of_root(true, &NO_PATHS);
}

#[test]
fn settings_of_the_system_are_added_for_a_jj_that_reads_them() {
    let dir = tempfile::tempdir().unwrap();
    let system = |version| system_paths(version, dir.path());
    assert_eq!(system((0, 48, 0)), NO_PATHS);
    let conf_d = dir.path().join("conf.d");
    fs::create_dir(&conf_d).unwrap();
    assert_eq!(system((0, 48, 0)), std::slice::from_ref(&conf_d));
    let config = dir.path().join("config.toml");
    fs::write(&config, "").unwrap();
    assert_eq!(system((0, 43, 0)), [config, conf_d]);
    assert_eq!(system((0, 42, 9)), NO_PATHS);
}

#[test]
fn each_line_that_jj_prints_is_a_path() {
    assert_eq!(printed_paths(b""), NO_PATHS);
    let paths = printed_paths(b"/a b/config.toml\n/x\xff\n");
    assert_eq!(paths[0], Path::new("/a b/config.toml"));
    assert_eq!(paths[1].as_os_str(), OsString::from_vec(b"/x\xff".to_vec()));
    assert_eq!(paths.len(), 2);
}

fn names(dir: &Path) -> Vec<OsString> {
    let entries = fs::read_dir(dir).unwrap();
    entries.map(|entry| entry.unwrap().file_name()).collect()
}

#[test]
fn the_directory_has_one_file_that_only_kleya_replaces() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join("jj/work/main/revset");
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    let check = |text: &str| {
        assert_eq!(fs::read_to_string(dir.join(FILE)).unwrap(), text);
        assert_eq!(names(&dir), [OsStr::new(FILE)]);
        assert_eq!((mode(&dir), mode(&dir.join(FILE))), (0o500, 0o400));
    };
    for text in ["one", "one", "two"] {
        write(&dir, text).unwrap();
        check(text);
    }
    // What an `exec` that was killed can leave.
    fs::set_permissions(&dir, Permissions::from_mode(0o700)).unwrap();
    fs::write(dir.join(UNFINISHED), "tw").unwrap();
    write(&dir, "two").unwrap();
    check("two");
    // Something else in its place is a failure, and nothing is written there.
    let taken = home.path().join("jj/work/main/switch");
    fs::write(&taken, "a file").unwrap();
    assert!(write(&taken, "one").is_err());
    fs::set_permissions(&dir, Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn a_reader_never_sees_half_of_the_file_while_several_write() {
    let home = tempfile::tempdir().unwrap();
    let dir = Arc::new(home.path().join("jj/work/main/revset"));
    let texts = ["a", "b", "c", "d"].map(|text| text.repeat(4_096));
    write(&dir, &texts[0]).unwrap();
    std::thread::scope(|scope| {
        for text in &texts {
            let dir = Arc::clone(&dir);
            scope.spawn(move || {
                for _ in 0..50 {
                    // Another one can have replaced it before it is looked at again.
                    let _ = write(&dir, text);
                    let read = fs::read_to_string(dir.join(FILE)).unwrap();
                    assert_eq!(read.len(), 4_096);
                    assert_eq!(read, read[..1].repeat(4_096));
                }
            });
        }
    });
    write(&dir, &texts[1]).unwrap();
    assert!(is_written(&dir, &texts[1]));
    fs::set_permissions(&*dir, Permissions::from_mode(0o700)).unwrap();
}
