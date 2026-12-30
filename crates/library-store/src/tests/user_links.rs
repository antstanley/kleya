//! Links and variables that move the files of a harness.

use super::{
    user::{for_all, one, two, Machine, GROK, NO_PATH},
    *,
};
use std::{
    cell::Cell,
    panic::{catch_unwind, AssertUnwindSafe},
    rc::Rc,
};

/// Move `path` to `to` and leave a link.
fn link_to(machine: &Machine, path: &str, to: &Path) {
    if machine.home(path).exists() {
        fs::rename(machine.home(path), to).unwrap();
    }
    fs::create_dir_all(machine.home(path).parent().unwrap()).unwrap();
    symlink(to, machine.home(path)).unwrap();
}

/// A directory outside the home directory.
fn outside(machine: &Machine, name: &str) -> PathBuf {
    let path = machine.node.root.path().canonicalize().unwrap().join(name);
    fs::create_dir_all(&path).unwrap();
    path
}

fn follow(machine: &Machine, library: &Library) -> Used {
    let used = machine.try_use(library, true, Options::default()).unwrap();
    used.report.validate().unwrap();
    assert_eq!(used.report.outcome, LibraryOutcome::Changed, "{used:?}");
    used
}

#[test]
fn a_link_is_followed_only_with_consent_and_then_remembered() {
    // A directory and a file, below the home directory and outside of it.
    for (path, is_outside) in [
        (".codex", false),
        (".codex", true),
        (CODEX, false),
        (CODEX, true),
    ] {
        let machine = Machine::with_settings();
        let dotfiles = if is_outside {
            outside(&machine, "dotfiles")
        } else {
            fs::create_dir(machine.home("dotfiles")).unwrap();
            machine.home("dotfiles").canonicalize().unwrap()
        };
        let to = dotfiles.join("codex");
        link_to(&machine, path, &to);
        let file = if path == CODEX {
            to.clone()
        } else {
            to.join("config.toml")
        };
        let before = machine.snapshot();
        let conflict = (CODEX.to_owned(), Some(LibraryCause::Path));
        assert_eq!(machine.refused(&one(), false), [conflict]);
        let refused = machine.try_use(&one(), false, DRY_RUN).unwrap();
        let link = Link {
            at: machine.home(path).canonicalize().unwrap(),
            to: file.clone(),
            is_usable: true,
        };
        assert_eq!(refused.blocked_links.len(), 1);
        assert_eq!(refused.blocked_links[0].to, link.to);

        let used = follow(&machine, &one());
        assert_eq!(used.led, [(file.clone(), None)]);
        let text = || fs::read_to_string(&file).unwrap();
        assert!(text().contains("example.com/1"));
        // The link is still one, and no option is needed any more.
        assert!(fs::symlink_metadata(machine.home(path))
            .unwrap()
            .is_symlink());
        assert_eq!(machine.status().report.items, []);
        machine.install(&two());
        assert!(text().contains("example.com/2"));
        assert_eq!(machine.remove().outdated, NO_PATH);
        assert_eq!((text().as_str(), machine.snapshot()), (CODEX_TEXT, before));
        assert_eq!(fs::read_dir(&dotfiles).unwrap().count(), 1);
    }
}

#[test]
fn two_ways_to_one_directory_have_each_item_once() {
    let machine = Machine::new();
    fs::create_dir_all(machine.home(".agents/skills")).unwrap();
    link_to(&machine, ".claude/skills", Path::new("../.agents/skills"));
    let before = machine.snapshot();
    let used = follow(&machine, &one());
    let items = states(&used.report);
    let skills = items
        .iter()
        .filter(|(item, _)| item.contains("skills/review"));
    // Kiro has a directory of its own.
    assert_eq!(skills.count(), 2, "{items:?}");
    assert!(machine
        .home(".agents/skills/kleya-library/.mcp.json")
        .exists());
    assert_eq!(machine.status().report.items, []);
    machine.remove();
    assert_eq!(machine.snapshot(), before);
}

