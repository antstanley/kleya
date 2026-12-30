use super::*;
use node_core::library::{
    assemble, limits::LIBRARY_REPORT_ITEMS_MAX, LibraryCause, LibraryItem, LibrarySources,
};
use serde_json::json;

fn library(name: &str) -> Library {
    let manifest = json!({
        "version": 1,
        "name": name,
        "harnesses": ["codex"],
        "mcp": {
            "docs": {
                "url": "https://example.com",
                "bearer": { "credential": "docs" },
            },
            "local": { "command": "serve" },
        },
    });
    let manifest = serde_json::from_value(manifest).unwrap();
    assemble(&manifest, LibrarySources::default()).unwrap().0
}

fn report(outcome: LibraryOutcome, library: Option<&Library>) -> LibraryReport {
    LibraryReport {
        name: library.map(|library| library.index().name.clone()),
        digest: library.map(|library| library.digest().clone()),
        outcome,
        stale: false,
        items: Vec::new(),
        items_total: 0,
        missing_commands: Vec::new(),
        credentials_needed: Vec::new(),
        credentials_expire: None,
        loose_files: Vec::new(),
    }
}

fn with_item(mut report: LibraryReport, state: LibraryItemState) -> LibraryReport {
    let is_conflict = state == LibraryItemState::Conflict;
    report.items.push(LibraryItem {
        item: ".codex/config.toml".into(),
        state,
        cause: is_conflict.then_some(LibraryCause::Syntax),
    });
    report.items_total += 1;
    report
}

#[test]
fn a_report_that_cannot_be_true_is_refused() {
    use LibraryItemState::{Conflict, Create, Missing, Modified};
    use LibraryOutcome::{Changed, Planned, Refused, Status, Unchanged};
    let (ours, other) = (library("team"), library("other"));
    let attach = |dry_run| Asked::Attach {
        library: &ours,
        dry_run,
    };
    let detach = |dry_run| Asked::Detach { dry_run };
    let refused = with_item(report(Refused, Some(&other)), Missing);
    for (asked, report, expected) in [
        (attach(false), report(Changed, Some(&ours)), true),
        (attach(false), report(Unchanged, Some(&ours)), true),
        (attach(false), report(Changed, Some(&other)), false),
        (attach(false), report(Changed, None), false),
        (attach(false), report(Planned, Some(&ours)), false),
        (attach(false), report(Status, Some(&ours)), false),
        (
            attach(false),
            with_item(report(Unchanged, Some(&ours)), Create),
            false,
        ),
        (attach(false), refused.clone(), true),
        (attach(true), refused.clone(), true),
        (attach(true), report(Refused, None), false),
        (
            attach(true),
            with_item(report(Refused, None), Create),
            false,
        ),
        (attach(true), report(Planned, None), true),
        (attach(true), report(Changed, Some(&ours)), false),
        (detach(false), report(Changed, None), true),
        (detach(false), report(Unchanged, None), true),
        (detach(false), report(Changed, Some(&ours)), false),
        (detach(false), refused.clone(), true),
        (detach(true), report(Planned, Some(&ours)), true),
        (detach(true), report(Changed, None), false),
        (Asked::Status, report(Status, Some(&other)), true),
        (Asked::Status, report(Changed, Some(&other)), false),
        (Asked::Status, refused, false),
    ] {
        assert_eq!(
            asked.is_answered_by(&report),
            expected,
            "{asked:?} {report:?}"
        );
    }
    // A change that was made, or can be, meets nothing that would have refused it.
    for state in [Conflict, Missing, Modified] {
        for (asked, report) in [
            (attach(false), report(Changed, Some(&ours))),
            (attach(true), report(Planned, None)),
            (detach(false), report(Changed, None)),
        ] {
            assert!(
                !asked.is_answered_by(&with_item(report, state)),
                "{asked:?}"
            );
        }
    }
    // Only what the Library has can be missing.
    let mut changed = report(Changed, Some(&ours));
    changed.missing_commands = vec![LibraryServerName::new("local").unwrap()];
    let variable = LibraryVariable::new("KLEYA_MCP_DOCS__AUTHORIZATION").unwrap();
    changed.credentials_needed = vec![variable];
    assert!(attach(false).is_answered_by(&changed));
    let mut forged = changed.clone();
    forged.missing_commands = vec![LibraryServerName::new("run-this").unwrap()];
    assert!(!attach(false).is_answered_by(&forged));
    // Nothing is missing for a Library that is gone.
    (forged.name, forged.digest) = (None, None);
    assert!(!detach(false).is_answered_by(&forged));
    changed.credentials_needed = vec![LibraryVariable::new("KLEYA_MCP_X__Y").unwrap()];
    assert!(!attach(false).is_answered_by(&changed));
}

