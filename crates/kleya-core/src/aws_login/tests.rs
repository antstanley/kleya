#![allow(clippy::unwrap_used)]

use super::*;
use std::{cell::Cell, fs, os::unix::fs::symlink};

const WHOLE: &str = r#"{"accessToken":"example-token","expiresAt":"2099-01-01T00:00:00Z"}"#;
const OTHER: &str = r#"{"accessToken":"other-token","expiresAt":"2098-01-01T00:00:00Z"}"#;
const OVER: &str = r#"{"accessToken":"example-token","expiresAt":"2020-01-01T00:00:00Z"}"#;

/// A login of `aws login`.
const CONSOLE: &str = r#"{"accessToken":{"accessKeyId":"example-id","secretAccessKey":"example-word","sessionToken":"example-token","accountId":"111122223333","expiresAt":"2099-01-01T00:00:00Z"},"tokenType":"aws_sigv4","refreshToken":"example-refresh","clientId":"example-client","dpopKey":"example-key"}"#;

struct Home {
    _dir: tempfile::TempDir,
    file: LoginFile,
}

impl Home {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let file = LoginFile::in_home(dir.path(), "corp");
        Self::of(dir, file)
    }

    fn of(dir: tempfile::TempDir, file: LoginFile) -> Self {
        fs::create_dir_all(file.path().parent().unwrap()).unwrap();
        Self { _dir: dir, file }
    }

    /// With the file of `aws login`.
    fn with_console(text: impl AsRef<[u8]>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let file = LoginFile::console_in(&dir.path().join("cache"), "dev", "me");
        let home = Self::of(dir, file);
        home.write(text);
        home
    }

    fn with(text: impl AsRef<[u8]>) -> Self {
        let home = Self::new();
        home.write(text);
        home
    }

    fn write(&self, text: impl AsRef<[u8]>) {
        fs::write(self.file.path(), text).unwrap();
    }

    /// The same in one step, for a test that reads meanwhile.
    fn write_anew(&self, text: impl AsRef<[u8]>) {
        let other = self.file.path().with_file_name("other");
        fs::write(&other, text).unwrap();
        fs::rename(other, self.file.path()).unwrap();
    }

    fn text(&self) -> String {
        fs::read_to_string(self.file.path()).unwrap()
    }

    fn lock(&self) -> PathBuf {
        self.file.path().with_file_name("kleya.lock")
    }

    /// Names in the directory, in order.
    fn names(&self) -> Vec<String> {
        let entries = fs::read_dir(self.file.path().parent().unwrap()).unwrap();
        let name = |entry: io::Result<fs::DirEntry>| entry.unwrap().file_name();
        let mut names: Vec<_> = entries.map(|it| name(it).into_string().unwrap()).collect();
        names.sort();
        names
    }

    /// Ask as the SDK does: only a file that it can read gives credentials.
    async fn ask(&self) -> (Result<(), LoginError<&'static str>>, usize, Vec<String>) {
        let (asked, said) = (Cell::new(0), std::cell::RefCell::new(Vec::new()));
        let answer = self
            .file
            .guard(
                || {
                    asked.set(asked.get() + 1);
                    let text = fs::read(self.file.path()).unwrap_or_default();
                    async move {
                        let one = serde_json::from_slice::<serde_json::Map<_, _>>(&text);
                        one.map(|_| ()).map_err(|_| "no credentials")
                    }
                },
                |repaired| said.borrow_mut().push(repaired.to_string()),
            )
            .await;
        (answer, asked.get(), said.into_inner())
    }
}

#[test]
fn the_file_is_the_one_of_the_aws_tools() {
    let file = LoginFile::in_home(Path::new("/h"), "corp");
    let expected = "/h/.aws/sso/cache/ee0bfd2552fbd840c02cc48b6e823320543c450f.json";
    assert_eq!(file.path(), Path::new(expected));

    // The SDK takes spaces off the value, and the digest is another one.
    let expected = "/c/2744ccd10c7533bd736ad890f9dd5cab2adb27b07d500b9493f29cdc420cb2e0.json";
    for session in ["me", " me\t"] {
        let file = LoginFile::console_in(Path::new("/c"), "dev", session);
        assert_eq!(file.path(), Path::new(expected));
    }
}

