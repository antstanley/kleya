//! Stored secrets for the MCP servers on this machine: which server can get one at each start, and
//! the question about it. The value itself is only read by `kleya library start-server`.

use super::{here::Machine, invalid, repository::is_program, start::without_projects};
use crate::{
    caller::Kleya,
    creds::{for_each_start, SecretInfo, SecretStore},
    dispatch::{ask_person, can_ask, Answer},
    output,
    session::{needs_of_some, rest_of_servers, table_of_servers, Need},
};
use kleya_core::{Error, ParsedConfig, Result, SecretName};
use kleya_ipc::forbid_core_dumps;
use library_store::{Grants, NeededSecret, Permission, Permissions, Used};
use node_core::library::{HarnessId, Library, LibraryServer, LibraryServerName, Transport};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};
use tokio_util::sync::CancellationToken;

/// The stored secrets of the operator, and what can take their place.
pub(super) struct Secrets<'a> {
    pub store: SecretStore,
    pub cfg: &'a ParsedConfig,
}

impl<'a> Secrets<'a> {
    pub fn open(cfg: &'a ParsedConfig) -> Result<Self> {
        Ok(Self {
            store: SecretStore::open_default()?,
            cfg,
        })
    }

    pub fn for_each_start(&self, name: &SecretName) -> std::result::Result<SecretInfo, String> {
        for_each_start(&self.store, name, self.cfg)
    }

    /// Say why each server is left out, and what helps.
    pub fn tell_left_out(&self, credentials: &[NeededSecret]) {
        let mut told = BTreeSet::new();
        for one in credentials {
            let why = if one.in_header {
                format!(
                    "a harness would have to keep the value of {} for a header. kleya library run \
                     gives it to claude and opencode (version 1) for one session",
                    one.secret
                )
            } else {
                match self.for_each_start(&one.secret) {
                    Err(why) => why,
                    // Another credential of this server is the reason, or it was stored since.
                    Ok(_) if self.has_other_reason(one, credentials) => continue,
                    Ok(_) => format!(
                        "it is not allowed to have {} yet. Run {Kleya} library use again",
                        one.secret
                    ),
                }
            };
            if told.insert((&one.server, why.clone())) {
                output::hint(format_args!(
                    "the server '{}' is left out: {why}",
                    one.server
                ));
            }
        }
    }

    fn has_other_reason(&self, one: &NeededSecret, all: &[NeededSecret]) -> bool {
        let mut others = all.iter().filter(|other| other.server == one.server);
        others.any(|other| self.for_each_start(&other.secret).is_err())
    }

    /// See whether the servers that may have a secret would get it now, and name in the report the
    /// credentials that are missing. At a terminal, macOS can ask here, for example after an
    /// update of `kleya`. At the start of a server it cannot.
    pub fn check_allowed(&self, used: &mut Used) {
        let mut missing: BTreeMap<&SecretName, Option<String>> = BTreeMap::new();
        for one in &used.allowed {
            let why = missing
                .entry(&one.secret)
                .or_insert_with(|| self.problem_with(&one.secret));
            if let Some(why) = why {
                output::hint(format_args!(
                    "the server '{}' cannot start: {why}",
                    one.server
                ));
                used.report.credentials_needed.push(one.variable.clone());
            }
        }
        used.report.credentials_needed.sort();
        used.report.credentials_needed.dedup();
    }

    /// Why the value of a secret cannot be read now, or none if it can.
    fn problem_with(&self, name: &SecretName) -> Option<String> {
        if let Err(error) = forbid_core_dumps() {
            return Some(error.to_string());
        }
        let info = match self.store.info(name) {
            Ok(Some(info)) => info,
            Ok(None) => return Some(format!("{name} is not stored on this machine any more")),
            Err(error) => return Some(error.to_string()),
        };
        match self.store.value(&info, can_ask()) {
            Ok(_) => None,
            Err(Error::UserAborted) => Some(format!(
                "macOS has to ask whether this version of kleya may read {name}. Run {Kleya} \
                 library status --here in a terminal window on this Mac"
            )),
            Err(error) => Some(error.to_string()),
        }
    }
}

/// Whether one of `harnesses` gets the server. In a packed Library, each server names its own.
pub(super) fn is_for(server: &LibraryServer, harnesses: &[HarnessId]) -> bool {
    let own = server.harnesses.as_deref().unwrap_or_default();
    own.iter().any(|harness| harnesses.contains(harness))
}

/// The servers of a Library that `kleya library start-server` can start with stored secrets.
pub(super) struct Startable<'l> {
    needs: Vec<Need<'l>>,
    infos: Vec<SecretInfo>,
    /// Those that start in an empty directory, because nothing names another.
    without_directory: Vec<&'l LibraryServerName>,
}

impl<'l> Startable<'l> {
    /// Those that `harnesses` get, or every harness of the Library. None if there is none.
    pub fn find(
        library: &'l Library,
        harnesses: Option<&[HarnessId]>,
        secrets: &Secrets<'_>,
    ) -> Result<Option<Self>> {
        let harnesses = harnesses.unwrap_or(&library.index().harnesses);
        let mut infos: BTreeMap<SecretName, Option<SecretInfo>> = BTreeMap::new();
        let mut chosen = BTreeSet::new();
        for (name, entry) in &library.index().servers {
            let is_program = matches!(entry.server.transport, Transport::Stdio { .. });
            let credentials = entry.server.credentials(name)?;
            if !is_program || credentials.is_empty() || !is_for(&entry.server, harnesses) {
                continue;
            }
            // The file of a stored secret has its value.
            forbid_core_dumps()?;
            let mut has_all = true;
            for one in &credentials {
                let secret = &one.source.credential;
                let info = infos
                    .entry(secret.clone())
                    .or_insert_with(|| secrets.for_each_start(secret).ok());
                has_all &= info.is_some();
            }
            if has_all {
                chosen.insert(name);
            }
        }
        if chosen.is_empty() {
            return Ok(None);
        }
        let needs = needs_of_some(library, |name, _| chosen.contains(name))?;
        let infos = infos.into_values().flatten();
        let infos = infos.filter(|info| needs.iter().any(|need| *need.secret() == info.name));
        let without_directory = chosen
            .into_iter()
            .filter(|name| has_no_directory(library, name));
        Ok(Some(Self {
            infos: infos.collect(),
            without_directory: without_directory.collect(),
            needs,
        }))
    }

