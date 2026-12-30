//! Canonical CLI structured output types and versioned `CliEnvelope` writers.

use crate::output;
use kleya_core::{
    remote::Enrollment, AlpnName, Blake3Digest, CapabilityName, Error, IrohEndpointId, JsonData,
    JsonList, PluginName, Result,
};
use node_core::{NodeBackendInfo, SetupDirection, SetupPlan, SetupStepOutcome, TaskStatus};
use serde::{Deserialize, Serialize};
use space_core::model::SpaceName;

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
    /// The modes of all backends, each once.
    pub enrollment_modes: Vec<Enrollment>,
    pub backends: Vec<NodeBackendInfo>,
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
    /// Release archive, named after the Cargo package that builds the binary.
    pub archive: String,
    /// The digest `blake3.sum` lists for the archive. `None` for an unchanged
    /// binary, whose archive is not looked up.
    pub blake3: Option<Blake3Digest>,
    pub action: BinaryUpdateAction,
}

/// Multi-binary update plan: `kleya` first, then every other installed release binary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdatePlan {
    pub current_version: String,
    pub target_version: String,
    pub entries: Vec<BinaryUpdateEntry>,
}

/// The tasks of one Node in `kleya task list --json`. It has either `tasks` or `error`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeTasks {
    /// Its name on this host, or its host ID.
    pub node: String,
    pub host_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tasks: Option<Vec<TaskStatus>>,
    /// Why nobody knows its tasks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Result of `kleya node revoke --json`, emitted only when the local revocation is complete.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeRevocation {
    pub host_id: String,
    pub node_endpoint: IrohEndpointId,
    /// Connections to the Node that the command closed.
    pub closed_sessions: u64,
    pub node_acknowledged: bool,
    /// Why the Node did not acknowledge. `None` when it did.
    pub reason: Option<String>,
    /// Every Space configured on this host. `None` without `--spaces`, or if they cannot be
    /// listed.
    pub spaces: Option<Vec<SpaceRevocation>>,
}

/// What `kleya node revoke --spaces` did about one Space.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpaceRevocation {
    pub space: SpaceName,
    pub outcome: SpaceRevocationOutcome,
    /// `None` for `revoked` and `not-listed`, which say all there is.
    pub reason: Option<String>,
}

/// Whether a Node that was revoked still has access to a Space.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SpaceRevocationOutcome {
    /// Its access has ended, and nothing is left to do.
    Revoked,
    /// Its access has ended, and steps named on stderr are left.
    StepsLeft,
    /// The Node is no live member that the store shows. Nothing was changed.
    NotListed,
    /// Whether the Node is a live member could not be found out. Nothing was changed.
    Unchecked,
    /// The Node is a live member, and nothing was changed.
    NotRevoked,
    /// The Node was a live member, and whether the change is or will be in force is not known.
    Unknown,
}

/// How `kleya node provider setup` ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SetupResult {
    /// The plan was made, and nobody asked for more or could be asked.
    Planned,
    /// Everything in the plan is in place.
    Done,
    /// The plan has a conflict, and nothing was changed.
    Conflict,
    /// The operator said no, and nothing was changed.
    Declined,
    /// A step failed. Those before it stay.
    Failed,
    /// The operator interrupted the command.
    Cancelled,
}

/// Result of `kleya node provider setup --json`, printed whenever a plan could be made.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetupReport {
    pub direction: SetupDirection,
    pub dry_run: bool,
    pub result: SetupResult,
    pub plan: SetupPlan,
    /// One for each step of the plan that changes something.
    pub outcomes: Vec<SetupStepOutcome>,
}

/// Print a versioned `{ "version": "1", "items": [...] }` JSON envelope to stdout.
pub fn print_json_list<T: Serialize>(items: &[T]) -> Result<()> {
    let json = serde_json::to_string_pretty(&JsonList::new(items))
        .map_err(|e| Error::Io(std::io::Error::other(e)))?;
    output::document(&(json + "\n"))
}

/// Print a versioned `{ "version": "1", "data": {...} }` JSON envelope to stdout.
pub fn print_json_data<T: Serialize>(data: &T) -> Result<()> {
    let json = serde_json::to_string_pretty(&JsonData::new(data))
        .map_err(|e| Error::Io(std::io::Error::other(e)))?;
    output::document(&(json + "\n"))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use kleya_core::{model::market::MarketKind, remote::NodeKind};
    use node_core::{BackendName, SpacesSupport};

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
            backends: vec![NodeBackendInfo {
                name: BackendName::new("ec2").unwrap(),
                node_kind: NodeKind::AwsEc2,
                enrollment_modes: vec![Enrollment::Secret, Enrollment::Fingerprint],
                markets: vec![MarketKind::Spot, MarketKind::OnDemand],
                spaces: SpacesSupport::Mount,
            }],
        };
        let p_val = serde_json::to_value(&plugin).unwrap();
        assert_eq!(p_val["protocol"], "node-provider/v1");
        assert_eq!(p_val["enrollment_modes"][0], "secret");
        assert_eq!(p_val["backends"][0]["name"], "ec2");

        let plan = UpdatePlan {
            current_version: "0.1.0-rc.6".into(),
            target_version: "0.1.0-rc.7".into(),
            entries: vec![BinaryUpdateEntry {
                binary: "kleya-spaced".into(),
                target: "aarch64-apple-darwin".into(),
                archive: "space-daemon-aarch64-apple-darwin.tar.xz".into(),
                blake3: Some(Blake3Digest::new("a".repeat(64)).unwrap()),
                action: BinaryUpdateAction::StageOnly,
            }],
        };
        let plan_val = serde_json::to_value(&plan).unwrap();
        assert_eq!(plan_val["entries"][0]["action"], "stage-only");
        assert_eq!(plan_val["entries"][0]["blake3"], "a".repeat(64));
    }

    #[test]
    fn an_unchanged_binary_has_a_null_digest() {
        let entry = BinaryUpdateEntry {
            binary: "kleyad".into(),
            target: "aarch64-apple-darwin".into(),
            archive: "kleya-daemon-aarch64-apple-darwin.tar.xz".into(),
            blake3: None,
            action: BinaryUpdateAction::Unchanged,
        };
        let value = serde_json::to_value(&entry).unwrap();
        assert_eq!(value["action"], "unchanged");
        // Present and null, not left out: the schema requires the field.
        assert!(value.as_object().unwrap().contains_key("blake3"));
        assert!(value["blake3"].is_null());
        let back: BinaryUpdateEntry = serde_json::from_value(value).unwrap();
        assert_eq!(back, entry);
    }
}
