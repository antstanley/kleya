//! From the names on the command line to one packet: find each source, ask, get the values.

use super::{
    allowed,
    approval::{self, NotCovered, Use},
    fingerprint, invalid, io, now_unix,
    providers::{Choice, Git},
    servers::{table_of_servers, Need, ToServers},
    variables_of, verify_identity, Consent, Error, Result, SessionPacket, SESSION_PACKET_MAX,
};
use crate::{
    creds::{self, utc_minutes, DeliveredAs, SecretInfo, SecretStore},
    output, plugin,
};
use kleya_core::{
    limits::{PRESETS_MAX, SECRET_COPY_HOURS},
    model::primitives::SecretName,
    remote::Enrollment,
    secrets::{PresetUse, SecretVariable, AGENT_VARIABLES},
    sources::SessionSources,
};
use kleya_ipc::HostBinding;
use node_core::library::limits::LIBRARY_CREDENTIAL_VALUES_MAX;
use std::{
    collections::BTreeMap,
    fmt,
    path::{Path, PathBuf},
};
use zeroize::Zeroizing;

pub(super) const HOUR_SECONDS: u64 = 60 * 60;
/// How long the identity of a loaded SSH key counts after consent.
const GIT_GRANT_SECONDS: u64 = 15 * 60;

/// Where the credentials of a name can come from.
pub struct Sources<'a> {
    /// Program that supplies every name, from `KLEYA_SESSION_PROVIDER`.
    pub provider: Option<PathBuf>,
    /// Directory of the plugins `kleya-auth-<name>`.
    pub bin_dir: Option<&'a Path>,
    /// Bindings of the configuration and of the Space.
    pub configured: &'a SessionSources,
    pub store: &'a SecretStore,
}

enum Source<'a> {
    /// Kept on this machine, and without an expiry that Kleya knows.
    Stored(SecretInfo),
    /// A session of another program, which ends by itself.
    Session(Choice<'a>),
}

struct Planned<'a> {
    name: &'a SecretName,
    /// For this one use, in place of the variable that the source names.
    variable: Option<&'a SecretVariable>,
    source: Source<'a>,
}

impl Planned<'_> {
    /// Variables that this entry is sure to set, as far as that is known before the grant.
    fn known_variables(&self) -> Vec<&str> {
        if let Some(variable) = self.variable {
            return vec![variable.as_str()];
        }
        match (&self.source, self.name.as_str()) {
            (Source::Stored(info), _) => vec![info.variable.as_str()],
            (_, "agent") => Vec::new(),
            (_, preset) => variables_of(preset).unwrap_or_default().to_vec(),
        }
    }
}

/// Who gets the packet.
#[derive(Debug, Clone, Copy)]
pub enum Receiver<'a> {
    ThisMachine,
    Node {
        handle: &'a str,
        host_id: &'a str,
        enrollment: Enrollment,
    },
    /// A Node that is launched after the question.
    NewNode {
        name: &'a str,
        enrollment: Enrollment,
    },
}

impl<'a> Receiver<'a> {
    /// The Node behind `binding`, which the operator calls `handle`.
    #[must_use]
    pub fn node(handle: &'a str, binding: &'a HostBinding) -> Self {
        Self::Node {
            handle,
            host_id: &binding.host_id,
            enrollment: binding.enrollment,
        }
    }

    /// How this machine came to trust the Node. `None` for this machine itself.
    pub(super) const fn enrollment(&self) -> Option<Enrollment> {
        match self {
            Self::ThisMachine => None,
            Self::Node { enrollment, .. } | Self::NewNode { enrollment, .. } => Some(*enrollment),
        }
    }
}

impl fmt::Display for Receiver<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ThisMachine => f.write_str("this machine"),
            Self::Node {
                handle, host_id, ..
            } => write!(f, "node '{handle}' ({host_id})"),
            Self::NewNode { name, .. } => write!(f, "the new node '{name}'"),
        }
    }
}

/// Which programs get the packet.
#[derive(Debug, Clone, Copy)]
pub enum Purpose<'a> {
    /// All that start in a Space.
    Space {
        name: &'a str,
        /// Longest life of the copy in the daemon. `None` leaves it to the source.
        ttl_hours: Option<u64>,
    },
    /// Those of one command, as in `one program`.
    Command(&'a str),
    /// The MCP servers of a Library, and the harnesses that start them.
    Servers {
        to: ToServers<'a>,
        /// Longest life of the copy in the daemon. `None` leaves it to the source.
        ttl_hours: Option<u64>,
    },
    /// One harness on this machine that has a Library, and the MCP servers that need them.
    Harness {
        to: ToServers<'a>,
        /// Its name, as in `claude`.
        program: &'a str,
    },
}