    /// One permission for each of them.
    pub fn permissions(&self) -> Permissions {
        permissions_of(&self.needs, false)
    }

    pub fn has(&self, name: &LibraryServerName) -> bool {
        self.needs.iter().any(|need| need.server_name() == name)
    }

    /// What the set would allow, before anybody has agreed.
    pub fn grants(&self, machine: &Machine) -> Result<Grants> {
        Ok(Grants {
            kleya: path_of_kleya(&machine.search_path)?,
            permissions: self.permissions(),
            agreed: BTreeSet::new(),
        })
    }

    /// The servers that `known` does not allow as they are now.
    pub fn not_in(&self, known: &Permissions) -> BTreeSet<LibraryServerName> {
        let all = self.permissions().into_iter();
        let open = all.filter(|(name, permission)| known.get(name) != Some(permission));
        open.map(|(name, _)| name).collect()
    }

    /// Ask whether the servers `open` may get their secrets. Everything but a yes at a terminal is
    /// an error, and `undone` says what did not happen then.
    pub async fn ask(
        &self,
        open: &BTreeSet<LibraryServerName>,
        (question, undone): (&str, &str),
        secrets: &Secrets<'_>,
        cancel: &CancellationToken,
    ) -> Result<()> {
        assert!(!open.is_empty(), "there is something to ask");
        let needs = self.needs.iter();
        let needs = needs.filter(|need| open.contains(need.server_name()));
        let needs: Vec<Need<'_>> = needs.cloned().collect();
        let infos = self.infos.iter();
        let infos = infos.filter(|info| needs.iter().any(|need| *need.secret() == info.name));
        let infos: Vec<SecretInfo> = infos.cloned().collect();
        output::hint(
            "These programs on this machine can read and keep these secrets whenever a harness \
             starts them, and each works until its issuer ends it:",
        );
        for line in table_of_servers(infos.iter(), &needs) {
            output::hint(line);
        }
        let rest = rest_of_servers(&infos, &needs);
        if !rest.is_empty() {
            output::hint("Look at these parts of them first in the Library:");
            rest.iter().for_each(output::hint);
        }
        if !can_ask() {
            output::hint(format_args!(
                "Only a person at a terminal can allow that, and no option does. {undone}"
            ));
            return Err(Error::UserAborted);
        }
        match ask_person(question, cancel).await? {
            Answer::Yes => {}
            Answer::No | Answer::Late | Answer::Cancelled | Answer::NotAsked => {
                output::hint(undone);
                return Err(Error::UserAborted);
            }
        }
        // Here macOS can ask whether this program may read them. At the start of a server it
        // cannot. A value that does not fit to its file is refused here too.
        for info in &infos {
            secrets.store.value(info, true)?;
        }
        Ok(())
    }

    /// Say which servers do not start in the directory of the harness.
    pub fn tell_directories(&self) {
        self.without_directory
            .iter()
            .for_each(|name| tell_directory(name));
    }
}

/// Whether neither its definition nor a plugin says where the program of a server starts.
pub(super) fn has_no_directory(library: &Library, name: &LibraryServerName) -> bool {
    library.index().servers.get(name).is_some_and(|entry| {
        let has_none = matches!(&entry.server.transport, Transport::Stdio { cwd: None, .. });
        has_none && entry.plugin.is_none()
    })
}

/// Say that a server does not start in the directory of the harness.
pub(super) fn tell_directory(name: &LibraryServerName) {
    output::hint(format_args!(
        "the server '{name}' starts in an empty directory, so that no file of a project decides \
         what gets its secret. It has to ask the harness for the project"
    ));
}

/// One permission for each server of `needs`.
pub(super) fn permissions_of(needs: &[Need<'_>], from_environment: bool) -> Permissions {
    let mut all = Permissions::new();
    for need in needs {
        let one = all
            .entry(need.server_name().clone())
            .or_insert_with(|| Permission {
                server: need.digest().clone(),
                secrets: BTreeSet::new(),
                from_environment,
            });
        one.secrets.insert(need.secret().clone());
    }
    all
}

/// The path of `kleya` for an entry: the one in `search_path`, whose links are not resolved, so
/// that it is still right after an update. If that is another program, the path of this one. A
/// directory of a project does not count, because its owner could replace the program later.
pub(super) fn path_of_kleya(search_path: &str) -> Result<String> {
    let own = std::env::current_exe()?;
    let real = own.canonicalize().unwrap_or_else(|_| own.clone());
    let found = std::env::split_paths(&without_projects(search_path.as_ref()))
        .filter(|directory| directory.is_absolute())
        .map(|directory| directory.join("kleya"))
        .find(|path| is_program(path));
    let is_own = |path: &PathBuf| path.canonicalize().is_ok_and(|path| path == real);
    let path = found.filter(is_own).unwrap_or(own);
    let text = path.to_str().filter(|_| is_program(Path::new(&path)));
    text.map(str::to_owned).ok_or_else(|| {
        invalid(format!(
            "the program kleya is not at {} any more; repeat the command",
            path.display()
        ))
    })
}
