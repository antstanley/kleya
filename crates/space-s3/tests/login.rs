//! What the store says without good credentials, with the credential chain of the SDK, a home
//! directory of its own and a loopback server in place of AWS.
#![allow(clippy::unwrap_used)]

use kleya_core::aws_login::LoginFile;
use space_core::{ports::ObjectStore as _, store_access::StoreBarrier};
use space_s3::{S3ObjectStore, S3StoreConfig, StaticS3Credentials};
use std::{
    path::Path,
    sync::{Arc, Mutex},
};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{TcpListener, TcpStream},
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
role_arn = arn:aws:iam::111122223333:role/Other
source_profile = both
[profile both]
sso_session = corp
sso_account_id = 111122223333
sso_role_name = Dev
aws_access_key_id = example-id
aws_secret_access_key = example-key
[profile program]
credential_process = sh -c 'echo no variable VAULT_ADDR >&2; exit 3'
[profile legacy]
sso_region = eu-west-1
sso_start_url = https://login.example/start
sso_account_id = 111122223333
sso_role_name = Dev
[profile console]
login_session = arn:aws:iam::111122223333:user/Dev
";
/// Where the login of `[sso-session corp]` is kept: the SHA-1 of its name.
const CORP: &str = "ee0bfd2552fbd840c02cc48b6e823320543c450f";
/// And that of a profile that names the start URL itself.
const START_URL: &str = "8fee3377e8dba90b93a06d5846d4efed36b41855";
const OVER: &str = "2020-01-01T00:00:00Z";
const LONG: &str = "2099-01-01T00:00:00Z";

/// Status, error type and body of an answer.
type Answer = (u16, &'static str, String);

#[derive(Clone, Default)]
struct Aws {
    /// Tokens of logins that IAM Identity Center knows.
    good: Arc<Mutex<Vec<&'static str>>>,
    /// Error with which it answers to a known one, if it does.
    refusal: Arc<Mutex<Option<(u16, &'static str)>>>,
    /// Error with which STS answers to a request for a role.
    sts: Arc<Mutex<Option<(u16, &'static str)>>>,
    /// Error with which the store answers.
    store: Arc<Mutex<Option<(u16, &'static str)>>>,
}

impl Aws {
    async fn start(&self) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let aws = self.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(aws.clone().serve(stream));
            }
        });
        url
    }

    async fn serve(self, mut stream: TcpStream) {
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            let Ok(byte) = stream.read_u8().await else {
                return;
            };
            head.push(byte);
        }
        let (status, kind, body) = self.answer(&String::from_utf8(head).unwrap());
        let answer = format!(
            "HTTP/1.1 {status} x\r\ncontent-length: {}\r\nx-amzn-errortype: {kind}\r\n\
             x-amzn-requestid: request-1\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(answer.as_bytes()).await;
    }

    fn answer(&self, head: &str) -> Answer {
        let failed = |(status, kind): (u16, &'static str)| {
            let body = r#"{"message":"Session token not found or invalid"}"#.to_owned();
            (status, kind, body)
        };
        if head.starts_with("GET /federation/credentials") {
            let good = self.good.lock().unwrap();
            if !good.iter().any(|token| head.contains(token)) {
                return failed((401, "UnauthorizedException"));
            }
            if let Some(refusal) = *self.refusal.lock().unwrap() {
                return failed(refusal);
            }
            let keys = r#"{"roleCredentials":{"accessKeyId":"example-id","secretAccessKey":
                "example-key","sessionToken":"example","expiration":4070908800000}}"#;
            return (200, "", keys.to_owned());
        }
        if head.starts_with("POST / ") {
            let (status, code) = self.sts.lock().unwrap().unwrap();
            let body = format!(
                "<ErrorResponse><Error><Type>Sender</Type><Code>{code}</Code><Message>m</Message>\
                 </Error><RequestId>request-1</RequestId></ErrorResponse>"
            );
            return (status, "", body);
        }
        let (status, code) = self.store.lock().unwrap().unwrap_or((404, "NoSuchKey"));
        let body = format!(
            "<Error><Code>{code}</Code><Message>m</Message><RequestId>request-1</RequestId></Error>"
        );
        (status, "", body)
    }
}

