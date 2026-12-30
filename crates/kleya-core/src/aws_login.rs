//! The file in which the AWS tools keep a login: one of IAM Identity Center (`aws sso login`), or
//! one of the AWS console (`aws login`).
//!
//! The AWS CLI and every SDK renew the login in place. If two of them do that at the same moment,
//! the end of one text can stay behind the other, and then the AWS CLI and others cannot read the
//! file. [`LoginFile::guard`] lets the programs of Kleya renew it one at a time, and repairs what
//! others have done.

mod profile;

pub use profile::{
    base_profile, has_environment_keys, login_of_profile, BaseProfile, RenewedLogin,
};

use crate::{
    limits::{
        AWS_CONSOLE_RENEW_SECONDS, AWS_LOGIN_BYTES_MAX, AWS_LOGIN_LOCK_POLL_MS,
        AWS_LOGIN_LOCK_SECONDS, AWS_LOGIN_RECHECK_MS, AWS_LOGIN_RENEW_SECONDS,
    },
    util::shell_word,
};
use rustix::{fs::OFlags, process::geteuid};
use serde::{de::IgnoredAny, Deserialize};
use sha1::{Digest as _, Sha1};
use sha2::Sha256;
use std::{
    ffi::OsStr,
    fmt::{self, Write as _},
    fs::{File, Metadata, OpenOptions, Permissions},
    future::Future,
    io::{self, Read as _, Write as _},
    os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime},
};
use time::{format_description::well_known::Rfc3339, OffsetDateTime};
use tokio::{
    task::spawn_blocking,
    time::{sleep, Instant},
};
use zeroize::Zeroizing;

/// The words with which an error says that the file cannot be used and was not repaired.
pub const DAMAGED: &str = "the file with the AWS login is damaged";

/// How the name of a file ends that is to replace a damaged one.
const SPARE_SUFFIX: &str = ".kleya";

/// What the file holds. It has secrets, so it is wiped and never shown.
type Text = Zeroizing<Vec<u8>>;

/// The lock among the programs of Kleya. It ends with the last copy of it, or with the program.
type Lock = Arc<File>;

/// Which command has made the file, and so what is in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Form {
    /// `aws sso login`. Its login lasts for an hour, as a rule.
    Session,
    /// `aws login`. Its login lasts for 15 minutes.
    Console,
}

impl Form {
    /// A login that lasts for longer than this is not renewed now.
    const fn renewal(self) -> Duration {
        Duration::from_secs(match self {
            Self::Session => AWS_LOGIN_RENEW_SECONDS,
            Self::Console => AWS_CONSOLE_RENEW_SECONDS,
        })
    }
}

/// The file with one login.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginFile {
    form: Form,
    /// What the command that replaces the login has to name: the `[sso-session]` or the profile.
    name: String,
    path: PathBuf,
}

/// What is in the file.
#[derive(PartialEq, Eq)]
enum Look {
    /// There is no file, or none that Kleya may look at.
    Nothing,
    /// One JSON object, and the end of its login if it says one.
    Whole {
        until: Option<SystemTime>,
        text: Text,
    },
    /// Anything else.
    Damaged(Text),
}

impl Look {
    fn of(text: Text, form: Form) -> Self {
        let Some(end) = first_object(&text) else {
            return Self::Damaged(text);
        };
        if !text[end..].iter().all(|byte| is_json_space(*byte)) {
            return Self::Damaged(text);
        }
        let until = Fields::of(&text[..end], form).and_then(|fields| fields.until());
        Self::Whole { until, text }
    }

    /// Whether no program will renew the login soon.
    fn lasts(&self, form: Form, now: SystemTime) -> bool {
        let Self::Whole {
            until: Some(until), ..
        } = self
        else {
            return false;
        };
        until.duration_since(now).unwrap_or_default() > form.renewal()
    }
}

/// What Kleya has to know of a login. Its secrets are not copied out of the text.
struct Fields {
    expires_at: Option<String>,
    /// Whether everything is there without which no program can use or renew the login.
    is_login: bool,
}

/// The login of `aws sso login`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionLogin {
    access_token: Option<IgnoredAny>,
    expires_at: Option<String>,
}

/// The login of `aws login`. Its requests are signed with the key.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConsoleLogin {
    access_token: Option<ConsoleToken>,
    refresh_token: Option<IgnoredAny>,
    client_id: Option<IgnoredAny>,
    dpop_key: Option<IgnoredAny>,
}

