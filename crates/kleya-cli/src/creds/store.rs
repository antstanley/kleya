//! The secrets that the operator has stored on this machine.

use super::{
    files::{self, at, invalid, read_private},
    keychain::{self, Keychain},
    value::{Salt, SecretFingerprint, SecretValue},
};
use crate::{
    bindings::{write_private_atomic, TEMPORARY_PREFIX},
    caller::Kleya,
    interrupt::block_until_interrupt,
};
use kleya_core::{
    limits::{SECRETS_MAX, SECRET_BYTES_MAX},
    model::primitives::SecretName,
    secrets::{check_variable_of, SecretVariable},
    Error, Result,
};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, TryLockError},
    io,
    path::{Path, PathBuf},
};
use zeroize::Zeroizing;

/// Longest file of a secret. In JSON, a character of the value can take two bytes.
const FILE_BYTES_MAX: usize = 2 * SECRET_BYTES_MAX + 1_024;

/// Version of a file of a secret, and of one of its approval.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum FileVersion {
    #[serde(rename = "1")]
    V1,
}

/// `creds/secrets/<name>.json`.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredSecret {
    version: FileVersion,
    variable: SecretVariable,
    fingerprint: SecretFingerprint,
    salt: Salt,
    /// Unix time.
    stored: u64,
    /// Absent if the value is in the Keychain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    value: Option<SecretValue>,
}

/// What may be shown about a stored secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretInfo {
    pub name: SecretName,
    pub variable: SecretVariable,
    pub fingerprint: SecretFingerprint,
}

/// Stored secrets below `~/.config/kleya/creds`.
pub struct SecretStore {
    root: PathBuf,
    /// Has the values in place of the files.
    keychain: Option<Box<dyn Keychain>>,
}

impl SecretStore {
    /// That of this user. Nothing is created before something is stored.
    pub fn open_default() -> Result<Self> {
        Ok(Self {
            root: files::default_root()?,
            keychain: keychain::of_this_machine(),
        })
    }

    #[cfg(test)]
    pub(crate) fn at(root: PathBuf, keychain: Option<Box<dyn Keychain>>) -> Self {
        Self { root, keychain }
    }

    /// The directory with everything about stored secrets.
    pub(super) fn root(&self) -> &Path {
        &self.root
    }

    fn dir(&self) -> PathBuf {
        self.root.join("secrets")
    }

    fn path(&self, name: &SecretName) -> PathBuf {
        self.dir().join(format!("{name}.json"))
    }

    fn has_dirs(&self) -> Result<bool> {
        Ok(files::has_dir(&self.root)? && files::has_dir(&self.dir())?)
    }

    /// Wait until no other command changes the store, or the user interrupts. Closing the file ends
    /// that.
    fn lock(&self) -> Result<File> {
        let dir = self.dir();
        let file = File::open(&dir).map_err(|error| at(&dir, "lock", &error))?;
        match file.try_lock() {
            Ok(()) => Ok(file),
            // The other command can wait for an answer to a question of the Keychain.
            Err(TryLockError::WouldBlock) => block_until_interrupt(move || {
                let locked = file.lock().map(|()| file);
                locked.map_err(|error| at(&dir, "lock", &error))
            }),
            Err(TryLockError::Error(error)) => Err(at(&dir, "lock", &error)),
        }
    }

    /// Keep `value` under `name`, in place of what is stored there. A file that is not used is
    /// replaced without reading it.
    pub fn store(
        &self,
        name: &SecretName,
        variable: SecretVariable,
        value: SecretValue,
        now: u64,
    ) -> Result<SecretInfo> {
        check_variable_of(name, &variable)?;
        files::make_dir(&self.root)?;
        files::make_dir(&self.dir())?;
        let _lock = self.lock()?;
        self.sweep()?;
        let others = self.files()?.into_iter().filter(|other| other != name);
        if others.count() >= SECRETS_MAX {
            return Err(invalid(format!(
                "there are {SECRETS_MAX} stored secrets, and no more are possible; remove one \
                 with: {Kleya} creds remove NAME"
            )));
        }
        let salt = Salt::random()?;
        let info = SecretInfo {
            name: name.clone(),
            variable: variable.clone(),
            fingerprint: SecretFingerprint::of(&value, &salt),
        };
        let mut file = StoredSecret {
            version: FileVersion::V1,
            variable,
            fingerprint: info.fingerprint.clone(),
            salt,
            stored: now,
            value: None,
        };
        // First, so that a value without its file is never left behind unnoticed: the file that
        // is there does not match it any more, and nothing is sent.
        match &self.keychain {
            Some(keychain) => keychain.set(name, &value)?,
            None => file.value = Some(value),
        }
        let written = self.write(name, &file);
        if let (Err(_), Some(keychain)) = (&written, &self.keychain) {
            let _ = keychain.delete(name);
        }
        written.map(|()| info)
    }