async fn store(endpoint: &str, given: bool) -> S3ObjectStore {
    let static_credentials = given.then(|| StaticS3Credentials {
        access_key_id: "example-id".into(),
        secret_access_key: "example-key".into(),
        session_token: Some("example".into()),
    });
    let config = S3StoreConfig {
        bucket: "bucket".into(),
        prefix: String::new(),
        endpoint_url: Some(endpoint.into()),
        region: Some("eu-west-1".into()),
        force_path_style: Some(true),
        static_credentials,
    };
    S3ObjectStore::from_config(&config).await.unwrap()
}

async fn said(store: &S3ObjectStore) -> String {
    let text = store.get("manifest.sealed").await.unwrap_err().to_string();
    for private in ["request-1", "token-", "example-"] {
        assert!(!text.contains(private), "{private} is in {text}");
    }
    text
}

fn log_in(home: &Path, file: &str, token: &str, expires_at: &str) {
    let dir = home.join(".aws/sso/cache");
    std::fs::create_dir_all(&dir).unwrap();
    let login = format!(r#"{{"accessToken":"{token}","expiresAt":"{expires_at}"}}"#);
    std::fs::write(dir.join(format!("{file}.json")), login).unwrap();
}

/// What has nothing to do with the login of a profile is not named as that.
async fn keys_and_buckets_are_no_login(aws: &Aws, url: &str) {
    let expired = StoreBarrier::LoginExpired;
    // The keys of a source profile win over the login that it names too. A bucket that is not
    // there, or a wrong clock, has nothing to do with either.
    std::env::set_var("AWS_PROFILE", "keys");
    std::env::set_var("AWS_ENDPOINT_URL_STS", url);
    for (answer, barrier) in [
        ((403, "ExpiredToken"), Some(expired)),
        ((403, "AccessDenied"), Some(StoreBarrier::Refused)),
        ((403, "RequestExpired"), Some(StoreBarrier::WrongClock)),
    ] {
        *aws.sts.lock().unwrap() = Some(answer);
        let text = said(&store(url, false).await).await;
        assert_eq!(StoreBarrier::named_in(&text), barrier, "{text}");
        assert!(!text.contains("aws sso login"), "{text}");
        let names_profile = text.contains("AWS profile both");
        assert_eq!(names_profile, barrier == Some(expired), "{text}");
    }
    let given = store(url, true).await;
    *aws.store.lock().unwrap() = Some((404, "NoSuchBucket"));
    let text = given.list("").await.unwrap_err().to_string();
    assert_eq!(StoreBarrier::named_in(&text), None, "{text}");
    assert!(text.contains("NoSuchBucket"), "{text}");
    // Nor does it say that an object of the bucket is missing, whichever way it is read.
    let record = given.get_record("a").await.unwrap_err().to_string();
    let changed = given.get_if_changed("a", None).await.unwrap_err();
    for text in [said(&given).await, record, changed.to_string()] {
        assert!(text.contains("NoSuchBucket"), "{text}");
    }
    *aws.store.lock().unwrap() = None;
    assert!(given.get("a").await.unwrap().is_none());

    // One variable without the other is not used, and the profile counts.
    std::env::set_var("AWS_PROFILE", "session");
    std::env::set_var("AWS_ENDPOINT_URL_SSO", url);
    std::env::set_var("AWS_ACCESS_KEY_ID", "example-id");
    aws.good.lock().unwrap().clear();
    assert_eq!(
        said(&store(url, false).await).await,
        format!("storage adapter s3: {expired}; run `aws sso login --sso-session corp`")
    );
    std::env::remove_var("AWS_ACCESS_KEY_ID");
}

/// A program that gives the credentials gets few variables from a daemon, and says what it misses.
async fn a_program_that_gives_no_credentials_is_named(url: &str) {
    std::env::set_var("AWS_PROFILE", "program");
    let text = said(&store(url, false).await).await;
    let missing = Some(StoreBarrier::NoCredentials);
    assert_eq!(StoreBarrier::named_in(&text), missing, "{text}");
    for part in ["credential_process of the AWS profile program", "variables"] {
        assert!(text.contains(part), "{text}");
    }
    // The SDK runs it only with a feature, which `kleya-node-aws` turns on for the workspace.
    let is_run = text.contains("no variable VAULT_ADDR");
    assert!(is_run || text.contains("feature"), "{text}");
}

/// The end of one text behind another is taken away. Anything else is named, with the file.
async fn a_damaged_file_is_repaired_or_named(aws: &Aws, home: &Path, url: &str) {
    let path = home.join(format!(".aws/sso/cache/{CORP}.json"));
    std::env::set_var("AWS_ENDPOINT_URL_SSO", url);
    std::env::set_var("AWS_PROFILE", "session");
    *aws.refusal.lock().unwrap() = None;
    log_in(home, CORP, "token-new", LONG);
    let whole = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, format!("{whole}0Z\"}}")).unwrap();
    let running = store(url, false).await;
    assert!(running.get("manifest.sealed").await.unwrap().is_none());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), whole);

    std::fs::write(&path, &whole[..whole.len() - 9]).unwrap();
    let text = said(&store(url, false).await).await;
    let damaged = Some(StoreBarrier::LoginDamaged);
    assert_eq!(StoreBarrier::named_in(&text), damaged, "{text}");
    let (path, words) = (path.display(), StoreBarrier::LoginDamaged);
    let help = "run `aws sso login --sso-session corp`";
    assert_eq!(text, format!("storage adapter s3: {words}: {path}; {help}"));
    log_in(home, CORP, "token-new", LONG);
}