#[test]
fn a_link_that_kleya_may_not_follow_stays_a_conflict() {
    let refused = |prepare: &dyn Fn(&mut Machine)| {
        let mut machine = Machine::new();
        prepare(&mut machine);
        let conflict = (CODEX.to_owned(), Some(LibraryCause::Path));
        assert_eq!(machine.refused(&one(), true), [conflict]);
    };
    // Into a Space, which is not looked at, and in a circle.
    refused(&|machine| {
        let space = outside(machine, "space");
        link_to(machine, ".codex", &space.join("codex"));
        machine.spaces.push(space);
    });
    refused(&|machine| link_to(machine, ".codex", Path::new(".codex")));
    // Where the operator cannot write, or somebody else can.
    if !rustix::process::geteuid().is_root() {
        let machine = Machine::new();
        link_to(&machine, ".codex", Path::new("/etc"));
        let used = machine.try_use(&one(), true, Options::default()).unwrap();
        let usable = used.blocked_links.iter().map(|link| link.is_usable);
        assert!(usable.eq([false]));
        refused(&|machine| link_to(machine, ".codex", Path::new("/etc")));
        refused(&|machine| {
            let to = outside(machine, "closed");
            link_to(machine, ".codex", &to);
            fs::set_permissions(&to, Permissions::from_mode(0o500)).unwrap();
        });
    }
    // The settings of two harnesses in one file.
    let machine = Machine::new();
    machine.node.write("both.toml", "");
    for path in [CODEX, GROK] {
        link_to(&machine, path, &machine.home("other.toml"));
    }
    machine.node.write("other.toml", "");
    let conflict = ("other.toml".to_owned(), Some(LibraryCause::Path));
    assert_eq!(machine.refused(&one(), true), [conflict]);
    // The item itself is a link.
    let machine = Machine::new();
    link_to(
        &machine,
        ".agents/skills/review",
        &outside(&machine, "review"),
    );
    let conflict = (".agents/skills/review".to_owned(), Some(LibraryCause::Path));
    assert_eq!(machine.refused(&one(), true), [conflict]);
}

#[test]
fn a_variable_moves_the_files_of_its_harness() {
    for (name, own, file) in [
        (
            "CLAUDE_CONFIG_DIR",
            ".claude",
            "skills/kleya-library/.mcp.json",
        ),
        ("CODEX_HOME", ".codex", "config.toml"),
        ("GROK_HOME", ".grok", "config.toml"),
        ("KIRO_HOME", ".kiro", "settings/mcp.json"),
        (
            "XDG_CONFIG_HOME",
            ".config/opencode",
            "opencode/opencode.json",
        ),
    ] {
        // Its directory does not have to exist.
        for is_present in [true, false] {
            let mut machine = Machine::new();
            let base = outside(&machine, "elsewhere");
            let to = if is_present {
                base.clone()
            } else {
                base.join("new/one")
            };
            machine.variables.insert(name.into(), to.clone().into());
            let before = machine.snapshot();
            let used = machine.install(&one());
            assert!(
                used.led.iter().all(|(_, variable)| *variable == Some(name)),
                "{used:?}"
            );
            assert_ne!(used.led.len(), 0);
            assert!(to.join(file).exists(), "{name}");
            assert!(!machine.home(own).exists(), "{name}");
            assert_eq!(machine.status().report.items, [], "{name}");
            machine.install(&two());
            machine.remove();
            assert_eq!(machine.snapshot(), before, "{name}");
            assert_eq!(fs::read_dir(&base).unwrap().count(), 0, "{name}");
        }
    }
}

