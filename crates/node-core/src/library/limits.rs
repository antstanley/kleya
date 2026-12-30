//! Bounds of a Library. Counts of characters are Unicode scalar values, as in JSON Schema.

/// Bundle, which is held in memory (16 MiB).
pub const LIBRARY_BUNDLE_BYTES_MAX: usize = 16_777_216;
/// Index in the bundle (1 MiB).
pub const LIBRARY_INDEX_BYTES_MAX: usize = 1_048_576;
/// Files in one Library.
pub const LIBRARY_FILES_MAX: usize = 4_096;
/// Files and directories that are looked at to pack one Library, with those that are left out.
pub const LIBRARY_ENTRIES_MAX: usize = 16_384;
/// Path of a file in the index, in bytes.
pub const LIBRARY_PATH_BYTES_MAX: usize = 256;
/// `library.toml`, `plugin.json` and `mcp.json`, each, in bytes.
pub const LIBRARY_MANIFEST_BYTES_MAX: usize = 262_144;
/// Frontmatter of a `SKILL.md`, in bytes.
pub const LIBRARY_FRONTMATTER_BYTES_MAX: usize = 65_536;
/// Skills, including those of plugins.
pub const LIBRARY_SKILLS_MAX: usize = 128;
/// MCP servers, including those of plugins.
pub const LIBRARY_SERVERS_MAX: usize = 32;
/// Plugins.
pub const LIBRARY_PLUGINS_MAX: usize = 32;
/// Credentials in one Library.
pub const LIBRARY_CREDENTIAL_VALUES_MAX: usize = 32;
/// Configuration file of a harness that is edited, before and after, and each file that an adapter
/// writes, in bytes (1 MiB).
pub const LIBRARY_CONFIG_BYTES_MAX: usize = 1_048_576;
/// Attempts to merge into a file that another program changes at the same time.
pub const LIBRARY_MERGE_ATTEMPTS_MAX: u32 = 4;
/// Record of what a Library wrote on a Node, and the journal of a change, each, in bytes (64 MiB).
pub const LIBRARY_RECORD_BYTES_MAX: usize = 67_108_864;
/// Nodes that one `kleya library status` asks at a time.
pub const LIBRARY_STATUS_NODES_MAX: usize = 8;
/// Limit for each Node in `kleya library status`, in seconds.
pub const LIBRARY_STATUS_TIMEOUT_SECONDS: u64 = 10;
/// Longest wait for another program that changes a Library in the same home directory, in seconds.
pub const LIBRARY_LOCK_WAIT_SECONDS: u64 = 5;
/// Time between two attempts to get the lock of a home directory, in milliseconds.
pub const LIBRARY_LOCK_RETRY_MILLISECONDS: u64 = 20;
/// Longest search of a repository for tracked paths, in seconds.
pub const LIBRARY_HISTORY_SEARCH_SECONDS: u64 = 60;
/// What Git or `jj` may answer to one question about tracked paths, in bytes (64 MiB).
pub const LIBRARY_HISTORY_ANSWER_BYTES_MAX: usize = 67_108_864;
/// Existing `.gitignore` in a project to which Kleya adds lines, in bytes.
pub const LIBRARY_GITIGNORE_BYTES_MAX: usize = 65_536;
/// Projects with a Library on one machine.
pub const LIBRARY_PROJECTS_MAX: usize = 256;
/// Longest wait for a harness that says its version, in seconds.
pub const LIBRARY_HARNESS_VERSION_SECONDS: u64 = 10;
/// What is read of the answer of a harness that says its version, in bytes.
pub const LIBRARY_HARNESS_VERSION_BYTES_MAX: usize = 4_096;
/// Longest wait for a Node to install or remove a Library, in seconds.
pub const LIBRARY_CHANGE_TIMEOUT_SECONDS: u64 = 300;
/// Items named in one report.
pub const LIBRARY_REPORT_ITEMS_MAX: usize = 64;
/// Name of an item in a report, in bytes.
pub const LIBRARY_REPORT_ITEM_BYTES_MAX: usize = 160;
/// Name of a skill, in bytes.
pub const LIBRARY_SKILL_NAME_BYTES_MAX: usize = 64;
/// Description of a skill, in characters.
pub const LIBRARY_DESCRIPTION_CHARS_MAX: usize = 1_024;
/// Name of an MCP server, in bytes.
pub const LIBRARY_SERVER_NAME_BYTES_MAX: usize = 32;
/// Key of a skill or plugin entry in the manifest, in bytes.
pub const LIBRARY_LABEL_BYTES_MAX: usize = 64;
/// Name of an environment variable, in bytes.
pub const LIBRARY_ENV_NAME_BYTES_MAX: usize = 128;
/// Name of an HTTP header, in bytes.
pub const LIBRARY_HEADER_NAME_BYTES_MAX: usize = 64;
/// Name of a variable that holds a credential, in bytes.
pub const LIBRARY_VARIABLE_BYTES_MAX: usize = 180;
/// Command and working directory of a server, each, in characters.
pub const LIBRARY_COMMAND_CHARS_MAX: usize = 256;
/// Arguments of a server.
pub const LIBRARY_ARGS_MAX: usize = 128;
/// One argument, or one literal value of a variable or header, in characters.
pub const LIBRARY_LITERAL_CHARS_MAX: usize = 4_096;
/// Environment variables of a server.
pub const LIBRARY_ENV_MAX: usize = 64;
/// Headers of a server.
pub const LIBRARY_HEADERS_MAX: usize = 32;
/// URL of a server, in characters.
pub const LIBRARY_URL_CHARS_MAX: usize = 2_048;