/// Its credentials. The SDK reads no login in which one of them is missing.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConsoleToken {
    access_key_id: Option<IgnoredAny>,
    secret_access_key: Option<IgnoredAny>,
    session_token: Option<IgnoredAny>,
    account_id: Option<IgnoredAny>,
    expires_at: Option<String>,
}

impl ConsoleToken {
    fn is_whole(&self) -> bool {
        let keys = [&self.access_key_id, &self.secret_access_key];
        let rest = [&self.session_token, &self.account_id];
        keys.into_iter().chain(rest).all(Option::is_some)
    }
}

impl Fields {
    fn of(object: &[u8], form: Form) -> Option<Self> {
        let (expires_at, has_rest) = match form {
            Form::Session => {
                let login: SessionLogin = serde_json::from_slice(object).ok()?;
                (login.expires_at, login.access_token.is_some())
            }
            Form::Console => {
                let login: ConsoleLogin = serde_json::from_slice(object).ok()?;
                let rest = [login.refresh_token, login.client_id, login.dpop_key];
                let token = login.access_token.as_ref();
                let is_whole = token.is_some_and(ConsoleToken::is_whole);
                let expires_at = login.access_token.and_then(|token| token.expires_at);
                (expires_at, is_whole && rest.iter().all(Option::is_some))
            }
        };
        let is_login = has_rest && expires_at.is_some();
        Some(Self {
            expires_at,
            is_login,
        })
    }

    fn until(&self) -> Option<SystemTime> {
        let until = OffsetDateTime::parse(self.expires_at.as_deref()?, &Rfc3339).ok()?;
        Some(until.into())
    }
}

/// Whether `byte` may stand beside a JSON object. Others do not, such as a form feed.
const fn is_json_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r')
}

/// Where the JSON object ends with which `text` begins.
fn first_object(text: &[u8]) -> Option<usize> {
    let start = text.iter().position(|byte| !is_json_space(*byte))?;
    if text[start] != b'{' {
        return None;
    }
    let mut values = serde_json::Deserializer::from_slice(text).into_iter::<IgnoredAny>();
    values.next()?.ok()?;
    let end = values.byte_offset();
    assert!(end > start && end <= text.len());
    std::str::from_utf8(&text[..end]).ok()?;
    Some(end)
}

/// The login at the start of a damaged `text`, if it is whole.
fn salvage(text: &[u8], form: Form) -> Option<&[u8]> {
    let object = &text[..first_object(text)?];
    Fields::of(object, form)
        .is_some_and(|it| it.is_login)
        .then_some(object)
}

/// The file was damaged, and Kleya has repaired it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repaired {
    path: PathBuf,
}

impl fmt::Display for Repaired {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "repaired the file with the AWS login, which other programs had damaged: {}",
            self.path.display()
        )
    }
}

/// The file is damaged, and what is in it does not allow a repair.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{DAMAGED}: {}; run `{command}`", .path.display())]
pub struct DamagedLogin {
    path: PathBuf,
    /// What replaces the file.
    command: String,
}

/// Why nobody has given credentials for a login.
#[derive(Debug, thiserror::Error)]
pub enum LoginError<E> {
    /// The file with the login is damaged for good.
    #[error(transparent)]
    Damaged(#[from] DamagedLogin),
    /// What the program was told that asks AWS.
    #[error("{0}")]
    Other(E),
}

impl LoginFile {
    /// The file that the AWS tools use for `login`, unless this process has no home directory.
    #[must_use]
    pub fn of(login: RenewedLogin<'_>) -> Option<Self> {
        match login {
            RenewedLogin::Session(session) => Self::of_session(session),
            RenewedLogin::Console { profile, session } => Self::of_console(profile, session),
        }
    }

    /// The file of the `[sso-session]` with the name `session`, unless this process has no home
    /// directory.
    #[must_use]
    pub fn of_session(session: &str) -> Option<Self> {
        // The SDK asks for no other variable on Unix.
        let home = std::env::var("HOME").ok()?;
        Some(Self::in_home(Path::new(&home), session))
    }

    /// The same below `home`.
    #[must_use]
    pub fn in_home(home: &Path, session: &str) -> Self {
        // AWS has chosen the digest. It names a file and protects nothing.
        let digest = Sha1::digest(session.as_bytes());
        let dir = home.join(".aws/sso/cache");
        Self::in_dir(Form::Session, &dir, session, &digest)
    }