    fn write(&self, name: &SecretName, file: &StoredSecret) -> Result<()> {
        let path = self.path(name);
        let mut content = Zeroizing::new(Vec::with_capacity(FILE_BYTES_MAX));
        serde_json::to_writer(&mut *content, file)
            .map_err(|_| Error::Io(io::Error::other("cannot encode the secret")))?;
        assert!(content.len() <= FILE_BYTES_MAX);
        write_private_atomic(&self.dir(), &path, &content).map_err(|error| match error {
            Error::Io(error) => at(&path, "store", &error),
            other => other,
        })
    }

    /// Delete what a command that was killed has left. The caller holds the lock.
    fn sweep(&self) -> Result<()> {
        for path in self.entries()? {
            let name = path.file_name().and_then(|name| name.to_str());
            if name.is_some_and(|name| name.starts_with(TEMPORARY_PREFIX)) {
                fs::remove_file(&path).map_err(|error| at(&path, "delete", &error))?;
            }
        }
        Ok(())
    }

    fn entries(&self) -> Result<Vec<PathBuf>> {
        let dir = self.dir();
        let entries = fs::read_dir(&dir).and_then(|entries| {
            entries
                .map(|entry| entry.map(|entry| entry.path()))
                .collect()
        });
        entries.map_err(|error| at(&dir, "read", &error))
    }

    /// Names that have a file, whether it can be used or not.
    fn files(&self) -> Result<Vec<SecretName>> {
        let mut names = Vec::new();
        for path in self.entries()? {
            if path.extension().is_some_and(|kind| kind == "json") {
                let stem = path.file_stem().and_then(|stem| stem.to_str());
                names.extend(stem.and_then(|stem| SecretName::new(stem).ok()));
            }
        }
        names.sort();
        Ok(names)
    }

