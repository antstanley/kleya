//! `kleya update` asks every release binary for its version before and after
//! it replaces one.

#![allow(missing_docs, clippy::unwrap_used)]

use std::process::{Command, Stdio};

fn run(args: &[&str]) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_kleya-enroll-aws"))
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    (out.status.success(), String::from_utf8(out.stdout).unwrap())
}

#[test]
fn version_is_printed_without_reading_a_request() {
    let line = format!("kleya-enroll-aws {}\n", env!("CARGO_PKG_VERSION"));
    assert_eq!(run(&["--version"]), (true, line));
}

#[test]
fn any_other_arguments_still_serve_the_protocol() {
    for args in [&[][..], &["--version", "x"][..], &["-V"][..]] {
        let (ok, answer) = run(args);
        assert!(ok, "{args:?}");
        assert!(answer.contains(r#""kind":"error""#), "{args:?} {answer}");
    }
}
