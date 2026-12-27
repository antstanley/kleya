use super::{look::Finding, *};

const DIR: &str = "/home/me/.cache/kleya/workspaces/ab/main";

fn variables(set: &[(&str, &str)]) -> Variables {
    set.iter()
        .map(|(name, value)| (name.into(), value.into()))
        .collect()
}

fn seen(pnpm: Finding, uv: Finding, cargo: Finding) -> Seen {
    Seen {
        pnpm,
        uv,
        cargo,
        installed: Vec::new(),
    }
}

fn all() -> BTreeSet<HostFilesTool> {
    HostFilesTool::ALL.into()
}

/// What a program gets that is started with `edits` from `variables`.
fn applied(mut variables: Variables, edits: &Edits) -> Variables {
    for (name, value) in edits {
        match value {
            Some(value) => variables.insert(name.into(), value.clone()),
            None => variables.remove(OsStr::new(name)),
        };
    }
    variables
}

fn free(variables: &Variables) -> Edits {
    let wanted = all();
    let wanted = wanted
        .into_iter()
        .filter(|tool| !is_chosen(*tool, variables));
    let nothing = seen(Finding::Free, Finding::Free, Finding::Free);
    decide(DIR, &wanted.collect(), variables, &nothing).0
}

/// What an `exec` with host files gives to its program, inside another one or not.
fn exec(mut variables: Variables) -> Variables {
    let edits = take_back(&mut variables);
    let program = applied(variables.clone(), &edits);
    assert_eq!(program, variables, "the edits do what was taken back");
    let set = free(&variables);
    applied(variables, &set)
}

#[test]
fn a_tool_without_a_choice_gets_its_variables() {
    let program = exec(variables(&[("HOME", "/home/me")]));
    let expected = variables(&[
        (
            "CARGO_BUILD_BUILD_DIR",
            &format!("{DIR}/cargo/{{workspace-path-hash}}"),
        ),
        ("HOME", "/home/me"),
        ("KLEYA_HOST_DIR", DIR),
        (
            "KLEYA_HOST_VARIABLES",
            "CARGO_BUILD_BUILD_DIR PNPM_CONFIG_CACHE_DIR PNPM_CONFIG_STORE_DIR \
             PNPM_CONFIG_VIRTUAL_STORE_TYPE XDG_CONFIG_DIRS",
        ),
        ("PNPM_CONFIG_CACHE_DIR", &format!("{DIR}/pnpm/cache")),
        ("PNPM_CONFIG_STORE_DIR", &format!("{DIR}/pnpm")),
        ("PNPM_CONFIG_VIRTUAL_STORE_TYPE", "global"),
        ("XDG_CONFIG_DIRS", &format!("/etc/xdg:{DIR}/config")),
    ]);
    assert_eq!(program, expected);
}

#[test]
fn directories_for_configuration_keep_their_order_before_that_of_kleya() {
    let dirs = |set: &str| {
        let program = exec(variables(&[(CONFIG_DIRS, set)]));
        program[OsStr::new(CONFIG_DIRS)]
            .clone()
            .into_string()
            .unwrap()
    };
    assert_eq!(dirs("/a:/b"), format!("/a:/b:{DIR}/config"));
    assert_eq!(dirs(""), format!("/etc/xdg:{DIR}/config"));
    // uv 0.11.25 does not get to what comes after an empty one.
    assert_eq!(dirs("/a::/b:"), format!("/a:/b:{DIR}/config"));
    assert_eq!(dirs("::"), format!("/etc/xdg:{DIR}/config"));
}

#[test]
fn a_variable_of_the_caller_leaves_its_tool_alone() {
    for name in PNPM_CHOICES {
        for name in [name.to_owned(), name.to_lowercase()] {
            let before = variables(&[(&name, "")]);
            let program = exec(before);
            assert_eq!(program[OsStr::new(&name)], "", "{name}");
            let others = PNPM_OWN.iter().filter(|other| **other != name);
            assert_eq!(
                others
                    .filter(|o| program.contains_key(OsStr::new(o)))
                    .count(),
                0
            );
            assert!(program.contains_key(OsStr::new(CONFIG_DIRS)));
        }
    }
    for name in UV_CHOICES {
        let program = exec(variables(&[(name, "x")]));
        assert_eq!(program[OsStr::new(name)], "x");
        assert!(!program.contains_key(OsStr::new(CONFIG_DIRS)), "{name}");
        assert!(program.contains_key(OsStr::new(PNPM_STORE_TYPE)));
    }
    for name in CARGO_CHOICES {
        let program = exec(variables(&[(name, "")]));
        assert_eq!(program[OsStr::new(name)], "", "{name}");
        let set = CARGO_CHOICES.iter().filter(|name| {
            let name: &OsStr = OsStr::new(name);
            program.contains_key(name)
        });
        assert_eq!(set.count(), 1, "{name}");
        assert!(program.contains_key(OsStr::new(PNPM_STORE_TYPE)));
    }
    // A wrapper of the compiler has nothing to do with the directory. Cargo reads no lower case.
    let others = [
        ("UV_OFFLINE", "1"),
        ("RUSTC_WRAPPER", "sccache"),
        ("CARGO_HOME", "/x"),
        ("cargo_target_dir", "/x"),
    ];
    let others = variables(&others);
    assert!(!is_chosen(HostFilesTool::Uv, &others));
    assert!(!is_chosen(HostFilesTool::Cargo, &others));
    let program = exec(others);
    assert_eq!(program[OsStr::new("RUSTC_WRAPPER")], "sccache");
}