#[test]
fn the_first_state_that_applies_counts() {
    let (ours, other) = (library("team"), library("other"));
    let is = |library| {
        let library: &Library = library;
        Here::Is(&library.index().name, library.digest())
    };
    let status = |library| report(LibraryOutcome::Status, library);
    let mut stale = status(Some(&ours));
    stale.stale = true;
    let drifted = with_item(stale.clone(), LibraryItemState::Modified);
    // One of the two is enough, whatever a Node says.
    let (mut renamed, mut changed) = (status(Some(&ours)), status(Some(&ours)));
    renamed.name = Some(other.index().name.clone());
    changed.digest = Some(other.digest().clone());
    for (report, here, state) in [
        (drifted.clone(), is(&ours), State::Drifted),
        (drifted, Here::Unknown, State::Drifted),
        (stale.clone(), is(&ours), State::Outdated),
        (stale, Here::Unknown, State::Outdated),
        (status(Some(&other)), is(&ours), State::Outdated),
        (renamed, is(&ours), State::Outdated),
        (changed, is(&ours), State::Outdated),
        (status(Some(&ours)), is(&ours), State::Current),
        (status(Some(&ours)), Here::Unknown, State::Unknown),
        (status(None), Here::Unknown, State::None),
        (status(None), is(&ours), State::None),
    ] {
        assert_eq!(state_of(&report, here), state, "{report:?}");
        let shown = serde_json::to_value(state).unwrap();
        assert_eq!(shown, state.as_str());
    }
}

#[test]
fn each_situation_has_its_exit_code() {
    use LibraryOutcome::{Changed, Planned, Refused, Status, Unchanged};
    let ours = library("team");
    let incomplete = |outcome| {
        let mut report = report(outcome, Some(&ours));
        report.missing_commands = vec![LibraryServerName::new("local").unwrap()];
        report
    };
    for (report, state, code) in [
        (report(Changed, Some(&ours)), Some(State::Current), 0),
        (report(Unchanged, Some(&ours)), Some(State::Current), 0),
        (report(Changed, None), Some(State::None), 0),
        (report(Planned, None), None, 0),
        (incomplete(Planned), None, 0),
        (incomplete(Changed), Some(State::Current), 1),
        (incomplete(Unchanged), Some(State::Current), 1),
        (incomplete(Refused), None, 2),
    ] {
        let result = LibraryNodeStatus::changed(At::Node("dev"), report);
        assert_eq!((result.state, result.code_of_change()), (state, code));
    }
    let here = Here::Is(&ours.index().name, ours.digest());
    let code = |report, here, is_named| {
        LibraryNodeStatus::reported(At::Node("dev"), report, here).code_of_status(is_named)
    };
    assert_eq!(code(report(Status, Some(&ours)), here, true), 0);
    assert_eq!(code(incomplete(Status), here, false), 1);
    assert_eq!(code(report(Status, Some(&ours)), Here::Unknown, false), 1);
    assert_eq!(code(report(Status, None), here, false), 0);
    assert_eq!(code(report(Status, None), here, true), 1);
    let lost = Error::Io(std::io::Error::other("a\u{1b}[2J\n".repeat(100)));
    let lost = LibraryNodeStatus::failed(At::Node("dev"), Some(State::Unreachable), &lost);
    assert_eq!(lost.code_of_status(false), 74);
    let reason = lost.reason.unwrap();
    assert!(reason.len() <= REMOTE_REASON_CHARS_MAX && !reason.contains(char::is_control));

    for (codes, code) in [
        (&[][..], 0),
        (&[0, 0], 0),
        (&[0, 1], 1),
        (&[1, 2, 0], 2),
        (&[2, 74, 1], 74),
    ] {
        assert_eq!(combined(codes), code);
    }
    let invalid = Error::ConfigInvalid { reason: "x".into() };
    let not_ready = Error::CloudInitFailed { status: "x".into() };
    assert_eq!(
        (code_of_error(&invalid), code_of_error(&not_ready)),
        (2, 74)
    );
}

#[test]
fn json_has_the_fields_of_the_schema() {
    let ours = library("team");
    let report = report(LibraryOutcome::Changed, Some(&ours));
    let json = serde_json::to_value(LibraryNodeStatus::changed(At::Node("dev"), report)).unwrap();
    assert_eq!(json["node"], "dev");
    assert_eq!(json["state"], "current");
    assert_eq!(json["report"]["items"], json!([]));
    assert!(json["reason"].is_null());
    let mut full = with_item(
        self::report(LibraryOutcome::Status, Some(&ours)),
        LibraryItemState::Conflict,
    );
    full.items_total = LIBRARY_REPORT_ITEMS_MAX as u64;
    full.validate().unwrap();
    let item = &serde_json::to_value(&full).unwrap()["items"][0];
    assert_eq!(item["cause"], "syntax");
}