#[test]
fn a_variable_that_nobody_can_follow_is_a_conflict() {
    for (name, value) in [
        ("CODEX_HOME", "relative"),
        ("CODEX_HOME", "~/codex"),
        ("OMP_PROFILE", "work"),
        ("PI_CODING_AGENT_DIR", "/somewhere"),
    ] {
        let mut machine = Machine::new();
        machine.variables.insert(name.into(), value.into());
        let conflict = (name.to_owned(), Some(LibraryCause::Machine));
        assert_eq!(machine.refused(&one(), true), [conflict]);
        // Only for its harness, and an empty one is none.
        let library = library_for(json!(["kiro"]), "team", &[("review", "x")], json!({}));
        machine.install(&library);
        machine.remove();
        machine.variables.insert(name.into(), "".into());
        machine.install(&one());
        // It appears later.
        machine.variables.insert(name.into(), value.into());
        let status = machine.status().report;
        assert_eq!(states(&status), [(name, State::Conflict)]);
        machine.remove();
    }
}

#[test]
fn a_set_follows_a_variable_that_changes() {
    let mut machine = Machine::with_settings();
    let before = machine.snapshot();
    machine.install(&one());
    let to = outside(&machine, "elsewhere");
    fs::write(to.join("config.toml"), "other = 1").unwrap();
    machine
        .variables
        .insert("CODEX_HOME".into(), to.clone().into());
    let status = machine.status();
    let new = to.join("config.toml");
    let real = |path: &str| machine.home("").canonicalize().unwrap().join(path);
    let moved = Moved {
        place: CODEX.into(),
        from: real(CODEX),
        to: new.clone(),
    };
    assert_eq!(status.moved, [moved]);
    let items = states(&status.report);
    assert!(items.contains(&(CODEX, State::Remove)), "{items:?}");
    assert!(
        items.iter().any(|(_, state)| *state == State::Create),
        "{items:?}"
    );

    machine.install(&one());
    assert_eq!(machine.node.read(CODEX), CODEX_TEXT);
    assert!(fs::read_to_string(&new).unwrap().contains("example.com/1"));
    assert_eq!(machine.status().report.items, []);
    // The recorded directory counts, whatever the variable says now.
    machine.variables.clear();
    machine.remove();
    assert_eq!(fs::read_to_string(&new).unwrap(), "other = 1");
    assert_eq!(machine.snapshot(), before);
}

#[test]
fn a_link_that_leads_elsewhere_needs_consent_again() {
    let machine = Machine::with_settings();
    let (one_place, other) = (outside(&machine, "one"), outside(&machine, "other"));
    fs::remove_dir_all(machine.home(".codex")).unwrap();
    symlink(&one_place, machine.home(".codex")).unwrap();
    follow(&machine, &one());
    fs::remove_file(machine.home(".codex")).unwrap();
    symlink(&other, machine.home(".codex")).unwrap();
    let status = machine.status();
    assert_eq!(
        (status.moved[0].from.as_path(), status.moved[0].to.as_path()),
        (
            one_place.join("config.toml").as_path(),
            other.join("config.toml").as_path()
        )
    );
    let conflict = (CODEX.to_owned(), Some(LibraryCause::Path));
    assert_eq!(machine.refused(&one(), false), [conflict]);
    follow(&machine, &one());
    assert_eq!(fs::read_dir(&one_place).unwrap().count(), 0);
    assert!(other.join("config.toml").exists());
    machine.remove();
    assert_eq!(fs::read_dir(&other).unwrap().count(), 0);
}

#[test]
fn a_directory_that_was_moved_and_linked_keeps_the_set() {
    let machine = Machine::with_settings();
    machine.install(&one());
    let dotfiles = outside(&machine, "dotfiles");
    for name in [".codex", ".agents"] {
        link_to(&machine, name, &dotfiles.join(name));
    }
    assert_eq!(machine.status().report.outcome, LibraryOutcome::Status);
    let refused = machine.try_remove(Options::default()).unwrap();
    assert_eq!(refused.report.outcome, LibraryOutcome::Refused);
    // Nothing but the way to the items has changed.
    let used = machine.try_use(&one(), true, Options::default()).unwrap();
    assert_eq!(used.report.outcome, LibraryOutcome::Unchanged);
    assert_eq!(machine.status().report.items, []);
    follow(&machine, &two());
    assert_eq!(machine.remove().outdated, NO_PATH);
    let text = fs::read_to_string(dotfiles.join(CODEX)).unwrap();
    assert_eq!(text, CODEX_TEXT);
    assert!(!dotfiles.join(".agents/skills/review").exists());
}