/// The same for a login of `aws login`, which has a file of another form.
async fn a_console_login_is_repaired_or_named(home: &Path, url: &str) {
    std::env::set_var("AWS_PROFILE", "console");
    let help = "run `aws login --profile console`";
    let missing = StoreBarrier::NoCredentials;
    assert_eq!(
        said(&store(url, false).await).await,
        format!("storage adapter s3: {missing}; {help}")
    );
    let dir = home.join(".aws/login/cache");
    let file = LoginFile::console_in(&dir, "console", "arn:aws:iam::111122223333:user/Dev");
    std::fs::create_dir_all(&dir).unwrap();
    let whole = format!(
        r#"{{"accessToken":{{"accessKeyId":"example-id","secretAccessKey":"example-key","sessionToken":"token-new","accountId":"111122223333","expiresAt":"{LONG}"}},"refreshToken":"example-refresh","clientId":"example-client","dpopKey":"example-key"}}"#
    );
    std::fs::write(file.path(), format!("{whole}0Z\"}}")).unwrap();
    let running = store(url, false).await;
    assert!(running.get("manifest.sealed").await.unwrap().is_none());
    assert_eq!(std::fs::read_to_string(file.path()).unwrap(), whole);
    // It has the credentials now, and shows none of them.
    let shown = format!("{running:?}");
    for private in ["token-new", "example-refresh", "example-key"] {
        assert!(!shown.contains(private), "{private} is shown");
    }

    std::fs::write(file.path(), &whole[..whole.len() - 9]).unwrap();
    let text = said(&store(url, false).await).await;
    let (path, words) = (file.path().display(), StoreBarrier::LoginDamaged);
    assert_eq!(text, format!("storage adapter s3: {words}: {path}; {help}"));
}

