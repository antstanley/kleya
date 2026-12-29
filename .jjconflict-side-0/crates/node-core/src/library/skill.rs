//! The `SKILL.md` of a skill in the Agent Skills format.
//!
//! Harnesses read the frontmatter with parsers of their own. Whatever two of them could read
//! differently is refused, so that no field is hidden from `kleya library check`.

use super::{
    limits::{LIBRARY_DESCRIPTION_CHARS_MAX, LIBRARY_FRONTMATTER_BYTES_MAX},
    names::SkillName,
};
use crate::config_invalid;
use kleya_core::{display_text::is_unsafe, Error, Result};
use serde_json::Value;
use std::collections::BTreeMap;

/// File that makes a directory a skill.
pub const SKILL_FILE: &str = "SKILL.md";
/// Fields that the Agent Skills specification has.
const KNOWN_FIELDS: [&str; 6] = [
    "name",
    "description",
    "license",
    "compatibility",
    "metadata",
    "allowed-tools",
];

/// What a valid `SKILL.md` says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SkillFile {
    pub name: SkillName,
    /// What is accepted but deserves a look.
    pub notes: Vec<String>,
}

/// Validate a `SKILL.md`.
///
/// # Errors
///
/// Returns [`Error::ConfigInvalid`] if the text or its frontmatter breaks a rule.
pub(super) fn parse(contents: &[u8]) -> Result<SkillFile> {
    let text = std::str::from_utf8(contents).map_err(|_| config_invalid("it is not UTF-8"))?;
    let (frontmatter, body) = split(text)?;
    let fields = parse_fields(frontmatter)?;
    let text_of = |field: &str| match fields.get(field) {
        Some(Value::String(text)) => Ok(text.as_str()),
        _ => Err(config_invalid(format!("the field '{field}' must be text"))),
    };
    let name = SkillName::new(text_of("name")?)?;
    let description = text_of("description")?;
    let length = description.chars().count();
    if description.trim().is_empty() || length > LIBRARY_DESCRIPTION_CHARS_MAX {
        return Err(config_invalid(format!(
            "description must have 1 to {LIBRARY_DESCRIPTION_CHARS_MAX} characters"
        )));
    }
    if fields.contains_key("hooks") {
        return Err(config_invalid(
            "the field 'hooks' makes Claude Code run commands, and is refused",
        ));
    }
    let notes = notes(&fields, body);
    debug_assert!((1..=LIBRARY_DESCRIPTION_CHARS_MAX).contains(&length));
    Ok(SkillFile { name, notes })
}

/// Split the text into its frontmatter and its body.
fn split(text: &str) -> Result<(&str, &str)> {
    let missing = || config_invalid("it does not begin with frontmatter between two lines '---'");
    let rest = text.strip_prefix("---\n").ok_or_else(missing)?;
    let mut at = 0;
    for line in rest.split_inclusive('\n') {
        if line.trim_end_matches('\n') == "---" {
            let (frontmatter, body) = (&rest[..at], &rest[at + line.len()..]);
            if frontmatter.len() > LIBRARY_FRONTMATTER_BYTES_MAX {
                return Err(config_invalid(format!(
                    "the frontmatter is larger than {LIBRARY_FRONTMATTER_BYTES_MAX} bytes"
                )));
            }
            let unsafe_char = |c: char| is_unsafe(c) && !matches!(c, '\n' | '\t');
            if frontmatter.contains(unsafe_char) || frontmatter.contains('\u{feff}') {
                return Err(config_invalid(
                    "the frontmatter contains a control character or a carriage return",
                ));
            }
            return Ok((frontmatter, body));
        }
        // Some parsers would end the frontmatter here, and some would not.
        if line.trim_start().starts_with("---") || line.starts_with("...") {
            return Err(config_invalid(
                "the frontmatter contains a line that begins like its end",
            ));
        }
        at += line.len();
    }
    Err(missing())
}

fn parse_fields(frontmatter: &str) -> Result<BTreeMap<String, Value>> {
    let mut options = serde_saphyr::options! {
        merge_keys: serde_saphyr::options::MergeKeyPolicy::Error,
        duplicate_keys: serde_saphyr::options::DuplicateKeyPolicy::Error,
    };
    options.with_snippet = false;
    let fields: BTreeMap<String, Value> = serde_saphyr::from_str_with_options(frontmatter, options)
        .map_err(|error| {
            let line = error.location().map_or(0, |place| place.line());
            config_invalid(format!(
                "the frontmatter is not a YAML mapping without duplicate or merge keys \
                 (line {})",
                line + 1
            ))
        })?;
    let mut open: Vec<&Value> = fields.values().collect();
    let mut merges = fields.contains_key("<<");
    while let Some(value) = open.pop() {
        match value {
            Value::Array(items) => open.extend(items),
            Value::Object(entries) => {
                merges |= entries.contains_key("<<");
                open.extend(entries.values());
            }
            _ => {}
        }
    }
    if merges {
        return Err(config_invalid("the frontmatter contains a merge key '<<'"));
    }
    Ok(fields)
}

fn notes(fields: &BTreeMap<String, Value>, body: &str) -> Vec<String> {
    let mut notes = Vec::new();
    for (field, value) in fields {
        if field == "allowed-tools" {
            let tools = value
                .as_str()
                .map_or_else(|| value.to_string(), str::to_owned);
            notes.push(format!("allowed-tools: {tools}"));
        } else if !KNOWN_FIELDS.contains(&field.as_str()) {
            notes.push(format!(
                "the frontmatter field '{field}' is not in the Agent Skills specification"
            ));
        }
    }
    if body.contains("!`") || body.contains("```!") {
        notes.push(
            "the body contains a command that Claude Code runs when it loads the skill".into(),
        );
    }
    notes
}

