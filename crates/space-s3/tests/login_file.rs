//! Several processes with one login: the SDK renews it, and a loopback server stands for AWS.
#![allow(clippy::unwrap_used)]

use kleya_core::{
    aws_login::LoginFile,
    limits::{AWS_LOGIN_LOCK_SECONDS, AWS_SDK_RENEW_SECONDS},
};
use space_core::ports::ObjectStore as _;
use space_s3::{S3ObjectStore, S3StoreConfig};
use std::{
    fs::{self, File},
    io::{BufRead as _, BufReader, Read as _, Write as _},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant, SystemTime},
};
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

const PROFILES: &str = "\
[sso-session corp]
sso_region = eu-west-1
sso_start_url = https://login.example/start
[profile session]
sso_session = corp
sso_account_id = 111122223333
sso_role_name = Dev
[profile console]
login_session = arn:aws:iam::111122223333:user/Dev
";
const CONSOLE: &str = "arn:aws:iam::111122223333:user/Dev";
/// A key for signatures that is no secret: each byte of it is 1.
const KEY: &str = "MCUCAQEEIAEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEB";
const WORKERS: usize = 8;

/// What stands for AWS.
#[derive(Default)]
struct Aws {
    /// Requests to renew a login.
    renewals: AtomicUsize,
    /// How long such a request takes, in milliseconds.
    delay_ms: AtomicU64,
}

impl Aws {
    fn start(self: &Arc<Self>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let aws = Arc::clone(self);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let aws = Arc::clone(&aws);
                std::thread::spawn(move || aws.serve(&stream));
            }
        });
        url
    }

    fn serve(&self, mut stream: &TcpStream) {
        let mut reader = BufReader::new(stream);
        let (mut head, mut line) = (String::new(), String::new());
        while reader.read_line(&mut line).is_ok_and(|read| read > 2) {
            head.push_str(&line.to_lowercase());
            line.clear();
        }
        let length = head.split("content-length: ").nth(1);
        let length = length.and_then(|rest| rest.lines().next()?.trim().parse().ok());
        let mut body = vec![0; length.unwrap_or(0)];
        let _ = reader.read_exact(&mut body);
        let (status, answer) = self.answer(&head);
        let _ = write!(
            stream,
            "HTTP/1.1 {status} x\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{answer}",
            answer.len()
        );
    }

    fn answer(&self, head: &str) -> (u16, String) {
        let is_console = head.starts_with("post /v1/token");
        if is_console || head.starts_with("post /token") {
            let count = self.renewals.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(self.delay_ms.load(Ordering::SeqCst)));
            // Each login is longer than the next one, so that two at once damage the file.
            let token = "x".repeat(40 - count % WORKERS);
            if is_console {
                assert!(head.contains("dpop: "), "the request is signed");
                let answer = format!(
                    r#"{{"accessToken":{{"accessKeyId":"example-id","secretAccessKey":"example-key","sessionToken":"example-{token}"}},"expiresIn":900,"refreshToken":"example-refresh","tokenType":"aws_sigv4"}}"#
                );
                return (200, answer);
            }
            let answer = format!(
                r#"{{"accessToken":"example-{token}","expiresIn":3600,"tokenType":"Bearer"}}"#
            );
            return (200, answer);
        }
        if head.starts_with("get /federation/credentials") {
            let answer = r#"{"roleCredentials":{"accessKeyId":"example-id","secretAccessKey":
                "example-key","sessionToken":"example","expiration":4070908800000}}"#;
            return (200, answer.to_owned());
        }
        let answer = "<Error><Code>NoSuchKey</Code><Message>m</Message></Error>";
        (404, answer.to_owned())
    }
}

/// The command with which somebody has logged in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// `aws sso login`
    Session,
    /// `aws login`
    Console,
}

impl Kind {
    /// How long a new login lasts.
    const fn life(self) -> Duration {
        match self {
            Self::Session => Duration::from_hours(1),
            Self::Console => Duration::from_mins(15),
        }
    }
}

struct Host {
    kind: Kind,
    home: tempfile::TempDir,
    aws: Arc<Aws>,
    url: String,
    login: PathBuf,
}

