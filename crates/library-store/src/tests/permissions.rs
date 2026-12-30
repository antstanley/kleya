//! Which servers may have a secret, and what starts them then.

use super::{user::Machine, *};
use crate::permissions::{
    allowed_start, needed, permissions_in, Grants, Permission, SET_ID_DIGITS,
};
use kleya_core::SecretName;
use node_core::library::{HarnessId, LibraryServerName};

const KLEYA: &str = "/opt/bin/kleya";

fn name(text: &str) -> LibraryServerName {
    LibraryServerName::new(text).unwrap()
}

/// Two servers with a secret, and one without.
fn with_secrets(argument: &str) -> Library {
    let key = json!({ "credential": "docs" });
    let servers = json!({
        "docs": { "command": "sh", "args": [argument], "env": { "KEY": key, "MODE": "a" } },
        "more": { "command": "sh", "cwd": "work", "env": { "KEY": key } },
        "plain": { "command": "sh" },
    });
    library("team", &[], servers)
}

/// The permissions that the operator gives now to `servers`, and those that count already.
fn grants(library: &Library, servers: &[&str], agreed: &[&str]) -> Grants {
    let permissions = servers.iter().map(|server| {
        let digest = library.server_digest(&name(server)).unwrap().unwrap();
        let permission = Permission {
            server: digest,
            secrets: BTreeSet::from([SecretName::new("docs").unwrap()]),
            from_environment: false,
        };
        (name(server), permission)
    });
    Grants {
        kleya: KLEYA.to_owned(),
        permissions: permissions.collect(),
        agreed: agreed.iter().map(|server| name(server)).collect(),
    }
}

fn install(machine: &Machine, library: &Library, grants: &Grants, force: bool) -> Result<Used> {
    let request = Request {
        library,
        source: Path::new("/libraries/team"),
        harnesses: None,
        follow_links: false,
        grants: Some(grants),
        options: Options {
            force,
            ..Options::default()
        },
    };
    machine.with(|set, around| set.install(request, around, &|| Ok(())))
}

fn start(machine: &Machine, set: &str, server: &str) -> Result<crate::AllowedStart> {
    let home = machine.node.root.path().join("home");
    allowed_start(
        &home,
        &home.join(".config/kleya/in-use"),
        set,
        &name(server),
    )
}

#[track_caller]
fn refused(machine: &Machine, server: &str, why: &str) {
    let error = start(machine, USER_SET, server).unwrap_err();
    assert!(matches!(error, Error::ConfigInvalid { .. }), "{error}");
    assert!(error.to_string().contains(why), "{error}");
}

#[test]
fn a_permission_starts_the_server_and_goes_with_the_set() {
    let machine = Machine::new();
    let before = machine.snapshot();
    let library = with_secrets("one");
    assert_eq!(permissions_in(&machine.state()).unwrap(), BTreeMap::new());
    let grants = grants(&library, &["docs", "more"], &["docs", "more"]);
    let used = install(&machine, &library, &grants, false).unwrap();
    assert_eq!((used.left_out.len(), used.allowed.len()), (0, 2));
    assert_eq!(
        permissions_in(&machine.state()).unwrap(),
        grants.permissions
    );
    let entry = format!("\"user\", \"docs\"]\ncommand = \"{KLEYA}\"\n");
    let config = fs::read_to_string(machine.home(CODEX)).unwrap();
    assert_eq!(config.matches(&entry).count(), 1, "{config}");

    let docs = start(&machine, USER_SET, "docs").unwrap();
    assert_eq!(docs.program.args, ["one"]);
    assert_eq!(docs.program.env["MODE"], "a");
    let secrets = docs.program.secrets.iter();
    let secrets: Vec<_> = secrets
        .map(|one| (one.name.as_str(), one.secret.as_str()))
        .collect();
    assert_eq!(secrets, [("KEY", "docs")]);
    assert!(docs.directory.ends_with("user/library/start"));
    let mode = fs::metadata(&docs.directory).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o700);
    let other = start(&machine, USER_SET, "more").unwrap();
    assert!(other.directory.ends_with("home/work"));
    refused(&machine, "plain", "nobody has allowed it");

    // What a server has left there goes too.
    fs::write(docs.directory.join("left"), "x").unwrap();
    machine.try_remove(Options::default()).unwrap();
    assert_eq!(machine.snapshot(), before);
    refused(&machine, "docs", "there is no such set any more");
}

