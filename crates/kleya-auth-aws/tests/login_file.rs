//! What a session login says about a damaged file, with a home directory of its own and a loopback
//! server in place of AWS.
#![allow(clippy::unwrap_used)]

use kleya_core::aws_login::{LoginFile, DAMAGED};
use std::{
    cell::RefCell,
    io::{BufRead as _, BufReader, Write as _},
    net::TcpListener,
};

const PROFILES: &str = "\
[sso-session corp]
sso_region = eu-west-1
sso_start_url = https://login.example/start
[profile session]
sso_session = corp
sso_account_id = 111122223333
sso_role_name = Dev
[profile legacy]
sso_region = eu-west-1
sso_start_url = https://login.example/start
sso_account_id = 111122223333
sso_role_name = Dev
";
const WHOLE: &str = r#"{"accessToken":"example-token","expiresAt":"2099-01-01T00:00:00Z"}"#;

/// A server that gives credentials to whoever asks.
fn aws() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut line = String::new();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            while reader.read_line(&mut line).is_ok_and(|read| read > 2) {
                line.clear();
            }
            let answer = r#"{"roleCredentials":{"accessKeyId":"example-id","secretAccessKey":
                "example-key","sessionToken":"example","expiration":4070908800000}}"#;
            let length = answer.len();
            let head = format!("HTTP/1.1 200 x\r\ncontent-length: {length}\r\n");
            let _ = write!(stream, "{head}connection: close\r\n\r\n{answer}");
        }
    });
    url
}

/// A home directory of the test, with `PROFILES` and no other setting of AWS.
fn home(url: &str) -> tempfile::TempDir {
    let home = tempfile::tempdir().unwrap();
    for (name, _) in std::env::vars_os() {
        if name.to_str().is_some_and(|name| name.starts_with("AWS_")) {
            std::env::remove_var(name);
        }
    }
    std::env::set_var("HOME", home.path());
    std::env::set_var("AWS_EC2_METADATA_DISABLED", "true");
    std::env::set_var("AWS_ENDPOINT_URL_SSO", url);
    let file = LoginFile::in_home(home.path(), "corp");
    std::fs::create_dir_all(file.path().parent().unwrap()).unwrap();
    std::fs::write(home.path().join(".aws/config"), PROFILES).unwrap();
    home
}

/// Every case is in one test, because the SDK reads the environment of the process.
#[tokio::test]
async fn a_damaged_login_is_repaired_or_named() {
    let home = home(&aws());
    let file = LoginFile::in_home(home.path(), "corp");
    let said = RefCell::new(Vec::new());
    let ask = |profile| {
        kleya_auth_aws::sso(profile, |repaired| {
            said.borrow_mut().push(repaired.to_string());
        })
    };

    std::fs::write(file.path(), format!("{WHOLE}0Z\"}}")).unwrap();
    let given = ask("session").await.unwrap();
    assert_eq!(given.access_key_id(), "example-id");
    assert_eq!(std::fs::read_to_string(file.path()).unwrap(), WHOLE);
    assert_eq!(said.borrow().len(), 1);

    std::fs::write(file.path(), &WHOLE[..40]).unwrap();
    let error = ask("session").await.unwrap_err().to_string();
    let help = "run `aws sso login --sso-session corp`";
    let named = format!(
        "{DAMAGED}; {help}, which replaces {}",
        file.path().display()
    );
    assert!(error.contains(&named), "{error}");
    assert!(!error.contains("example-token"), "{error}");

    // Other failures have the message that they always had.
    std::fs::remove_file(file.path()).unwrap();
    for profile in ["session", "legacy", "absent"] {
        let error = ask(profile).await.unwrap_err().to_string();
        assert!(error.contains("check AWS session login"), "{error}");
    }
    assert_eq!(said.borrow().len(), 1);
}
