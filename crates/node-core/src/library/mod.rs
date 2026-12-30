//! Library: a named set of skills, MCP servers and plugins that an operator defines once.
//!
//! `kleya` reads the files and calls [`assemble`], which applies every rule and packs a
//! [`Library`]. A Node gets the bundle and applies the rules again with [`Library::unpack`].
//! [`harness::render`] turns it into what each coding harness reads. Everything here is pure, and
//! treats the files, names and links of a Library as hostile, because they can come from others.

mod assemble;
mod bundle;
pub mod config;
mod credentials;
pub mod harness;
mod index;
pub mod limits;
mod literal;
pub mod machine;
mod manifest;
mod names;
mod paths;
mod pinned;
mod plugin;
mod report;
mod server;
mod skill;

pub use assemble::{assemble, LibraryFile, LibrarySources, LibraryTree, Note};
pub use bundle::{Library, LibraryPayload};
pub use credentials::LibraryPacket;
pub use index::{IndexedFile, IndexedServer, LibraryIndex};
pub use manifest::{LibraryManifest, PluginEntry, ServerSettings, SkillEntry};
pub use names::{
    EnvName, HarnessId, HeaderName, LibraryLabel, LibraryServerName, LibraryVariable, SkillName,
};
pub use paths::{is_ignored, safe_path, IGNORED_NAMES};
pub use report::{LibraryCause, LibraryItem, LibraryItemState, LibraryOutcome, LibraryReport};
pub use server::{
    CredentialPlace, CredentialRef, LibraryServer, ServerCredential, Setting, Transport,
};
pub use skill::SKILL_FILE;
