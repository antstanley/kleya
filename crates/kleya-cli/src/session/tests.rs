//! From names to a packet, with programs and a store in temporary directories.

use super::*;
use crate::creds::{store_tests, SecretStore, SecretValue};
use kleya_core::{
    limits::{PRESETS_MAX, SECRET_BYTES_MAX},
    model::primitives::SecretName,
    remote::Enrollment,
    secrets::PresetUse,
    sources::{Provider, SessionSource, SessionSources},
};
use std::{cell::RefCell, fs, os::unix::fs::PermissionsExt as _, path::PathBuf};

const MOCK_AUTH: &str = r#"
if [ "$1" = describe ]; then
  echo '{"identity":"alice","verified":true}'
else
  echo '{"identity":"alice","verified":true,"expires":4102444800,"values":{"GH_TOKEN":"synthetic-secret"}}'
fi"#;
const MARKER: &str = "marker-value-0815";
const HOUR: u64 = 3_600;

/// Somebody at a terminal who has decided before.
struct Person {
    can_ask: bool,
    /// Answers to the first questions. All others are yes.
    answers: Vec<bool>,
    asked: Vec<String>,
}

impl Person {
    fn who_answers(answers: &[bool]) -> Self {
        Self {
            can_ask: true,
            answers: answers.to_vec(),
            asked: Vec::new(),
        }
    }
}

impl Consent for Person {
    fn can_ask(&self) -> bool {
        self.can_ask
    }

    async fn ask(&mut self, facts: &[String], question: &str) -> Result<bool> {
        assert!(self.can_ask);
        let answer = self.answers.get(self.asked.len()).copied();
        self.asked.push(
            format!("{}\n{question}", facts.join("\n"))
                .trim()
                .to_owned(),
        );
        Ok(answer.unwrap_or(true))
    }
}

/// A machine of an operator, with plugins, bindings and stored secrets.
struct Machine {
    tmp: tempfile::TempDir,
    store: SecretStore,
    configured: SessionSources,
    provider: Option<PathBuf>,
    ttl_hours: Option<u64>,
    /// Of the Node.
    enrollment: Enrollment,
}

impl Machine {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        fs::create_dir(&bin).unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).unwrap();
        Self {
            store: SecretStore::at(tmp.path().join("creds"), None),
            tmp,
            configured: SessionSources::new(),
            provider: None,
            ttl_hours: None,
            enrollment: Enrollment::Secret,
        }
    }

    fn bin(&self) -> PathBuf {
        self.tmp.path().join("bin")
    }

    fn plugin(&self, name: &str, body: &str) -> PathBuf {
        let path = self.bin().join(format!("kleya-auth-{name}"));
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        path
    }

    fn put(&self, name: &str, variable: &str, value: &str) {
        let value = SecretValue::new(value.as_bytes()).unwrap();
        let (name, variable) = (store_tests::name(name), store_tests::variable(variable));
        self.store.store(&name, variable, value, 1).unwrap();
    }

    async fn authorize(&self, uses: &str, person: &mut Person) -> Result<Authorized> {
        let uses: Result<Vec<PresetUse>> = uses.split_whitespace().map(str::parse).collect();
        let uses = uses?;
        let bin = self.bin();
        let sources = Sources {
            provider: self.provider.clone(),
            bin_dir: Some(&bin),
            configured: &self.configured,
            store: &self.store,
        };
        let terms = Terms {
            receiver: Receiver::Node {
                handle: "dev",
                host_id: "box-1",
                enrollment: self.enrollment,
            },
            purpose: Purpose::Space {
                name: "work",
                ttl_hours: self.ttl_hours,
            },
        };
        Plan::resolve(&uses, &sources)?
            .authorize(&terms, person)
            .await
    }

    /// Approve `name` as it is stored now, for the time from `given` to `expires`.
    fn approve(&self, name: &str, given: u64, expires: u64) {
        let info = self.store.info(&store_tests::name(name)).unwrap().unwrap();
        self.write_approval(name, info.fingerprint.as_str(), given, expires);
    }

    /// The same for the servers `mcp` as they are now.
    fn approve_for(&self, name: &str, mcp: &serde_json::Value, given: u64, expires: u64) {
        let library = servers::tests::library(mcp);
        let name = store_tests::name(name);
        let info = self.store.info(&name).unwrap().unwrap();
        self.write(
            name.as_str(),
            &serde_json::json!({
                "version": "1", "fingerprint": info.fingerprint.as_str(), "given": given,
                "expires": expires, "servers": servers_with(&needs_of(&library).unwrap(), &name),
            }),
        );
    }

    fn write_approval(&self, name: &str, fingerprint: &str, given: u64, expires: u64) {
        let approval = serde_json::json!({
            "version": "1", "fingerprint": fingerprint, "given": given, "expires": expires,
        });
        self.write(name, &approval);
    }

    fn write(&self, name: &str, approval: &serde_json::Value) {
        let dir = self.tmp.path().join("creds/approvals");
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.join(format!("{name}.json"));
        fs::write(&path, approval.to_string()).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    }

    /// With somebody who agrees to everything.
    async fn granted(&self, uses: &str) -> Result<Authorized> {
        self.authorize(uses, &mut Person::who_answers(&[])).await
    }

    async fn refusal(&self, uses: &str) -> Error {
        match self.granted(uses).await {
            Ok(_) => panic!("{uses} was not refused"),
            Err(error) => error,
        }
    }
}

