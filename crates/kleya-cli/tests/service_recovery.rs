//! Exercise the controller journal independently of a live AWS account.
use kleya_cli::remote::{
    registry::{Pending, Registry},
    trust::{self, State},
};
use kleya_core::{
    model::{
        instance::{InstanceId, InstanceName},
        launch::ServiceLaunch,
        market::MarketKind,
        region::AmiId,
    },
    ports::cloud_compute::CloudCompute,
    remote::Enrollment,
    test_support::InMemoryCompute,
    Error, Result,
};

struct Fixture {
    _home: tempfile::TempDir,
    registry: Registry,
    cloud: InMemoryCompute,
    pending: Pending,
}

impl Fixture {
    fn new() -> Result<Self> {
        let home = tempfile::tempdir()?;
        let registry = Registry {
            root: home.path().join("remote"),
            account: "123456789012".into(),
            region: "eu-west-1".into(),
        };
        let _lock = trust::lock(&registry.root)?;
        let pending = Pending {
            controller: trust::identity(&registry.root, true)?.public(),
            nonce: hex::encode(trust::random()?),
            enrollment: Enrollment::Fingerprint,
            delivery_key: None,
            account: registry.account.clone(),
            region: registry.region.clone(),
        };
        registry.begin(&pending)?;
        Ok(Self {
            _home: home,
            registry,
            cloud: InMemoryCompute::new(),
            pending,
        })
    }

    async fn submit(&self) -> Result<InstanceId> {
        let subnet_id = self.cloud.resolve_default_subnet().await?;
        let group = self
            .cloud
            .ensure_service_security_group("kleya-service", &subnet_id)
            .await?;
        let instance = self
            .cloud
            .instance_launch_service(&ServiceLaunch {
                nonce: self.pending.nonce.clone(),
                instance_name: InstanceName::new("dev")?,
                ami_id: AmiId::new("ami-12345678")?,
                instance_type: "m8g.large".into(),
                subnet_id,
                group,
                market: MarketKind::OnDemand,
                spot_type: None,
                user_data_base64: "YQ==".into(),
                enrollment: self.pending.enrollment,
            })
            .await?;
        Ok(instance.id)
    }
}

#[tokio::test]
async fn lost_response_blocks_resubmission_then_preserves_paired_binding() -> Result<()> {
    let f = Fixture::new()?;
    let r = &f.registry;
    let _lock = trust::lock(&r.root)?;
    assert!(matches!(
        r.reconcile(&f.cloud, true).await,
        Err(Error::Io(_))
    ));
    assert!(r.begin(&f.pending).is_err());
    let id = f.submit().await?;
    assert!(r.read(&id)?.is_none());
    // A delayed response became visible. Recover, then stop this launch.
    assert!(matches!(
        r.reconcile(&f.cloud, true).await,
        Err(Error::Io(_))
    ));
    let mut binding = r
        .read(&id)?
        .ok_or_else(|| std::io::Error::other("missing binding"))?;
    assert_eq!(binding.state, State::Pending);
    let peer = iroh::SecretKey::generate().public();
    binding.commit(&r.path(&id), peer)?;
    // Simulate a crash between saving the binding and unlinking the journal.
    r.begin(&f.pending)?;
    r.reconcile(&f.cloud, false).await?;
    assert_eq!(r.read(&id)?.and_then(|b| b.service), Some(peer));
    assert_eq!(
        f.cloud
            .instances_by_launch_nonce(&f.pending.nonce)
            .await?
            .len(),
        1
    );
    Ok(())
}

#[tokio::test]
async fn failed_binding_write_remains_recoverable_until_confirmed_termination() -> Result<()> {
    let f = Fixture::new()?;
    let r = &f.registry;
    let _lock = trust::lock(&r.root)?;
    let id = f.submit().await?;
    std::fs::create_dir(r.path(&id))?;
    assert!(r.finish(&id, &f.pending).is_err());
    assert!(r.begin(&f.pending).is_err());
    std::fs::remove_dir(r.path(&id))?;
    r.reconcile(&f.cloud, false).await?;
    assert!(r.read(&id)?.is_some());
    r.begin(&f.pending)?;
    f.cloud.instance_terminate(&id).await?;
    r.reconcile(&f.cloud, false).await?;
    assert!(r.read(&id)?.is_none());
    r.begin(&f.pending)?;
    Ok(())
}