    /// Delete the secret and its value, if there is one. Its file is not read.
    pub fn remove(&self, name: &SecretName) -> Result<()> {
        let has_dirs = self.has_dirs()?;
        let _lock = has_dirs.then(|| self.lock()).transpose()?;
        // First, so that the file still says that there is a value if this fails.
        if let Some(keychain) = &self.keychain {
            keychain.delete(name)?;
        }
        if !has_dirs {
            return Ok(());
        }
        self.sweep()?;
        let path = self.path(name);
        match fs::remove_file(&path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                Err(at(&path, "delete", &error))
            }
            _ => files::sync_dir(&self.dir()),
        }
    }

    fn read(&self, name: &SecretName) -> Result<Option<StoredSecret>> {
        if !self.has_dirs()? {
            return Ok(None);
        }
        let path = self.path(name);
        let Some(content) = read_private(&path, FILE_BYTES_MAX)? else {
            return Ok(None);
        };
        // The message of the parser can quote the value.
        let file: Option<StoredSecret> = serde_json::from_slice(&content).ok();
        let file = file.filter(|file| file.value.is_none() == self.keychain.is_some());
        let file = file.filter(|file| check_variable_of(name, &file.variable).is_ok());
        file.map(Some).ok_or_else(|| {
            invalid(format!(
                "'{}' is not used, because it is not a valid file of a stored secret; store the \
                 secret again",
                path.display()
            ))
        })
    }

    /// What is known about a secret. `None` if it is not stored. The value is not checked.
    pub fn info(&self, name: &SecretName) -> Result<Option<SecretInfo>> {
        let file = self.read(name)?;
        Ok(file.map(|file| SecretInfo {
            name: name.clone(),
            variable: file.variable,
            fingerprint: file.fingerprint,
        }))
    }

    /// Every stored secret by name, or why its file is not used.
    pub fn list(&self) -> Result<Vec<Result<SecretInfo>>> {
        if !self.has_dirs()? {
            return Ok(Vec::new());
        }
        let names = self.files()?;
        let infos = names.iter().map(|name| self.info(name).transpose());
        Ok(infos.flatten().collect())
    }

    /// The value of the secret that `info` describes, if it is still that one.
    ///
    /// Without `may_ask`, the operating system does not ask the user for access.
    pub fn value(&self, info: &SecretInfo, may_ask: bool) -> Result<SecretValue> {
        let name = &info.name;
        let changed = || {
            invalid(format!(
                "the secret '{name}' has just been stored again or removed; repeat the command"
            ))
        };
        let file = self.read(name)?.ok_or_else(changed)?;
        if file.fingerprint != info.fingerprint || file.variable != info.variable {
            return Err(changed());
        }
        let value = match (&self.keychain, file.value) {
            (Some(keychain), _) => keychain.get(name, may_ask)?,
            (None, value) => value,
        };
        let matching = value.filter(|it| SecretFingerprint::of(it, &file.salt) == file.fingerprint);
        matching.ok_or_else(|| {
            invalid(format!(
                "the value of '{name}' is not the one that was stored; store it again with: \
                 {}",
                super::store_command(name, &file.variable)
            ))
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::{
        super::{files::tests::set_mode, keychain::tests::Fake},
        *,
    };
    use std::os::unix::fs::{symlink, MetadataExt as _};

    const MARKER: &str = "marker-value-0815";

    /// Damages the file of a secret.
    type Spoil<'a> = Box<dyn Fn() + 'a>;

    pub(crate) fn name(raw: &str) -> SecretName {
        SecretName::new(raw).unwrap()
    }

    pub(crate) fn variable(raw: &str) -> SecretVariable {
        SecretVariable::new(raw).unwrap()
    }

    pub(crate) fn value(raw: &str) -> SecretValue {
        SecretValue::new(raw.as_bytes()).unwrap()
    }

    fn put(store: &SecretStore, raw: &str) -> SecretInfo {
        let stored = store.store(&name(raw), variable("NPM_TOKEN"), value(MARKER), 7);
        stored.unwrap()
    }

    fn in_files() -> (tempfile::TempDir, SecretStore) {
        let tmp = tempfile::tempdir().unwrap();
        let store = SecretStore::at(tmp.path().join("creds"), None);
        (tmp, store)
    }

    fn with_keychain() -> (tempfile::TempDir, SecretStore, Fake) {
        let tmp = tempfile::tempdir().unwrap();
        let fake = Fake::default();
        let store = SecretStore::at(tmp.path().join("creds"), Some(Box::new(fake.clone())));
        (tmp, store, fake)
    }

    fn reason<T>(outcome: Result<T>) -> String {
        match outcome {
            Err(Error::ConfigInvalid { reason }) => reason,
            Err(other) => panic!("{other}"),
            Ok(_) => panic!("not refused"),
        }
    }

    #[test]
    fn a_secret_is_kept_in_a_private_file() {
        let (_tmp, store) = in_files();
        assert!(store.info(&name("npm")).unwrap().is_none());
        assert!(store.list().unwrap().is_empty());
        assert!(!store.root.exists(), "looking creates nothing");
        let info = put(&store, "npm");
        assert_eq!(store.info(&name("npm")).unwrap().as_ref(), Some(&info));
        assert_eq!(store.value(&info, false).unwrap().expose(), MARKER);
        let mode = |path: &Path| fs::metadata(path).unwrap().mode() & 0o777;
        assert_eq!(mode(&store.root), 0o700);
        assert_eq!(mode(&store.dir()), 0o700);
        assert_eq!(mode(&store.path(&name("npm"))), 0o600);
    }

    #[test]
    fn a_change_waits_for_the_one_before_it() {
        let (_tmp, store) = in_files();
        put(&store, "npm");
        let held = store.lock().unwrap();
        std::thread::scope(|scope| {
            let root = store.root.clone();
            let removes = scope.spawn(|| SecretStore::at(root, None).remove(&name("npm")));
            std::thread::sleep(std::time::Duration::from_millis(200));
            assert!(!removes.is_finished() && store.path(&name("npm")).exists());
            drop(held);
            removes.join().unwrap().unwrap();
        });
        assert!(!store.path(&name("npm")).exists());
    }

    #[test]
    fn storing_again_replaces_and_gives_another_fingerprint() {
        let (_tmp, store) = in_files();
        let first = put(&store, "npm");
        let second = put(&store, "npm");
        assert_ne!(first.fingerprint, second.fingerprint);
        assert!(reason(store.value(&first, false)).contains("stored again"));
        assert!(store.value(&second, false).is_ok());
        assert_eq!(store.list().unwrap().len(), 1);
    }

    #[test]
    fn removing_deletes_and_succeeds_without_a_secret() {
        let (_tmp, store) = in_files();
        store.remove(&name("npm")).unwrap();
        assert!(!store.root.exists());
        let info = put(&store, "npm");
        store.remove(&name("npm")).unwrap();
        store.remove(&name("npm")).unwrap();
        assert!(!store.path(&name("npm")).exists());
        assert!(reason(store.value(&info, false)).contains("removed"));
        fs::create_dir(store.path(&name("npm"))).unwrap();
        let stays = store.remove(&name("npm"));
        assert!(
            matches!(stays, Err(Error::Io(_))),
            "not deleted, and not said"
        );
    }

    #[test]
    fn a_file_that_is_not_private_or_valid_is_not_used_but_replaced() {
        let (tmp, store) = in_files();
        let path = store.path(&name("npm"));
        let good = {
            put(&store, "npm");
            fs::read_to_string(&path).unwrap()
        };
        let elsewhere = tmp.path().join("elsewhere");
        fs::write(&elsewhere, &good).unwrap();
        set_mode(&elsewhere, 0o600);
        let write = |text: String| -> Spoil<'_> {
            let path = path.clone();
            Box::new(move || fs::write(&path, &text).unwrap())
        };
        let link = || {
            fs::remove_file(&path).unwrap();
            symlink(&elsewhere, &path).unwrap();
        };
        let spoils: Vec<Spoil<'_>> = vec![
            Box::new(|| set_mode(&store.path(&name("npm")), 0o644)),
            write(String::new()),
            write(good[..good.len() - 2].to_owned()),
            write(good.replace("\"1\"", "\"2\"")),
            write(good.replace("NPM_TOKEN", "PATH")),
            write(good.replace("\"stored\"", "\"other\"")),
            write(good.replace("\"value\"", "\"note\"")),
            write(format!("{good}{}", " ".repeat(FILE_BYTES_MAX))),
        ];
        let link: Spoil<'_> = Box::new(link);
        for spoil in spoils.iter().chain([&link]) {
            put(&store, "npm");
            spoil();
            let text = reason(store.info(&name("npm")));
            assert!(text.contains(path.to_str().unwrap()), "{text}");
            assert!(!text.contains("marker"), "{text}");
            assert!(store.list().unwrap()[0].is_err());
            put(&store, "npm");
            assert!(store.info(&name("npm")).is_ok());
            spoil();
            store.remove(&name("npm")).unwrap();
            assert!(fs::symlink_metadata(&path).is_err());
        }
        assert!(elsewhere.exists(), "a link is replaced, and not its target");
    }

    #[test]
    fn a_directory_that_is_not_private_refuses_everything() {
        let (tmp, store) = in_files();
        let info = put(&store, "npm");
        let moved = tmp.path().join("moved");
        for dir in [store.dir(), store.root.clone()] {
            let refused = |path: &Path| {
                let path = path.to_str().unwrap();
                let npm = name("npm");
                assert!(reason(store.info(&npm)).contains(path));
                assert!(reason(store.list()).contains(path));
                assert!(reason(store.remove(&npm)).contains(path));
                assert!(reason(store.value(&info, false)).contains(path));
                let again = store.store(&npm, variable("NPM_TOKEN"), value("x"), 7);
                assert!(reason(again).contains(path));
            };
            set_mode(&dir, 0o755);
            refused(&dir);
            set_mode(&dir, 0o700);
            fs::rename(&dir, &moved).unwrap();
            symlink(&moved, &dir).unwrap();
            refused(&dir);
            fs::remove_file(&dir).unwrap();
            fs::rename(&moved, &dir).unwrap();
        }
        assert!(store.value(&info, false).is_ok());
    }

    #[test]
    fn there_are_at_most_64_secrets() {
        let (_tmp, store) = in_files();
        for at in 0..SECRETS_MAX {
            put(&store, &format!("s{at}"));
        }
        let another = store.store(&name("more"), variable("NPM_TOKEN"), value("x"), 7);
        assert!(reason(another).contains("kleya creds remove"));
        put(&store, "s0");
        store.remove(&name("s1")).unwrap();
        put(&store, "more");
        assert_eq!(store.list().unwrap().len(), SECRETS_MAX);
    }

    #[test]
    fn what_a_killed_command_left_is_deleted() {
        let (_tmp, store) = in_files();
        put(&store, "npm");
        let left = store.dir().join(format!("{TEMPORARY_PREFIX}abc"));
        for change in [0, 1] {
            fs::write(&left, MARKER).unwrap();
            if change == 0 {
                put(&store, "npm");
            } else {
                store.remove(&name("other")).unwrap();
            }
            assert!(!left.exists());
        }
    }

    #[test]
    fn agent_takes_only_its_variables() {
        let (_tmp, store) = in_files();
        let put = |raw: &str| store.store(&name("agent"), variable(raw), value("x"), 7);
        assert!(reason(put("NPM_TOKEN")).contains("agent takes only"));
        assert!(put("CODEX_API_KEY").is_ok());
    }

    #[test]
    fn with_a_keychain_the_value_is_not_in_the_file() {
        let (_tmp, store, fake) = with_keychain();
        let info = put(&store, "npm");
        let text = fs::read_to_string(store.path(&name("npm"))).unwrap();
        assert!(
            !text.contains("marker") && !text.contains("value"),
            "{text}"
        );
        assert_eq!(store.value(&info, false).unwrap().expose(), MARKER);
        assert_eq!(*fake.reads.borrow(), 1);
        store.list().unwrap();
        store.info(&name("npm")).unwrap();
        assert_eq!(*fake.reads.borrow(), 1, "looking needs no value");
        // The value is deleted even if the file is gone.
        fs::remove_file(store.path(&name("npm"))).unwrap();
        store.remove(&name("npm")).unwrap();
        assert!(fake.items.borrow().is_empty());
    }

    #[test]
    fn a_value_that_does_not_match_its_file_is_not_used() {
        let (_tmp, store, fake) = with_keychain();
        let info = put(&store, "npm");
        fake.items.borrow_mut().insert(name("npm"), value("other"));
        let text = reason(store.value(&info, true));
        assert!(
            text.contains("kleya creds store npm --variable NPM_TOKEN"),
            "{text}"
        );
        fake.items.borrow_mut().clear();
        assert!(reason(store.value(&info, true)).contains("kleya creds store npm"));
    }

    #[test]
    fn the_keychain_asks_only_if_it_may() {
        let (_tmp, store, fake) = with_keychain();
        let info = put(&store, "npm");
        *fake.asks.borrow_mut() = true;
        assert!(matches!(store.value(&info, false), Err(Error::UserAborted)));
        assert!(store.value(&info, true).is_ok());
    }

    #[test]
    fn a_keychain_that_fails_leaves_the_file_to_say_so() {
        let (_tmp, store, fake) = with_keychain();
        let info = put(&store, "npm");
        *fake.is_broken.borrow_mut() = true;
        let again = store.store(&name("npm"), variable("NPM_TOKEN"), value("x"), 7);
        assert!(matches!(again, Err(Error::Io(_))));
        assert!(matches!(store.remove(&name("npm")), Err(Error::Io(_))));
        assert_eq!(store.info(&name("npm")).unwrap(), Some(info));
    }
}