#[test]
fn a_place_whose_name_cannot_be_shown_has_its_usual_one() {
    let machine = Machine::new();
    let to = outside(&machine, "caf\u{e9}");
    symlink(&to, machine.home(".codex")).unwrap();
    let library = for_all("team", &[], "https://example.com/1");
    let used = follow(&machine, &library);
    let items = states(&used.report);
    assert!(
        items.contains(&(".codex/config.toml#mcp_servers.docs", State::Create)),
        "{items:?}"
    );
    assert!(to.join("config.toml").exists());
    machine.remove();
    assert!(!to.join("config.toml").exists());
}

/// A move of the files of a harness out of a directory that Kleya created, and back, can stop
/// anywhere. The record then names one place, and the rest of the work is at the other one.
#[test]
fn a_move_of_the_files_can_stop_anywhere() {
    let moved = |machine: &mut Machine, names: &[(&str, &str)], to: Option<&Path>| {
        machine.variables = names
            .iter()
            .filter_map(|(name, below)| Some(((*name).to_owned(), to?.join(below).into())))
            .collect();
    };
    let codex = ("CODEX_HOME", "codex");
    let both = [("CLAUDE_CONFIG_DIR", "new/claude"), codex];
    // Codex alone leaves no directory of Kleya there, and only the exchange names the file.
    for (names, is_back) in [(&both[..], true), (&both, false), (&[codex], true)] {
        for_every_step(|at| {
            let mut machine = Machine::with_settings();
            let there = outside(&machine, "there");
            fs::create_dir(there.join("codex")).unwrap();
            fs::write(there.join("codex/config.toml"), CODEX_TEXT).unwrap();
            let before = machine.snapshot();
            moved(&mut machine, names, is_back.then_some(&*there));
            machine.install(&one());
            moved(&mut machine, names, (!is_back).then_some(&*there));
            let (count, reached) = (Rc::new(Cell::new(0)), Rc::new(Cell::new(false)));
            let is_reached = Rc::clone(&reached);
            machine.node.hook = Some(Rc::new(move |_, _| {
                let now = count.replace(count.get() + 1);
                is_reached.set(is_reached.get() || now == at);
                assert!(now != at, "stopped by the test");
                Ok(())
            }));
            let _ = catch_unwind(AssertUnwindSafe(|| {
                drop(machine.try_use(&one(), false, Options::default()));
            }));
            machine.node.hook = None;
            machine.try_remove(Options::default()).unwrap();
            assert_eq!(machine.snapshot(), before, "{is_back} at {at}");
            let text = fs::read_to_string(there.join("codex/config.toml")).unwrap();
            assert_eq!(text, CODEX_TEXT, "{is_back} at {at}");
            assert_eq!(fs::read_dir(&there).unwrap().count(), 1, "{at}");
            assert_eq!(fs::read_dir(there.join("codex")).unwrap().count(), 1);
            assert!(!machine.home(".config/kleya/in-use").exists(), "{at}");
            reached.get()
        });
    }
}

#[test]
fn nothing_is_left_behind_a_link_to_the_directory_of_the_state() {
    let machine = Machine::new();
    fs::create_dir(machine.home("dot")).unwrap();
    symlink("dot", machine.home(".config")).unwrap();
    let before = machine.snapshot();
    follow(&machine, &one());
    assert!(machine.home("dot/kleya/in-use/user").exists());
    machine.remove();
    assert_eq!(machine.snapshot(), before);
}