const _: () = assert!(LIBRARY_INDEX_BYTES_MAX < LIBRARY_BUNDLE_BYTES_MAX);
const _: () = assert!(LIBRARY_MANIFEST_BYTES_MAX < LIBRARY_BUNDLE_BYTES_MAX);
const _: () = assert!(LIBRARY_BUNDLE_BYTES_MAX <= u32::MAX as usize);
const _: () = assert!(LIBRARY_FILES_MAX < LIBRARY_ENTRIES_MAX);
const _: () = assert!(LIBRARY_BUNDLE_BYTES_MAX < LIBRARY_RECORD_BYTES_MAX);
const _: () = assert!(LIBRARY_CONFIG_BYTES_MAX < LIBRARY_RECORD_BYTES_MAX);
const _: () = assert!(LIBRARY_MERGE_ATTEMPTS_MAX > 0 && LIBRARY_STATUS_NODES_MAX > 0);
const _: () = assert!(LIBRARY_STATUS_TIMEOUT_SECONDS < LIBRARY_CHANGE_TIMEOUT_SECONDS);
// So that a Node can still say in its answer to `status` that the lock was taken.
const _: () = assert!(LIBRARY_LOCK_WAIT_SECONDS < LIBRARY_STATUS_TIMEOUT_SECONDS);
const _: () = assert!(LIBRARY_LOCK_RETRY_MILLISECONDS < LIBRARY_LOCK_WAIT_SECONDS * 1_000);
const _: () = assert!(LIBRARY_GITIGNORE_BYTES_MAX < LIBRARY_CONFIG_BYTES_MAX);
const _: () = assert!(LIBRARY_SKILLS_MAX <= LIBRARY_FILES_MAX);
// `KLEYA_MCP_<SERVER>__<NAME>` holds the longest name of a server and of a variable.
const _: () = assert!(
    "KLEYA_MCP_".len()
        + LIBRARY_SERVER_NAME_BYTES_MAX
        + "__".len()
        + if LIBRARY_ENV_NAME_BYTES_MAX > LIBRARY_HEADER_NAME_BYTES_MAX {
            LIBRARY_ENV_NAME_BYTES_MAX
        } else {
            LIBRARY_HEADER_NAME_BYTES_MAX
        }
        <= LIBRARY_VARIABLE_BYTES_MAX
);