#[test]
fn a_choice_is_silent_and_a_doubt_is_told() {
    let doubt = Finding::Doubt("why".into());
    let found = seen(Finding::Choice, doubt.clone(), Finding::Choice);
    let (set, notes) = decide(DIR, &all(), &variables(&[]), &found);
    assert_eq!(set.keys().copied().collect::<Vec<_>>(), [HOST_DIR]);
    assert_eq!(notes, ["uv keeps its files in the mount: why"]);
    let found = seen(Finding::Choice, Finding::Choice, doubt);
    let (set, notes) = decide(DIR, &all(), &variables(&[]), &found);
    assert_eq!(set.len(), 1);
    assert_eq!(notes, ["cargo keeps its files in the mount: why"]);
}

#[test]
fn an_exec_inside_another_one_is_like_a_single_one() {
    for before in [
        variables(&[("HOME", "/home/me")]),
        variables(&[(CONFIG_DIRS, "/a:/b")]),
        variables(&[("pnpm_config_store_dir", "/x")]),
        variables(&[("UV_CACHE_DIR", "/x"), (CONFIG_DIRS, "/a")]),
        variables(&[("CARGO_TARGET_DIR", "/x")]),
        variables(&[(CARGO_BUILD_DIR, "/x")]),
    ] {
        let once = exec(before);
        assert_eq!(exec(once.clone()), once);
    }
}

#[test]
fn without_host_files_the_variables_of_an_outer_exec_are_gone() {
    let before = variables(&[("HOME", "/home/me"), (CONFIG_DIRS, "/a")]);
    let mut inside = exec(before.clone());
    let edits = take_back(&mut inside);
    assert_eq!(inside, before);
    assert_eq!(edits[CONFIG_DIRS], Some("/a".into()));

    // Another program has set nothing that is to be taken back.
    let mut own = variables(&[(PNPM_STORE_TYPE, "global"), (PNPM_STORE_DIR, "/x")]);
    assert_eq!(take_back(&mut own), Edits::new());
    assert_eq!(own.len(), 2);
}

#[test]
fn a_variable_that_was_changed_inside_belongs_to_the_caller() {
    let mut inside = exec(variables(&[]));
    inside.insert(PNPM_STORE_TYPE.into(), "project".into());
    let nested = exec(inside);
    assert_eq!(nested[OsStr::new(PNPM_STORE_TYPE)], "project");
    assert!(!nested.contains_key(OsStr::new(PNPM_STORE_DIR)));
    let left = format!("{CARGO_BUILD_DIR} {CONFIG_DIRS}");
    assert_eq!(nested[OsStr::new(HOST_VARIABLES)], *left);

    let mut inside = exec(variables(&[]));
    inside.insert(CARGO_BUILD_DIR.into(), "target".into());
    let nested = exec(inside);
    assert_eq!(nested[OsStr::new(CARGO_BUILD_DIR)], "target");
    let mut inside = exec(variables(&[]));
    inside.insert("CARGO_TARGET_DIR".into(), "/x".into());
    assert!(!exec(inside).contains_key(OsStr::new(CARGO_BUILD_DIR)));

    let mut inside = exec(variables(&[]));
    inside.insert(CONFIG_DIRS.into(), "/mine".into());
    let dirs = &exec(inside)[OsStr::new(CONFIG_DIRS)];
    assert_eq!(*dirs, OsString::from(format!("/mine:{DIR}/config")));
}

#[test]
fn a_volume_below_its_reserve_is_told() {
    let space = SpaceName::new("work").unwrap();
    let total = 100 * MIB;
    let reserve = reserve_of(total);
    assert_eq!(reserve, DISK_RESERVE_PERCENT * MIB);
    let told = |free| low_disk(DIR, &space, free, total);
    let line = told(reserve - 1).unwrap();
    assert!(line.contains("scratch clean work --host-files"));
    assert!(line.contains("has 4 MiB free, less than the 5 MiB"));
    assert_eq!(told(reserve), None);
    assert_eq!(told(reserve + 1), None);
    assert_eq!(reserve_of(u64::MAX), DISK_RESERVE_BYTES_MAX);
    assert_eq!(reserve_of(0), 0);
}

#[test]
fn a_variable_of_the_space_counts_like_one_of_the_caller() {
    let of_space = |set: &[(&str, &str)]| {
        let set = set
            .iter()
            .map(|(name, value)| ((*name).into(), (*value).into()));
        let mut variables = exec(variables(&[]));
        let mut edits = take_back(&mut variables);
        add(&set.collect(), &mut variables, &mut edits);
        // The program gets the variables of the Space first, and the edits after that.
        let kept = applied(variables.clone(), &edits);
        applied(kept, &free(&variables))
    };
    let program = of_space(&[("UV_CACHE_DIR", "/x"), (PNPM_STORE_DIR, "/y")]);
    assert_eq!(program[OsStr::new("UV_CACHE_DIR")], "/x");
    assert_eq!(program[OsStr::new(PNPM_STORE_DIR)], "/y");
    assert!(!program.contains_key(OsStr::new(PNPM_STORE_TYPE)));
    assert_ne!(
        program.get(OsStr::new(CONFIG_DIRS)),
        Some(&OsString::from(format!("/etc/xdg:{DIR}/config")))
    );
    let program = of_space(&[(CONFIG_DIRS, "/z")]);
    assert_eq!(
        program[OsStr::new(CONFIG_DIRS)],
        *format!("/z:{DIR}/config")
    );
}