/// What the operator is asked to agree to.
#[derive(Debug, Clone, Copy)]
pub struct Terms<'a> {
    pub receiver: Receiver<'a>,
    pub purpose: Purpose<'a>,
}

impl<'a> Terms<'a> {
    /// The servers that get the secrets. `None` for programs.
    const fn servers(&self) -> Option<ToServers<'a>> {
        match self.purpose {
            Purpose::Servers { to, .. } | Purpose::Harness { to, .. } => Some(to),
            Purpose::Space { .. } | Purpose::Command(_) => None,
        }
    }

    /// Life of the copy of a stored secret in the daemon, if one keeps it.
    fn copy_hours(&self) -> Option<u64> {
        match self.purpose {
            Purpose::Space { ttl_hours, .. } | Purpose::Servers { ttl_hours, .. } => {
                Some(ttl_hours.unwrap_or(SECRET_COPY_HOURS))
            }
            Purpose::Command(_) | Purpose::Harness { .. } => None,
        }
    }

    /// What did not happen, because nobody has agreed.
    const fn left_undone(&self) -> &'static str {
        match (self.purpose, self.receiver) {
            (Purpose::Space { .. } | Purpose::Servers { .. }, _) => "Nothing was sent",
            (Purpose::Command(_), Receiver::NewNode { .. }) => "Nothing was launched",
            (Purpose::Command(_) | Purpose::Harness { .. }, _) => "No program was started",
        }
    }
}

/// A stored secret that may be sent, with the variable that it gets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredUse {
    pub info: SecretInfo,
    pub delivered_as: DeliveredAs,
    /// Whether an approval in advance covered it, so that nobody was asked.
    pub approved: bool,
}

/// A packet that may be sent.
pub struct Authorized {
    pub packet: SessionPacket,
    pub bytes: Zeroizing<Vec<u8>>,
    /// Stored secrets in the packet.
    pub stored: Vec<StoredUse>,
    /// Life of the copy in a daemon. `None` for the programs of one command.
    pub copy_hours: Option<u64>,
}

impl Authorized {
    /// What the steps before a delivery look at.
    pub(crate) fn outgoing(&self) -> Outgoing<'_> {
        Outgoing {
            stored: &self.stored,
            servers: None,
            copy_hours: self.copy_hours,
            expires: self.packet.expires,
        }
    }
}

/// What is about to be sent, without any value.
#[derive(Debug, Clone, Copy)]
pub struct Outgoing<'a> {
    pub stored: &'a [StoredUse],
    /// The MCP servers that get it. `None` for programs.
    pub servers: Option<ToServers<'a>>,
    /// Life of the copy in a daemon. `None` for the programs of one command.
    pub copy_hours: Option<u64>,
    /// Unix time.
    pub expires: u64,
}

/// The values of one name, by the variable that the source gives them.
pub(super) type Values = BTreeMap<String, Zeroizing<String>>;

/// What the operator has agreed to. No value has been read yet.
pub struct Consented<'p, 'a> {
    plan: &'p Plan<'a>,
    agreed: Vec<Agreed<'p, 'a>>,
    stored: Vec<StoredUse>,
    copy_hours: Option<u64>,
    until: u64,
    may_ask: bool,
}

/// A session that the operator has agreed to.
struct Agreed<'p, 'a> {
    planned: &'p Planned<'a>,
    choice: &'p Choice<'a>,
    identity: String,
    author: BTreeMap<String, String>,
    asked_at: u64,
}

/// Each name with its source. Nothing has been asked, and no value has been read.
pub struct Plan<'a> {
    entries: Vec<Planned<'a>>,
    store: &'a SecretStore,
}

