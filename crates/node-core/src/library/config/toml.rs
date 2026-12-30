//! TOML, which Codex and Grok Build read.

use super::{raw_scalar, Document, Edited, Fields};
use crate::library::report::LibraryCause;
use serde_json::{Map, Value};
use toml_edit::{Array, DocumentMut, InlineTable, Item, Table, TableLike, Value as TomlValue};

pub(super) struct Toml(DocumentMut);

impl Toml {
    pub fn parse(text: &str) -> Edited<Self> {
        // The parser refuses duplicate keys and bounds the depth.
        let document = text.parse().map_err(|_| LibraryCause::Syntax)?;
        Ok(Self(document))
    }

    fn copy(&self) -> Box<Self> {
        Box::new(Self(self.0.clone()))
    }

    fn table_at(&mut self, keys: &[&str]) -> Option<&mut dyn TableLike> {
        let mut at: &mut dyn TableLike = self.0.as_table_mut();
        for key in keys {
            at = at.get_mut(key)?.as_table_like_mut()?;
        }
        Some(at)
    }

    /// Create the table `name` in the table at `keys`, in the style of that one, unless it exists.
    fn create(&mut self, keys: &[&str], name: &str, is_implicit: bool) -> Edited<()> {
        let mut at = Some(self.0.as_item());
        for key in keys {
            at = at.and_then(|item| item.get(key));
        }
        let is_inline = at.is_some_and(Item::is_inline_table);
        let parent = self.table_at(keys).ok_or(LibraryCause::Shape)?;
        if parent.contains_key(name) {
            return Ok(());
        }
        let item = if is_inline {
            Item::Value(TomlValue::InlineTable(InlineTable::new()))
        } else {
            let mut table = Table::new();
            table.set_implicit(is_implicit);
            Item::Table(table)
        };
        parent.insert(name, item);
        Ok(())
    }
}

impl Document for Toml {
    fn value(&self) -> Edited<Value> {
        Ok(value_of_table(self.0.as_table()))
    }

    fn set(&self, keys: &[&str], name: &str, fields: &Fields) -> Edited<Box<dyn Document>> {
        let mut copy = self.copy();
        for depth in 0..keys.len() {
            copy.create(&keys[..depth], keys[depth], true)?;
        }
        copy.create(keys, name, false)?;
        let table = copy.table_at(keys).ok_or(LibraryCause::Shape)?;
        let entry = table.get_mut(name).and_then(Item::as_table_like_mut);
        let entry = entry.ok_or(LibraryCause::Shape)?;
        for (field, value) in fields {
            if entry.get(field).and_then(value_of).as_ref() == Some(value) {
                continue;
            }
            let mut new = toml(value).ok_or(LibraryCause::Shape)?;
            // In place, because a new key would lose the comments above the old one.
            if let Some(old) = entry.get_mut(field).and_then(Item::as_value_mut) {
                *new.decor_mut() = old.decor().clone();
                *old = new;
                continue;
            }
            // Without its key, a table of the harness would be written in place of a value.
            entry.remove(field);
            entry.insert(field, Item::Value(new));
        }
        Ok(copy)
    }

    fn unset(&self, keys: &[&str], name: &str, fields: &[&str]) -> Edited<Box<dyn Document>> {
        let mut copy = self.copy();
        let table = copy.table_at(keys).ok_or(LibraryCause::Shape)?;
        let entry = table.get_mut(name).and_then(Item::as_table_like_mut);
        let entry = entry.ok_or(LibraryCause::Shape)?;
        for field in fields {
            entry.remove(field);
        }
        Ok(copy)
    }

    fn remove(&self, keys: &[&str], name: &str) -> Edited<Box<dyn Document>> {
        let mut copy = self.copy();
        let table = copy.table_at(keys).ok_or(LibraryCause::Shape)?;
        let above_key = comment_above_key(table, name);
        let removed = table.remove(name).ok_or(LibraryCause::Shape)?;
        if let Some((position, comment)) = removed.as_table().and_then(comment_above) {
            copy.keep_comment(position, &comment);
        } else if let Some(comment) = above_key {
            if let Some(text) = with_comment(&self.text(), &copy.text(), &comment) {
                return Ok(Box::new(Self::parse(&text)?));
            }
        }
        Ok(copy)
    }

    fn remove_empty(&self, keys: &[&str]) -> Edited<Option<Box<dyn Document>>> {
        let mut copy = self.copy();
        let Some((last, parents)) = keys.split_last() else {
            return Ok(None);
        };
        let Some(parent) = copy.table_at(parents) else {
            return Ok(None);
        };
        let empty = parent.get(last).and_then(Item::as_table_like);
        if !empty.is_some_and(TableLike::is_empty) {
            return Ok(None);
        }
        // A header that somebody has written since, with what stands above it.
        if parent
            .get(last)
            .and_then(Item::as_table)
            .and_then(comment_above)
            .is_some()
        {
            return Ok(None);
        }
        parent.remove(last);
        Ok(Some(copy))
    }

    fn is_blank(&self) -> bool {
        self.text().trim().is_empty()
    }

    fn text(&self) -> String {
        self.0.to_string()
    }
}

impl Toml {
    /// Put a comment that stood above a removed table above the next one, or at the end.
    fn keep_comment(&mut self, position: isize, comment: &str) {
        let mut next = None;
        first_after(self.0.as_table(), position, &mut next);
        let Some(next) = next else {
            let trailing = self.0.trailing().as_str().unwrap_or_default();
            let text = format!("{comment}{trailing}");
            self.0.set_trailing(text);
            return;
        };
        at_position(self.0.as_table_mut(), next, &mut |table| {
            let above = table.decor().prefix().and_then(|prefix| prefix.as_str());
            let text = format!("{comment}{}", above.unwrap_or_default());
            table.decor_mut().set_prefix(text);
        });
    }
}

