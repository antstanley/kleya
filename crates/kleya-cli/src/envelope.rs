//! Canonical CLI structured output types and versioned `CliEnvelope` writers.

use kleya_core::{
    remote::Enrollment, AlpnName, Blake3Digest, CapabilityName, Error, JsonData, JsonList,
    PluginName, Result,
};
use serde::{Deserialize, Serialize};

/// Canonical capability inventory entry emitted by `kleya cap list --json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapabilityStatus {
    pub capability: CapabilityName,
    pub installed: bool,
    pub enabled: bool,
    pub running: bool,
    pub binary_path: Option<String>,
    pub revision: Option<String>,
    pub alpn: Option<AlpnName>,
    pub control_socket: Option<String>,
}

/// Canonical compute provider plugin inventory entry emitted by `kleya node provider list --json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderPluginStatus {
    pub provider: PluginName,
    pub binary_path: String,
    pub protocol: String,
    pub version: Option<String>,
    pub enrollment_modes: Vec<Enrollment>,
}

/// Action planned for one locally managed binary during `kleya update`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BinaryUpdateAction {
    Replace,
    StageOnly,
    Unchanged,
}

/// One binary entry inside an [`UpdatePlan`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BinaryUpdateEntry {
    pub binary: String,
    pub target: String,
    pub archive: String,
    pub blake3: Blake3Digest,
    pub action: BinaryUpdateAction,
}

/// Multi-binary self-update plan covering `kleya`, `kleyad`, and installed plugins/daemons.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdatePlan {
    pub current_version: String,
    pub target_version: String,
    pub entries: Vec<BinaryUpdateEntry>,
}

/// Print a versioned `{ "version": "1", "items": [...] }` JSON envelope to stdout.
pub fn print_json_list<T: Serialize>(items: &[T]) -> Result<()> {
    let json = serde_json::to_string_pretty(&JsonList::new(items))
        .map_err(|e| Error::Io(std::io::Error::other(e)))?;
    println!("{json}");
    Ok(())
}

/// Print a versioned `{ "version": "1", "data": {...} }` JSON envelope to stdout.
pub fn print_json_data<T: Serialize>(data: &T) -> Result<()> {
    let json = serde_json::to_string_pretty(&JsonData::new(data))
        .map_err(|e| Error::Io(std::io::Error::other(e)))?;
    println!("{json}");
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn canonical_types_serialize_matching_schema() {
        let cap = CapabilityStatus {
            capability: CapabilityName::new("nodes").unwrap(),
            installed: true,
            enabled: true,
            running: true,
            binary_path: Some("/usr/local/bin/kleya-noded".into()),
            revision: Some("abc123def456".into()),
            alpn: Some(AlpnName::node_v1()),
            control_socket: Some("/tmp/kleya-1000/caps/nodes/default.sock".into()),
        };
        let cap_val = serde_json::to_value(&cap).unwrap();
        assert_eq!(cap_val["capability"], "nodes");
        assert_eq!(cap_val["alpn"], "kleya/node/1");

        let plugin = ProviderPluginStatus {
            provider: PluginName::new("aws").unwrap(),
            binary_path: "/usr/local/bin/kleya-node-aws".into(),
            protocol: node_core::NODE_PROVIDER_PROTOCOL.into(),
            version: Some("0.1.0-rc.7".into()),
            enrollment_modes: vec![Enrollment::Secret, Enrollment::Fingerprint],
        };
        let p_val = serde_json::to_value(&plugin).unwrap();
        assert_eq!(p_val["protocol"], "node-provider/v1");
        assert_eq!(p_val["enrollment_modes"][0], "secret");

        let plan = UpdatePlan {
            current_version: "0.1.0-rc.6".into(),
            target_version: "0.1.0-rc.7".into(),
            entries: vec![BinaryUpdateEntry {
                binary: "kleya-spaced".into(),
                target: "aarch64-apple-darwin".into(),
                archive: "kleya-spaced-aarch64-apple-darwin.tar.xz".into(),
                blake3: Blake3Digest::new("a".repeat(64)).unwrap(),
                action: BinaryUpdateAction::StageOnly,
            }],
        };
        let plan_val = serde_json::to_value(&plan).unwrap();
        assert_eq!(plan_val["entries"][0]["action"], "stage-only");
    }
}
