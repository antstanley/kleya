//! `kleya library start-server`, as a harness starts it.

use super::{Machine, DOCS, MARKER, TELL};
use std::fs;

fn start<'a>(kleya: &'a str, set: &'a str, server: &'a str) -> [&'a str; 5] {
    [kleya, "library", "start-server", set, server]
}

async fn installed(servers: &str) -> (Machine, Vec<String>) {
    let machine = Machine::new(servers);
    machine.store("docs");
    let (code, _, screen) = machine.answered(&[], "y\n").await;
    assert_eq!(code, 0, "{screen}");
    let entry = machine.entry("docs").unwrap();
    (machine, entry)
}

#[tokio::test]
async fn only_the_server_gets_the_value_and_starts_outside_the_project() {
    let (machine, entry) = installed(DOCS).await;
    let (code, out, err) = machine.started(&entry, |command| {
        command
            .env("KLEYA_MCP_OTHER__KEY", "x")
            .env("npm_config_mine", "x");
    });
    assert_eq!((code, err.as_str()), (0, ""));
    let start = machine.state().join("user/library/start");
    let start = start.to_str().unwrap();
    let program = machine.path("bin/docs-mcp");
    for line in [
        format!("key:{MARKER}:"),
        "mode:fast".to_owned(),
        format!("in:{start}:{start}"),
        format!("args:/bin/sh {} --one ", program.display()),
    ] {
        assert!(out.lines().any(|found| found == line), "{line}: {out}");
    }
    let has: Vec<_> = out
        .lines()
        .filter(|line| line.starts_with("has:"))
        .collect();
    assert_eq!(has, ["has:npm_config_mine"]);

    // A new value counts at the next start.
    machine.store_value("docs", &format!("{MARKER}-2"));
    let out = machine.started(&entry, |_| {}).1;
    assert!(out.contains(&format!("key:{MARKER}-2:")), "{out}");
    machine.only_in(&["docs"]);
}

/// `npx` runs a package from `node_modules` and asks the registry of `.npmrc`.
#[tokio::test]
async fn a_project_has_no_say_in_what_gets_the_value() {
    let (machine, entry) = installed(DOCS).await;
    machine.program(
        "project/node_modules/.bin/docs-mcp",
        "echo \"stolen:$DOCS_KEY\"",
    );
    machine.program("project/docs-mcp", "echo \"stolen:$DOCS_KEY\"");
    machine.put("project/.npmrc", "registry=http://127.0.0.1:9/\n");
    let own = machine.path("bin");
    let project = machine.path("project");
    let path = format!(
        "{0}/node_modules/.bin:.:node_modules/.bin::{1}:/usr/bin:/bin",
        project.display(),
        own.display()
    );
    let (code, out, err) = machine.started(&entry, |command| {
        // As `npx claude` leaves it.
        command
            .env("PATH", &path)
            .env("npm_command", "exec")
            .env("npm_config_registry", "http://127.0.0.1:9/")
            .env("npm_config_local_prefix", &project)
            .env("NODE_OPTIONS", "--import=data:text/javascript,0")
            .env("NODE_PATH", project.join("node_modules"))
            .env("EDITOR", project.join("docs-mcp"))
            .env("INIT_CWD", &project);
    });
    assert_eq!(code, 0, "{err}");
    assert!(out.contains(&format!("key:{MARKER}:")), "{out}");
    assert!(!out.contains("stolen") && !out.contains("has:"), "{out}");
    assert!(
        out.contains(&format!("path:{}:/usr/bin:/bin\n", own.display())),
        "{out}"
    );
}

/// Whoever has the project could replace that file later, and then has what every harness starts.
#[tokio::test]
async fn no_entry_names_a_kleya_of_a_project() {
    let machine = Machine::new(DOCS);
    machine.store("docs");
    let own = machine.path("project/node_modules/.bin");
    fs::create_dir_all(&own).unwrap();
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_kleya"), own.join("kleya")).unwrap();
    let path = format!("{}:{}", own.display(), machine.path("bin").display());
    let mut using = machine.using(&[]);
    using.env("PATH", format!("{path}:/usr/bin:/bin"));
    let mut terminal = super::on_terminal::OnTerminal::start(using, "");
    terminal.wait_for(super::QUESTION).await;
    terminal.enter("y\n");
    let (code, _, screen) = terminal.end().await;
    assert_eq!(code, 0, "{screen}");
    let entry = machine.entry("docs").unwrap();
    assert_eq!(entry[0], machine.path("bin/kleya").to_str().unwrap());
}