#[test]
fn a_login_lasts_only_if_it_ends_after_the_limit() {
    let now = SystemTime::UNIX_EPOCH + Duration::from_hours(1_000_000);
    let text = Text::default();
    let whole = |until| Look::Whole {
        until,
        text: text.clone(),
    };
    let second = Duration::from_secs(1);
    for (form, limit) in [
        (Form::Session, AWS_LOGIN_RENEW_SECONDS),
        (Form::Console, AWS_CONSOLE_RENEW_SECONDS),
    ] {
        for (left, lasts) in [
            (Duration::ZERO, false),
            (Duration::from_secs(limit - 1), false),
            (Duration::from_secs(limit), false),
            (Duration::from_secs(limit + 1), true),
        ] {
            let until = Some(now + left);
            assert_eq!(whole(until).lasts(form, now), lasts, "{form:?} {left:?}");
        }
        let until = Some(now - second);
        assert!(!whole(until).lasts(form, now));
        assert!(!whole(None).lasts(form, now));
        assert!(!Look::Nothing.lasts(form, now));
    }
}

#[test]
fn only_one_json_object_is_whole() {
    let look = |text: &str| Look::of(Zeroizing::new(text.as_bytes().to_vec()), Form::Session);
    let spaced = format!(" \n\t{WHOLE}\r\n");
    for whole in [WHOLE, OVER, "{}", r#"{"a":[1,{"b":"}"}]}"#, &spaced] {
        assert!(matches!(look(whole), Look::Whole { .. }), "{whole}");
    }
    let fed = format!("{WHOLE}\u{c}");
    let (rest, two) = (format!("{WHOLE}0Z\"}}"), format!("{WHOLE}{WHOLE}"));
    let cut = &WHOLE[..WHOLE.len() - 1];
    for damaged in ["", " ", "[]", "3", "null", cut, &rest, &two, &fed] {
        assert!(matches!(look(damaged), Look::Damaged(_)), "{damaged}");
    }
    // The end is known only if it is a time.
    let Look::Whole { until, .. } = look(WHOLE) else {
        panic!("a whole login is whole");
    };
    assert_eq!(
        until,
        Some(SystemTime::UNIX_EPOCH + Duration::from_hours(1_130_808))
    );
    for unknown in ["{}", r#"{"expiresAt":"soon"}"#, r#"{"expiresAt":1}"#] {
        assert!(matches!(look(unknown), Look::Whole { until: None, .. }));
    }
}

#[tokio::test]
async fn a_whole_login_is_repaired_whatever_follows_it() {
    for rest in ["0Z\"}", WHOLE, "}", "\u{0}"] {
        let home = Home::with(format!("{WHOLE}{rest}"));
        let (answer, asked, said) = home.ask().await;
        assert!(answer.is_ok(), "{rest}");
        assert_eq!((home.text().as_str(), asked), (WHOLE, 1));
        let mode = fs::metadata(home.file.path()).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(home.names().len(), 2, "the file and the lock");
        assert_eq!(fs::read(home.lock()).unwrap(), b"");
        // It says so once, and nothing of what is in the file.
        assert_eq!(said.len(), 1);
        assert!(said[0].contains(home.file.path().to_str().unwrap()));
        assert!(!said[0].contains("token") && !said[0].contains("2099"));
    }
}

#[tokio::test]
async fn a_console_login_is_repaired_if_everything_is_there() {
    let home = Home::with_console(CONSOLE);
    let Look::Whole { until, .. } = home.file.look().await else {
        panic!("a whole login is whole");
    };
    assert_eq!(
        until,
        Some(SystemTime::UNIX_EPOCH + Duration::from_hours(1_130_808))
    );
    assert!(home.ask().await.0.is_ok());
    assert!(!home.lock().exists());

    home.write(format!("{CONSOLE}Z\"}}"));
    let (answer, asked, said) = home.ask().await;
    assert!(answer.is_ok());
    assert_eq!((home.text().as_str(), asked, said.len()), (CONSOLE, 1, 1));
    assert!(!said[0].contains("example-"));

    // One that no program can use or renew does not take the place of what is there.
    let without = |field: &str| CONSOLE.replace(field, "other");
    for text in [
        without("accessKeyId"),
        without("secretAccessKey"),
        without("sessionToken"),
        without("accountId"),
        without("expiresAt"),
        without("refreshToken"),
        without("clientId"),
        without("dpopKey"),
        WHOLE.to_owned(),
    ] {
        let damaged = format!("{text}}}");
        let home = Home::with_console(&damaged);
        let (answer, asked, said) = home.ask().await;
        let path = home.file.path().display();
        let expected = format!("{DAMAGED}: {path}; run `aws login --profile dev`");
        assert_eq!(answer.unwrap_err().to_string(), expected);
        assert_eq!((home.text(), asked, said.len()), (damaged, 1, 0));
    }
}