impl<'a> Plan<'a> {
    /// Find the source of each of `uses`: `KLEYA_SESSION_PROVIDER`, the plugin, the binding, the
    /// stored secret. Only the first that exists counts.
    pub fn resolve(uses: &'a [PresetUse], sources: &Sources<'a>) -> Result<Self> {
        if uses.is_empty() {
            return Err(invalid("at least one credential preset is required"));
        }
        if uses.len() > PRESETS_MAX {
            return Err(invalid(&format!(
                "a command names at most {PRESETS_MAX} secrets"
            )));
        }
        let entries: Result<Vec<_>> = uses.iter().map(|it| find_source(it, sources)).collect();
        let entries = entries?;
        let mut taken = Taken::default();
        for entry in &entries {
            for variable in entry.known_variables() {
                taken.add(entry.name, variable)?;
            }
        }
        assert_eq!(entries.len(), uses.len());
        Ok(Self {
            entries,
            store: sources.store,
        })
    }

    /// Find the source of each of `names`, which the servers of a Library need. Every name is there
    /// once, and gets its variables later, so that none can be in the way of another.
    pub fn for_servers(names: &'a [PresetUse], sources: &Sources<'a>) -> Result<Self> {
        assert!((1..=LIBRARY_CREDENTIAL_VALUES_MAX).contains(&names.len()));
        debug_assert!(names.iter().all(|it| it.variable.is_none()));
        let entries: Result<Vec<_>> = names.iter().map(|it| find_source(it, sources)).collect();
        Ok(Self {
            entries: entries?,
            store: sources.store,
        })
    }

    /// The stored secrets among the entries, with the variable that each gets.
    #[must_use]
    pub fn stored(&self) -> Vec<SecretInfo> {
        let infos = self.entries.iter().filter_map(|entry| match &entry.source {
            Source::Stored(info) => Some((entry, info)),
            Source::Session(_) => None,
        });
        infos
            .map(|(entry, info)| SecretInfo {
                variable: entry.variable.unwrap_or(&info.variable).clone(),
                ..info.clone()
            })
            .collect()
    }

    /// Ask for everything, and only then get the values. Either all of them or none.
    pub async fn authorize(
        &self,
        terms: &Terms<'_>,
        consent: &mut impl Consent,
    ) -> Result<Authorized> {
        self.ask(terms, consent).await?.issue()
    }

    /// Ask for everything that no approval in advance covers. An operator who declines one thing
    /// declines all.
    pub async fn ask(
        &self,
        terms: &Terms<'_>,
        consent: &mut impl Consent,
    ) -> Result<Consented<'_, 'a>> {
        let stored = self.stored();
        let copy_hours = terms.copy_hours();
        let what = Use {
            enrollment: terms.receiver.enrollment(),
            servers: terms.servers(),
            copy_hours,
            copy_until: None,
        };
        let covered = approval::check(self.store, &stored, what)?;
        assert_eq!(covered.len(), stored.len());
        let open: Vec<Open<'_>> = stored
            .iter()
            .zip(&covered)
            .filter_map(|(info, covered)| Some((info, covered.as_ref().err()?)))
            .collect();
        let needs_answer = !open.is_empty() || stored.len() < self.entries.len();
        if needs_answer && !consent.can_ask() {
            self.explain_silence(terms, &open);
            return Err(Error::UserAborted);
        }
        let mut agreed = Vec::new();
        for planned in &self.entries {
            if let Source::Session(choice) = &planned.source {
                agreed.push(ask_for_session(planned, choice, terms, consent).await?);
            }
        }
        let ttl_hours = match terms.purpose {
            Purpose::Space { ttl_hours, .. } | Purpose::Servers { ttl_hours, .. } => ttl_hours,
            Purpose::Command(_) | Purpose::Harness { .. } => None,
        };
        // The harness has them until it ends, whenever that is.
        let is_for_harness = matches!(terms.purpose, Purpose::Harness { .. });
        let hours = match ttl_hours {
            None if !stored.is_empty() && !is_for_harness => Some(SECRET_COPY_HOURS),
            hours => hours,
        };
        let until = match hours {
            Some(hours) => now_unix()?.saturating_add(hours * HOUR_SECONDS),
            None => u64::MAX,
        };
        if !open.is_empty() {
            ask_for_stored(&open, terms, until, consent).await?;
        }
        let uses = stored
            .iter()
            .zip(&covered)
            .map(|(info, covered)| StoredUse {
                info: info.clone(),
                delivered_as: DeliveredAs::Secret(info.variable.clone()),
                approved: covered.is_ok(),
            });
        Ok(Consented {
            plan: self,
            agreed,
            stored: uses.collect(),
            copy_hours,
            until,
            may_ask: consent.can_ask(),
        })
    }