/// Every case is in one test, because the SDK reads the environment of the process.
#[tokio::test]
async fn a_store_without_good_credentials_says_what_is_wrong_and_what_helps() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    std::fs::create_dir(home.join(".aws")).unwrap();
    std::fs::write(home.join(".aws/config"), PROFILES).unwrap();
    let aws = Aws::default();
    let url = aws.start().await;
    for (name, _) in std::env::vars_os() {
        if name.to_str().is_some_and(|name| name.starts_with("AWS_")) {
            std::env::remove_var(name);
        }
    }
    std::env::set_var("HOME", home);
    std::env::set_var("AWS_EC2_METADATA_DISABLED", "true");
    std::env::set_var("AWS_ENDPOINT_URL_SSO", &url);

    let expired = StoreBarrier::LoginExpired;
    let missing = StoreBarrier::NoCredentials;
    let session = "run `aws sso login --sso-session corp`";
    let named =
        |barrier: StoreBarrier, help: &str| format!("storage adapter s3: {barrier}; {help}");

    // Nobody has configured anything, or has logged in.
    let text = said(&store(&url, false).await).await;
    assert_eq!(StoreBarrier::named_in(&text), Some(missing), "{text}");
    assert!(text.contains("AWS_PROFILE"), "{text}");
    // No login helps on an instance that gets its credentials from its role.
    assert!(text.contains("instance profile"), "{text}");
    std::env::set_var("AWS_PROFILE", "session");
    assert_eq!(
        said(&store(&url, false).await).await,
        named(missing, session)
    );

    // The login is over by the clock of this host, or only IAM Identity Center knows that it is.
    log_in(home, CORP, "token-over", OVER);
    let running = store(&url, false).await;
    assert_eq!(said(&running).await, named(expired, session));
    log_in(home, CORP, "token-ended", LONG);
    assert_eq!(said(&running).await, named(expired, session));
    std::env::set_var("AWS_PROFILE", "role");
    assert_eq!(
        said(&store(&url, false).await).await,
        named(expired, session)
    );

    std::env::set_var("AWS_PROFILE", "legacy");
    log_in(home, START_URL, "token-ended", LONG);
    let profile = "run `aws sso login --profile legacy`";
    assert_eq!(
        said(&store(&url, false).await).await,
        named(expired, profile)
    );

    // A daemon that runs goes on after the command that the text names.
    std::env::set_var("AWS_PROFILE", "session");
    aws.good.lock().unwrap().push("token-new");
    log_in(home, CORP, "token-new", LONG);
    assert!(running.get("manifest.sealed").await.unwrap().is_none());

    // A login that may not have the role, and a network that is down, are no expired login.
    *aws.refusal.lock().unwrap() = Some((403, "ForbiddenException"));
    let text = said(&store(&url, false).await).await;
    let refused = Some(StoreBarrier::Refused);
    assert_eq!(StoreBarrier::named_in(&text), refused, "{text}");
    *aws.refusal.lock().unwrap() = Some((400, "SomethingElse"));
    let text = said(&store(&url, false).await).await;
    assert_eq!(StoreBarrier::named_in(&text), None, "{text}");
    assert!(text.contains("SomethingElse"), "{text}");

    let nobody = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let nowhere = format!("http://{}", nobody.local_addr().unwrap());
    drop(nobody);
    std::env::set_var("AWS_ENDPOINT_URL_SSO", &nowhere);
    for silent in [store(&url, false).await, store(&nowhere, true).await] {
        let text = said(&silent).await;
        let unreachable = Some(StoreBarrier::Unreachable);
        assert_eq!(StoreBarrier::named_in(&text), unreachable, "{text}");
    }

    a_damaged_file_is_repaired_or_named(&aws, home, &url).await;
    a_console_login_is_repaired_or_named(home, &url).await;
    keys_and_buckets_are_no_login(&aws, &url).await;
    a_program_that_gives_no_credentials_is_named(&url).await;

    // The store itself answers to credentials that came with a grant.
    let given = store(&url, true).await;
    for (answer, barrier) in [
        ((400, "ExpiredToken"), expired),
        ((403, "AccessDenied"), StoreBarrier::Refused),
        ((403, "InvalidAccessKeyId"), StoreBarrier::Refused),
        ((403, "RequestTimeTooSkewed"), StoreBarrier::WrongClock),
        ((400, "RequestExpired"), StoreBarrier::WrongClock),
    ] {
        *aws.store.lock().unwrap() = Some(answer);
        let text = said(&given).await;
        assert_eq!(StoreBarrier::named_in(&text), Some(barrier), "{text}");
        assert!(!text.contains("aws sso login"), "{text}");
    }
}