    /// The file of the `login_session` with the name `session`, which the profile `profile` has.
    #[must_use]
    pub fn of_console(profile: &str, session: &str) -> Option<Self> {
        // The SDK takes the value as it is, also an empty one.
        let dir = if let Ok(dir) = std::env::var("AWS_LOGIN_CACHE_DIRECTORY") {
            PathBuf::from(dir)
        } else {
            Path::new(&std::env::var("HOME").ok()?).join(".aws/login/cache")
        };
        Some(Self::console_in(&dir, profile, session))
    }

    /// The same in the directory `dir`.
    #[must_use]
    pub fn console_in(dir: &Path, profile: &str, session: &str) -> Self {
        let digest = Sha256::digest(session.trim().as_bytes());
        Self::in_dir(Form::Console, dir, profile, &digest)
    }

    fn in_dir(form: Form, dir: &Path, name: &str, digest: &[u8]) -> Self {
        assert!(matches!(digest.len(), 20 | 32), "SHA-1 or SHA-256");
        let mut file = String::with_capacity(digest.len() * 2 + 5);
        for byte in digest {
            // Writing into a `String` cannot fail.
            let _ = write!(file, "{byte:02x}");
        }
        file.push_str(".json");
        Self {
            form,
            name: name.to_owned(),
            path: dir.join(file),
        }
    }

    /// The command that writes the file anew.
    fn command(&self) -> String {
        let name = shell_word(&self.name);
        match self.form {
            Form::Session => format!("aws sso login --sso-session {name}"),
            Form::Console => format!("aws login --profile {name}"),
        }
    }

    /// Where the file is.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Get something from AWS with `ask`, which reads the login and may renew it.
    ///
    /// If the login ends soon or the file is damaged, one program after the other does this. A
    /// damaged file is repaired if it begins with a whole login, and `on_repair` hears of it.
    ///
    /// # Errors
    ///
    /// Returns [`LoginError::Damaged`] if `ask` has failed and the file is still damaged, and
    /// otherwise the error of `ask`.
    pub async fn guard<T, E, F: Future<Output = Result<T, E>>>(
        &self,
        ask: impl Fn() -> F,
        on_repair: impl Fn(&Repaired),
    ) -> Result<T, LoginError<E>> {
        let mut turn = Turn::default();
        let before = match self.look().await {
            Look::Nothing => Look::Nothing,
            found if found.lasts(self.form, SystemTime::now()) => found,
            _ => {
                self.take(&mut turn).await;
                match self.look().await {
                    Look::Damaged(text) => self.mend(text, &turn, &on_repair).await,
                    // Another program has renewed the login meanwhile.
                    found if found.lasts(self.form, SystemTime::now()) => turn.lock = None,
                    _ => {}
                }
                self.look().await
            }
        };
        let written = self.written().await;
        let answer = ask().await;
        // Programs that do not know the lock can have written at the same time.
        let mut after = self.look().await;
        let was_damaged = matches!(after, Look::Damaged(_));
        if was_damaged {
            self.take(&mut turn).await;
            if let Look::Damaged(text) = self.look().await {
                self.mend(text, &turn, &on_repair).await;
            }
            after = self.look().await;
        }
        let Err(error) = answer else {
            return answer.map_err(LoginError::Other);
        };
        if matches!(after, Look::Damaged(_)) {
            let (path, command) = (self.path.clone(), self.command());
            return Err(DamagedLogin { path, command }.into());
        }
        if was_damaged || after != before || self.written().await != written {
            // The SDK can have read what was there for a moment only, also if the same text is back.
            return ask().await.map_err(LoginError::Other);
        }
        Err(LoginError::Other(error))
    }

    async fn look(&self) -> Look {
        let (path, form) = (self.path.clone(), self.form);
        // The home directory can be on a slow volume.
        let looked = spawn_blocking(move || read(&path)).await;
        let text = looked.ok().flatten();
        text.map_or(Look::Nothing, |text| Look::of(text, form))
    }

    /// Which file is there, and when it was last written.
    async fn written(&self) -> Option<(u64, SystemTime)> {
        let path = self.path.clone();
        let looked = spawn_blocking(move || {
            let found = std::fs::symlink_metadata(path).ok()?;
            Some((found.ino(), found.modified().ok()?))
        });
        looked.await.ok().flatten()
    }