#[test]
fn this_machine_has_a_path_and_words_of_its_own() {
    let ours = library("team");
    let done = report(LibraryOutcome::Changed, Some(&ours));
    let here =
        LibraryNodeStatus::changed(At::Machine(std::path::Path::new("/home/me")), done.clone());
    let json = serde_json::to_value(&here).unwrap();
    assert_eq!(
        (&json["place"], &json["path"]),
        (&json!("machine"), &json!("/home/me"))
    );
    assert!(json["node"].is_null());
    let node = LibraryNodeStatus::changed(At::Node("dev"), done);
    let json = serde_json::to_value(&node).unwrap();
    assert_eq!(
        (&json["place"], &json["node"]),
        (&json!("node"), &json!("dev"))
    );
    assert!(json["path"].is_null());
    assert_eq!((here.name(), node.name()), ("this machine", "dev"));
    // The text for a Node would name its machine settings, which nobody has here.
    for cause in [LibraryCause::Path, LibraryCause::Machine] {
        assert_ne!(here.cause(cause), node.cause(cause));
        assert_eq!(node.cause(cause), cause.reason());
    }
    assert_eq!(
        here.cause(LibraryCause::Exists),
        LibraryCause::Exists.reason()
    );
    let project = At::Project(std::path::Path::new("/home/me/app"));
    let project = LibraryNodeStatus::changed(project, report(LibraryOutcome::Changed, None));
    let json = serde_json::to_value(&project).unwrap();
    assert_eq!(json["place"], "project");
    assert!(json["node"].is_null() && json["path"] == "/home/me/app");
    assert_eq!(project.name(), "/home/me/app");
    // A second hard link is no conflict there, and the bound is that of an ignore file.
    for cause in [LibraryCause::Path, LibraryCause::Size] {
        assert_ne!(project.cause(cause), here.cause(cause));
    }
    for cause in [LibraryCause::Tracked, LibraryCause::Hidden] {
        assert_eq!(project.cause(cause), cause.reason());
    }
    let without = LibraryNodeStatus::reported(
        At::Machine(std::path::Path::new("/home/me")),
        report(LibraryOutcome::Status, None),
        Here::Unknown,
    );
    assert_eq!(
        (without.code_of_status(false), without.code_of_status(true)),
        (0, 1)
    );
}

#[test]
fn items_that_are_not_named_are_counted() {
    let whole = with_item(
        report(LibraryOutcome::Refused, None),
        LibraryItemState::Missing,
    );
    for (more, count) in [(0, None), (1, Some(1)), (7, Some(7))] {
        let mut report = whole.clone();
        report.items_total += more;
        assert_eq!(left_out(&report), count);
    }
}

#[test]
fn a_reason_is_bounded_and_visible() {
    let error = |text: String| Error::Io(std::io::Error::other(text));
    assert!(reason(&error("a\u{1b}[2J\nb".into())).ends_with("a[2Jb"));
    let max = REMOTE_REASON_CHARS_MAX;
    let prefix = error(String::new()).to_string().chars().count();
    for (length, shown) in [(max - 1, max - 1), (max, max), (max + 1, max)] {
        let text = reason(&error("\u{e4}".repeat(length - prefix)));
        assert_eq!(text.chars().count(), shown);
    }
}

#[test]
fn a_node_without_credentials_gets_the_command_that_sends_them() {
    use LibraryOutcome::{Changed, Planned, Refused, Status, Unchanged};
    let ours = library("team");
    let variable = LibraryVariable::new("KLEYA_MCP_DOCS__AUTHORIZATION").unwrap();
    for (outcome, when) in [
        (Changed, Some("to send them")),
        (Unchanged, Some("to send them")),
        (Planned, Some("once the Library is attached")),
        (Refused, None),
        (Status, None),
    ] {
        let mut report = report(outcome, Some(&ours));
        assert_eq!(advice_on_credentials(&report, "dev", "team"), None);
        report.credentials_needed.push(variable.clone());
        let advice = advice_on_credentials(&report, "dev box", "-odd/a b");
        let expected = when.map(|when| {
            format!(
                "servers of node 'dev box' start without 1 credential; {when}, run: kleya library \
                 creds sync './-odd/a b' --node 'dev box'"
            )
        });
        assert_eq!(advice, expected);
    }
}