/// Name the file in an error about its contents.
pub(super) fn in_file(path: &str, error: &Error) -> Error {
    match error {
        Error::ConfigInvalid { reason } => config_invalid(format!("{path}: {reason}")),
        other => config_invalid(format!("{path}: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with(fields: &str) -> Result<SkillFile> {
        parse(format!("---\nname: a\ndescription: b\n{fields}---\nbody\n").as_bytes())
    }

    #[test]
    fn a_skill_needs_a_name_and_a_description() {
        let skill = parse(b"---\nname: my-skill\ndescription: >\n  Does\n  it.\n---\n").unwrap();
        assert_eq!((skill.name.as_str(), skill.notes.len()), ("my-skill", 0));
        parse(b"---\nname: a\ndescription: b\n---").unwrap();
        for bad in [
            "",
            "---\n",
            "name: a\n",
            "---\n---\n",
            "\n---\nname: a\ndescription: b\n---\n",
            "\u{feff}---\nname: a\ndescription: b\n---\n",
            "---\nname: a\n---\n",
            "---\ndescription: a\n---\n",
            "---\nname: A\ndescription: b\n---\n",
            "---\nname: a\ndescription: ' '\n---\n",
            "---\nname: 1\ndescription: b\n---\n",
            "---\nname: a\ndescription: [b]\n---\n",
            "---\n- name: a\n---\n",
            "---\nname: a\ndescription: b\n",
            "---\nname: kleya-library\ndescription: b\n---\n",
        ] {
            assert!(parse(bad.as_bytes()).is_err(), "{bad:?}");
        }
        assert!(parse(b"---\nname: a\ndescription: \xff\n---\n").is_err());
    }

    #[test]
    fn the_description_is_bounded() {
        let described = |length: usize| {
            parse(format!("---\nname: a\ndescription: {}\n---\n", "ä".repeat(length)).as_bytes())
        };
        for length in [1, 1_023, 1_024] {
            described(length).unwrap();
        }
        assert!(described(1_025).is_err());
    }

    #[test]
    fn the_frontmatter_is_bounded() {
        // `name: a` and `description: b` have 23 bytes with their line feeds, `x: ''` has 6.
        let padded = |bytes: usize| with(&format!("x: '{}'\n", "a".repeat(bytes - 23 - 6)));
        for bytes in [65_535, 65_536] {
            padded(bytes).unwrap();
        }
        let refused = padded(65_537).unwrap_err().to_string();
        assert!(refused.contains("larger than 65536"), "{refused}");
    }

    #[test]
    fn hooks_cannot_be_hidden() {
        for hidden in [
            "hooks: {}\n",
            "hooks:\n",
            "\"hooks\": 1\n",
            "'hooks': 1\n",
            "? hooks\n: 1\n",
            "!!str hooks: 1\n",
            "\"\\x68ooks\": 1\n",
            "metadata: &m {hooks: 1}\n<<: *m\n",
            "metadata: {<<: {hooks: 1}}\n",
            "\"<<\": {hooks: 1}\n",
            "metadata: [{\"<<\": 1}]\n",
            "license: &h hooks\n*h : 1\n",
            "name: a\n",
            "license: a\rhooks: 1\n",
            "license: a\u{85}hooks: 1\n",
            "license: a\u{2028}hooks: 1\n",
            "--- \nhooks: 1\n",
            "---\t\nhooks: 1\n",
            "--- # end\nhooks: 1\n",
            " ---\nhooks: 1\n",
            "...\nhooks: 1\n",
        ] {
            assert!(with(hidden).is_err(), "{hidden:?}");
        }
        assert!(parse(b"---\r\nname: a\r\ndescription: b\r\n---\r\n").is_err());
        // Below another field they are data, and behind the frontmatter they are text.
        with("metadata: {hooks: '1'}\n").unwrap();
        parse(b"---\nname: a\ndescription: b\n---\n---\nhooks: 1\n---\n").unwrap();
    }

    #[test]
    fn an_unclear_frontmatter_is_not_left_to_the_parser() {
        for (text, reason) in [
            ("license: a\u{7}\n", "control character"),
            ("license: a\u{feff}\n", "control character"),
            ("license: a\r\n", "control character"),
            (" ---\n", "begins like its end"),
            ("...\n", "begins like its end"),
        ] {
            let refused = with(text).unwrap_err().to_string();
            assert!(refused.contains(reason), "{text:?}: {refused}");
        }
    }

    #[test]
    fn a_yaml_bomb_is_refused() {
        let mut bomb = String::from("a0: &a0 [x, x, x, x, x, x, x, x, x, x]\n");
        for level in 1..12 {
            let below = format!("*a{}, ", level - 1).repeat(10);
            bomb.push_str(&["a", &level.to_string(), ": &a", &level.to_string()].concat());
            bomb.push_str(&[" [", &below, "]\n"].concat());
        }
        assert!(with(&bomb).is_err());
        assert!(with(&format!("a: {}\n", "[".repeat(60_000))).is_err());
    }

    #[test]
    fn notes_name_what_deserves_a_look() {
        let noted = with("license: MIT\nallowed-tools: Bash(git *)\nmodel: x\n").unwrap();
        assert_eq!(noted.notes.len(), 2);
        assert_eq!(noted.notes[0], "allowed-tools: Bash(git *)");
        assert!(noted.notes[1].contains("'model'"));
        for body in ["now !`date`", "```!\ndate\n```"] {
            let text = format!("---\nname: a\ndescription: b\n---\n{body}\n");
            assert_eq!(parse(text.as_bytes()).unwrap().notes.len(), 1, "{body}");
        }
    }
}
