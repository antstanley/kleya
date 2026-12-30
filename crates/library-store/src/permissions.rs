//! Which servers of a set may get secrets, and what `kleya library start-server` starts for them.
//!
//! No file here has the value of a secret. The caller reads it after [`allowed_start`] has agreed.

use crate::{
    change::record_in,
    contents::{Contents, Stored},
    failure, invalid,
    lock::SharedLock,
    places::Places,
    private_dir::is_private,
    record::{Record, SetRecord},
    tree::Tree,
    user::is_for,
};
use kleya_core::{Blake3Digest, Result, SecretName};
use node_core::library::{
    harness::{program_of, NodePaths, Program, Receivers},
    CredentialPlace, HarnessId, Library, LibraryServerName, LibraryVariable,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

/// Name of the set of the user, and of its state directory.
pub const USER_SET: &str = "user";
/// Hex digits of the 16 random bytes that name every other set.
pub const SET_ID_DIGITS: usize = 32;

/// Directory with the state of every `kleya library run`, below that for all sets.
pub(crate) const RUNS: &str = "run";

/// What the operator has allowed one server to get, at each start until the set or the server is
/// changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Permission {
    /// Digest of the whole definition of the server.
    pub server: Blake3Digest,
    /// The names of the secrets.
    pub secrets: BTreeSet<SecretName>,
    /// Whether the values are in the environment of the harness, and not stored. Only for one
    /// process of a harness.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub from_environment: bool,
}

/// The servers of a set that may get secrets.
pub type Permissions = BTreeMap<LibraryServerName, Permission>;

/// What a command asks to allow, or has asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grants {
    /// Absolute path of `kleya`, for the entries of these servers.
    pub kleya: String,
    /// Every server that gets secrets.
    pub permissions: Permissions,
    /// Those to which the operator has agreed just now. The set must have allowed the others
    /// already.
    pub agreed: BTreeSet<LibraryServerName>,
}

/// A credential of a server of the set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NeededSecret {
    /// The server.
    pub server: LibraryServerName,
    /// The name of the secret.
    pub secret: SecretName,
    /// The variable that stands for the credential in a report.
    pub variable: LibraryVariable,
    /// Whether a header has it, so that the harness itself would need the value.
    pub in_header: bool,
}

/// The credentials of the servers that these harnesses get and that `is_wanted` names.
pub(crate) fn needed(
    library: &Library,
    harnesses: &[HarnessId],
    is_wanted: impl Fn(&LibraryServerName) -> bool,
) -> Vec<NeededSecret> {
    let mut all = Vec::new();
    for (name, entry) in &library.index().servers {
        if !is_for(library, name, harnesses) || !is_wanted(name) {
            continue;
        }
        let credentials = entry.server.credentials(name).unwrap_or_default();
        all.extend(credentials.into_iter().map(|one| NeededSecret {
            server: name.clone(),
            secret: one.source.credential.clone(),
            in_header: one.place != CredentialPlace::Variable,
            variable: one.variable,
        }));
    }
    all
}

/// The part of a set that says who gets secrets.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Allowed {
    /// None if no server gets any.
    pub kleya: Option<String>,
    pub permissions: Permissions,
}

impl Allowed {
    /// What `grants` allows for the set in place of `old`.
    ///
    /// Refuses a server that nobody was asked about. The question comes before the lock, and
    /// another command can have changed the set since.
    pub fn new(
        grants: Option<&Grants>,
        (library, harnesses): (&Library, &[HarnessId]),
        old: Option<&Record>,
        dry_run: bool,
    ) -> Result<Self> {
        let Some(grants) = grants else {
            return Ok(Self::default());
        };
        let known = old.and_then(|old| old.set.as_ref());
        let mut permissions = Permissions::new();
        for (name, permission) in &grants.permissions {
            if !is_for(library, name, harnesses) {
                continue;
            }
            if library.server_digest(name)?.as_ref() != Some(&permission.server) {
                return Err(invalid("a permission is for another server"));
            }
            let was_allowed =
                known.is_some_and(|set| set.permissions.get(name) == Some(permission));
            if !dry_run && !was_allowed && !grants.agreed.contains(name) {
                return Err(failure(&format!(
                    "another command has changed this set meanwhile, and nobody was asked whether \
                     the server '{name}' may get a secret; try again"
                )));
            }
            permissions.insert(name.clone(), permission.clone());
        }
        let kleya = (!permissions.is_empty()).then(|| grants.kleya.clone());
        Ok(Self { kleya, permissions })
    }

    pub fn of(set: &SetRecord) -> Self {
        Self {
            kleya: set.kleya.clone(),
            permissions: set.permissions.clone(),
        }
    }

