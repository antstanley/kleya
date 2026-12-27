//! JSON with comments and trailing commas, which is what `OpenCode` reads.

use super::{raw_scalar, Document, Edited, Fields};
use crate::library::report::LibraryCause;
use jsonc_parser::{
    cst::{CstInputValue, CstNode, CstObject, CstRootNode},
    ParseOptions,
};
use serde_json::{Map, Value};

/// JSON with comments and trailing commas, and none of the other liberties of the parser, which
/// the harnesses do not take.
const OPTIONS: ParseOptions = ParseOptions {
    allow_comments: true,
    allow_loose_object_property_names: false,
    allow_trailing_commas: true,
    allow_missing_commas: false,
    allow_single_quoted_strings: false,
    allow_hexadecimal_numbers: false,
    allow_unary_plus_numbers: false,
    allow_bare_decimal_point_numbers: false,
    allow_non_finite_numbers: false,
    allow_extended_string_escapes: false,
};

pub(super) struct Jsonc(CstRootNode);

impl Jsonc {
    pub fn parse(text: &str) -> Edited<Self> {
        let root = CstRootNode::parse(text, &OPTIONS).map_err(|_| LibraryCause::Syntax)?;
        Ok(Self(root))
    }

    /// A copy to change. The tree itself is shared and mutable.
    fn copy(&self) -> Edited<(Box<Self>, CstObject)> {
        let copy = Self::parse(&self.text())?;
        let root = copy.0.object_value_or_create().ok_or(LibraryCause::Shape)?;
        Ok((Box::new(copy), root))
    }
}

/// The object at `keys` below `root`.
fn object_at(root: &CstObject, keys: &[&str]) -> Option<CstObject> {
    let mut at = root.clone();
    for key in keys {
        at = at.object_value(key)?;
    }
    Some(at)
}

impl Document for Jsonc {
    fn value(&self) -> Edited<Value> {
        // A file without a value is a new one. Harnesses leave such files behind.
        self.0
            .value()
            .map_or(Ok(Value::Object(Map::new())), |root| value_of(&root))
    }

    fn set(&self, keys: &[&str], name: &str, fields: &Fields) -> Edited<Box<dyn Document>> {
        let (copy, mut at) = self.copy()?;
        for key in keys {
            at = at.object_value_or_create(key).ok_or(LibraryCause::Shape)?;
        }
        if at.get(name).is_none() {
            at.append(name, input(&Value::Object(fields.clone())));
            return Ok(copy);
        }
        let entry = at.object_value(name).ok_or(LibraryCause::Shape)?;
        for (field, value) in fields {
            match entry.get(field) {
                Some(property) => {
                    let now = property.value().map(|node| value_of(&node)).transpose()?;
                    if now.as_ref() != Some(value) {
                        property.set_value(input(value));
                    }
                }
                None => {
                    entry.append(field, input(value));
                }
            }
        }
        Ok(copy)
    }

    fn unset(&self, keys: &[&str], name: &str, fields: &[&str]) -> Edited<Box<dyn Document>> {
        let (copy, root) = self.copy()?;
        let entry = object_at(&root, keys).and_then(|table| table.object_value(name));
        let entry = entry.ok_or(LibraryCause::Shape)?;
        for field in fields {
            if let Some(property) = entry.get(field) {
                property.remove();
            }
        }
        Ok(copy)
    }

    fn remove(&self, keys: &[&str], name: &str) -> Edited<Box<dyn Document>> {
        let (copy, root) = self.copy()?;
        let entry = object_at(&root, keys).and_then(|table| table.get(name));
        entry.ok_or(LibraryCause::Shape)?.remove();
        Ok(copy)
    }

    fn remove_empty(&self, keys: &[&str]) -> Edited<Option<Box<dyn Document>>> {
        let (copy, root) = self.copy()?;
        let Some((last, parents)) = keys.split_last() else {
            return Ok(None);
        };
        let Some(parent) = object_at(&root, parents) else {
            return Ok(None);
        };
        let Some(table) = parent.object_value(last) else {
            return Ok(None);
        };
        if !is_blank(&table.into()) {
            return Ok(None);
        }
        if let Some(property) = parent.get(last) {
            property.remove();
        }
        Ok(Some(copy))
    }

    fn is_blank(&self) -> bool {
        self.0.children().iter().all(|node| {
            (node.is_trivia() && !node.is_comment())
                || (node.as_object().is_some() && is_blank(node))
        })
    }

    fn text(&self) -> String {
        self.0.to_string()
    }
}

/// Whether an object has neither a property nor a comment.
fn is_blank(object: &CstNode) -> bool {
    let children = object.children();
    children
        .iter()
        .all(|node| node.is_token() || (node.is_trivia() && !node.is_comment()))
}

/// The value of a node. The parser bounds the depth.
fn value_of(node: &CstNode) -> Edited<Value> {
    if let Some(object) = node.as_object() {
        let mut fields = Map::new();
        for property in object.properties() {
            let name = property.decoded_name().ok_or(LibraryCause::Syntax)?;
            let value = value_of(&property.value().ok_or(LibraryCause::Syntax)?)?;
            if fields.insert(name, value).is_some() {
                return Err(LibraryCause::Syntax);
            }
        }
        return Ok(Value::Object(fields));
    }
    if let Some(array) = node.as_array() {
        let items = array.elements();
        return items
            .iter()
            .map(value_of)
            .collect::<Edited<_>>()
            .map(Value::Array);
    }
    if let Some(text) = node.as_string_lit() {
        let text = text.decoded_value().map_err(|_| LibraryCause::Syntax)?;
        return Ok(Value::from(text));
    }
    if let Some(boolean) = node.as_boolean_lit() {
        return Ok(Value::from(boolean.value()));
    }
    if node.as_null_keyword().is_some() {
        return Ok(Value::Null);
    }
    let number = node.as_number_lit().ok_or(LibraryCause::Syntax)?;
    Ok(raw_scalar(number.to_string()))
}

/// What an adapter writes, in the form that the tree takes.
fn input(value: &Value) -> CstInputValue {
    match value {
        Value::Null => CstInputValue::Null,
        Value::Bool(boolean) => CstInputValue::Bool(*boolean),
        Value::Number(number) => CstInputValue::Number(number.to_string()),
        Value::String(text) => CstInputValue::String(text.clone()),
        Value::Array(items) => CstInputValue::Array(items.iter().map(input).collect()),
        Value::Object(fields) => {
            let fields = fields
                .iter()
                .map(|(name, value)| (name.clone(), input(value)));
            CstInputValue::Object(fields.collect())
        }
    }
}
