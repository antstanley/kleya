//! Entries of MCP servers in a configuration file that also holds the settings of a user.
//!
//! An edit changes the entries that it names and nothing else. It is made in a tree that keeps
//! comments and layout. [`ConfigFile::finish`] then parses the text once more and compares every
//! value, so a mistake of the tree is an error and never reaches the file.

mod jsonc;
mod toml;

use super::{
    harness::ConfigFormat, limits::LIBRARY_CONFIG_BYTES_MAX, names::LibraryServerName,
    report::LibraryCause,
};
use serde::de::IgnoredAny;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};

/// Fields of the entry of a server.
pub type Fields = Map<String, Value>;
/// The outcome of an edit. The error says why the file is in conflict.
pub type Edited<T> = std::result::Result<T, LibraryCause>;

const BYTE_ORDER_MARK: &str = "\u{feff}";

/// What stands at the name of a server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    /// A table with these fields.
    Fields(Fields),
    /// Anything else.
    Other,
}

/// A document that keeps its comments and layout.
trait Document {
    /// Every value, or an error for duplicate keys.
    fn value(&self) -> Edited<Value>;
    /// Set fields of the entry `name`, which is created if necessary with the tables above it.
    fn set(&self, keys: &[&str], name: &str, fields: &Fields) -> Edited<Box<dyn Document>>;
    /// Remove fields of the entry `name`.
    fn unset(&self, keys: &[&str], name: &str, fields: &[&str]) -> Edited<Box<dyn Document>>;
    /// Remove the entry `name`, which exists.
    fn remove(&self, keys: &[&str], name: &str) -> Edited<Box<dyn Document>>;
    /// Remove the table at `keys` if it is there with neither a value nor a comment.
    fn remove_empty(&self, keys: &[&str]) -> Edited<Option<Box<dyn Document>>>;
    /// Whether it has neither a value nor a comment.
    fn is_blank(&self) -> bool;
    fn text(&self) -> String;
}

/// A configuration file with the table for MCP servers at `keys`.
pub struct ConfigFile<'a> {
    format: ConfigFormat,
    keys: &'a [&'a str],
    has_byte_order_mark: bool,
    has_carriage_returns: bool,
    before: Value,
    document: Box<dyn Document>,
    touched: BTreeSet<LibraryServerName>,
}

