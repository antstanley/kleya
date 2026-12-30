//! What `kleya-noded` answers on its control socket: its health, the secrets of one run, and those
//! of the servers of its Library.

use crate::{config_invalid, health::NodeHealth, is_lower_hex_64, library::LibraryPacket};
use kleya_core::{secrets::SessionPacket, Blake3Digest, Error, Result};
use serde::{Deserialize, Serialize};
use std::fmt;

/// Status of a `kleya-noded` that serves.
pub const HEALTH_OK: &str = "ok";

/// Names the secrets that wait for one run: 32 random bytes in lowercase hexadecimal.
///
/// Whoever knows it can use the secrets once, so it is not shown.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct RunCredentialsId(String);

impl RunCredentialsId {
    /// Check `id`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::ConfigInvalid`] unless it has 64 lowercase hexadecimal characters.
    pub fn new(id: impl Into<String>) -> Result<Self> {
        let id = id.into();
        if !is_lower_hex_64(&id) {
            return Err(config_invalid(
                "the ID of the secrets of a run has 64 lowercase hexadecimal characters",
            ));
        }
        Ok(Self(id))
    }

    /// The characters of the ID.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for RunCredentialsId {
    type Error = Error;

    fn try_from(id: String) -> Result<Self> {
        Self::new(id)
    }
}

impl From<RunCredentialsId> for String {
    fn from(id: RunCredentialsId) -> Self {
        id.0
    }
}

impl fmt::Debug for RunCredentialsId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RunCredentialsId(..)")
    }
}

/// Request on the control socket, in the payload of `CapabilityControl`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum NodeControlRequest {
    /// Ask how the Node is.
    Health {},
    /// Keep secrets in memory for the one request that names `id`.
    RunCredentials {
        /// Chosen by the controller, and never used twice.
        id: RunCredentialsId,
        /// Values of the environment variables, and when they end.
        packet: SessionPacket,
    },
    /// Keep the credentials of the MCP servers in memory, in place of all earlier ones.
    LibraryCredentials {
        /// The Library that they are for. A Node that has another one refuses them.
        library: Blake3Digest,
        /// Values of the variables, and when they end.
        packet: LibraryPacket,
    },
    /// Wipe the credentials of the MCP servers. There can be none.
    LibraryCredentialsRevoke {},
}

/// Answer to a [`NodeControlRequest`]. None has a value of a secret.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum NodeControlReply {
    /// Who answers, and how the Node is.
    Health {
        /// Always `nodes`.
        capability: String,
        /// Always `default`.
        instance: String,
        /// Build of `kleya-noded`.
        revision: String,
        /// [`HEALTH_OK`].
        status: String,
        /// What was measured for this answer.
        health: Box<NodeHealth>,
    },
    /// The request was carried out.
    Ok,
    /// Nothing was kept.
    Invalid {
        /// Why, without a word of the request.
        reason: String,
    },
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const ID: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn an_id_has_64_lowercase_hexadecimal_characters() {
        assert!(RunCredentialsId::new(ID).is_ok());
        let longer = format!("{ID}0");
        let upper = ID.to_uppercase();
        for bad in ["", &ID[1..], &longer, &upper, &ID.replace('0', "g")] {
            assert!(RunCredentialsId::new(bad).is_err(), "{bad}");
            let json = serde_json::to_string(bad).unwrap();
            assert!(serde_json::from_str::<RunCredentialsId>(&json).is_err());
        }
    }

    #[test]
    fn neither_the_id_nor_a_value_is_shown() {
        let json = format!(
            r#"{{"kind":"run-credentials","id":"{ID}","packet":{{"generation":1,"expires":2,
            "values":{{"NPM_TOKEN":"marker-value"}}}}}}"#
        );
        let request: NodeControlRequest = serde_json::from_str(&json).unwrap();
        let shown = format!("{request:?}");
        assert!(shown.contains("NPM_TOKEN"), "{shown}");
        assert!(!shown.contains("marker") && !shown.contains(ID), "{shown}");
    }

    #[test]
    fn the_wire_form_is_fixed() {
        let health = serde_json::to_string(&NodeControlRequest::Health {}).unwrap();
        assert_eq!(health, r#"{"kind":"health"}"#);
        let reply = r#"{"kind":"health","capability":"nodes","instance":"default","revision":"r","status":"ok","health":{"volumes":[],"load":0.5,"readiness":{"ready":false,"reason":"why"},"sessions":2,"library_credentials_expire_at":7,"measured_at":8}}"#;
        let read: NodeControlReply = serde_json::from_str(reply).unwrap();
        assert_eq!(serde_json::to_string(&read).unwrap(), reply);
        let ok = serde_json::to_string(&NodeControlReply::Ok).unwrap();
        assert_eq!(ok, r#"{"kind":"ok"}"#);
        let revoke = NodeControlRequest::LibraryCredentialsRevoke {};
        let revoke = serde_json::to_string(&revoke).unwrap();
        assert_eq!(revoke, r#"{"kind":"library-credentials-revoke"}"#);
        let digest = "1".repeat(64);
        let credentials = format!(
            r#"{{"kind":"library-credentials","library":"{digest}","packet":{{"expires":2,"values":{{"KLEYA_MCP_A__B":"marker-value"}}}}}}"#
        );
        let request: NodeControlRequest = serde_json::from_str(&credentials).unwrap();
        assert_eq!(serde_json::to_string(&request).unwrap(), credentials);
        assert!(!format!("{request:?}").contains("marker"));
        let run = credentials.replace("KLEYA_MCP_A__B", "PATH");
        assert!(serde_json::from_str::<NodeControlRequest>(&run).is_err());
        for bad in [
            r#"{"ping":true}"#,
            r#"{"kind":"health","more":1}"#,
            r#"{"kind":"run-credentials","id":"a"}"#,
        ] {
            assert!(serde_json::from_str::<NodeControlRequest>(bad).is_err());
        }
    }
}