    /// The part of a record for a set with these permissions and nothing else yet.
    pub fn set(&self, source: String, harnesses: &[HarnessId], places: Places) -> SetRecord {
        SetRecord {
            source,
            harnesses: harnesses.to_vec(),
            places,
            kleya: self.kleya.clone(),
            permissions: self.permissions.clone(),
            originals: BTreeMap::new(),
            ignores: BTreeMap::new(),
            given_up: BTreeSet::new(),
        }
    }

    pub fn has(&self, name: &LibraryServerName) -> bool {
        self.permissions.contains_key(name)
    }

    /// For the adapters. `state` is the directory of the set, whose name is that of the set.
    pub fn receivers(&self, state: &Path) -> Receivers {
        let set = state.file_name().unwrap_or_default().to_string_lossy();
        Receivers {
            kleya: self.kleya.clone().unwrap_or_default(),
            set: set.into_owned(),
            started: self.permissions.keys().cloned().collect(),
            in_environment: BTreeSet::new(),
        }
    }
}

/// The permissions of the set in the directory `state`, as its record has them now. Needs no lock,
/// because the record is replaced in one step, and creates nothing.
///
/// # Errors
///
/// Returns an I/O error if the record cannot be read.
pub fn permissions_in(state: &Path) -> Result<Permissions> {
    if !state.try_exists()? {
        return Ok(Permissions::new());
    }
    let set = record_in(&Tree::open(state)?)?.and_then(|record| record.set);
    Ok(set.map_or_default(|set| set.permissions))
}

/// What starts a server that may have its secrets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AllowedStart {
    /// The program, as the operator has allowed it.
    pub program: Program,
    /// Its working directory.
    pub directory: PathBuf,
    /// Whether the values are in the environment of the harness, and not stored.
    pub from_environment: bool,
}

/// Find the server `server` of the set `set`, whose state is below `all`, the directory for all
/// sets of the operator with this home.
///
/// Every byte of the stored Library is compared with the record, and the definition of the server
/// with what the operator has allowed. The entry in the file of a harness counts for nothing.
///
/// # Errors
///
/// Returns [`kleya_core::Error::ConfigInvalid`] if the server may have no secret, and an I/O error
/// if the set cannot be read.
pub fn allowed_start(
    home: &Path,
    all: &Path,
    set: &str,
    server: &LibraryServerName,
) -> Result<AllowedStart> {
    let state = state_of(all, set)?;
    for directory in [all, &state] {
        is_private(directory)?;
    }
    if state.parent() == Some(all.join(RUNS).as_path()) && !SharedLock::is_held(&state)? {
        // Nobody has removed it yet, for example because `kleya` was killed.
        return Err(invalid("the harness of this run has ended"));
    }
    let tree = Tree::open(&state)?;
    let record = record_in(&tree)?;
    let refused = |why: &str| invalid(&format!("the server '{server}' gets no secret: {why}"));
    let set = record.as_ref().and_then(|record| record.set.as_ref());
    let permission = set.and_then(|set| set.permissions.get(server));
    let (Some(record), Some(permission)) = (&record, permission) else {
        return Err(refused("nobody has allowed it in this set"));
    };
    let contents = Contents {
        tree: &tree,
        state: &state,
    };
    let Stored::Whole(library) = contents.load(&record.digest)? else {
        return Err(refused("the stored contents of the Library are damaged"));
    };
    let (Some(home), Some(own)) = (home.to_str(), state.to_str()) else {
        return Err(invalid("a path is not UTF-8"));
    };
    let program = program_of(&library, server, &NodePaths::new(home, own)?)?;
    let is_allowed = library.server_digest(server)?.as_ref() == Some(&permission.server);
    let Some(program) = program.filter(|program| {
        let mut secrets = program.secrets.iter();
        is_allowed && secrets.all(|one| permission.secrets.contains(&one.secret))
    }) else {
        return Err(refused("it is not the one that was allowed"));
    };
    let directory = program.directory.as_ref().map(PathBuf::from);
    if directory.is_none() && !contents.has_start_directory()? {
        return Err(refused("the directory in which it starts is gone"));
    }
    Ok(AllowedStart {
        directory: directory.unwrap_or_else(|| contents.start_directory()),
        program,
        from_environment: permission.from_environment,
    })
}

/// The state directory of the set `set`, which is there.
fn state_of(all: &Path, set: &str) -> Result<PathBuf> {
    let is_digit = |byte: u8| matches!(byte, b'0'..=b'9' | b'a'..=b'f');
    let parents: &[PathBuf] = if set == USER_SET {
        &[all.to_path_buf()]
    } else if set.len() == SET_ID_DIGITS && set.bytes().all(is_digit) {
        &["projects", RUNS].map(|kind| all.join(kind))
    } else {
        return Err(invalid("this is no name of a set"));
    };
    for parent in parents {
        let state = parent.join(set);
        if state.try_exists()? {
            return Ok(state);
        }
    }
    Err(invalid("there is no such set any more"))
}
