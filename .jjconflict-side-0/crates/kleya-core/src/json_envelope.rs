//! Versioned wrappers for `--json` CLI outputs (`CliEnvelope`).
//!
//! Agent consumers parse `version` first and branch on it; raw arrays or
//! unwrapped objects are avoided on structured CLI output.

/// Versioned wrapper for `--json` list outputs (`{ "version": "1", "items": [...] }`).
#[derive(Debug, serde::Serialize)]
pub struct JsonList<'a, T: serde::Serialize> {
    /// Envelope schema version. Currently always `"1"`; bumped on a
    /// breaking shape change.
    pub version: &'a str,
    /// The actual payload — a borrowed slice of items to serialize.
    pub items: &'a [T],
}

impl<'a, T: serde::Serialize> JsonList<'a, T> {
    /// Current envelope schema version emitted by [`JsonList::new`].
    pub const VERSION: &'static str = "1";

    /// Wrap a slice of items in the current versioned envelope.
    pub fn new(items: &'a [T]) -> Self {
        Self {
            version: Self::VERSION,
            items,
        }
    }
}

/// Versioned wrapper for `--json` single-record outputs (`{ "version": "1", "data": {...} }`).
#[derive(Debug, serde::Serialize)]
pub struct JsonData<'a, T: serde::Serialize> {
    /// Envelope schema version. Currently always `"1"`.
    pub version: &'a str,
    /// Single structured record payload.
    pub data: &'a T,
}

impl<'a, T: serde::Serialize> JsonData<'a, T> {
    /// Current envelope schema version emitted by [`JsonData::new`].
    pub const VERSION: &'static str = "1";

    /// Wrap a single structured object in the current versioned envelope.
    pub fn new(data: &'a T) -> Self {
        Self {
            version: Self::VERSION,
            data,
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn json_list_envelope_shape() {
        let items = vec!["a", "b"];
        let env = JsonList::new(&items);
        let s = serde_json::to_string(&env).unwrap();
        assert!(s.contains("\"version\":\"1\""), "got: {s}");
        assert!(s.contains("\"items\":[\"a\",\"b\"]"), "got: {s}");
    }

    #[test]
    fn json_list_envelope_empty_items() {
        let items: Vec<&str> = vec![];
        let env = JsonList::new(&items);
        let s = serde_json::to_string(&env).unwrap();
        assert!(s.contains("\"version\":\"1\""), "got: {s}");
        assert!(s.contains("\"items\":[]"), "got: {s}");
    }

    #[test]
    fn json_data_envelope_shape() {
        let payload = serde_json::json!({"ok": true});
        let env = JsonData::new(&payload);
        let s = serde_json::to_string(&env).unwrap();
        assert!(s.contains("\"version\":\"1\""), "got: {s}");
        assert!(s.contains("\"data\":{\"ok\":true}"), "got: {s}");
    }
}