impl Host {
    fn new(kind: Kind) -> Self {
        let home = tempfile::tempdir().unwrap();
        let file = match kind {
            Kind::Session => LoginFile::in_home(home.path(), "corp"),
            Kind::Console => {
                LoginFile::console_in(&home.path().join(".aws/login/cache"), "console", CONSOLE)
            }
        };
        let login = file.path().to_owned();
        fs::create_dir_all(login.parent().unwrap()).unwrap();
        fs::write(home.path().join(".aws/config"), PROFILES).unwrap();
        let aws = Arc::new(Aws::default());
        let url = aws.start();
        Self {
            kind,
            home,
            aws,
            url,
            login,
        }
    }

    fn lock(&self) -> PathBuf {
        self.login.with_file_name("kleya.lock")
    }

    /// Log in for `left` from now.
    fn log_in(&self, left: Duration) {
        fs::write(&self.login, login(self.kind, "example-first", left)).unwrap();
    }

    fn go(&self) -> PathBuf {
        self.home.path().join("go")
    }

    /// Start a program that uses the store once `go` is there.
    fn worker(&self) -> Child {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.args(["--exact", "worker", "--ignored", "--nocapture"]);
        command.env_clear().env("HOME", self.home.path());
        let profile = match self.kind {
            Kind::Session => "session",
            Kind::Console => "console",
        };
        command.env("AWS_PROFILE", profile);
        command.env("AWS_EC2_METADATA_DISABLED", "true");
        command.env("AWS_MAX_ATTEMPTS", "1");
        command.env("AWS_ENDPOINT_URL", &self.url);
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        command.spawn().unwrap()
    }

    /// Have `count` programs begin at the same moment, and `meanwhile` run beside them.
    fn round(&self, count: usize, meanwhile: impl FnOnce()) {
        let _ = fs::remove_file(self.go());
        let mut workers: Vec<_> = (0..count).map(|_| self.worker()).collect();
        for worker in &mut workers {
            // Each says when it is there.
            let mut output = BufReader::new(worker.stdout.as_mut().unwrap());
            let mut line = String::new();
            while !line.contains("ready") {
                line.clear();
                assert_ne!(
                    output.read_line(&mut line).unwrap(),
                    0,
                    "a worker has ended"
                );
            }
        }
        File::create(self.go()).unwrap();
        meanwhile();
        for worker in workers {
            let ended = worker.wait_with_output().unwrap();
            let said = String::from_utf8_lossy(&ended.stderr);
            assert!(ended.status.success(), "{said}");
        }
    }

    fn renewals(&self) -> usize {
        self.aws.renewals.swap(0, Ordering::SeqCst)
    }

    fn is_whole(&self) -> bool {
        let text = fs::read(&self.login).unwrap();
        serde_json::from_slice::<serde_json::Map<_, _>>(&text).is_ok()
    }
}

/// A login that the SDK can renew.
fn login(kind: Kind, token: &str, left: Duration) -> String {
    let until = OffsetDateTime::from(SystemTime::now() + left);
    let until = until.replace_nanosecond(0).unwrap();
    let until = until.format(&Rfc3339).unwrap();
    if kind == Kind::Console {
        let label = "EC PRIVATE KEY";
        return format!(
            r#"{{"accessToken":{{"accessKeyId":"example-id","secretAccessKey":"example-key","sessionToken":"{token}","accountId":"111122223333","expiresAt":"{until}"}},"tokenType":"aws_sigv4","refreshToken":"example-refresh","clientId":"example-client","dpopKey":"-----BEGIN {label}-----\n{KEY}\n-----END {label}-----\n"}}"#
        );
    }
    format!(
        r#"{{"accessToken":"{token}","expiresAt":"{until}","refreshToken":"example-refresh","clientId":"example-client","clientSecret":"example-word","registrationExpiresAt":"2099-01-01T00:00:00Z","region":"eu-west-1","startUrl":"https://login.example/start"}}"#
    )
}