#[test]
fn the_store_takes_no_permission_that_nobody_gave() {
    let machine = Machine::new();
    let before = machine.snapshot();
    let library = with_secrets("one");
    let half = grants(&library, &["docs", "more"], &["docs"]);
    let error = install(&machine, &library, &half, false).unwrap_err();
    assert!(error.to_string().contains("the server 'more'"), "{error}");
    // A permission for the server as it is in another Library.
    let other = grants(&with_secrets("two"), &["docs"], &["docs"]);
    let error = install(&machine, &library, &other, false).unwrap_err();
    assert!(error.to_string().contains("for another server"), "{error}");
    assert_eq!(machine.snapshot(), before);

    // What the set has allowed needs no answer, as long as it is the same.
    let first = grants(&library, &["docs"], &["docs"]);
    install(&machine, &library, &first, false).unwrap();
    let again = grants(&library, &["docs"], &[]);
    let used = install(&machine, &library, &again, false).unwrap();
    assert_eq!(used.report.outcome, LibraryOutcome::Unchanged);
    let changed = with_secrets("two");
    let unasked = grants(&changed, &["docs"], &[]);
    assert!(install(&machine, &changed, &unasked, false).is_err());
    let mut wider = again.clone();
    let secrets = &mut wider.permissions.get_mut(&name("docs")).unwrap().secrets;
    secrets.insert(SecretName::new("other").unwrap());
    assert!(install(&machine, &library, &wider, false).is_err());

    // Without it, the server is gone and the permission too.
    let used = install(&machine, &library, &grants(&library, &[], &[]), false).unwrap();
    assert_eq!((used.left_out.len(), used.allowed.len()), (2, 0));
    refused(&machine, "docs", "nobody has allowed it");
}

#[test]
fn a_record_that_does_not_fit_to_the_library_starts_nothing() {
    let machine = Machine::new();
    let library = with_secrets("one");
    let grants = grants(&library, &["docs"], &["docs"]);
    install(&machine, &library, &grants, false).unwrap();
    let record = machine.state().join("library.json");
    let text = fs::read_to_string(&record).unwrap();
    let digest = grants.permissions[&name("docs")].server.as_str();
    for (from, to, why) in [
        (
            digest,
            "0".repeat(digest.len()),
            "it is not the one that was allowed",
        ),
        (
            "\"secrets\":[\"docs\"]",
            "\"secrets\":[\"other\"]".to_owned(),
            "it is not the one that was allowed",
        ),
    ] {
        let changed = text.replace(from, &to);
        assert_ne!(changed, text, "{from}");
        fs::write(&record, changed).unwrap();
        refused(&machine, "docs", why);
    }
    fs::write(&record, &text).unwrap();
    start(&machine, USER_SET, "docs").unwrap();
    fs::set_permissions(machine.state(), Permissions::from_mode(0o750)).unwrap();
    let error = start(&machine, USER_SET, "docs").unwrap_err();
    assert!(error.to_string().contains("mode 0700"), "{error}");
    fs::set_permissions(machine.state(), Permissions::from_mode(0o700)).unwrap();

    fs::remove_dir(machine.state().join("library/start")).unwrap();
    refused(&machine, "docs", "the directory in which it starts is gone");
    let used = install(&machine, &library, &grants, true).unwrap();
    assert_eq!(used.report.outcome, LibraryOutcome::Changed);
    start(&machine, USER_SET, "docs").unwrap();
}

#[test]
fn only_the_name_of_a_set_leads_to_one() {
    let machine = Machine::new();
    let id = "0123456789abcdef".repeat(2);
    assert_eq!(id.len(), SET_ID_DIGITS);
    let longer = format!("{id}0");
    let upper = id.to_uppercase();
    for (set, why) in [
        (id.as_str(), "there is no such set any more"),
        (&id[1..], "this is no name of a set"),
        (&longer, "this is no name of a set"),
        (&upper, "this is no name of a set"),
        ("..", "this is no name of a set"),
        ("", "this is no name of a set"),
        (USER_SET, "there is no such set any more"),
    ] {
        let error = start(&machine, set, "docs").unwrap_err();
        assert!(error.to_string().contains(why), "{set}: {error}");
    }
}

#[test]
fn a_header_needs_the_harness_to_have_the_secret() {
    let key = json!({ "credential": "docs" });
    let servers = json!({
        "docs": { "command": "sh", "env": { "KEY": key } },
        "remote": { "url": "https://mcp.example.com/", "headers": { "X-Key": key } },
        "unwanted": { "command": "sh", "env": { "KEY": key } },
    });
    let library = library("team", &[], servers);
    let wanted = |server: &LibraryServerName| server != &name("unwanted");
    let all = needed(&library, &[HarnessId::ClaudeCode], wanted);
    let found: Vec<_> = all
        .iter()
        .map(|one| (one.server.as_str(), one.in_header))
        .collect();
    assert_eq!(found, [("docs", false), ("remote", true)]);
}
