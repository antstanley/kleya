//! The ways in which this plugin runs a Node, and what each of them has to do.

use crate::{
    config::AwsProviderConfig, ec2::Ec2Backend, rpc::EnrollmentSealParams, AwsPluginError, Result,
};
use async_trait::async_trait;
use kleya_core::{
    model::market::MarketKind,
    remote::{Enrollment, NodeKind},
};
use node_core::{
    BackendName, NodeBackendInfo, NodeLaunchSpec, ProviderNode, ProviderNodeId, SpacesSupport,
};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// A backend that this plugin has.
///
/// Another one gets a variant, an entry in [`Backend::ALL`] and an implementation of
/// [`ComputeBackend`]. Everything else follows from the matches here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(try_from = "String", into = "&'static str")]
pub enum Backend {
    /// EC2 instances.
    #[default]
    Ec2,
}

impl Backend {
    /// Every backend, in the order in which a list shows their Nodes.
    pub const ALL: [Self; 1] = [Self::Ec2];

    /// Its name, as `--backend` takes it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Ec2 => "ec2",
        }
    }

    /// The backend called `name`.
    ///
    /// # Errors
    ///
    /// Returns [`AwsPluginError::ConfigInvalid`] with the names that there are for any other.
    pub fn named(name: &str) -> Result<Self> {
        if let Some(found) = Self::ALL.into_iter().find(|known| known.name() == name) {
            return Ok(found);
        }
        let known = Self::ALL.map(|known| format!("'{}'", known.name()));
        Err(AwsPluginError::ConfigInvalid(format!(
            "this kleya-node-aws does not know the backend '{name}', only {}",
            known.join(", ")
        )))
    }

    /// The backend of a launch: the one asked for, or else the configured one.
    ///
    /// # Errors
    ///
    /// Returns [`AwsPluginError::ConfigInvalid`] if this plugin does not have it.
    pub fn chosen(asked: Option<&BackendName>, cfg: &AwsProviderConfig) -> Result<Self> {
        asked.map_or(Ok(cfg.backend), |name| Self::named(name.as_str()))
    }

    /// The backend that a Node belongs to. The IDs of two backends never look alike.
    ///
    /// # Errors
    ///
    /// Returns [`AwsPluginError::ConfigInvalid`] if no backend has IDs of this form.
    pub fn of_node(id: &ProviderNodeId) -> Result<Self> {
        let hex = id.as_str().strip_prefix("i-").unwrap_or_default();
        if !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(Self::Ec2);
        }
        Err(AwsPluginError::ConfigInvalid(format!(
            "'{id}' is not the ID of a Node that this kleya-node-aws can run: that of an EC2 \
             instance is i- and hexadecimal digits"
        )))
    }

    /// Its enrollment modes. The first is the default.
    #[must_use]
    pub const fn enrollment_modes(self) -> &'static [Enrollment] {
        match self {
            Self::Ec2 => &[Enrollment::Secret, Enrollment::Fingerprint],
        }
    }

    /// Its name in a message to `kleya`.
    ///
    /// # Errors
    ///
    /// Never for the names above, which a test checks.
    pub fn wire_name(self) -> Result<BackendName> {
        Ok(BackendName::new(self.name())?)
    }

    /// What `describe-provider` says about it.
    ///
    /// # Errors
    ///
    /// As [`Backend::wire_name`].
    pub fn info(self) -> Result<NodeBackendInfo> {
        let name = self.wire_name()?;
        let enrollment_modes = self.enrollment_modes().to_vec();
        Ok(match self {
            Self::Ec2 => NodeBackendInfo {
                name,
                node_kind: NodeKind::AwsEc2,
                enrollment_modes,
                markets: vec![MarketKind::Spot, MarketKind::OnDemand],
                spaces: SpacesSupport::Mount,
            },
        })
    }

    /// The implementation for the account, region and settings of `cfg`.
    pub async fn connect(self, cfg: AwsProviderConfig) -> Box<dyn ComputeBackend> {
        match self {
            Self::Ec2 => Box::new(Ec2Backend::connect(cfg).await),
        }
    }
}

impl TryFrom<String> for Backend {
    type Error = AwsPluginError;

    fn try_from(name: String) -> Result<Self> {
        Self::named(&name)
    }
}

impl From<Backend> for &'static str {
    fn from(backend: Backend) -> Self {
        backend.name()
    }
}

/// What a backend has verified before a launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verified {
    /// Account and region of the launch.
    pub scope: String,
    /// The key that seals the secret, for [`Enrollment::Secret`] and for nothing else.
    pub delivery_key: Option<String>,
}

/// Result of a launch: either a dry-run summary or a live [`ProviderNode`].
#[derive(Debug, Clone)]
pub enum LaunchOutcome {
    /// The plan was checked, and nothing was started.
    DryRun(String),
    /// The Node was started.
    Created(ProviderNode),
}

/// What one backend does for the methods of `node-provider/v1`.
///
/// The caller has settled which backend is meant, by its name or by the form of the Node's ID. So
/// an implementation sees only IDs of its own form. It has its configuration and clients from
/// [`Backend::connect`]. A method that only some backends have gets a default that refuses it.
#[async_trait]
pub trait ComputeBackend: Send + Sync {
    /// Verify what a launch with this enrollment mode needs, and refuse it if AWS does not name the
    /// account. Changes nothing.
    async fn preflight(&self, enrollment: Enrollment) -> Result<Verified>;