#[tokio::test]
async fn other_damage_stays_and_is_named() {
    for text in [
        "",
        &WHOLE[..20],
        "{}{}",
        r#"{"accessToken":"example-token"}}"#,
        "[]",
    ] {
        let home = Home::with(text);
        let (answer, asked, said) = home.ask().await;
        let error = answer.unwrap_err();
        assert!(matches!(error, LoginError::Damaged(_)), "{text}");
        let path = home.file.path().display();
        let expected = format!("{DAMAGED}: {path}; run `aws sso login --sso-session corp`");
        assert_eq!(error.to_string(), expected);
        assert!(!format!("{error:?}").contains("example-token"));
        assert_eq!((home.text().as_str(), asked, said.len()), (text, 1, 0));
    }
}

#[tokio::test]
async fn a_good_login_takes_no_lock_and_one_that_ends_soon_does() {
    let home = Home::with(WHOLE);
    assert!(home.ask().await.0.is_ok());
    assert!(!home.lock().exists());

    home.write(OVER);
    assert!(home.ask().await.0.is_ok());
    assert!(home.lock().exists());
    assert_eq!(home.text(), OVER);
    // It is free again.
    open_lock(&home.lock()).unwrap().try_lock().unwrap();
}

#[tokio::test]
async fn an_error_that_has_nothing_to_do_with_the_file_stays_as_it_is() {
    for text in [WHOLE, OVER] {
        let home = Home::with(text);
        let asked = Cell::new(0);
        let ask = || {
            asked.set(asked.get() + 1);
            async { Err::<(), _>("refused") }
        };
        let refused = home.file.guard(ask, |_| ()).await;
        assert_eq!(refused.unwrap_err().to_string(), "refused");
        assert_eq!(asked.get(), 1);
    }
}

#[tokio::test]
async fn a_file_that_is_not_for_kleya_is_left_alone() {
    let damaged = format!("{WHOLE}}}");
    // There is none, not even a directory.
    let dir = tempfile::tempdir().unwrap();
    let file = LoginFile::in_home(dir.path(), "corp");
    let error = file.guard(|| async { Err::<(), _>("none") }, |_| ()).await;
    assert!(matches!(error, Err(LoginError::Other("none"))));
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);

    let home = Home::new();
    assert!(home.ask().await.0.is_err());
    assert_eq!(home.names().len(), 0);

    // It is a link.
    let target = home.file.path().with_file_name("target");
    fs::write(&target, &damaged).unwrap();
    symlink(&target, home.file.path()).unwrap();
    let (answer, _, said) = home.ask().await;
    assert!(matches!(answer, Err(LoginError::Other(_))));
    assert!(said.is_empty() && !home.lock().exists());
    assert_eq!(fs::read_to_string(&target).unwrap(), damaged);
    assert!(home.file.path().is_symlink());
}

#[tokio::test]
async fn a_file_is_looked_at_up_to_its_limit() {
    let limit = usize::try_from(AWS_LOGIN_BYTES_MAX).unwrap();
    for (length, is_repaired) in [(limit - 1, true), (limit, true), (limit + 1, false)] {
        let mut text = WHOLE.to_owned();
        text.push_str(&"}".repeat(length - WHOLE.len()));
        let home = Home::with(&text);
        // All of it is read, or nothing.
        let read = read(home.file.path()).map(|read| read.len());
        assert_eq!(read, is_repaired.then_some(length));
        let (answer, _, said) = home.ask().await;
        assert_eq!(answer.is_ok(), is_repaired, "{length}");
        assert_eq!(said.len(), usize::from(is_repaired));
        assert_eq!(home.text() == text, !is_repaired);
        assert_eq!(home.lock().exists(), is_repaired);
        if let Err(error) = answer {
            assert!(matches!(error, LoginError::Other(_)));
        }
    }
}