impl<'a> ConfigFile<'a> {
    /// Read a file, or begin a new one.
    ///
    /// # Errors
    ///
    /// Returns the cause if the file is too large or broken, if it could not be written back as
    /// it is, or if something other than a table is where the servers belong.
    pub fn open(bytes: Option<&[u8]>, format: ConfigFormat, keys: &'a [&'a str]) -> Edited<Self> {
        debug_assert_ne!(keys.len(), 0);
        let bytes = bytes.unwrap_or_default();
        if bytes.len() > LIBRARY_CONFIG_BYTES_MAX {
            return Err(LibraryCause::Size);
        }
        let text = std::str::from_utf8(bytes).map_err(|_| LibraryCause::Syntax)?;
        let body = text.strip_prefix(BYTE_ORDER_MARK);
        let has_byte_order_mark = body.is_some();
        let (document, has_carriage_returns) = parse_faithfully(body.unwrap_or(text), format)?;
        let before = document.value()?;
        let file = Self {
            format,
            keys,
            has_byte_order_mark,
            has_carriage_returns,
            before,
            document,
            touched: BTreeSet::new(),
        };
        file.depth()?;
        Ok(file)
    }

    /// How many of the tables that lead to the servers exist.
    ///
    /// # Errors
    ///
    /// Returns [`LibraryCause::Shape`] if something else is in the place of one.
    pub fn depth(&self) -> Edited<usize> {
        let value = self.document.value()?;
        let mut at = value.as_object().ok_or(LibraryCause::Shape)?;
        for (depth, key) in self.keys.iter().enumerate() {
            let Some(below) = at.get(*key) else {
                return Ok(depth);
            };
            at = as_table(below).ok_or(LibraryCause::Shape)?;
        }
        Ok(self.keys.len())
    }

    /// What is at the name of a server.
    ///
    /// # Errors
    ///
    /// Returns the cause if the document has no value.
    pub fn entry(&self, name: &LibraryServerName) -> Edited<Option<Entry>> {
        let value = self.document.value()?;
        let entry = table_at(&value, self.keys).and_then(|table| table.get(name.as_str()));
        Ok(entry.map(|entry| match as_table(entry) {
            Some(fields) => Entry::Fields(fields.clone()),
            None => Entry::Other,
        }))
    }

    /// Whether the harness finds a server of this name in the table at `keys` too.
    ///
    /// # Errors
    ///
    /// Returns the cause if the document has no value.
    pub fn has_server_at(&self, keys: &[&str], name: &LibraryServerName) -> Edited<bool> {
        let is_the_table = self.keys.split_last() == Some((&name.as_str(), keys));
        let value = self.document.value()?;
        let found = table_at(&value, keys).and_then(|table| table.get(name.as_str()));
        Ok(!is_the_table && found.is_some_and(|entry| as_table(entry).is_some()))
    }

    /// Set `fields` of an entry and remove the fields `gone`. Every other field stays.
    ///
    /// # Errors
    ///
    /// Returns the cause if the document cannot be changed.
    pub fn set(&mut self, name: &LibraryServerName, gone: &[&str], fields: &Fields) -> Edited<()> {
        debug_assert!(gone.iter().all(|field| !fields.contains_key(*field)));
        self.touched.insert(name.clone());
        if !gone.is_empty() {
            self.document = self.document.unset(self.keys, name.as_str(), gone)?;
        }
        self.document = self.document.set(self.keys, name.as_str(), fields)?;
        let Some(Entry::Fields(now)) = self.entry(name)? else {
            return Err(LibraryCause::Layout);
        };
        if !has_fields(&now, fields) || gone.iter().any(|field| now.contains_key(*field)) {
            return Err(LibraryCause::Layout);
        }
        Ok(())
    }

    /// Remove an entry with every field, if it exists.
    ///
    /// # Errors
    ///
    /// Returns the cause if the document cannot be changed.
    pub fn remove(&mut self, name: &LibraryServerName) -> Edited<()> {
        if self.entry(name)?.is_none() {
            return Ok(());
        }
        self.touched.insert(name.clone());
        self.document = self.document.remove(self.keys, name.as_str())?;
        if self.entry(name)?.is_some() {
            return Err(LibraryCause::Layout);
        }
        Ok(())
    }

    /// Remove the tables that lead to the servers if they are empty, but not the first `kept`.
    ///
    /// # Errors
    ///
    /// Returns the cause if the document cannot be changed.
    pub fn prune(&mut self, kept: usize) -> Edited<()> {
        for depth in (kept + 1..=self.keys.len()).rev() {
            match self.document.remove_empty(&self.keys[..depth])? {
                Some(document) => self.document = document,
                None => break,
            }
        }
        Ok(())
    }

    /// Whether the file has neither a value nor a comment.
    #[must_use]
    pub fn is_blank(&self) -> bool {
        self.document.is_blank()
    }

    /// The new contents, in which every value outside the entries that were changed is the same.
    ///
    /// # Errors
    ///
    /// Returns [`LibraryCause::Size`] above `LIBRARY_CONFIG_BYTES_MAX`, and
    /// [`LibraryCause::Layout`] if another value would change.
    pub fn finish(&self) -> Edited<Vec<u8>> {
        let text = self.document.text();
        let after = parse(&text, self.format).and_then(|document| document.value());
        let after = after.map_err(|_| LibraryCause::Layout)?;
        if self.document.value()? != after
            || self.without_touched(after) != self.without_touched(self.before.clone())
        {
            return Err(LibraryCause::Layout);
        }
        let mut whole = String::with_capacity(BYTE_ORDER_MARK.len() + text.len());
        if self.has_byte_order_mark {
            whole.push_str(BYTE_ORDER_MARK);
        }
        if self.has_carriage_returns {
            whole.push_str(&text.replace('\n', "\r\n"));
        } else {
            whole.push_str(&text);
        }
        if whole.len() > LIBRARY_CONFIG_BYTES_MAX {
            return Err(LibraryCause::Size);
        }
        Ok(whole.into_bytes())
    }

    /// Every value but the entries that were changed and the tables above them if they are empty.
    fn without_touched(&self, mut value: Value) -> Value {
        for depth in (0..=self.keys.len()).rev() {
            let (parents, last) = self.keys.split_at(depth);
            let mut at = Some(&mut value);
            for key in parents {
                at = at.and_then(|value| value.get_mut(*key));
            }
            let Some(table) = at.and_then(Value::as_object_mut) else {
                continue;
            };
            if let Some(key) = last.first() {
                if table
                    .get(*key)
                    .is_some_and(|below| *below == Value::Object(Map::new()))
                {
                    table.remove(*key);
                }
            } else {
                table.retain(|name, _| !self.touched.iter().any(|n| n.as_str() == name));
            }
        }
        value
    }
}