    /// Launch a Node, or only plan it. Every value of `spec` that the backend does not take is
    /// refused, and none is ignored.
    async fn launch(
        &self,
        spec: &NodeLaunchSpec,
        cancel: &CancellationToken,
    ) -> Result<LaunchOutcome>;

    /// Wait until a Node runs. A Node that will not start ends the wait at once, with the reason.
    async fn wait_running(
        &self,
        node_id: &ProviderNodeId,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<ProviderNode>;

    /// The Nodes that kleya manages, or those of them with this exact name. None if the backend
    /// was never set up. A failure is an error and never an empty list.
    async fn list(&self, name: Option<&str>) -> Result<Vec<ProviderNode>>;

    /// One Node, also one that has ended if the provider still shows it.
    ///
    /// `kleya` can delete the record of a Node, with its key, if this fails with a
    /// [`verified_absence`](AwsPluginError::verified_absence). So a backend sets that scope only if
    /// AWS itself has named the account and has said that nothing there has this ID. A call that
    /// was denied, a cluster that is missing or an endpoint in place of AWS proves nothing.
    async fn describe(&self, node_id: &ProviderNodeId) -> Result<ProviderNode>;

    /// The Nodes of the launch with this nonce. Empty if the backend cannot find them that way.
    async fn find_by_nonce(&self, launch_nonce: &str) -> Result<Vec<ProviderNode>>;

    /// End a Node that kleya manages, and refuse any other.
    async fn terminate(&self, node_id: &ProviderNodeId) -> Result<()>;

    /// Seal the secret for a Node, if the backend has [`Enrollment::Secret`].
    async fn seal(&self, params: &EnrollmentSealParams<'_>) -> Result<String> {
        Err(AwsPluginError::ConfigInvalid(format!(
            "the backend of {} does not enroll with a secret",
            params.host_id
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use node_core::ProviderErrorCode;

    #[test]
    fn a_backend_is_known_by_its_name_alone() {
        for backend in Backend::ALL {
            assert_eq!(Backend::named(backend.name()).unwrap(), backend);
            let info = backend.info().unwrap();
            assert_eq!(info.name.as_str(), backend.name());
            assert_eq!(info.enrollment_modes, backend.enrollment_modes());
        }
        for other in ["fargate", "microvm", "EC2", "ec2 ", ""] {
            let err = Backend::named(other).unwrap_err();
            assert_eq!(err.code(), ProviderErrorCode::ConfigInvalid);
            let told = format!("does not know the backend '{other}', only 'ec2'");
            assert!(err.to_string().ends_with(&told), "{err}");
        }
    }

    #[test]
    fn a_launch_chooses_before_the_configuration() {
        let cfg = AwsProviderConfig::default();
        assert_eq!(Backend::chosen(None, &cfg).unwrap(), Backend::Ec2);
        let ec2 = BackendName::new("ec2").unwrap();
        assert_eq!(Backend::chosen(Some(&ec2), &cfg).unwrap(), Backend::Ec2);
        let fargate = BackendName::new("fargate").unwrap();
        assert!(Backend::chosen(Some(&fargate), &cfg).is_err());
    }

    #[test]
    fn the_id_of_a_node_tells_its_backend() {
        for ec2 in ["i-0123456789abcdef0", "i-deadbeef", "i-0"] {
            let id = ProviderNodeId::new(ec2).unwrap();
            assert_eq!(Backend::of_node(&id).unwrap(), Backend::Ec2, "{ec2}");
        }
        for other in [
            "i-",
            "i-xyz",
            "devbox",
            "0123456789abcdef0123456789abcdef",
            "microvm-01234567-89ab-cdef-0123-456789abcdef",
            "arn:i-0123",
        ] {
            let err = Backend::of_node(&ProviderNodeId::new(other).unwrap()).unwrap_err();
            assert_eq!(err.code(), ProviderErrorCode::ConfigInvalid);
            assert!(err.to_string().contains(other), "{err}");
        }
    }

    /// A backend with nothing but the defaults of the trait.
    struct Bare;

    #[async_trait]
    impl ComputeBackend for Bare {
        async fn preflight(&self, _: Enrollment) -> Result<Verified> {
            unreachable!()
        }
        async fn launch(&self, _: &NodeLaunchSpec, _: &CancellationToken) -> Result<LaunchOutcome> {
            unreachable!()
        }
        async fn wait_running(
            &self,
            _: &ProviderNodeId,
            _: Duration,
            _: &CancellationToken,
        ) -> Result<ProviderNode> {
            unreachable!()
        }
        async fn list(&self, _: Option<&str>) -> Result<Vec<ProviderNode>> {
            unreachable!()
        }
        async fn describe(&self, _: &ProviderNodeId) -> Result<ProviderNode> {
            unreachable!()
        }
        async fn find_by_nonce(&self, _: &str) -> Result<Vec<ProviderNode>> {
            unreachable!()
        }
        async fn terminate(&self, _: &ProviderNodeId) -> Result<()> {
            unreachable!()
        }
    }

    #[tokio::test]
    async fn a_backend_without_secrets_refuses_to_seal_one() {
        let host = ProviderNodeId::new("node-1").unwrap();
        let params = EnrollmentSealParams {
            delivery_key: "key",
            host_id: &host,
            nonce: "nonce",
            controller: "controller",
            node_endpoint: "endpoint",
            secret_b64: "secret",
            provider_config: &serde_json::Value::Null,
        };
        let err = Bare.seal(&params).await.unwrap_err();
        assert_eq!(err.code(), ProviderErrorCode::ConfigInvalid);
        let told = "the backend of node-1 does not enroll with a secret";
        assert!(err.to_string().ends_with(told), "{err}");
    }
}