#[tokio::test]
async fn nothing_is_written_into_a_directory_without_access() {
    if geteuid().is_root() {
        return;
    }
    let text = format!("{WHOLE}}}");
    let home = Home::with(&text);
    let dir = home.file.path().parent().unwrap().to_owned();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o500)).unwrap();
    let (answer, asked, said) = home.ask().await;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(matches!(answer, Err(LoginError::Damaged(_))));
    assert_eq!((home.text(), asked, said.len()), (text, 1, 0));
    assert_eq!(home.names().len(), 1);
}

#[tokio::test]
async fn what_another_program_writes_during_the_pause_stays() {
    // It finishes in time, or leaves other damage.
    for written in [OTHER.to_owned(), format!("{OTHER}}}")] {
        let home = Home::with(format!("{WHOLE}}}"));
        let Look::Damaged(text) = home.file.look().await else {
            panic!("the file is damaged");
        };
        let turn = Turn::default();
        let mending = home.file.mend(text, &turn, &|_: &Repaired| {
            panic!("nothing is repaired");
        });
        let writing = async {
            sleep(Duration::from_millis(AWS_LOGIN_RECHECK_MS / 4)).await;
            home.write(&written);
        };
        tokio::join!(mending, writing);
        assert_eq!(home.text(), written);
    }
}

#[test]
fn what_another_program_writes_during_the_repair_stays() {
    // `replace` was given what was there before.
    let home = Home::with(format!("{OTHER}}}"));
    let before = Zeroizing::new(format!("{WHOLE}}}").into_bytes());
    assert!(!replace(&home.file, &before, None).unwrap());
    assert_eq!(home.text(), format!("{OTHER}}}"));
    assert_eq!(home.names().len(), 1);
}

#[test]
fn what_a_killed_program_has_left_is_removed_only_under_the_lock() {
    let damaged = format!("{WHOLE}}}");
    let home = Home::with(&damaged);
    let left = home.file.path().with_extension("a1b2c3.kleya");
    // The login of another session, and files of other programs.
    let others = ["other.a1b2c3.kleya", "other.json", "kleya.lock"];
    for name in others {
        fs::write(home.file.path().with_file_name(name), "").unwrap();
    }
    fs::write(&left, "left").unwrap();
    let text = Zeroizing::new(damaged.clone().into_bytes());
    // It does not stand in the way either.
    assert!(replace(&home.file, &text, None).unwrap());
    assert_eq!(fs::read_to_string(&left).unwrap(), "left");
    home.write(&damaged);
    let lock = Arc::new(open_lock(&home.lock()).unwrap());
    assert!(replace(&home.file, &text, Some(&lock)).unwrap());
    assert_eq!(home.text(), WHOLE);
    assert!(!left.exists());
    assert_eq!(home.names().len(), others.len() + 1);
}

#[tokio::test]
async fn a_lock_that_is_a_link_is_not_followed_and_stops_nobody() {
    let home = Home::with(format!("{WHOLE}}}"));
    let target = home.lock().with_file_name("target");
    symlink(&target, home.lock()).unwrap();
    assert!(home.ask().await.0.is_ok());
    assert_eq!(home.text(), WHOLE);
    assert!(!target.exists() && home.lock().is_symlink());
}

#[tokio::test]
async fn a_file_that_is_damaged_while_aws_is_asked_is_repaired_and_asked_for_again() {
    let home = Home::with(WHOLE);
    let asked = Cell::new(0);
    let answer = home.file.guard(
        || {
            asked.set(asked.get() + 1);
            let is_first = asked.get() == 1;
            if is_first {
                home.write(format!("{OTHER}\"}}"));
            }
            async move {
                if is_first {
                    Err("damaged")
                } else {
                    Ok(())
                }
            }
        },
        |_| (),
    );
    answer.await.unwrap();
    assert_eq!((asked.get(), home.text().as_str()), (2, OTHER));

    // An answer is not asked for again.
    asked.set(0);
    let answer = home.file.guard(
        || {
            asked.set(asked.get() + 1);
            home.write(format!("{WHOLE}\"}}"));
            async { Ok::<_, &str>(()) }
        },
        |_| (),
    );
    answer.await.unwrap();
    assert_eq!((asked.get(), home.text().as_str()), (1, WHOLE));
}

