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