    /// Take the lock, or go on without it after a while. A lock must not stop everything.
    async fn take(&self, turn: &mut Turn) {
        if turn.lock.is_some() {
            return;
        }
        let path = self.path.with_file_name("kleya.lock");
        let opened = spawn_blocking(move || open_lock(&path)).await;
        let Ok(Ok(file)) = opened else {
            return;
        };
        let end = Instant::now() + turn.patience;
        loop {
            match file.try_lock() {
                Ok(()) => {
                    turn.lock = Some(Arc::new(file));
                    break;
                }
                Err(std::fs::TryLockError::WouldBlock) if Instant::now() < end => {
                    sleep(Duration::from_millis(AWS_LOGIN_LOCK_POLL_MS)).await;
                }
                Err(_) => break,
            }
        }
        turn.patience = end.saturating_duration_since(Instant::now());
    }

    /// Repair the file, which held `text`, unless somebody is writing it.
    async fn mend(&self, text: Text, turn: &Turn, on_repair: &impl Fn(&Repaired)) {
        sleep(Duration::from_millis(AWS_LOGIN_RECHECK_MS)).await;
        if !matches!(self.look().await, Look::Damaged(now) if now == text) {
            return;
        }
        let (file, lock) = (self.clone(), turn.lock.clone());
        // The lock goes along, so that it lasts as long as the work if nobody waits any more.
        let replaced = spawn_blocking(move || replace(&file, &text, lock.as_ref())).await;
        if matches!(replaced, Ok(Ok(true))) {
            let path = self.path.clone();
            on_repair(&Repaired { path });
        }
    }
}

/// The turn of one program at the file.
struct Turn {
    lock: Option<Lock>,
    /// How long it can still wait for the lock, if it needs it more than once.
    patience: Duration,
}

impl Default for Turn {
    fn default() -> Self {
        Self {
            lock: None,
            patience: Duration::from_secs(AWS_LOGIN_LOCK_SECONDS),
        }
    }
}

/// Flags to open what may be something else than a file: never a link, and never wait.
fn careful() -> i32 {
    // The flags are bits, so the sign means nothing.
    (OFlags::NOFOLLOW | OFlags::NONBLOCK).bits().cast_signed()
}

/// Whether this is a file of `user` that is not too large.
fn is_for_kleya(found: &Metadata, user: u32) -> bool {
    found.is_file() && found.uid() == user && found.len() <= AWS_LOGIN_BYTES_MAX
}

/// What the file holds, if it is one of this user and not too large.
fn read(path: &Path) -> Option<Text> {
    let mut options = OpenOptions::new();
    let file = options.read(true).custom_flags(careful()).open(path).ok()?;
    if !is_for_kleya(&file.metadata().ok()?, geteuid().as_raw()) {
        return None;
    }
    // Room for all of it at once, so that no copy stays behind in memory.
    let room = usize::try_from(AWS_LOGIN_BYTES_MAX + 1).ok()?;
    let mut text = Zeroizing::new(Vec::with_capacity(room));
    file.take(AWS_LOGIN_BYTES_MAX + 1)
        .read_to_end(&mut text)
        .ok()?;
    // It can have grown.
    (text.len() < room).then_some(text)
}

/// Open the lock file, and make it if it is not there.
fn open_lock(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(false).mode(0o600);
    options.custom_flags(careful()).open(path)
}

/// Put the login at the start of `text` in the place of the file, unless that has changed. Says
/// whether it did.
fn replace(file: &LoginFile, text: &Text, lock: Option<&Lock>) -> io::Result<bool> {
    let path = file.path();
    let Some(login) = salvage(text, file.form) else {
        return Ok(false);
    };
    assert!(login.len() < text.len(), "a whole file needs no repair");
    let (Some(dir), Some(name)) = (path.parent(), path.file_stem().and_then(OsStr::to_str)) else {
        return Ok(false);
    };
    let prefix = format!("{name}.");
    if lock.is_some() {
        remove_spares(dir, &prefix);
    }
    // The name is a new one each time. A program that waited for the lock in vain can be here too,
    // and must not put a file in place that another one is still writing.
    let mut spare = tempfile::Builder::new()
        .prefix(&prefix)
        .suffix(SPARE_SUFFIX)
        .permissions(Permissions::from_mode(0o600))
        .tempfile_in(dir)?;
    spare.write_all(login)?;
    spare.as_file().sync_all()?;
    if read(path).as_ref() != Some(text) {
        return Ok(false);
    }
    spare.persist(path).map_err(|failed| failed.error)?;
    Ok(true)
}

/// Remove what programs have left that were killed during a repair. If one without the lock still
/// needs its file, its repair fails, and the one of the caller takes its place.
fn remove_spares(dir: &Path, prefix: &str) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.starts_with(prefix) && name.ends_with(SPARE_SUFFIX) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests;