fn grant(expires: u64, values: &str) -> String {
    format!(
        "if [ \"$1\" = describe ]; then echo '{{\"identity\":\"alice\",\"verified\":true}}'; else \
         echo '{{\"identity\":\"alice\",\"verified\":true,\"expires\":{expires},\
         \"values\":{{{values}}}}}'; fi"
    )
}

#[tokio::test]
async fn a_plugin_in_the_bin_dir_supplies_a_preset() {
    let machine = Machine::new();
    machine.plugin("github", MOCK_AUTH);
    let mut person = Person::who_answers(&[]);
    let got = machine.authorize("github", &mut person).await.unwrap();
    assert_eq!(got.packet.values["GH_TOKEN"], "synthetic-secret");
    assert!(got.bytes.len() <= SESSION_PACKET_MAX && got.stored.is_empty());
    let asked = person.asked.concat();
    assert!(asked.contains("alice") && !asked.contains("synthetic-secret"));
    assert!(asked.contains("space:work on node 'dev' (box-1)?"));
}

#[tokio::test]
async fn declined_consent_and_bad_grants_send_nothing() {
    let mut machine = Machine::new();
    let provider = machine.plugin("other", MOCK_AUTH);
    machine.provider = Some(provider);
    let mut person = Person::who_answers(&[false]);
    let declined = machine.authorize("github", &mut person).await;
    assert!(matches!(declined, Err(Error::UserAborted)));
    let identity = r#"alice","verified":true,"expires"#;
    for body in [
        MOCK_AUTH.replace(identity, r#"bob","verified":true,"expires"#),
        MOCK_AUTH.replace(identity, r#"alice","verified":false,"expires"#),
        MOCK_AUTH.replace(r#""verified":true}"#, r#""verified":false}"#),
        MOCK_AUTH.replace("4102444800", "1"),
        MOCK_AUTH.replace("GH_TOKEN", "UNEXPECTED"),
    ] {
        assert_ne!(body, MOCK_AUTH);
        machine.plugin("other", &body);
        let refusal = machine.refusal("github").await;
        assert!(matches!(refusal, Error::ConfigInvalid { .. }), "{refusal}");
        assert!(!refusal.to_string().contains("synthetic"));
    }
}

#[tokio::test]
async fn a_reply_outside_the_protocol_is_an_io_error_that_does_not_quote_it() {
    let machine = Machine::new();
    for broken in [
        "echo not-json-synthetic-secret",
        "printf '\\377'",
        r#"echo '{"identity":"alice","verified":true,"expires":1,"note":"synthetic-secret"}'"#,
        "head -c 131073 /dev/zero | tr '\\0' x",
    ] {
        for phase in ["describe", "issue"] {
            let body = format!("if [ \"$1\" = {phase} ]; then {broken}; exit; fi\n{MOCK_AUTH}");
            machine.plugin("github", &body);
            let refusal = machine.refusal("github").await;
            assert!(matches!(refusal, Error::Io(_)), "{body}: {refusal}");
            let text = refusal.to_string();
            let quotes = text.contains("synthetic") || text.contains("note");
            assert!(!quotes, "{text}");
        }
    }
}

#[tokio::test]
async fn a_question_that_cannot_be_printed_ends_the_authorization() {
    struct Deaf;
    impl Consent for Deaf {
        fn can_ask(&self) -> bool {
            true
        }
        async fn ask(&mut self, _: &[String], _: &str) -> Result<bool> {
            Err(io("closed"))
        }
    }
    let machine = Machine::new();
    machine.put("npm", "NPM_TOKEN", MARKER);
    let uses = ["npm".parse().unwrap()];
    let configured = SessionSources::new();
    let sources = Sources {
        provider: None,
        bin_dir: None,
        configured: &configured,
        store: &machine.store,
    };
    let terms = Terms {
        receiver: Receiver::ThisMachine,
        purpose: Purpose::Space {
            name: "work",
            ttl_hours: None,
        },
    };
    let plan = Plan::resolve(&uses, &sources).unwrap();
    let outcome = plan.authorize(&terms, &mut Deaf).await;
    assert!(matches!(outcome, Err(Error::Io(_))));
}

#[tokio::test]
async fn all_stored_secrets_are_in_one_question() {
    let machine = Machine::new();
    machine.put("agent", "CLAUDE_CODE_OAUTH_TOKEN", "first");
    machine.put("npm", "NPM_TOKEN", MARKER);
    let mut person = Person::who_answers(&[]);
    let before = now_unix().unwrap();
    let uses = "agent npm=NODE_AUTH_TOKEN npm";
    let got = machine.authorize(uses, &mut person).await.unwrap();
    let values: Vec<_> = got.packet.values.iter().collect();
    assert_eq!(values.len(), 3);
    assert_eq!(got.packet.values["CLAUDE_CODE_OAUTH_TOKEN"], "first");
    assert_eq!(got.packet.values["NODE_AUTH_TOKEN"], MARKER);
    assert_eq!(got.packet.values["NPM_TOKEN"], MARKER);
    let ends = before + 24 * HOUR..=now_unix().unwrap() + 24 * HOUR;
    assert!(ends.contains(&got.packet.expires));
    let [asked] = &person.asked[..] else {
        panic!("{:?}", person.asked);
    };
    let lines: Vec<&str> = asked.lines().collect();
    let print = got.stored[1].info.fingerprint.as_str();
    assert!(got.stored.iter().all(|it| !it.approved));
    assert_eq!(lines.len(), 5);
    assert!(lines[0].starts_with("Programs on the Node can read and keep these secrets"));
    assert_eq!(
        lines[2],
        format!("  npm    NODE_AUTH_TOKEN          {print}")
    );
    assert!(lines[4].starts_with("Send them to node 'dev' (box-1) for programs in space 'work'"));
    assert!(lines[4].ends_with(" UTC?"));
    assert!(!asked.contains("marker") && !asked.contains("first"));
}

#[tokio::test]
async fn one_no_sends_nothing_and_reads_no_value() {
    let machine = Machine::new();
    machine.put("npm", "NPM_TOKEN", MARKER);
    let issued = machine.tmp.path().join("issued");
    let marks = format!(
        "[ \"$1\" = describe ] || touch {}\n{MOCK_AUTH}",
        issued.display()
    );
    machine.plugin("github", &marks);
    for answers in [&[false][..], &[true, false]] {
        let mut person = Person::who_answers(answers);
        let outcome = machine.authorize("github npm", &mut person).await;
        assert!(matches!(outcome, Err(Error::UserAborted)));
        assert!(!issued.exists(), "nothing is issued before every yes");
        assert_eq!(person.asked.len(), answers.len());
    }
}

#[tokio::test]
async fn without_a_person_nothing_is_asked_or_sent() {
    let machine = Machine::new();
    machine.put("npm", "NPM_TOKEN", MARKER);
    let mut nobody = Person::who_answers(&[]);
    nobody.can_ask = false;
    let outcome = machine.authorize("npm", &mut nobody).await;
    assert!(matches!(outcome, Err(Error::UserAborted)));
    assert_eq!(nobody.asked.len(), 0);
}

#[tokio::test]
async fn only_the_first_source_counts() {
    let mut machine = Machine::new();
    machine.put("npm", "NPM_TOKEN", MARKER);
    let used = |person: &Person| person.asked.concat();
    let mut person = Person::who_answers(&[]);
    machine.authorize("npm", &mut person).await.unwrap();
    assert!(used(&person).contains("can read and keep"));
    // A binding comes before the stored secret, also if it does not work.
    let binding = SessionSource {
        provider: Provider::MacosKeychain,
        selector: "npm".into(),
        identity: "of-the-binding".into(),
    };
    machine.configured.insert("npm".into(), binding);
    let refusal = machine.refusal("npm").await.to_string();
    assert!(refusal.contains("npm via macos-keychain"), "{refusal}");
    // A plugin comes before both.
    machine.plugin("npm", &grant(4_102_444_800, "\"NPM_TOKEN\":\"of-plugin\""));
    let got = machine.granted("npm").await;
    assert_eq!(got.unwrap().packet.values["NPM_TOKEN"], "of-plugin");
    // KLEYA_SESSION_PROVIDER comes before all.
    let provider = machine.plugin("x", &grant(4_102_444_800, "\"NPM_TOKEN\":\"of-provider\""));
    machine.provider = Some(provider);
    let got = machine.granted("npm").await;
    assert_eq!(got.unwrap().packet.values["NPM_TOKEN"], "of-provider");
}

#[tokio::test]
async fn a_plugin_for_another_name_gives_one_secret() {
    let machine = Machine::new();
    for (values, is_taken) in [
        ("\"DOCS_TOKEN\":\"x\"", true),
        ("\"DATABASE_URL\":\"x\"", true),
        ("\"DOCS_TOKEN\":\"x\",\"DOCS_KEY\":\"y\"", false),
        ("", false),
        ("\"PATH\":\"x\"", false),
        ("\"GIT_AUTHOR_NAME\":\"x\"", false),
        ("\"DOCS_TOKEN\":\"\"", false),
    ] {
        machine.plugin("docs", &grant(4_102_444_800, values));
        let got = machine.granted("docs").await;
        assert_eq!(got.is_ok(), is_taken, "{values}");
    }
    machine.plugin("docs", &grant(4_102_444_800, "\"DOCS_TOKEN\":\"x\""));
    let mut person = Person::who_answers(&[]);
    let got = machine.authorize("docs=OTHER_KEY", &mut person).await;
    assert_eq!(got.unwrap().packet.values["OTHER_KEY"], "x");
    assert!(person.asked[0].contains("docs alice as OTHER_KEY via external"));
}

#[tokio::test]
async fn a_session_without_a_real_end_is_refused_and_does_not_stop_kleya() {
    let mut machine = Machine::new();
    machine.plugin("docs", &grant(u64::MAX, "\"DOCS_TOKEN\":\"x\""));
    let refusal = machine.refusal("docs").await;
    assert!(matches!(refusal, Error::ConfigInvalid { .. }), "{refusal}");
    machine.ttl_hours = Some(1);
    assert!(matches!(
        machine.refusal("docs").await,
        Error::ConfigInvalid { .. }
    ));
}

#[tokio::test]
async fn a_missing_secret_names_the_command_that_stores_it() {
    let machine = Machine::new();
    machine.put("npm", "NPM_TOKEN", MARKER);
    for (uses, help) in [
        ("npm docs", "kleya creds store docs --variable DOCS_TOKEN"),
        (
            "npm agent",
            "claude setup-token, and store it with: kleya creds store agent",
        ),
    ] {
        let text = machine.refusal(uses).await.to_string();
        assert!(text.ends_with(help), "{text}");
        assert!(text.contains("is not stored on this machine. Nothing was sent."));
    }
    let text = machine.refusal("npm aws").await.to_string();
    assert!(text.contains("credentials.aws"), "{text}");
}

#[tokio::test]
async fn a_variable_has_one_value_and_an_agent_one_login() {
    let machine = Machine::new();
    machine.put("agent", "CLAUDE_CODE_OAUTH_TOKEN", "a");
    machine.put("codex", "CODEX_API_KEY", "b");
    machine.put("npm", "NPM_TOKEN", "c");
    machine.put("other", "NPM_TOKEN", "d");
    machine.plugin("github", MOCK_AUTH);
    for (uses, words) in [
        ("npm npm", "both set NPM_TOKEN"),
        ("npm other", "npm and other both set NPM_TOKEN"),
        ("npm=GH_TOKEN github", "both set GH_TOKEN"),
        ("agent codex", "both the login of an agent"),
        ("agent npm=OPENAI_API_KEY", "both the login of an agent"),
        (
            "agent agent=ANTHROPIC_API_KEY",
            "both the login of an agent",
        ),
    ] {
        let mut person = Person::who_answers(&[]);
        let Err(refusal) = machine.authorize(uses, &mut person).await else {
            panic!("{uses}");
        };
        assert!(refusal.to_string().contains(words), "{refusal}");
        assert!(person.asked.is_empty(), "refused before anybody is asked");
    }
    // Which login a plugin supplies is only known after it has.
    machine.plugin("agent", &grant(4_102_444_800, "\"OPENAI_API_KEY\":\"x\""));
    let refusal = machine.refusal("agent codex").await.to_string();
    assert!(refusal.contains("both the login of an agent"), "{refusal}");
    let both = machine.granted("npm other=OTHER_TOKEN").await;
    assert_eq!(both.unwrap().packet.values.len(), 2);
}

#[tokio::test]
async fn a_command_names_1_to_16_secrets() {
    let machine = Machine::new();
    let uses = |count: usize| {
        let names: Vec<String> = (0..count).map(|at| format!("s{at}=S{at}_TOKEN")).collect();
        names.join(" ")
    };
    for at in 0..=PRESETS_MAX {
        machine.put(&format!("s{at}"), "NPM_TOKEN", "x");
    }
    for (count, is_allowed) in [
        (0, false),
        (1, true),
        (PRESETS_MAX - 1, true),
        (PRESETS_MAX, true),
        (PRESETS_MAX + 1, false),
    ] {
        let mut person = Person::who_answers(&[]);
        let got = machine.authorize(&uses(count), &mut person).await;
        assert_eq!(got.is_ok(), is_allowed, "{count}");
    }
}

#[tokio::test]
async fn a_packet_that_is_too_large_is_refused_as_a_whole() {
    let machine = Machine::new();
    let long = "x".repeat(SECRET_BYTES_MAX);
    let names: Vec<String> = (0..6).map(|at| format!("s{at}=S{at}_TOKEN")).collect();
    for at in 0..6 {
        machine.put(&format!("s{at}"), "NPM_TOKEN", &long);
    }
    let few = machine.granted(&names[..5].join(" ")).await;
    assert!(few.is_ok());
    let text = machine.refusal(&names.join(" ")).await.to_string();
    assert!(text.contains("48 KiB") && !text.contains("xxx"), "{text}");
}

#[tokio::test]
async fn ttl_hours_sets_the_end_for_a_stored_secret_and_only_shortens_others() {
    let mut machine = Machine::new();
    machine.put("npm", "NPM_TOKEN", "x");
    let now = now_unix().unwrap();
    machine.plugin("docs", &grant(now + 2 * HOUR, "\"DOCS_TOKEN\":\"x\""));
    for (uses, ttl_hours, hours) in [
        ("npm", None, 24),
        ("npm", Some(168), 168),
        ("npm", Some(1), 1),
        ("docs", None, 2),
        ("docs", Some(168), 2),
        ("docs", Some(1), 1),
        ("docs npm", Some(168), 2),
    ] {
        machine.ttl_hours = ttl_hours;
        let got = machine.granted(uses).await;
        let ends = got.unwrap().packet.expires;
        let expected = now + hours * HOUR;
        assert!(
            (expected..expected + 60).contains(&ends),
            "{uses} {ttl_hours:?}"
        );
    }
}

#[tokio::test]
async fn a_secret_that_changes_while_the_question_waits_is_not_sent() {
    struct Changes<'a>(&'a Machine, RefCell<u8>);
    impl Consent for Changes<'_> {
        fn can_ask(&self) -> bool {
            true
        }
        async fn ask(&mut self, _: &[String], _: &str) -> Result<bool> {
            *self.1.borrow_mut() += 1;
            self.0.put("npm", "NPM_TOKEN", "other");
            Ok(true)
        }
    }
    let machine = Machine::new();
    machine.put("npm", "NPM_TOKEN", MARKER);
    let uses = ["npm".parse().unwrap()];
    let sources = Sources {
        provider: None,
        bin_dir: None,
        configured: &machine.configured,
        store: &machine.store,
    };
    let terms = Terms {
        receiver: Receiver::ThisMachine,
        purpose: Purpose::Space {
            name: "work",
            ttl_hours: None,
        },
    };
    let plan = Plan::resolve(&uses, &sources).unwrap();
    let mut person = Changes(&machine, RefCell::new(0));
    let Err(refusal) = plan.authorize(&terms, &mut person).await else {
        panic!("sent");
    };
    assert!(refusal.to_string().contains("just been stored again"));
    assert_eq!(*person.1.borrow(), 1);
}

#[test]
fn a_copy_lives_for_1_to_168_hours() {
    for (hours, is_allowed) in [
        (Some(0), false),
        (Some(1), true),
        (Some(167), true),
        (Some(168), true),
        (Some(169), false),
        (Some(u64::MAX), false),
        (None, true),
    ] {
        assert_eq!(check_ttl(hours).is_ok(), is_allowed, "{hours:?}");
    }
}

#[test]
fn a_name_that_is_no_preset_has_the_variable_of_a_secret() {
    assert!(variables_of("npm").is_none());
    for preset in kleya_core::secrets::SESSION_PRESETS {
        let variables = variables_of(preset).unwrap();
        for variable in variables {
            let is_valid = kleya_core::secrets::is_credential_variable(variable);
            assert!(is_valid, "{variable} would be refused by kleya-spaced");
        }
        assert!(SecretName::new(*preset).is_ok());
    }
}

fn nobody() -> Person {
    let mut person = Person::who_answers(&[]);
    person.can_ask = false;
    person
}

#[tokio::test]
async fn an_approved_secret_needs_no_answer_and_no_terminal() {
    let machine = Machine::new();
    machine.put("npm", "NPM_TOKEN", MARKER);
    let now = now_unix().unwrap();
    machine.approve("npm", now, now + HOUR);
    for can_ask in [true, false] {
        let mut person = nobody();
        person.can_ask = can_ask;
        let uses = "npm npm=NODE_AUTH_TOKEN";
        let got = machine.authorize(uses, &mut person).await.unwrap();
        assert_eq!(got.packet.values.len(), 2, "whatever the variable is");
        assert!(got.stored.iter().all(|it| it.approved));
        assert_eq!((got.copy_hours, person.asked.len()), (Some(24), 0));
    }
}

#[tokio::test]
async fn an_approval_answers_for_nothing_but_its_secret() {
    let mut machine = Machine::new();
    machine.put("npm", "NPM_TOKEN", MARKER);
    machine.put("docs", "DOCS_TOKEN", "x");
    machine.plugin("github", MOCK_AUTH);
    let now = now_unix().unwrap();
    machine.approve("npm", now, now + HOUR);
    for uses in ["npm docs", "docs", "npm github", "github"] {
        let outcome = machine.authorize(uses, &mut nobody()).await;
        assert!(matches!(outcome, Err(Error::UserAborted)), "{uses}");
    }
    // Only the others are in the question.
    let mut person = Person::who_answers(&[]);
    let got = machine.authorize("npm docs github", &mut person).await;
    let approved: Vec<_> = got.unwrap().stored.iter().map(|it| it.approved).collect();
    assert_eq!(approved, [true, false]);
    let [session, stored] = &person.asked[..] else {
        panic!("{:?}", person.asked);
    };
    assert!(session.contains("github alice"));
    assert!(
        stored.contains("docs") && !stored.contains("npm"),
        "{stored}"
    );

    // What a plugin gives under the approved name is something else.
    machine.plugin("npm", &grant(4_102_444_800, "\"NPM_TOKEN\":\"x\""));
    let outcome = machine.authorize("npm", &mut nobody()).await;
    assert!(matches!(outcome, Err(Error::UserAborted)));
    fs::remove_file(machine.bin().join("kleya-auth-npm")).unwrap();
    // Neither is what the configuration or the Space names as its own source.
    let binding = SessionSource {
        provider: Provider::MacosKeychain,
        selector: "a".into(),
        identity: "b".into(),
    };
    machine.configured.insert("npm".into(), binding);
    let outcome = machine.authorize("npm", &mut nobody()).await;
    assert!(matches!(outcome, Err(Error::UserAborted)));
    machine.configured = SessionSources::new();
    assert!(machine.authorize("npm", &mut nobody()).await.is_ok());
    machine.provider = Some(machine.plugin("x", &grant(4_102_444_800, "\"NPM_TOKEN\":\"x\"")));
    let outcome = machine.authorize("npm", &mut nobody()).await;
    assert!(matches!(outcome, Err(Error::UserAborted)));
}

#[tokio::test]
async fn a_question_despite_an_approval_says_why() {
    let mut machine = Machine::new();
    machine.put("npm", "NPM_TOKEN", MARKER);
    let mut person = Person::who_answers(&[]);
    machine.authorize("npm", &mut person).await.unwrap();
    assert!(person.asked[0].starts_with("Programs on the Node"));

    let now = now_unix().unwrap();
    machine.approve("npm", now - 2 * HOUR, now - HOUR);
    let mut person = Person::who_answers(&[]);
    let uses = "npm npm=NODE_AUTH_TOKEN";
    machine.authorize(uses, &mut person).await.unwrap();
    let asked = &person.asked[0];
    assert_eq!(asked.matches("needs an answer").count(), 1, "{asked}");
    assert!(asked.contains("its approval ended at"), "{asked}");

    machine.approve("npm", now, now + HOUR);
    machine.enrollment = Enrollment::Fingerprint;
    let mut person = Person::who_answers(&[]);
    machine.authorize("npm", &mut person).await.unwrap();
    assert!(person.asked[0].contains("was enrolled by hand"));
}

#[tokio::test]
async fn an_approval_covers_a_copy_for_at_most_24_hours() {
    let mut machine = Machine::new();
    machine.put("npm", "NPM_TOKEN", MARKER);
    let now = now_unix().unwrap();
    machine.approve("npm", now, now + HOUR);
    for (ttl_hours, is_covered) in [
        (None, true),
        (Some(1), true),
        (Some(23), true),
        (Some(24), true),
        (Some(25), false),
        (Some(168), false),
    ] {
        machine.ttl_hours = ttl_hours;
        let outcome = machine.authorize("npm", &mut nobody()).await;
        assert_eq!(outcome.is_ok(), is_covered, "{ttl_hours:?}");
    }
}

#[tokio::test]
async fn what_ends_an_approval_after_the_first_check_stops_the_delivery() {
    let machine = Machine::new();
    machine.put("docs", "DOCS_TOKEN", "x");
    let now = now_unix().unwrap();
    let launched = Receiver::Node {
        handle: "dev",
        host_id: "box-1",
        enrollment: Enrollment::Secret,
    };
    let by_hand = Receiver::Node {
        handle: "dev",
        host_id: "box-1",
        enrollment: Enrollment::Fingerprint,
    };
    for case in [
        "kept", "ended", "ran out", "replaced", "removed", "by hand", "set back",
    ] {
        machine.put("npm", "NPM_TOKEN", MARKER);
        machine.approve("npm", now, now + HOUR);
        // Docs is not approved, and a person has just agreed to it.
        let mut person = Person::who_answers(&[]);
        let mut got = machine.authorize("npm docs", &mut person).await.unwrap();
        let mut receiver = launched;
        let npm = store_tests::name("npm");
        match case {
            "ended" => {
                let approvals = machine.tmp.path().join("creds/approvals/npm.json");
                fs::remove_file(approvals).unwrap();
            }
            "ran out" => machine.approve("npm", now - 2 * HOUR, now),
            "replaced" => machine.put("npm", "NPM_TOKEN", MARKER),
            "removed" => machine.store.remove(&npm).unwrap(),
            "by hand" => receiver = by_hand,
            // As if the packet had been made an hour later than now.
            "set back" => got.packet.expires += HOUR,
            _ => {}
        }
        match delivery::still_approved(&machine.store, receiver, &got.outgoing()) {
            Ok(approved) => {
                assert_eq!(case, "kept");
                assert_eq!(approved.len(), 1);
                let (sent, until) = approved[0];
                assert_eq!((&sent.info.name, until), (&npm, now + HOUR));
            }
            Err(error) => {
                assert_ne!(case, "kept");
                assert!(matches!(error, Error::UserAborted), "{case}: {error}");
            }
        }
    }
}

/// The servers that most tests have: one secret for two of them, and one for a program.
fn servers() -> serde_json::Value {
    serde_json::json!({
        "docs": {"url": "https://mcp.example.com/docs", "bearer": {"credential": "docs"}},
        "issues": {"command": "sh", "env": {"ISSUES_TOKEN": {"credential": "github"}}},
        "search": {"command": "sh", "args": ["-x"], "env": {"SEARCH_KEY": {"credential": "docs"}}},
    })
}

/// What the servers of a Library would get.
struct Delivered {
    packet: node_core::library::LibraryPacket,
    stored: Vec<StoredUse>,
}

impl Machine {
    /// Ask for the credentials of the servers `mcp`, and get them.
    async fn for_servers(&self, mcp: &serde_json::Value, person: &mut Person) -> Result<Delivered> {
        let library = servers::tests::library(mcp);
        let needs = needs_of(&library)?;
        let names: std::collections::BTreeSet<_> = needs.iter().map(Need::secret).collect();
        let uses = names.into_iter().map(|name| PresetUse {
            name: name.clone(),
            variable: None,
        });
        let uses: Vec<_> = uses.collect();
        let bin = self.bin();
        let sources = Sources {
            provider: self.provider.clone(),
            bin_dir: Some(&bin),
            configured: &self.configured,
            store: &self.store,
        };
        let plan = Plan::for_servers(&uses, &sources)?;
        let to = ToServers {
            library: "team",
            needs: &needs,
            changed_on_node: false,
        };
        let terms = Terms {
            receiver: Receiver::Node {
                handle: "dev",
                host_id: "box-1",
                enrollment: self.enrollment,
            },
            purpose: Purpose::Servers {
                to,
                ttl_hours: self.ttl_hours,
            },
        };
        let consented = plan.ask(&terms, person).await?;
        let got = ForServers::issue(&consented, &library, to)?;
        Ok(Delivered {
            packet: got.packet().clone(),
            stored: got.stored().to_vec(),
        })
    }
}

#[tokio::test]
async fn the_question_names_each_server_and_each_gets_only_its_own_value() {
    let machine = Machine::new();
    machine.put("docs", "DOCS_TOKEN", MARKER);
    machine.plugin("github", MOCK_AUTH);
    let mut person = Person::who_answers(&[]);
    let got = machine.for_servers(&servers(), &mut person).await.unwrap();
    let values = got.packet.values.iter();
    let values: Vec<_> = values.map(|(k, v)| (k.as_str(), v.as_str())).collect();
    assert_eq!(
        values,
        [
            ("KLEYA_MCP_DOCS__AUTHORIZATION", "Bearer marker-value-0815"),
            ("KLEYA_MCP_ISSUES__ISSUES_TOKEN", "synthetic-secret"),
            ("KLEYA_MCP_SEARCH__SEARCH_KEY", MARKER),
        ]
    );
    let [session, stored] = &person.asked[..] else {
        panic!("{:?}", person.asked);
    };
    assert!(
        session.ends_with(" for issues (sh) on node 'dev' (box-1)?"),
        "{session}"
    );
    let info = machine.store.info(&store_tests::name("docs")).unwrap();
    let print = info.unwrap().fingerprint;
    let lines: Vec<&str> = stored.lines().collect();
    assert_eq!(lines.len(), 4, "{stored}");
    assert_eq!(
        lines[1],
        format!("  docs  {print}  for docs (https://mcp.example.com/docs)")
    );
    assert_eq!(lines[2], format!("  docs  {print}  for search (sh -x)"));
    assert!(lines[3].starts_with("Send them to node 'dev' (box-1) for these servers, until "));
    assert!(!person.asked.concat().contains("marker"));
    // One entry in the list of deliveries for each server.
    let delivered = got.stored.iter().map(|it| it.delivered_as.to_string());
    let delivered: Vec<_> = delivered.collect();
    assert_eq!(delivered, [values[0].0, values[2].0]);
}

#[tokio::test]
async fn an_approval_for_programs_covers_no_server() {
    let machine = Machine::new();
    machine.put("docs", "DOCS_TOKEN", MARKER);
    let now = now_unix().unwrap();
    machine.approve("docs", now, now + HOUR);
    let docs = serde_json::json!({"docs": servers()["docs"]});
    let outcome = machine.for_servers(&docs, &mut nobody()).await;
    assert!(matches!(outcome, Err(Error::UserAborted)));
    let mut person = Person::who_answers(&[]);
    let got = machine.for_servers(&docs, &mut person).await.unwrap();
    assert!(got.stored.iter().all(|it| !it.approved));
    let asked = &person.asked[0];
    assert!(asked.contains("needs an answer: its approval is for programs"));
    let mut person = Person::who_answers(&[false]);
    let outcome = machine.for_servers(&docs, &mut person).await;
    assert!(matches!(outcome, Err(Error::UserAborted)));
}

#[tokio::test]
async fn an_approval_for_servers_sends_to_them_with_nobody_there() {
    let mut machine = Machine::new();
    machine.put("docs", "DOCS_TOKEN", MARKER);
    let now = now_unix().unwrap();
    let mut mcp = servers();
    mcp.as_object_mut().unwrap().remove("issues");
    machine.approve_for("docs", &mcp, now, now + HOUR);
    let got = machine.for_servers(&mcp, &mut nobody()).await.unwrap();
    assert_eq!(got.packet.values.len(), 2);
    assert!(got.stored.iter().all(|it| it.approved));
    // Fewer servers are covered too, and programs are not.
    let docs = serde_json::json!({"docs": mcp["docs"]});
    machine.for_servers(&docs, &mut nobody()).await.unwrap();
    let outcome = machine.authorize("docs", &mut nobody()).await;
    assert!(matches!(outcome, Err(Error::UserAborted)));
    // Neither is a server that gets another credential.
    machine.plugin("github", MOCK_AUTH);
    let outcome = machine.for_servers(&servers(), &mut nobody()).await;
    assert!(matches!(outcome, Err(Error::UserAborted)));

    let mut changed = mcp.clone();
    changed["search"]["args"] = serde_json::json!(["-y"]);
    let outcome = machine.for_servers(&changed, &mut nobody()).await;
    assert!(matches!(outcome, Err(Error::UserAborted)));
    // One server that has changed is enough for a question about all that get the secret.
    let mut person = Person::who_answers(&[]);
    let got = machine.for_servers(&changed, &mut person).await.unwrap();
    assert!(got.stored.iter().all(|it| !it.approved));
    let [asked] = &person.asked[..] else {
        panic!("{:?}", person.asked);
    };
    assert!(asked.contains("the server 'search' has changed"), "{asked}");
    assert!(asked.contains("for docs (") && asked.contains("for search (sh -y)"));

    machine.ttl_hours = Some(25);
    let outcome = machine.for_servers(&mcp, &mut nobody()).await;
    assert!(matches!(outcome, Err(Error::UserAborted)));
    machine.ttl_hours = None;
    machine.enrollment = Enrollment::Fingerprint;
    let outcome = machine.for_servers(&mcp, &mut nobody()).await;
    assert!(matches!(outcome, Err(Error::UserAborted)));
}

#[tokio::test]
async fn an_approval_for_other_servers_after_the_first_check_sends_nothing() {
    let machine = Machine::new();
    machine.put("docs", "DOCS_TOKEN", MARKER);
    let now = now_unix().unwrap();
    let mcp = serde_json::json!({"docs": servers()["docs"]});
    let other = serde_json::json!({"docs": servers()["search"]});
    machine.approve_for("docs", &mcp, now, now + HOUR);
    let got = machine.for_servers(&mcp, &mut nobody()).await.unwrap();
    let library = servers::tests::library(&mcp);
    let needs = needs_of(&library).unwrap();
    let outgoing = Outgoing {
        stored: &got.stored,
        servers: Some(ToServers {
            library: "team",
            needs: &needs,
            changed_on_node: false,
        }),
        copy_hours: Some(24),
        expires: got.packet.expires,
    };
    let receiver = Receiver::Node {
        handle: "dev",
        host_id: "box-1",
        enrollment: Enrollment::Secret,
    };
    let still = || delivery::still_approved(&machine.store, receiver, &outgoing);
    assert_eq!(still().unwrap().len(), 1);
    machine.approve_for("docs", &other, now, now + HOUR);
    assert!(matches!(still(), Err(Error::UserAborted)));
    machine.approve("docs", now, now + HOUR);
    assert!(matches!(still(), Err(Error::UserAborted)));
}

#[tokio::test]
async fn the_first_credential_that_ends_ends_all_of_them() {
    let mut machine = Machine::new();
    machine.put("docs", "DOCS_TOKEN", MARKER);
    let now = now_unix().unwrap();
    machine.plugin("github", &grant(now + 2 * HOUR, "\"GH_TOKEN\":\"x\""));
    let docs = serde_json::json!({"docs": servers()["docs"]});
    let issues = serde_json::json!({"issues": servers()["issues"]});
    for (mcp, ttl_hours, hours) in [
        (&docs, None, 24),
        (&docs, Some(168), 168),
        (&issues, None, 2),
        (&issues, Some(1), 1),
        (&servers(), Some(168), 2),
        (&servers(), Some(1), 1),
    ] {
        machine.ttl_hours = ttl_hours;
        let mut person = Person::who_answers(&[]);
        let got = machine.for_servers(mcp, &mut person);
        let ends = got.await.unwrap().packet.expires;
        let expected = now + hours * HOUR;
        assert!((expected..expected + 60).contains(&ends), "{ttl_hours:?}");
    }
}

#[tokio::test]
async fn a_value_that_a_header_cannot_have_is_refused_and_not_repeated() {
    let machine = Machine::new();
    machine.put("docs", "DOCS_TOKEN", "marker${HOME}");
    let mut person = Person::who_answers(&[]);
    let docs = serde_json::json!({"docs": servers()["docs"]});
    let Err(refused) = machine.for_servers(&docs, &mut person).await else {
        panic!("it was sent");
    };
    let text = refused.to_string();
    assert!(text.contains("the server 'docs' cannot get docs"), "{text}");
    assert!(text.ends_with("nothing was sent") && !text.contains("marker"));
    // A program gets it unchanged.
    let search = serde_json::json!({"search": servers()["search"]});
    assert!(machine.for_servers(&search, &mut person).await.is_ok());
}

#[tokio::test]
async fn a_library_can_need_more_secrets_than_a_command_names() {
    let machine = Machine::new();
    let mut mcp = serde_json::Map::new();
    for at in 0..=PRESETS_MAX {
        // Each has the variable of a login, which only programs can have once.
        machine.put(&format!("s{at}"), "OPENAI_API_KEY", MARKER);
        let env = serde_json::json!({"API_KEY": {"credential": format!("s{at}")}});
        mcp.insert(
            format!("server-{at}"),
            serde_json::json!({"command": "sh", "env": env}),
        );
    }
    let mcp = mcp.into();
    let mut person = Person::who_answers(&[]);
    let got = machine.for_servers(&mcp, &mut person).await.unwrap();
    assert_eq!(got.packet.values.len(), PRESETS_MAX + 1);
    assert_eq!(person.asked.len(), 1);
}

#[tokio::test]
async fn a_server_without_a_source_is_refused_before_a_question() {
    let machine = Machine::new();
    machine.plugin("github", MOCK_AUTH);
    let mut person = Person::who_answers(&[]);
    let Err(refused) = machine.for_servers(&servers(), &mut person).await else {
        panic!("it was sent");
    };
    let text = refused.to_string();
    assert!(text.ends_with("kleya creds store docs --variable DOCS_TOKEN"));
    assert_eq!(person.asked.len(), 0);
}