/// The program that `Host::worker` starts. It is no test.
#[test]
#[ignore = "started by the other tests"]
fn worker() {
    let Some(home) = std::env::var_os("HOME") else {
        return;
    };
    let go = Path::new(&home).join("go");
    let config = S3StoreConfig {
        bucket: "bucket".into(),
        prefix: String::new(),
        endpoint_url: Some(std::env::var("AWS_ENDPOINT_URL").unwrap()),
        region: Some("eu-west-1".into()),
        force_path_style: Some(true),
        static_credentials: None,
    };
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let store = runtime.block_on(S3ObjectStore::from_config(&config));
    println!("ready");
    while !go.exists() {
        std::thread::sleep(Duration::from_millis(1));
    }
    let found = runtime.block_on(store.unwrap().get("manifest.sealed"));
    assert!(found.unwrap().is_none());
}

/// About to be renewed by the SDK.
const SOON: Duration = Duration::from_secs(AWS_SDK_RENEW_SECONDS / 2);

fn programs_with_a_good_login_do_not_wait(kind: Kind) {
    let host = Host::new(kind);
    host.log_in(kind.life());
    host.round(20, || ());
    assert_eq!(host.renewals(), 0);
    assert!(!host.lock().exists());
}

#[test]
fn programs_with_a_good_login_do_not_wait_for_each_other() {
    programs_with_a_good_login_do_not_wait(Kind::Session);
}

#[test]
fn programs_with_a_good_console_login_do_not_wait_for_each_other() {
    programs_with_a_good_login_do_not_wait(Kind::Console);
}

fn several_programs_renew_a_login_once(kind: Kind) {
    let host = Host::new(kind);
    host.aws.delay_ms.store(100, Ordering::SeqCst);
    for round in 0..5 {
        host.log_in(SOON);
        host.round(WORKERS, || ());
        assert_eq!(host.renewals(), 1, "round {round}");
        assert!(host.is_whole(), "round {round}");
    }
    assert!(host.lock().exists());
}

#[test]
fn several_programs_renew_a_login_once_and_leave_a_whole_file() {
    several_programs_renew_a_login_once(Kind::Session);
}

#[test]
fn several_programs_renew_a_console_login_once_and_leave_a_whole_file() {
    several_programs_renew_a_login_once(Kind::Console);
}

/// Two programs empty the file, and then both write it, as the AWS CLI does. The longer text comes
/// first, so that its end stays.
fn write_in_place(kind: Kind, path: &Path) {
    let open = || File::options().write(true).truncate(true).open(path);
    let (mut first, mut second) = (open().unwrap(), open().unwrap());
    let (long, short) = ("example-longer", "example-short");
    let left = kind.life();
    first.write_all(login(kind, long, left).as_bytes()).unwrap();
    second
        .write_all(login(kind, short, left).as_bytes())
        .unwrap();
}

#[test]
fn a_file_that_others_damage_is_whole_again_after_the_next_program() {
    a_file_that_others_damage_is_whole_again(Kind::Session);
}

#[test]
fn a_console_login_that_others_damage_is_whole_again_after_the_next_program() {
    a_file_that_others_damage_is_whole_again(Kind::Console);
}

fn a_file_that_others_damage_is_whole_again(kind: Kind) {
    let host = Host::new(kind);
    for round in 0..4 {
        host.log_in(SOON);
        // Programs that do not know the lock write while those of Kleya renew the login.
        host.round(WORKERS / 2, || {
            for _ in 0..20 {
                fs::write(&host.login, login(kind, "example-other", SOON)).unwrap();
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        write_in_place(kind, &host.login);
        assert!(!host.is_whole(), "round {round}");
        host.round(1, || ());
        assert!(host.is_whole(), "round {round}");
        let text = fs::read_to_string(&host.login).unwrap();
        assert!(text.contains("example-short"), "round {round}");
    }
}

/// With one attempt, the SDK itself gives up after 6.2 s.
#[test]
fn a_program_that_has_waited_for_the_lock_still_gets_credentials() {
    let host = Host::new(Kind::Session);
    host.log_in(SOON);
    host.aws.delay_ms.store(3_000, Ordering::SeqCst);
    let lock = File::create(host.lock()).unwrap();
    lock.lock().unwrap();
    let begin = Instant::now();
    host.round(1, || {
        std::thread::sleep(Duration::from_millis(AWS_LOGIN_LOCK_SECONDS * 1_000 - 500));
        drop(lock);
    });
    assert!(
        begin.elapsed() > Duration::from_secs(7),
        "{:?}",
        begin.elapsed()
    );
    assert_eq!(host.renewals(), 1);
}