    /// Say why nothing is sent although nobody has said no.
    fn explain_silence(&self, terms: &Terms<'_>, open: &[Open<'_>]) {
        let left_undone = terms.left_undone();
        for entry in &self.entries {
            if let Source::Session(choice) = &entry.source {
                output::hint(format_args!(
                    "{} was not sent to {}: it comes from {}, which no approval covers. \
                     {left_undone}. The operator can repeat the command at a terminal",
                    entry.name,
                    terms.receiver,
                    choice.name()
                ));
            }
        }
        let library = terms.servers().map(|it| it.library);
        explain_not_sent(open, terms.receiver, library, left_undone);
    }
}

impl<'a> Consented<'_, 'a> {
    /// Where the stored secrets are.
    pub(crate) fn store(&self) -> &'a SecretStore {
        self.plan.store
    }

    /// Get the values, either all of them or none. Each call gets them anew.
    pub fn issue(&self) -> Result<Authorized> {
        let packet = self.packet()?;
        let bytes = encode(&packet)?;
        Ok(Authorized {
            packet,
            bytes,
            stored: self.stored.clone(),
            copy_hours: self.copy_hours,
        })
    }

    /// Whether the secret `name` is a stored one, and how it may be sent.
    pub(super) fn stored(&self, name: &SecretName) -> Option<&StoredUse> {
        self.stored.iter().find(|it| it.info.name == *name)
    }

    /// Life of the copy of a stored secret in the daemon.
    pub(super) const fn copy_hours(&self) -> Option<u64> {
        self.copy_hours
    }

    /// Get the values of each name, either all of them or none, and when the first of them ends.
    pub(super) fn values(&self) -> Result<(BTreeMap<&SecretName, Values>, u64)> {
        let mut expires = self.until;
        let mut all = BTreeMap::new();
        for session in &self.agreed {
            let (values, end) = session.values()?;
            expires = expires.min(end);
            all.insert(session.planned.name, values);
        }
        for planned in &self.plan.entries {
            if let Source::Stored(info) = &planned.source {
                let value = self.plan.store.value(info, self.may_ask)?;
                let value = Zeroizing::new(value.expose().to_owned());
                let values = Values::from([(info.variable.as_str().to_owned(), value)]);
                all.insert(planned.name, values);
            }
        }
        if expires <= now_unix()? {
            return Err(ended());
        }
        assert_eq!(all.len(), self.plan.entries.len());
        Ok((all, expires))
    }

    fn packet(&self) -> Result<SessionPacket> {
        let mut packet = SessionPacket {
            generation: now_unix()?,
            expires: self.until,
            values: BTreeMap::new(),
        };
        let mut taken = Taken::default();
        for session in &self.agreed {
            session.issue(&mut packet, &mut taken)?;
        }
        for planned in &self.plan.entries {
            let Source::Stored(info) = &planned.source else {
                continue;
            };
            let value = self.plan.store.value(info, self.may_ask)?;
            let variable = planned.variable.unwrap_or(&info.variable).as_str();
            taken.add(planned.name, variable)?;
            let value = value.expose().to_owned();
            packet.values.insert(variable.to_owned(), value);
        }
        if packet.expires <= now_unix()? {
            return Err(ended());
        }
        assert!(!packet.values.is_empty() && packet.expires < u64::MAX);
        Ok(packet)
    }
}

fn ended() -> Error {
    invalid("session expired during authorization")
}

/// A stored secret about which a person has to be asked, and why.
type Open<'a> = (&'a SecretInfo, &'a NotCovered);