/// The comment lines before the first header of a table, and where that header is.
fn comment_above(table: &Table) -> Option<(isize, String)> {
    let mut first = None;
    first_after(table, isize::MIN, &mut first);
    let own = table.position().filter(|_| !table.is_implicit());
    let position = first.into_iter().chain(own).min()?;
    let mut text = String::new();
    let mut read = |table: &Table| {
        let above = table.decor().prefix().and_then(|prefix| prefix.as_str());
        above.unwrap_or_default().clone_into(&mut text);
    };
    if own == Some(position) {
        read(table);
    } else {
        at_position(&mut table.clone(), position, &mut |table| read(table));
    }
    text.contains('#').then_some((position, text))
}

/// The comment lines before an entry that is written as a key or as dotted keys.
fn comment_above_key(table: &dyn TableLike, name: &str) -> Option<String> {
    let (mut key, mut item) = table.get_key_value(name)?;
    // The first of the dotted keys has what stands above the entry.
    while let Some(below) = item.as_table_like().filter(|_| !item.is_inline_table()) {
        if !below.is_dotted() {
            return None;
        }
        (key, item) = below.get_key_value(below.iter().next()?.0)?;
    }
    let above = key.leaf_decor().prefix()?.as_str()?;
    above.contains('#').then(|| above.to_owned())
}

/// `after` with the `comment` that stood above the lines which `before` has more.
fn with_comment(before: &str, after: &str, comment: &str) -> Option<String> {
    let removed = before.len().checked_sub(after.len())?;
    let mut places = before.match_indices(comment).map(|(at, _)| at);
    let at = places.find(|at| {
        let end = at + removed;
        before.get(..*at) == after.get(..*at) && before.get(end..) == after.get(*at..)
    })?;
    Some(format!("{}{comment}{}", &after[..at], &after[at..]))
}

/// Call `visit` for each table directly below this one that has a place in the document.
fn below(table: &Table) -> impl Iterator<Item = &Table> {
    table.iter().flat_map(|(_, item)| {
        let tables = item.as_array_of_tables().into_iter().flatten();
        item.as_table().into_iter().chain(tables)
    })
}

/// Find the first header after `position`. The parser bounds the depth.
fn first_after(table: &Table, position: isize, first: &mut Option<isize>) {
    for table in below(table) {
        let own = table
            .position()
            .filter(|_| !table.is_implicit() && !table.is_dotted());
        if let Some(own) = own.filter(|own| *own > position) {
            *first = Some(first.map_or(own, |first| first.min(own)));
        }
        first_after(table, position, first);
    }
}

/// Change the table whose header is at `position`.
fn at_position(table: &mut Table, position: isize, change: &mut dyn FnMut(&mut Table)) {
    for (_, item) in table.iter_mut() {
        let tables: Vec<&mut Table> = match item {
            Item::Table(table) => vec![table],
            Item::ArrayOfTables(tables) => tables.iter_mut().collect(),
            _ => Vec::new(),
        };
        for table in tables {
            if table.position() == Some(position) && !table.is_implicit() {
                change(table);
            }
            at_position(table, position, change);
        }
    }
}

fn value_of_table(table: &dyn TableLike) -> Value {
    let fields = table
        .iter()
        .filter_map(|(name, item)| Some((name.to_owned(), value_of(item)?)));
    Value::Object(fields.collect::<Map<_, _>>())
}

fn value_of(item: &Item) -> Option<Value> {
    match item {
        Item::None => None,
        Item::Value(value) => Some(value_of_value(value)),
        Item::Table(table) => Some(value_of_table(table)),
        Item::ArrayOfTables(tables) => {
            let tables = tables.iter().map(|table| value_of_table(table));
            Some(Value::Array(tables.collect()))
        }
    }
}

fn value_of_value(value: &TomlValue) -> Value {
    match value {
        TomlValue::String(text) => Value::from(text.value().as_str()),
        TomlValue::Boolean(boolean) => Value::from(*boolean.value()),
        TomlValue::Integer(number) => raw_scalar(number.value().to_string()),
        TomlValue::Float(number) => raw_scalar(format!("{:?}", number.value())),
        TomlValue::Datetime(time) => raw_scalar(time.value().to_string()),
        TomlValue::Array(items) => items.iter().map(value_of_value).collect(),
        TomlValue::InlineTable(table) => value_of_table(table),
    }
}

/// A value of an adapter on one line, for a command line.
pub(super) fn on_one_line(value: &Value) -> Option<String> {
    let text = toml(value)?.to_string();
    (!text.contains(['\n', '\r'])).then_some(text)
}

/// What an adapter writes: text, truth values, and lists and tables of them.
fn toml(value: &Value) -> Option<TomlValue> {
    match value {
        Value::String(text) => Some(TomlValue::from(text.as_str())),
        Value::Bool(boolean) => Some(TomlValue::from(*boolean)),
        Value::Array(items) => {
            let items = items.iter().map(toml).collect::<Option<Array>>()?;
            Some(TomlValue::Array(items))
        }
        Value::Object(fields) => {
            let mut table = InlineTable::new();
            for (name, value) in fields {
                table.insert(name, toml(value)?);
            }
            Some(TomlValue::InlineTable(table))
        }
        Value::Null | Value::Number(_) => None,
    }
}