/// The SDK can have read the moment in which the file was empty, also if the same text is back.
#[tokio::test]
async fn a_file_that_is_written_anew_with_the_same_text_is_asked_for_again() {
    let home = Home::with(WHOLE);
    let asked = Cell::new(0);
    let ask = || {
        asked.set(asked.get() + 1);
        let is_first = asked.get() == 1;
        if is_first {
            home.write("");
        }
        let text = fs::read(home.file.path()).unwrap();
        if is_first {
            home.write(WHOLE);
        }
        async move { (!text.is_empty()).then_some(()).ok_or("no credentials") }
    };
    home.file.guard(ask, |_| ()).await.unwrap();
    assert_eq!((asked.get(), home.text().as_str()), (2, WHOLE));
}

#[tokio::test]
async fn a_program_that_hangs_with_the_lock_does_not_stop_the_next() {
    let home = Home::with(format!("{WHOLE}}}"));
    let hangs = open_lock(&home.lock()).unwrap();
    hangs.lock().unwrap();
    let begin = std::time::Instant::now();
    assert!(home.ask().await.0.is_ok());
    let limit = Duration::from_secs(AWS_LOGIN_LOCK_SECONDS);
    assert!(begin.elapsed() >= limit, "{:?}", begin.elapsed());
    assert!(begin.elapsed() < limit * 2, "it waits once");
    assert_eq!(home.text(), WHOLE);
}

#[tokio::test]
async fn who_waited_for_a_renewal_does_not_keep_the_lock() {
    let home = Home::with(OVER);
    let renews = open_lock(&home.lock()).unwrap();
    renews.lock().unwrap();
    let is_free = Cell::new(false);
    let asking = home.file.guard(
        || {
            let lock = open_lock(&home.lock()).unwrap();
            is_free.set(lock.try_lock().is_ok());
            async { Ok::<_, &str>(()) }
        },
        |_| (),
    );
    let renewing = async {
        sleep(Duration::from_millis(AWS_LOGIN_LOCK_POLL_MS * 4)).await;
        assert!(!is_free.get());
        home.write(WHOLE);
        drop(renews);
    };
    let (answer, ()) = tokio::join!(asking, renewing);
    answer.unwrap();
    assert!(is_free.get());
}

/// It has given the lock back, and takes it again for a repair.
#[tokio::test]
async fn who_waited_for_a_renewal_repairs_the_file_under_the_lock() {
    let home = Home::with(OVER);
    let renews = open_lock(&home.lock()).unwrap();
    renews.lock().unwrap();
    let is_free = Cell::new(None);
    let ask = || {
        home.write(format!("{WHOLE}}}"));
        async { Ok::<_, &str>(()) }
    };
    let asking = home.file.guard(ask, |_| {
        let lock = open_lock(&home.lock()).unwrap();
        is_free.set(Some(lock.try_lock().is_ok()));
    });
    let renewing = async {
        sleep(Duration::from_millis(AWS_LOGIN_LOCK_POLL_MS * 4)).await;
        home.write(WHOLE);
        drop(renews);
    };
    let (answer, ()) = tokio::join!(asking, renewing);
    answer.unwrap();
    assert_eq!((home.text().as_str(), is_free.get()), (WHOLE, Some(false)));
}

