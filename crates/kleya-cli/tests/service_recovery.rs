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
    let pqc = trust::pqc_generate()?;
    let pqc_hash = trust::pqc_digest(aws_lc_rs::signature::KeyPair::public_key(&pqc).as_ref());
    binding.commit_pqc(&r.path(&id), peer, &pqc_hash, &trust::random()?)?;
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

#[tokio::test]
async fn local_adapter_hands_off_lock_and_pins_context() -> Result<()> {
    use kleya_cli::{clap_args::RemoteCommand, remote::operator::Operator};
    use tokio::time::{sleep, timeout, Duration};
    use tokio_util::sync::CancellationToken;

    let f = Fixture::new()?;
    let id = f.submit().await?;
    let mut binding = f.registry.finish(&id, &f.pending)?;
    let pqc = trust::pqc_generate()?;
    let pqc_hash = trust::pqc_digest(aws_lc_rs::signature::KeyPair::public_key(&pqc).as_ref());
    binding.commit_pqc(
        &f.registry.path(&id),
        iroh::SecretKey::generate().public(),
        &pqc_hash,
        &trust::random()?,
    )?;
    let instance = f.cloud.instance_describe(&id).await?;
    let adapter = f.registry.root.join("desktop.json");
    let marker = f.registry.root.join("handoff");
    let signal = f.registry.root.join("release");
    let wrapper = r#"set -eu
marker=$1
release=$2
shift 2
printf '%s\n' "$KLEYA_EXPECTED_ACCOUNT" "$@" >"$marker"
while [ ! -f "$release" ]; do sleep 0.05; done
echo session-id"#;
    std::fs::write(&adapter,serde_json::json!({
        "name":"fixture","launch":["/bin/sh","-c",wrapper,"fixture",marker,signal],"result":"line"
    }).to_string())?;
    let sdk = aws_config::SdkConfig::builder().build();
    let cancel = CancellationToken::new();
    let op = Operator {
        sdk: &sdk,
        cloud: &f.cloud,
        registry: f.registry,
        cancel: &cancel,
        profile: Some("lab"),
    };
    let action = RemoteCommand::Terminal {
        handle: "dev".into(),
        local_adapter: Some(adapter),
        argv: vec!["program".into(), "$HOME a".into()],
    };
    let child = async {
        while !marker.try_exists()? {
            sleep(Duration::from_millis(10)).await;
        }
        let _lock = trust::lock(&op.registry.root)?;
        std::fs::write(&signal, b"")?;
        Ok::<_, Error>(())
    };
    let (code, ()) = timeout(Duration::from_secs(10), async {
        tokio::try_join!(
            op.access(
                &instance,
                Some(&action),
                tokio::time::Instant::now() + Duration::from_secs(30)
            ),
            child
        )
    })
    .await
    .map_err(|_| std::io::Error::other("terminal handoff timed out"))??;
    assert_eq!(code, 0);
    let data = std::fs::read_to_string(marker)?;
    let args = data.lines().collect::<Vec<_>>();
    assert_eq!(args[0], op.registry.account);
    assert!(std::path::Path::new(args[1]).is_absolute());
    assert_eq!(
        &args[2..],
        [
            "--provider",
            "aws",
            "--region",
            "eu-west-1",
            "--profile",
            "lab",
            "--expected-account",
            op.registry.account.as_str(),
            "remote",
            "harness",
            "--pty",
            id.as_str(),
            "--",
            "program",
            "$HOME a"
        ]
    );
    Ok(())
}

#[tokio::test]
async fn unresolved_launch_never_locks_out_a_bound_box() -> Result<()> {
    use kleya_cli::{clap_args::RemoteCommand, remote::operator::Operator};
    use tokio::time::{Duration, Instant};
    use tokio_util::sync::CancellationToken;

    let f = Fixture::new()?;
    let id = f.submit().await?;
    let mut binding = f.registry.finish(&id, &f.pending)?;
    let pqc = trust::pqc_generate()?;
    let pqc_hash = trust::pqc_digest(aws_lc_rs::signature::KeyPair::public_key(&pqc).as_ref());
    binding.commit_pqc(
        &f.registry.path(&id),
        iroh::SecretKey::generate().public(),
        &pqc_hash,
        &trust::random()?,
    )?;
    // A later launch failed ambiguously and left its journal behind.
    f.registry.begin(&Pending {
        nonce: hex::encode(trust::random()?),
        ..f.pending.clone()
    })?;
    let bound = f.cloud.instance_describe(&id).await?;
    let adapter = f.registry.root.join("echo.json");
    std::fs::write(
        &adapter,
        r#"{"name":"echo","launch":["/bin/echo","session"],"result":"line"}"#,
    )?;
    let sdk = aws_config::SdkConfig::builder().build();
    let cancel = CancellationToken::new();
    let op = Operator {
        sdk: &sdk,
        cloud: &f.cloud,
        registry: f.registry,
        cancel: &cancel,
        profile: None,
    };
    let action = RemoteCommand::Terminal {
        handle: "dev".into(),
        local_adapter: Some(adapter),
        argv: vec!["true".into()],
    };
    let until = Instant::now() + Duration::from_secs(30);
    assert_eq!(op.access(&bound, Some(&action), until).await?, 0);
    // The journal still refuses a new launch and names the file to inspect.
    let refused = op.registry.reconcile(&f.cloud, true).await;
    assert!(matches!(&refused, Err(Error::Io(e)) if e.to_string().contains("launch.json")));
    // A target without its own trust record stops at the unresolved launch.
    let mut unbound = bound.clone();
    unbound.id = InstanceId::new("i-0123456789abcdef0")?;
    assert!(matches!(
        op.access(&unbound, Some(&action), until).await,
        Err(Error::Io(e)) if e.to_string().contains("unresolved launch")
    ));
    Ok(())
}
