//! What a test expects of a message, apart from the configuration file of the test itself.

const GIVEN: &str = "kleya --config ";

/// `said` with the commands that it proposes as they would be for a caller without `--config`.
///
/// Every test gives a file of its own, and a proposed command repeats it. The tests of that are
/// in `space_access/hints.rs`.
#[must_use]
pub fn without_config(said: &str) -> String {
    let mut parts = said.split(GIVEN);
    let mut bare = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        let (_file, rest) = part.split_once(' ').unwrap_or((part, ""));
        bare.push_str("kleya ");
        bare.push_str(rest);
    }
    bare
}
