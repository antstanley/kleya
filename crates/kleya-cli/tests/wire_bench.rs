//! Measurement entry point for the remote wire path. It runs the production
//! operator code against a real `kleya service` on another host, with the
//! cloud lookups of the CLI replaced by an empty in-memory provider, so no
//! AWS credentials are needed on the measuring host. `scripts/wire-bench.py`
//! drives it. Run by the test runner it does nothing.
//!
//! ```text
//! wire_bench init INSTANCE NONCE       create the controller key and a pending record
//! wire_bench enroll INSTANCE BLAKE3    pair with the service fingerprint
//! wire_bench exec INSTANCE ARGV...     run one program, as `kleya remote exec`
//! wire_bench pty INSTANCE ARGV...      the same under a PTY, as `remote harness --pty`
//! wire_bench apply INSTANCE FILE       run a job document, as `kleya remote apply`
//! wire_bench copy INSTANCE SOURCE DEST [--force|--resume]
//!                                      copy one file, as `kleya remote copy`
//! ```
//!
//! `wire_bench daemon serve` is the local daemon, which the commands above
//! start on demand as the CLI does. `HOME` selects the state directory and `KLEYA_NO_DAEMON=1` the direct
//! path, exactly as for the CLI. The record uses `KLEYA_WIRE_REGION`.
use kleya_cli::{
    clap_args::{DaemonCommand, RemoteCommand},
    remote::{
        broker,
        operator::Operator,
        registry::Registry,
        storage,
        trust::{self, Binding, State},
    },
};
use kleya_core::{
    model::instance::{Instance, InstanceId, InstanceState},
    remote::Enrollment,
    test_support::InMemoryCompute,
    Error, Result,
};
use std::{process::ExitCode, time::Duration};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

const ACCOUNT: &str = "012345678901";

fn usage() -> Error {
    Error::ConfigInvalid {
        reason: "usage: wire_bench init|enroll|exec|pty|apply|copy INSTANCE ARGUMENTS".into(),
    }
}

fn registry() -> Result<Registry> {
    let region = std::env::var("KLEYA_WIRE_REGION").unwrap_or_else(|_| "us-east-1".into());
    Registry::new(ACCOUNT.into(), region)
}

fn init(registry: &Registry, id: &InstanceId, nonce: &str) -> Result<()> {
    storage::private_dir(&registry.root)?;
    let controller = trust::identity(&registry.root, true)?.public();
    let path = registry.path(id);
    storage::private_dir(path.parent().ok_or_else(usage)?)?;
    Binding {
        provider: "aws".into(),
        account: registry.account.clone(),
        region: registry.region.clone(),
        instance: id.to_string(),
        nonce: nonce.into(),
        controller,
        service: None,
        service_pqc: None,
        pairing_key: None,
        enrollment: Enrollment::Fingerprint,
        state: State::Pending,
        delivery_key: None,
    }
    .save(&path)?;
    println!("{controller}");
    Ok(())
}

async fn run(mut args: impl Iterator<Item = String>) -> Result<i32> {
    let role = args.next().ok_or_else(usage)?;
    if role == "daemon" {
        // The operator code starts its daemon from the running executable.
        return broker::manage(DaemonCommand::Serve, CancellationToken::new()).await;
    }
    let handle = args.next().ok_or_else(usage)?;
    let id = InstanceId::new(&handle)?;
    let registry = registry()?;
    let rest: Vec<String> = args.collect();
    let action = match (role.as_str(), rest.as_slice()) {
        ("init", [nonce]) => return init(&registry, &id, nonce).map(|()| 0),
        ("enroll", [fingerprint]) => RemoteCommand::Enroll {
            handle,
            fingerprint: fingerprint.clone(),
        },
        ("exec", [_, ..]) => RemoteCommand::Exec { handle, argv: rest },
        ("apply", [file]) => RemoteCommand::Apply {
            handle,
            file: file.into(),
        },
        ("copy", [source, dest, flags @ ..]) => RemoteCommand::Copy {
            handle,
            source: source.clone(),
            dest: dest.clone(),
            force: flags.iter().any(|flag| flag == "--force"),
            resume: flags.iter().any(|flag| flag == "--resume"),
        },
        ("pty", [_, ..]) => RemoteCommand::Harness {
            handle,
            pty: true,
            argv: rest,
        },
        _ => return Err(usage()),
    };
    let instance = Instance {
        id,
        name: None,
        state: InstanceState::Running,
        public_dns: None,
        public_ip: None,
        tags: Vec::new(),
    };
    let cancel = CancellationToken::new();
    let operator = Operator {
        sdk: &aws_config::SdkConfig::builder().build(),
        cloud: &InMemoryCompute::new(),
        registry,
        cancel: &cancel,
        profile: None,
    };
    let until = Instant::now() + Duration::from_mins(15);
    Box::pin(operator.access(&instance, Some(&action), until)).await
}

// The CLI runs on a current-thread runtime, so the measurement does too.
#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let mut args = std::env::args().skip(1).peekable();
    if args.peek().is_none_or(|first| first.starts_with('-')) {
        // The test runner lists and runs tests. There are none.
        return ExitCode::SUCCESS;
    }
    match run(args).await {
        Ok(status) => ExitCode::from(u8::try_from(status).unwrap_or(1)),
        Err(e) => {
            eprintln!("wire_bench: {e}");
            ExitCode::FAILURE
        }
    }
}