/// Say why each of `open` was not sent, to the servers of `library` if there is one, and what
/// helps.
pub(super) fn explain_not_sent(
    open: &[Open<'_>],
    receiver: Receiver<'_>,
    library: Option<&str>,
    left_undone: &str,
) {
    let mut named = Vec::new();
    for (info, why) in open {
        // One secret can have two variables.
        if named.contains(&&info.name) {
            continue;
        }
        named.push(&info.name);
        output::hint(format_args!(
            "{} ({}) was not sent to {receiver}: {}. {left_undone}. {}",
            info.name,
            info.fingerprint,
            why.reason,
            why.way_out(info, library)
        ));
    }
}

/// The source of one name.
fn find_source<'a>(entry: &'a PresetUse, sources: &Sources<'a>) -> Result<Planned<'a>> {
    let name = &entry.name;
    let program = match (&sources.provider, sources.bin_dir) {
        (Some(provider), _) => Some(provider.clone()),
        (None, Some(dir)) => plugin::discover_auth_plugin(dir, name.as_str())?,
        (None, None) => None,
    };
    let binding = sources.configured.get(name.as_str());
    let source = if program.is_none() && binding.is_none() && creds::can_be_stored(name) {
        let info = sources.store.info(name)?;
        Source::Stored(info.ok_or_else(|| creds::missing(name))?)
    } else {
        Source::Session(Choice::resolve(name.as_str(), program, binding)?)
    };
    Ok(Planned {
        name,
        variable: entry.variable.as_ref(),
        source,
    })
}

/// Which name has set which variable.
#[derive(Default)]
struct Taken(BTreeMap<String, String>);

impl Taken {
    /// Refuse a second value for a variable, and a second login of an agent.
    fn add(&mut self, name: &SecretName, variable: &str) -> Result<()> {
        if let Some(other) = self.0.get(variable) {
            return Err(invalid(&format!(
                "{other} and {name} both set {variable}; nothing was sent. Name one of them, or \
                 give one another variable with NAME=VARIABLE"
            )));
        }
        let is_login = |variable: &str| AGENT_VARIABLES.contains(&variable);
        let login = self.0.iter().find(|(known, _)| is_login(known.as_str()));
        if let (true, Some((known, other))) = (is_login(variable), login) {
            return Err(invalid(&format!(
                "{other} ({known}) and {name} ({variable}) are both the login of an agent, and a \
                 program gets only one; nothing was sent. Name one of them"
            )));
        }
        self.0.insert(variable.to_owned(), name.to_string());
        Ok(())
    }
}

async fn ask_for_session<'p, 'a>(
    planned: &'p Planned<'a>,
    choice: &'p Choice<'a>,
    terms: &Terms<'_>,
    consent: &mut impl Consent,
) -> Result<Agreed<'p, 'a>> {
    let (public, author) = choice.describe().map_err(|e| choice.diagnostic(e))?;
    let name = planned.name.as_str();
    if !public.verified || !verify_identity(name, &public.identity) {
        return Err(choice.diagnostic(invalid("unverified session identity")));
    }
    let label = if name == "aws" {
        "AWS account/role"
    } else {
        name
    };
    let renamed = planned.variable.map(|it| format!(" as {it}"));
    let purpose = match terms.purpose {
        Purpose::Space { name, .. } => format!("space:{name}"),
        Purpose::Command(programs) => programs.to_owned(),
        Purpose::Servers { to, .. } | Purpose::Harness { to, .. } => {
            servers_of(to.needs, planned.name)
        }
    };
    let question = format!(
        "Authorize {label} {}{} via {} for {} on {}?",
        public.identity,
        renamed.unwrap_or_default(),
        choice.name(),
        purpose,
        terms.receiver
    );
    if !consent.ask(&[], &question).await? {
        return Err(Error::UserAborted);
    }
    let asked_at = now_unix()?;
    Ok(Agreed {
        planned,
        choice,
        identity: public.identity,
        author: ask_for_author(author, consent).await?,
        asked_at,
    })
}

/// The servers that get the credential `name`, for a question.
fn servers_of(needs: &[Need<'_>], name: &SecretName) -> String {
    let own = needs.iter().filter(|need| need.secret() == name);
    let own: Vec<_> = own.map(Need::server).collect();
    debug_assert!(!own.is_empty(), "every name is there for a server");
    own.join(" and ")
}

/// Ask for each field of the author. A grant without any would be empty.
async fn ask_for_author(
    author: Git,
    consent: &mut impl Consent,
) -> Result<BTreeMap<String, String>> {
    let mut fields = BTreeMap::new();
    if author.0.is_empty() {
        return Ok(fields);
    }
    for (key, value) in author.0 {
        if consent
            .ask(&[], &format!("Send {key} = {value:?}?"))
            .await?
        {
            fields.insert(key, value);
        }
    }
    if fields.is_empty() {
        return Err(Error::UserAborted);
    }
    Ok(fields)
}

/// One question for all stored secrets that no approval covers.
async fn ask_for_stored(
    open: &[Open<'_>],
    terms: &Terms<'_>,
    until: u64,
    consent: &mut impl Consent,
) -> Result<()> {
    let place = match terms.receiver {
        Receiver::ThisMachine => "this machine",
        Receiver::Node { .. } | Receiver::NewNode { .. } => "the Node",
    };
    // Whoever has approved a secret can wonder why there is a question.
    let mut facts = Vec::new();
    for (info, why) in open.iter().filter(|(_, why)| why.was_approved) {
        let (name, print) = (&info.name, &info.fingerprint);
        let fact = format!("{name} ({print}) needs an answer: {}", why.reason);
        // One secret can have two variables.
        if !facts.contains(&fact) {
            facts.push(fact);
        }
    }
    facts.push(format!(
        "Programs on {place} can read and keep these secrets, and each works until its issuer \
         ends it:"
    ));
    let infos = open.iter().map(|(info, _)| *info);
    facts.extend(match terms.purpose {
        Purpose::Servers { to, .. } | Purpose::Harness { to, .. } => {
            table_of_servers(infos, to.needs)
        }
        Purpose::Space { .. } | Purpose::Command(_) => creds::table(infos),
    });
    let purpose = match terms.purpose {
        Purpose::Space { name, .. } => {
            let until = utc_minutes(until);
            format!("programs in space '{name}', until {until}")
        }
        Purpose::Command(programs) => programs.to_owned(),
        Purpose::Servers { .. } => format!("these servers, until {}", utc_minutes(until)),
        Purpose::Harness { program, .. } => {
            facts.push(format!(
                "{program} itself gets them in its environment, so everything that it starts can \
                 read them too"
            ));
            format!("{program} and these servers, until it ends")
        }
    };
    let question = format!("Send them to {} for {purpose}?", terms.receiver);
    if consent.ask(&facts, &question).await? {
        Ok(())
    } else {
        Err(Error::UserAborted)
    }
}

impl Agreed<'_, '_> {
    /// Get the values of this session, and when they end.
    fn values(&self) -> Result<(Values, u64)> {
        let (name, choice) = (self.planned.name, self.choice);
        let is_own_git = name.as_str() == "git" && !choice.is_external();
        if name.as_str() == "git"
            && fingerprint().map_err(|e| choice.diagnostic(e))? != self.identity
        {
            return Err(choice.diagnostic(invalid("SSH agent identity changed")));
        }
        let mut grant = choice
            .issue(&self.identity, self.author.clone())
            .map_err(|e| choice.diagnostic(e))?;
        if !grant.verified
            || grant.identity != self.identity
            || !allowed(name.as_str(), &grant)
            || grant.expires <= now_unix()?
            // A plugin says so if it does not know the end, and that is refused.
            || grant.expires == u64::MAX
        {
            return Err(choice.diagnostic(invalid(
                "session authorization invalid, expired or identity changed",
            )));
        }
        let mut end = grant.expires;
        if is_own_git {
            end = end.min(self.asked_at + GIT_GRANT_SECONDS);
        }
        let values = std::mem::take(&mut grant.values).into_iter();
        let values: Values = values
            .map(|(variable, value)| (variable, Zeroizing::new(value)))
            .collect();
        assert!(self.planned.variable.is_none() || values.len() == 1);
        Ok((values, end))
    }

    /// Get the values of this session and put them into `packet`.
    fn issue(&self, packet: &mut SessionPacket, taken: &mut Taken) -> Result<()> {
        let (values, end) = self.values()?;
        packet.expires = packet.expires.min(end);
        for (variable, mut value) in values {
            let variable = self
                .planned
                .variable
                .map_or(variable.as_str(), |it| it.as_str());
            taken.add(self.planned.name, variable)?;
            packet
                .values
                .insert(variable.to_owned(), std::mem::take(&mut *value));
        }
        Ok(())
    }
}

fn encode(packet: &SessionPacket) -> Result<Zeroizing<Vec<u8>>> {
    // With all its room at the start, because growing leaves copies behind.
    let mut bytes = Zeroizing::new(Vec::with_capacity(SESSION_PACKET_MAX));
    serde_json::to_writer(&mut *bytes, packet).map_err(|_| io("cannot encode session packet"))?;
    if bytes.len() > SESSION_PACKET_MAX {
        return Err(invalid(
            "session packet exceeds 48 KiB limit; nothing was sent. Name fewer secrets",
        ));
    }
    Ok(bytes)
}