/// Names of the servers in the table at `keys` of a file that is only read, whatever its layout.
///
/// # Errors
///
/// Returns [`LibraryCause::Syntax`] if the file cannot be parsed or has duplicate keys.
pub fn server_names(bytes: &[u8], format: ConfigFormat, keys: &[&str]) -> Edited<BTreeSet<String>> {
    let text = std::str::from_utf8(bytes).map_err(|_| LibraryCause::Syntax)?;
    let text = text.strip_prefix(BYTE_ORDER_MARK).unwrap_or(text);
    let value = parse(text, format)?.value()?;
    let table = table_at(&value, keys).into_iter();
    Ok(table.flat_map(|table| table.keys().cloned()).collect())
}

/// A value of an adapter as TOML on one line, or none if TOML has no such value.
#[must_use]
pub fn to_toml_line(value: &Value) -> Option<String> {
    toml::on_one_line(value)
}

/// The first of `entries` whose name has a server at `keys` of a file that is only read, with a
/// field that the entry lacks. A harness that merges both would mix the two servers.
///
/// # Errors
///
/// Returns [`LibraryCause::Syntax`] if the file cannot be parsed or has duplicate keys.
pub fn mixed_server(
    bytes: &[u8],
    (format, keys): (ConfigFormat, &[&str]),
    entries: &BTreeMap<LibraryServerName, Value>,
) -> Edited<Option<LibraryServerName>> {
    let text = std::str::from_utf8(bytes).map_err(|_| LibraryCause::Syntax)?;
    let text = text.strip_prefix(BYTE_ORDER_MARK).unwrap_or(text);
    let value = parse(text, format)?.value()?;
    let Some(table) = table_at(&value, keys) else {
        return Ok(None);
    };
    let mut entries = entries.iter();
    let mixed = entries.find(|(name, entry)| {
        let other = table.get(name.as_str());
        other.is_some_and(|other| leaves_something(other, entry))
    });
    Ok(mixed.map(|(name, _)| name.clone()))
}

/// Whether a part of `old` is still there after `new` was merged into it.
fn leaves_something(old: &Value, new: &Value) -> bool {
    let (Some(old), Some(new)) = (as_table(old), as_table(new)) else {
        return false;
    };
    old.iter().any(|(key, value)| {
        let replaced = new.get(key);
        replaced.is_none_or(|new| leaves_something(value, new))
    })
}

/// Whether every JSON parser takes the file: it has neither a comment nor a trailing comma nor a
/// byte order mark. A file without a value is a new one.
#[must_use]
pub fn is_strict_json(bytes: &[u8]) -> bool {
    let is_blank = bytes.iter().all(|byte| b" \t\r\n".contains(byte));
    is_blank || serde_json::from_slice::<IgnoredAny>(bytes).is_ok()
}

/// Whether an entry has each of these fields with the same value.
#[must_use]
pub fn has_fields(entry: &Fields, fields: &Fields) -> bool {
    fields
        .iter()
        .all(|(key, value)| entry.get(key) == Some(value))
}

/// Parse the text so that it can be written back without a change.
///
/// `toml_edit` writes line feeds only and moves scattered dotted keys together. Text whose lines
/// all end with a carriage return is therefore edited without them. A document that would still
/// change is refused. A last line without an end gets one.
fn parse_faithfully(text: &str, format: ConfigFormat) -> Edited<(Box<dyn Document>, bool)> {
    let mut text = text.to_owned();
    if format == ConfigFormat::Toml && !text.is_empty() && !text.ends_with('\n') {
        text.push_str(if text.contains("\r\n") { "\r\n" } else { "\n" });
    }
    let document = parse(&text, format)?;
    if document.text() == text {
        return Ok((document, false));
    }
    let plain = text.replace("\r\n", "\n");
    if plain.replace('\n', "\r\n") == text {
        let document = parse(&plain, format)?;
        if document.text() == plain {
            return Ok((document, true));
        }
    }
    Err(LibraryCause::Layout)
}

fn parse(text: &str, format: ConfigFormat) -> Edited<Box<dyn Document>> {
    Ok(match format {
        ConfigFormat::Jsonc => Box::new(jsonc::Jsonc::parse(text)?),
        ConfigFormat::Toml => Box::new(toml::Toml::parse(text)?),
    })
}

/// Marks a scalar whose text is compared, because it has no exact JSON value.
const RAW_SCALAR: &str = "\0raw";

/// A value that no text of a JSON or TOML table can equal, for a number or a date.
fn raw_scalar(text: String) -> Value {
    Value::Array(vec![Value::from(RAW_SCALAR), Value::from(text)])
}

fn as_table(value: &Value) -> Option<&Fields> {
    value.as_object()
}

fn table_at<'v>(value: &'v Value, keys: &[&str]) -> Option<&'v Fields> {
    let mut at = value;
    for key in keys {
        at = at.get(*key)?;
    }
    at.as_object()
}

#[cfg(test)]
mod tests;