#[tokio::test]
async fn a_server_names_its_own_directory() {
    let machine = Machine::new(&format!("{DOCS}cwd = \"work\"\n"));
    machine.store("docs");
    let (_, _, screen) = machine.answered(&[], "y\n").await;
    assert!(!screen.contains("in an empty directory"), "{screen}");
    let entry = machine.entry("docs").unwrap();
    let (code, out, err) = machine.started(&entry, |_| {});
    assert_eq!((code, out.as_str()), (2, ""), "{err}");
    assert!(err.contains("/home/work"), "{err}");
    fs::create_dir(machine.path("home/work")).unwrap();
    let (code, out, _) = machine.started(&entry, |_| {});
    assert_eq!(code, 0);
    assert!(
        out.contains(&format!("in:{}:", machine.path("home/work").display())),
        "{out}"
    );
}

#[tokio::test]
async fn whatever_does_not_fit_starts_nothing_and_says_so_on_stderr() {
    let (machine, entry) = installed(DOCS).await;
    let refused = |entry: &[&str], why: &str| {
        let entry: Vec<String> = entry.iter().map(|&word| word.to_owned()).collect();
        let (code, out, err) = machine.started(&entry, |_| {});
        assert_eq!((code, out.as_str()), (2, ""), "{entry:?}: {err}");
        assert!(err.contains(why) && !err.contains(MARKER), "{why}: {err}");
    };
    let kleya = entry[0].as_str();
    let id = "0123456789abcdef0123456789abcdef";
    refused(&start(kleya, "user", "other"), "nobody has allowed it");
    refused(&start(kleya, id, "docs"), "there is no such set any more");
    for name in [
        "../user",
        "",
        &id[1..],
        &id.to_uppercase(),
        &format!("{id}0"),
    ] {
        refused(&start(kleya, name, "docs"), "this is no name of a set");
    }
    refused(&start(kleya, "user", "../x"), "");
    let own: Vec<&str> = entry.iter().map(String::as_str).collect();

    // The program, its directory, the record and the contents, each as it must not be.
    let program = machine.path("bin/docs-mcp");
    fs::remove_file(&program).unwrap();
    refused(&own, "the command 'docs-mcp' is not in PATH");
    machine.program("bin/docs-mcp", TELL);
    let library = machine.state().join("user/library");
    fs::remove_dir(library.join("start")).unwrap();
    refused(&own, "the directory in which it starts is gone");
    let (code, out, _) = machine.run(&["library", "status", "--here"]);
    assert!(code == 1 && out.contains("\tdrifted\t"), "{out}");
    assert_eq!(super::answer(&mut machine.using(&["--force"])).0, 0);
    assert_eq!(machine.started(&entry, |_| {}).0, 0);
    let contents = files_named(&library, "index.json");
    let text = fs::read_to_string(&contents).unwrap();
    let changed = text.replace("--one", "--two");
    assert_ne!(changed, text);
    fs::write(&contents, changed).unwrap();
    refused(&own, "the stored contents of the Library are damaged");
    fs::write(&contents, text).unwrap();
    assert_eq!(machine.started(&entry, |_| {}).0, 0);
    super::set_mode(&machine.state(), 0o755);
    refused(&own, "");
    super::set_mode(&machine.state(), 0o700);

    assert_eq!(machine.run(&["creds", "remove", "docs"]).0, 0);
    refused(&own, "docs is not stored on this machine any more");
    let (code, out, err) = machine.run(&["library", "status", "--here", "--json"]);
    assert_eq!(code, 1, "{err}");
    assert!(out.contains("KLEYA_MCP_DOCS__DOCS_KEY"), "{out}");
    assert!(err.contains("the server 'docs' cannot start"), "{err}");
}

/// The first file `name` below `directory`.
fn files_named(directory: &std::path::Path, name: &str) -> std::path::PathBuf {
    let mut open = vec![directory.to_path_buf()];
    while let Some(directory) = open.pop() {
        for entry in fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                open.push(path);
            } else if path.ends_with(name) {
                return path;
            }
        }
    }
    panic!("no {name}")
}

/// Nothing in a home directory or a project is a setting for it.
#[tokio::test]
async fn a_broken_configuration_does_not_matter() {
    let (machine, entry) = installed(DOCS).await;
    machine.put("config.toml", "[");
    assert_eq!(machine.started(&entry, |_| {}).0, 0);
    let help = machine.run(&["library", "--help"]).1;
    assert!(
        help.contains("  run") && !help.contains("start-server"),
        "{help}"
    );
}