/// However often it needs the lock.
#[tokio::test(start_paused = true)]
async fn a_program_waits_for_the_lock_only_so_long_in_all() {
    let home = Home::with(OVER);
    let hangs = open_lock(&home.lock()).unwrap();
    hangs.lock().unwrap();
    let (mut turn, limit) = (Turn::default(), Duration::from_secs(AWS_LOGIN_LOCK_SECONDS));
    let begin = Instant::now();
    home.file.take(&mut turn).await;
    assert!(turn.lock.is_none() && begin.elapsed() >= limit);
    assert_eq!(turn.patience, Duration::ZERO);
    let again = Instant::now();
    home.file.take(&mut turn).await;
    assert!(turn.lock.is_none() && again.elapsed() < limit / 10);
    // One that is free costs no patience.
    drop(hangs);
    home.file.take(&mut turn).await;
    assert!(turn.lock.is_some());
}

#[tokio::test]
async fn aws_is_asked_again_if_another_program_was_writing() {
    let home = Home::with(WHOLE);
    let asked = Cell::new(0);
    let answer = home.file.guard(
        || {
            asked.set(asked.get() + 1);
            // The first attempt has seen the empty file, and the other program is done by now.
            home.write(OTHER);
            let is_first = asked.get() == 1;
            async move {
                if is_first {
                    Err("empty")
                } else {
                    Ok(())
                }
            }
        },
        |_| panic!("nothing is repaired"),
    );
    answer.await.unwrap();
    assert_eq!((asked.get(), home.text().as_str()), (2, OTHER));
}

#[tokio::test]
async fn the_lock_is_held_while_a_login_is_renewed() {
    for text in [OVER.to_owned(), format!("{OVER}}}")] {
        let home = Home::with(text);
        let ask = || {
            let other = open_lock(&home.lock()).unwrap();
            let is_free = other.try_lock().is_ok();
            async move { Ok::<_, &str>(is_free) }
        };
        assert!(!home.file.guard(ask, |_| ()).await.unwrap());
        assert_eq!(home.text(), OVER);
    }
}

#[test]
fn the_home_directory_is_that_of_the_environment() {
    let home = std::env::var("HOME").unwrap();
    let expected = LoginFile::in_home(Path::new(&home), "corp");
    assert_eq!(LoginFile::of_session("corp"), Some(expected.clone()));
    assert_eq!(LoginFile::of(RenewedLogin::Session("corp")), Some(expected));

    let dir = std::env::var("AWS_LOGIN_CACHE_DIRECTORY");
    let dir = dir.unwrap_or_else(|_| format!("{home}/.aws/login/cache"));
    let expected = LoginFile::console_in(Path::new(&dir), "dev", "me");
    let (profile, session) = ("dev", "me");
    let console = RenewedLogin::Console { profile, session };
    assert_eq!(LoginFile::of(console), Some(expected));
}

#[test]
fn only_a_file_of_the_same_user_is_for_kleya() {
    let home = Home::with(WHOLE);
    let found = fs::metadata(home.file.path()).unwrap();
    let user = geteuid().as_raw();
    assert!(is_for_kleya(&found, user));
    assert!(!is_for_kleya(&found, user + 1));
    let dir = fs::metadata(home.file.path().parent().unwrap()).unwrap();
    assert!(!is_for_kleya(&dir, user));
}

/// One of them has waited for the lock in vain, and then the other one got it.
#[test]
fn two_repairs_at_once_never_show_a_part_of_a_login() {
    const ROUNDS: usize = 200;
    let damaged = format!("{WHOLE}}}");
    let home = Home::with(&damaged);
    let text = Zeroizing::new(damaged.clone().into_bytes());
    let lock = Arc::new(open_lock(&home.lock()).unwrap());
    for round in 0..ROUNDS {
        home.write_anew(&damaged);
        let start = std::sync::Barrier::new(3);
        std::thread::scope(|scope| {
            let repairs = [Some(&lock), None].map(|lock| {
                let (start, home, text) = (&start, &home, &text);
                scope.spawn(move || {
                    start.wait();
                    // One of the two can fail, and nothing is lost by that.
                    let _ = replace(&home.file, text, lock);
                })
            });
            start.wait();
            while !repairs
                .iter()
                .all(std::thread::ScopedJoinHandle::is_finished)
            {
                let seen = home.text();
                assert!(seen == damaged || seen == WHOLE, "round {round}: {seen:?}");
            }
        });
        assert_eq!(home.text(), WHOLE, "round {round}");
        assert_eq!(home.names().len(), 2, "round {round}");
    }
}
