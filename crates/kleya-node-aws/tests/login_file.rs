//! What the plugin does with a damaged file that has the login, with a home directory of its own and
//! a loopback server in place of AWS.
#![allow(clippy::unwrap_used)]

use aws_credential_types::provider::ProvideCredentials as _;
use kleya_core::aws_login::{LoginFile, DAMAGED};
use kleya_node_aws::{client::load_sdk_config, AwsPluginError};
use std::{
    io::{BufRead as _, BufReader, Write as _},
    net::TcpListener,
    path::Path,
};

const PROFILES: &str = "\
[sso-session corp]
sso_region = eu-west-1
sso_start_url = https://login.example/start
[profile session]
sso_session = corp
sso_account_id = 111122223333
sso_role_name = Dev
[profile role]
role_arn = arn:aws:iam::111122223333:role/Other
source_profile = session
[profile keys]
aws_access_key_id = example-id
aws_secret_access_key = example-key
[profile console]
login_session = arn:aws:iam::111122223333:user/Dev
[profile console-role]
role_arn = arn:aws:iam::111122223333:role/Other
source_profile = console
[profile process]
credential_process = echo {}
";
const WHOLE: &str = r#"{"accessToken":"example-token","expiresAt":"2099-01-01T00:00:00Z"}"#;

const CONSOLE: &str = r#"{"accessToken":{"accessKeyId":"example-id","secretAccessKey":"example-key","sessionToken":"example-token","accountId":"111122223333","expiresAt":"2099-01-01T00:00:00Z"},"refreshToken":"example-refresh","clientId":"example-client","dpopKey":"example-key"}"#;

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
    std::env::set_var("AWS_ENDPOINT_URL_STS", url);
    let file = LoginFile::in_home(home.path(), "corp");
    std::fs::create_dir_all(file.path().parent().unwrap()).unwrap();
    std::fs::write(home.path().join(".aws/config"), PROFILES).unwrap();
    home
}

/// What the SDK gives for `profile`, or the text of the plugin's error.
async fn credentials(profile: Option<&str>) -> Result<String, String> {
    let sdk = load_sdk_config("eu-west-1", None, profile).await;
    let provider = sdk.credentials_provider().unwrap();
    let given = provider.provide_credentials().await;
    given
        .map(|given| given.access_key_id().to_owned())
        .map_err(|error| AwsPluginError::sdk(error).to_string())
}

/// The file of `aws login` in the directory `dir`.
async fn a_console_login_is_repaired_or_named(dir: &Path) {
    let session = "arn:aws:iam::111122223333:user/Dev";
    let file = LoginFile::console_in(dir, "console", session);
    std::fs::create_dir_all(dir).unwrap();
    let text = || std::fs::read_to_string(file.path()).unwrap();
    std::fs::write(file.path(), format!("{CONSOLE}0Z\"}}")).unwrap();
    assert_eq!(credentials(Some("console")).await.unwrap(), "example-id");
    assert_eq!(text(), CONSOLE);

    let cut = &CONSOLE[..200];
    std::fs::write(file.path(), cut).unwrap();
    for profile in ["console", "console-role"] {
        let error = credentials(Some(profile)).await.unwrap_err();
        let path = file.path().display();
        let named = format!("{DAMAGED}: {path}; run `aws login --profile console`");
        assert!(error.contains(&named), "{error}");
        assert!(!error.contains("example-"), "{error}");
        assert_eq!(text(), cut);
    }
}

/// Every case is in one test, because the SDK reads the environment of the process.
#[tokio::test]
async fn the_login_of_a_profile_is_repaired_or_named_as_damaged() {
    let home = home(&aws());
    let file = LoginFile::in_home(home.path(), "corp");
    let text = || std::fs::read_to_string(file.path()).unwrap();
    let write = |text: &str| std::fs::write(file.path(), text).unwrap();
    let damaged = format!("{WHOLE}0Z\"}}");

    // The profile can also come from the environment.
    write(&damaged);
    assert_eq!(credentials(Some("session")).await.unwrap(), "example-id");
    assert_eq!(text(), WHOLE);
    write(&damaged);
    std::env::set_var("AWS_PROFILE", "session");
    assert_eq!(credentials(None).await.unwrap(), "example-id");
    assert_eq!(text(), WHOLE);

    // The server does not know roles, but the login came before that.
    write(&damaged);
    let error = credentials(Some("role")).await.unwrap_err();
    assert!(!error.contains(DAMAGED), "{error}");
    assert_eq!(text(), WHOLE);

    let cut = &WHOLE[..40];
    write(cut);
    for profile in ["session", "role"] {
        let error = credentials(Some(profile)).await.unwrap_err();
        let path = file.path().display();
        let named = format!("{DAMAGED}: {path}; run `aws sso login --sso-session corp`");
        assert!(error.contains(&named), "{error}");
        assert!(!error.contains("example-token"), "{error}");
        assert_eq!(text(), cut);
    }

    a_console_login_is_repaired_or_named(&home.path().join(".aws/login/cache")).await;
    // The variable of the AWS tools for another directory.
    let elsewhere = home.path().join("elsewhere");
    std::env::set_var("AWS_LOGIN_CACHE_DIRECTORY", &elsewhere);
    a_console_login_is_repaired_or_named(&elsewhere).await;

    // Others do not depend on the file.
    write(&damaged);
    std::fs::remove_file(file.path().with_file_name("kleya.lock")).unwrap();
    assert!(credentials(Some("keys")).await.is_ok());
    assert!(credentials(Some("process")).await.is_err());
    assert!(credentials(Some("absent")).await.is_err());
    std::env::set_var("AWS_ACCESS_KEY_ID", "example-id");
    std::env::set_var("AWS_SECRET_ACCESS_KEY", "example-key");
    assert!(credentials(Some("session")).await.is_ok());
    assert_eq!(text(), damaged);
    assert!(!file.path().with_file_name("kleya.lock").exists());
}
