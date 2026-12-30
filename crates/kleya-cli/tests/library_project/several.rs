//! Several sets at once, and projects that are moved, copied or gone.

use super::*;

fn states(machine: &Machine, at: &Path) -> Vec<(String, String)> {
    let (_, out, _) = machine.run(at, &["status", "--here", "--json"]);
    let shown = |item: &Value| {
        let name = item["report"]["name"].as_str().unwrap_or("-");
        let state = item["state"].as_str().unwrap();
        (
            item["path"].as_str().unwrap().to_owned(),
            format!("{state} {name}"),
        )
    };
    items(&out).iter().map(shown).collect()
}

#[test]
fn two_projects_and_the_user_have_sets_of_their_own() {
    let machine = Machine::new();
    machine.write("mine", LOCAL, "mine");
    machine.write("other", LOCAL, "other");
    let (one, two) = (machine.repository("one"), machine.repository("two"));
    let mine = machine.path("mine");
    let (code, _, err) = machine.run(&one, &["use", mine.to_str().unwrap()]);
    assert_eq!(code, 0, "{err}");
    machine.install(&one, "team");
    machine.install(&two, "other");
    let home = machine.home();
    let expected = [
        (&home, "current mine"),
        (&one, "current team"),
        (&two, "current other"),
    ];
    let expected = expected.map(|(path, state)| (path.display().to_string(), state.to_owned()));
    assert_eq!(states(&machine, &home), expected);
    // Without `--here`, only the project of the current directory is shown.
    let (code, out, _) = machine.run(&two, &["status"]);
    assert!(
        code == 0 && out.lines().count() == 2 && out.contains("\tother\t"),
        "{out}"
    );
    let (_, out, _) = machine.run(&home, &["status"]);
    assert_eq!(out.lines().count(), 1, "{out}");
    machine.remove(&one);
    assert_eq!(
        states(&machine, &home),
        [expected[0].clone(), expected[2].clone()]
    );
    machine.remove(&two);
    assert_eq!(machine.run(&home, &["use", "--none"]).0, 0);
    assert!(!machine.state().exists());
}

#[test]
fn a_moved_project_keeps_its_set_and_nobody_else_gets_it() {
    let machine = Machine::new();
    let home = machine.home();
    let one = machine.repository("one");
    machine.install(&one, "team");
    let copy = home.join("copy");
    let copied = Command::new("cp").arg("-R").args([&one, &copy]).status();
    assert!(copied.unwrap().success());
    let (rows, said) = machine.refused(&copy);
    assert!(rows.contains("exists already"), "{rows}");
    assert!(
        said.contains("If it is a copy of another project, delete them"),
        "{said}"
    );

    let moved = home.join("moved");
    fs::rename(&one, &moved).unwrap();
    let gone = |path: &Path| {
        vec![
            (home.display().to_string(), "none -".to_owned()),
            (path.display().to_string(), "unreachable -".to_owned()),
        ]
    };
    assert_eq!(states(&machine, &home), gone(&one));
    let mut found = gone(&moved);
    found[1].1 = "current team".to_owned();
    assert_eq!(states(&machine, &moved), found);
    // From now on it is known there.
    assert_eq!(states(&machine, &home), found);
    let new = machine.repository("one");
    assert_eq!(states(&machine, &new), found);
    machine.install(&new, "team");
    assert_eq!(states(&machine, &home).len(), 3);
    machine.remove(&moved);
    machine.remove(&new);
    assert!(!machine.state().exists());
}

#[test]
fn the_state_of_a_project_that_is_gone_is_removed_by_its_path() {
    let machine = Machine::new();
    let one = machine.repository("one");
    machine.install(&one, "team");
    fs::remove_dir_all(&one).unwrap();
    let option = format!("--project={}", one.display());
    let row = |what: &str| format!("{}\t{what}\n", one.display());
    let run = |args: &[&str]| machine.run(&machine.home(), args);
    let (code, out, _) = run(&["use", "--none", &option, "--dry-run"]);
    assert_eq!((code, out), (0, row("planned")));
    let (code, out, _) = run(&["status", "--here"]);
    assert!(code == 74 && out.contains("the project is gone"), "{out}");
    let (code, out, err) = run(&["use", "--none", &option]);
    assert_eq!((code, out), (0, row("changed")), "{err}");
    assert!(err.contains("the project is not there any more"), "{err}");
    assert_eq!(run(&["use", "--none", &option]).1, row("unchanged"));
    assert!(!machine.state().exists());

    // Another project is there now.
    let one = machine.repository("one");
    machine.install(&one, "team");
    fs::rename(&one, machine.home().join("away")).unwrap();
    fs::remove_dir_all(machine.home().join("away")).unwrap();
    let one = machine.repository("one");
    let before = files(&one);
    assert_eq!(machine.remove(&one), row("changed"));
    assert_eq!(files(&one), before);
    assert!(!machine.state().exists());
}

#[test]
fn a_skill_of_the_user_can_hide_one_of_a_project() {
    let machine = Machine::new();
    let one = machine.repository("one");
    machine.install(&one, "team");
    let own = machine.home().join(".claude/skills/team");
    put(&own, "SKILL.md", "mine");
    let (code, out, _) = machine.run(&one, &["status"]);
    let row = "\tconflict\t.claude/skills/team\tis hidden by a skill of the user";
    assert!(code == 1 && out.contains(row), "{out}");
    let (rows, said) = machine.refused(&one);
    assert!(
        rows.contains(row) && said.contains("prefers a skill of the user"),
        "{rows}{said}"
    );
    fs::remove_dir_all(&own).unwrap();
    assert_eq!(machine.run(&one, &["status"]).0, 0);
}
