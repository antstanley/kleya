//! Line-delimited UTF-8 JSON-RPC server (`node-provider/v1`) over stdin/stdout.
//!
//! Enforces `FRAME_MAX = 65_536`, monotonic request IDs, and immediate
//! cancellation of in-flight polls on `cancel` RPC or SIGINT.

use crate::{
    client::load_sdk_config,
    config::AwsProviderConfig,
    ec2::{AwsEc2Provider, LaunchOutcome},
    enrollment::{self, SealRequest},
    identity,
    setup::{self, Place, Prepared, Setup, Stepped},
    AwsPluginError, Result,
};
use async_trait::async_trait;
use kleya_core::remote::Enrollment;
use node_core::{
    decode_rpc_line, encode_rpc_line, NodeKind, NodeLaunchSpec, NodeProviderInfo,
    NodeProviderRequest, NodeProviderResponse, ProviderErrorCode, ProviderNode, ProviderNodeId,
    SetupPlan, SetupSpec, SetupStepOutcome, SetupStepState, FRAME_MAX, NODE_PROVIDER_PROTOCOL,
};
use std::{collections::VecDeque, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt},
    sync::mpsc,
};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroize as _;

/// Borrowed arguments for [`NodeProviderBackend::enrollment_seal`].
pub struct EnrollmentSealParams<'a> {
    /// Pinned KMS delivery key ARN.
    pub delivery_key: &'a str,
    /// Target EC2 instance ID.
    pub host_id: &'a ProviderNodeId,
    /// 64-hex launch nonce.
    pub nonce: &'a str,
    /// Controller 64-hex `iroh::EndpointId`.
    pub controller: &'a str,
    /// Node 64-hex `iroh::EndpointId`.
    pub node_endpoint: &'a str,
    /// Base64-encoded 32-byte enrollment secret.
    pub secret_b64: &'a str,
    /// Provider configuration object.
    pub provider_config: &'a serde_json::Value,
}

/// Trait abstracting `kleya-node-aws` operations for deterministic RPC testing.
#[async_trait]
pub trait NodeProviderBackend: Send + Sync + 'static {
    /// Static provider metadata.
    fn describe_provider(&self) -> NodeProviderInfo;

    /// Verify cloud prerequisites for `--enrollment secret`.
    async fn enrollment_preflight(
        &self,
        provider_config: &serde_json::Value,
    ) -> Result<(String, String)>;

    /// Launch or dry-run plan a Node.
    async fn launch(
        &self,
        spec: &NodeLaunchSpec,
        cancel: &CancellationToken,
    ) -> Result<LaunchOutcome>;

    /// Poll a Node until `Running`.
    async fn wait_running(
        &self,
        node_id: &ProviderNodeId,
        timeout: Duration,
        provider_config: &serde_json::Value,
        cancel: &CancellationToken,
    ) -> Result<ProviderNode>;

    /// List managed Nodes in scope.
    async fn list(
        &self,
        name: Option<&str>,
        provider_config: &serde_json::Value,
    ) -> Result<Vec<ProviderNode>>;

    /// Describe one Node by ID.
    async fn describe(
        &self,
        node_id: &ProviderNodeId,
        provider_config: &serde_json::Value,
    ) -> Result<ProviderNode>;

    /// Recover Nodes matching a `launch_nonce`.
    async fn find_by_nonce(
        &self,
        launch_nonce: &str,
        provider_config: &serde_json::Value,
    ) -> Result<Vec<ProviderNode>>;

    /// Terminate one Node by ID.
    async fn terminate(
        &self,
        node_id: &ProviderNodeId,
        provider_config: &serde_json::Value,
    ) -> Result<()>;

    /// Seal a 32-byte enrollment secret for a workload host.
    async fn enrollment_seal(&self, params: &EnrollmentSealParams<'_>) -> Result<String>;

    /// Read what exists in the account, plan a setup, and keep the plan for its steps.
    async fn setup_plan(
        &self,
        spec: &SetupSpec,
        provider_config: &serde_json::Value,
    ) -> Result<SetupPlan>;

    /// Carry out one step of the plan that was made last.
    async fn setup_step(&self, step: &str, cancel: &CancellationToken) -> Result<SetupStepOutcome>;
}

/// Live AWS SDK implementation of [`NodeProviderBackend`].
#[derive(Debug, Default)]
pub struct AwsBackend {
    /// The plan that was returned last.
    prepared: tokio::sync::Mutex<Option<Prepared>>,
}

impl AwsBackend {
    async fn sdk(cfg: &AwsProviderConfig) -> aws_config::SdkConfig {
        let endpoint = cfg.effective_endpoint_url();
        load_sdk_config(&cfg.region, endpoint.as_deref(), cfg.profile.as_deref()).await
    }

    /// The EC2 provider for `cfg`. If the account is pinned, nothing but it is asked for before
    /// it is known to be the right one.
    async fn build_ec2(cfg: &AwsProviderConfig) -> Result<AwsEc2Provider> {
        let sdk = Self::sdk(cfg).await;
        let setup = match identity::resolve(&sdk, cfg.account_id.as_deref()).await {
            Ok(identity) => {
                let place = Place::of(&identity, &cfg.region, cfg.profile.as_deref());
                Some(Setup::new(&sdk, place))
            }
            Err(err) if cfg.account_id.is_some() => return Err(err),
            Err(_) => None,
        };
        let scope = setup
            .as_ref()
            .map_or_else(|| cfg.region.clone(), |setup| setup.place().scope());
        Ok(AwsEc2Provider {
            ec2: aws_sdk_ec2::Client::new(&sdk),
            ssm: aws_sdk_ssm::Client::new(&sdk),
            region: cfg.region.clone(),
            scope,
            setup,
        })
    }
}

/// Fewest hexadecimal digits in the ID of an EC2 instance.
const ID_DIGITS_MIN: usize = 8;

/// Whether `text` has the form of the ID of an EC2 instance, whatever its length.
fn has_id_form(text: &str) -> bool {
    let hex = text.strip_prefix("i-").unwrap_or_default();
    !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Whether `text` can be the ID of an instance that exists.
fn can_be_id(text: &str) -> bool {
    has_id_form(text) && text.len() >= "i-".len() + ID_DIGITS_MIN
}

/// Refuse a handle that cannot be the ID of a Node, so that `kleya` takes it for a name whatever
/// AWS would answer.
fn check_id(id: &ProviderNodeId) -> Result<()> {
    if has_id_form(id.as_str()) {
        return Ok(());
    }
    Err(AwsPluginError::ConfigInvalid(format!(
        "'{id}' is not the ID of a Node: that of an EC2 instance is i- and hexadecimal digits"
    )))
}

/// Refuse a name that has the form of an ID. Who ends the Node with that ID would otherwise end
/// the one with that name.
fn check_name(name: &str) -> Result<()> {
    if !has_id_form(name) {
        return Ok(());
    }
    Err(AwsPluginError::ConfigInvalid(format!(
        "'{name}' has the form of the ID of a Node. Choose another --name"
    )))
}

#[async_trait]
impl NodeProviderBackend for AwsBackend {
    fn describe_provider(&self) -> NodeProviderInfo {
        NodeProviderInfo {
            provider: "aws".into(),
            protocol: NODE_PROVIDER_PROTOCOL.into(),
            version: env!("CARGO_PKG_VERSION").into(),
            node_kinds: vec![NodeKind::AwsEc2],
            enrollment_modes: vec![Enrollment::Secret, Enrollment::Fingerprint],
        }
    }

    async fn enrollment_preflight(
        &self,
        provider_config: &serde_json::Value,
    ) -> Result<(String, String)> {
        let cfg = AwsProviderConfig::from_value(provider_config)?;
        enrollment::preflight(&Self::sdk(&cfg).await, &cfg).await
    }

    async fn launch(
        &self,
        spec: &NodeLaunchSpec,
        cancel: &CancellationToken,
    ) -> Result<LaunchOutcome> {
        let cfg = AwsProviderConfig::from_value(&spec.provider_config)?;
        check_name(&spec.name)?;
        let provider = Self::build_ec2(&cfg).await?;
        provider.launch(spec, &cfg, cancel).await
    }

    async fn wait_running(
        &self,
        node_id: &ProviderNodeId,
        timeout: Duration,
        provider_config: &serde_json::Value,
        cancel: &CancellationToken,
    ) -> Result<ProviderNode> {
        let cfg = AwsProviderConfig::from_value(provider_config)?;
        let provider = Self::build_ec2(&cfg).await?;
        provider.wait_running(node_id, timeout, cancel).await
    }

    async fn list(
        &self,
        name: Option<&str>,
        provider_config: &serde_json::Value,
    ) -> Result<Vec<ProviderNode>> {
        let cfg = AwsProviderConfig::from_value(provider_config)?;
        if name.is_some_and(can_be_id) {
            // A `kleya` from before the exact names asks for this if the lookup of an ID failed,
            // and ends the Node that it gets.
            return Ok(Vec::new());
        }
        let provider = Self::build_ec2(&cfg).await?;
        provider.list(name).await
    }

    async fn describe(
        &self,
        node_id: &ProviderNodeId,
        provider_config: &serde_json::Value,
    ) -> Result<ProviderNode> {
        let cfg = AwsProviderConfig::from_value(provider_config)?;
        check_id(node_id)?;
        let provider = Self::build_ec2(&cfg).await?;
        provider.describe(node_id).await
    }

    async fn find_by_nonce(
        &self,
        launch_nonce: &str,
        provider_config: &serde_json::Value,
    ) -> Result<Vec<ProviderNode>> {
        let cfg = AwsProviderConfig::from_value(provider_config)?;
        let provider = Self::build_ec2(&cfg).await?;
        provider.find_by_nonce(launch_nonce).await
    }

    async fn terminate(
        &self,
        node_id: &ProviderNodeId,
        provider_config: &serde_json::Value,
    ) -> Result<()> {
        let cfg = AwsProviderConfig::from_value(provider_config)?;
        let provider = Self::build_ec2(&cfg).await?;
        provider.terminate(node_id).await
    }

    async fn enrollment_seal(&self, params: &EnrollmentSealParams<'_>) -> Result<String> {
        let cfg = AwsProviderConfig::from_value(params.provider_config)?;
        let sdk = Self::sdk(&cfg).await;
        enrollment::seal(
            &sdk,
            &SealRequest {
                region: &cfg.region,
                account_id: cfg.account_id.as_deref(),
                delivery_key: params.delivery_key,
                host_id: params.host_id.as_str(),
                nonce: params.nonce,
                controller: params.controller,
                node_endpoint: params.node_endpoint,
                secret_b64: params.secret_b64,
            },
        )
        .await
    }

    async fn setup_plan(
        &self,
        spec: &SetupSpec,
        provider_config: &serde_json::Value,
    ) -> Result<SetupPlan> {
        // Whatever happens, no step of an older plan can follow.
        let mut kept = self.prepared.lock().await;
        *kept = None;
        let cfg = AwsProviderConfig::from_value(provider_config)?;
        let (prepared, plan) = setup::prepare(&Self::sdk(&cfg).await, spec, &cfg).await?;
        *kept = Some(prepared);
        Ok(plan)
    }

    async fn setup_step(&self, step: &str, cancel: &CancellationToken) -> Result<SetupStepOutcome> {
        let kept = self.prepared.lock().await;
        let prepared = kept.as_ref().ok_or_else(|| {
            AwsPluginError::ConfigInvalid("ask for a setup-plan before its steps".into())
        })?;
        let (state, detail) = match prepared.step(step, cancel).await? {
            Stepped::Done => (SetupStepState::Done, None),
            Stepped::Pending(why) => (SetupStepState::Pending, Some(why)),
        };
        Ok(SetupStepOutcome::new(step, state, detail))
    }
}

/// Read one bounded UTF-8 line (`<= FRAME_MAX` payload bytes) without unbounded buffering.
async fn read_bounded_line<R: AsyncBufRead + Unpin>(reader: &mut R) -> std::io::Result<LineRead> {
    let mut buf = Vec::with_capacity(256);
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if buf.is_empty() {
                return Ok(LineRead::Eof);
            }
            return Ok(decode_utf8_line(buf));
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let chunk = &available[..pos];
            let new_len = buf.len().saturating_add(chunk.len());
            if new_len > FRAME_MAX {
                reader.consume(pos + 1);
                return Ok(LineRead::Oversized);
            }
            buf.extend_from_slice(chunk);
            reader.consume(pos + 1);
            return Ok(decode_utf8_line(buf));
        }
        let len = available.len();
        if buf.len().saturating_add(len) > FRAME_MAX {
            // Drain the remainder of the oversized line up to '\n' or EOF.
            reader.consume(len);
            drain_to_newline(reader).await?;
            return Ok(LineRead::Oversized);
        }
        buf.extend_from_slice(available);
        reader.consume(len);
    }
}

async fn drain_to_newline<R: AsyncBufRead + Unpin>(reader: &mut R) -> std::io::Result<()> {
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(());
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            reader.consume(pos + 1);
            return Ok(());
        }
        let len = available.len();
        reader.consume(len);
    }
}

fn decode_utf8_line(mut bytes: Vec<u8>) -> LineRead {
    if bytes.last() == Some(&b'\r') {
        bytes.pop();
    }
    match String::from_utf8(bytes) {
        Ok(s) => LineRead::Line(s),
        Err(_) => LineRead::InvalidUtf8,
    }
}

enum LineRead {
    Eof,
    Line(String),
    Oversized,
    InvalidUtf8,
}

async fn write_response<W: AsyncWrite + Unpin>(
    writer: &mut W,
    response: &NodeProviderResponse,
) -> std::io::Result<()> {
    let encoded = encode_rpc_line(response).unwrap_or_else(|_| {
        let fallback = NodeProviderResponse::Error {
            id: response.id(),
            code: ProviderErrorCode::Provider,
            message: "response exceeded FRAME_MAX".into(),
        };
        encode_rpc_line(&fallback).unwrap_or_else(|_| {
            r#"{"id":0,"kind":"error","code":"provider","message":"encoding error"}"#.into()
        })
    });
    writer.write_all(encoded.as_bytes()).await?;
    writer.write_all(b"\n").await?;
    writer.flush().await
}

fn error_response(id: u64, err: &AwsPluginError) -> NodeProviderResponse {
    NodeProviderResponse::Error {
        id,
        code: err.code(),
        message: err.sanitized_message(),
    }
}

async fn execute_launch(
    backend: &dyn NodeProviderBackend,
    id: u64,
    spec: &NodeLaunchSpec,
    cancel: &CancellationToken,
) -> NodeProviderResponse {
    match backend.launch(spec, cancel).await {
        Ok(LaunchOutcome::DryRun(summary)) => NodeProviderResponse::Launched {
            id,
            dry_run_summary: Some(summary),
            node: None,
        },
        Ok(LaunchOutcome::Created(node)) => NodeProviderResponse::Launched {
            id,
            dry_run_summary: None,
            node: Some(node),
        },
        Err(err) => error_response(id, &err),
    }
}

async fn execute_seal(
    backend: &dyn NodeProviderBackend,
    req: NodeProviderRequest,
) -> NodeProviderResponse {
    let id = req.id();
    let NodeProviderRequest::EnrollmentSeal {
        delivery_key,
        host_id,
        nonce,
        controller,
        node_endpoint,
        mut secret_b64,
        provider_config,
        ..
    } = req
    else {
        let other = AwsPluginError::ConfigInvalid("not an enrollment-seal request".into());
        return error_response(id, &other);
    };
    let params = EnrollmentSealParams {
        delivery_key: &delivery_key,
        host_id: &host_id,
        nonce: &nonce,
        controller: &controller,
        node_endpoint: &node_endpoint,
        secret_b64: &secret_b64,
        provider_config: &provider_config,
    };
    let outcome = backend.enrollment_seal(&params).await;
    secret_b64.zeroize();
    match outcome {
        Ok(envelope_b64) => NodeProviderResponse::Sealed { id, envelope_b64 },
        Err(err) => error_response(id, &err),
    }
}

async fn execute_setup_plan(
    backend: &dyn NodeProviderBackend,
    id: u64,
    spec: &SetupSpec,
    provider_config: &serde_json::Value,
) -> NodeProviderResponse {
    match backend.setup_plan(spec, provider_config).await {
        Ok(plan) => NodeProviderResponse::SetupPlan { id, plan },
        Err(err) => error_response(id, &err),
    }
}

async fn execute_setup_step(
    backend: &dyn NodeProviderBackend,
    id: u64,
    step: &str,
    cancel: &CancellationToken,
) -> NodeProviderResponse {
    match backend.setup_step(step, cancel).await {
        Ok(outcome) => NodeProviderResponse::SetupStep { id, outcome },
        Err(err) => error_response(id, &err),
    }
}

async fn execute_request(
    backend: Arc<dyn NodeProviderBackend>,
    req: NodeProviderRequest,
    cancel: CancellationToken,
) -> NodeProviderResponse {
    let id = req.id();
    match req {
        NodeProviderRequest::DescribeProvider { .. } => NodeProviderResponse::ProviderInfo {
            id,
            info: backend.describe_provider(),
        },
        NodeProviderRequest::EnrollmentPreflight {
            provider_config, ..
        } => match backend.enrollment_preflight(&provider_config).await {
            Ok((scope, delivery_key)) => NodeProviderResponse::Preflight {
                id,
                scope,
                delivery_key,
            },
            Err(err) => error_response(id, &err),
        },
        NodeProviderRequest::Launch { spec, .. } => {
            execute_launch(backend.as_ref(), id, &spec, &cancel).await
        }
        NodeProviderRequest::WaitRunning {
            node_id,
            timeout_seconds,
            provider_config,
            ..
        } => {
            let timeout = Duration::from_secs(u64::from(timeout_seconds));
            match backend
                .wait_running(&node_id, timeout, &provider_config, &cancel)
                .await
            {
                Ok(node) => NodeProviderResponse::Node { id, node },
                Err(err) => error_response(id, &err),
            }
        }
        NodeProviderRequest::List {
            name,
            provider_config,
            ..
        } => match backend.list(name.as_deref(), &provider_config).await {
            Ok(nodes) => NodeProviderResponse::Nodes { id, nodes },
            Err(err) => error_response(id, &err),
        },
        NodeProviderRequest::Describe {
            node_id,
            provider_config,
            ..
        } => match backend.describe(&node_id, &provider_config).await {
            Ok(node) => NodeProviderResponse::Node { id, node },
            Err(err) => error_response(id, &err),
        },
        NodeProviderRequest::FindByNonce {
            launch_nonce,
            provider_config,
            ..
        } => match backend.find_by_nonce(&launch_nonce, &provider_config).await {
            Ok(nodes) => NodeProviderResponse::Nodes { id, nodes },
            Err(err) => error_response(id, &err),
        },
        NodeProviderRequest::Terminate {
            node_id,
            provider_config,
            ..
        } => match backend.terminate(&node_id, &provider_config).await {
            Ok(()) => NodeProviderResponse::Ok { id },
            Err(err) => error_response(id, &err),
        },
        req @ NodeProviderRequest::EnrollmentSeal { .. } => {
            execute_seal(backend.as_ref(), req).await
        }
        NodeProviderRequest::SetupPlan {
            spec,
            provider_config,
            ..
        } => execute_setup_plan(backend.as_ref(), id, &spec, &provider_config).await,
        NodeProviderRequest::SetupStep { step, .. } => {
            execute_setup_step(backend.as_ref(), id, &step, &cancel).await
        }
        NodeProviderRequest::Cancel { .. } => NodeProviderResponse::Ok { id },
    }
}

const PENDING_MAX: usize = 64;

type InFlightOp = (
    CancellationToken,
    tokio::task::JoinHandle<NodeProviderResponse>,
);

struct RpcLoopState {
    last_id: u64,
    eof_seen: bool,
    pending: VecDeque<LineRead>,
}

enum LoopControl {
    Continue,
    Exit,
}

async fn poll_inflight<W: AsyncWrite + Unpin>(
    inflight: &mut Option<InFlightOp>,
    line_rx: &mut mpsc::Receiver<LineRead>,
    writer: &mut W,
    shutdown: &CancellationToken,
    state: &mut RpcLoopState,
) -> std::io::Result<LoopControl> {
    let Some((op_cancel, mut handle)) = inflight.take() else {
        return Ok(LoopControl::Continue);
    };
    let can_read = !state.eof_seen && state.pending.len() < PENDING_MAX;
    tokio::select! {
        res = &mut handle => {
            if let Ok(resp) = res {
                write_response(writer, &resp).await?;
            }
            Ok(LoopControl::Continue)
        }
        () = shutdown.cancelled() => {
            op_cancel.cancel();
            if let Ok(Ok(resp)) = tokio::time::timeout(Duration::from_secs(2), handle).await {
                write_response(writer, &resp).await?;
            }
            Ok(LoopControl::Exit)
        }
        maybe_line = line_rx.recv(), if can_read => match maybe_line {
            None | Some(LineRead::Eof) => {
                state.eof_seen = true;
                *inflight = Some((op_cancel, handle));
                Ok(LoopControl::Continue)
            }
            Some(LineRead::Line(line)) => {
                if let Some(resp) = try_handle_cancel(&line, &mut state.last_id, &op_cancel) {
                    write_response(writer, &resp).await?;
                } else {
                    state.pending.push_back(LineRead::Line(line));
                }
                *inflight = Some((op_cancel, handle));
                Ok(LoopControl::Continue)
            }
            Some(other) => {
                state.pending.push_back(other);
                *inflight = Some((op_cancel, handle));
                Ok(LoopControl::Continue)
            }
        }
    }
}

async fn write_frame_error<W: AsyncWrite + Unpin>(
    writer: &mut W,
    message: &str,
) -> std::io::Result<()> {
    write_response(
        writer,
        &NodeProviderResponse::Error {
            id: 0,
            code: ProviderErrorCode::ConfigInvalid,
            message: message.into(),
        },
    )
    .await
}

/// Run the line-delimited `node-provider/v1` JSON-RPC server loop over `reader`/`writer`.
///
/// Supports interrupting an in-flight operation (such as `wait-running`) via either
/// a `cancel` RPC line or `shutdown` cancellation (e.g. SIGINT).
///
/// # Errors
///
/// Returns `std::io::Error` if writing to `writer` or reading from `reader` fails.
pub async fn serve_rpc<R, W>(
    backend: Arc<dyn NodeProviderBackend>,
    mut reader: R,
    mut writer: W,
    shutdown: CancellationToken,
) -> std::io::Result<()>
where
    R: AsyncBufRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin,
{
    let (line_tx, mut line_rx) = mpsc::channel::<LineRead>(4);
    let reader_task = tokio::spawn(async move {
        loop {
            match read_bounded_line(&mut reader).await {
                Ok(LineRead::Eof) => {
                    let _ = line_tx.send(LineRead::Eof).await;
                    break;
                }
                Ok(item) => {
                    if line_tx.send(item).await.is_err() {
                        break;
                    }
                }
                Err(err) => {
                    tracing::error!(error = %err, "stdin read failed");
                    break;
                }
            }
        }
    });

    let mut state = RpcLoopState {
        last_id: 0,
        eof_seen: false,
        pending: VecDeque::new(),
    };
    let mut inflight: Option<InFlightOp> = None;

    loop {
        if inflight.is_some() {
            if matches!(
                poll_inflight(
                    &mut inflight,
                    &mut line_rx,
                    &mut writer,
                    &shutdown,
                    &mut state
                )
                .await?,
                LoopControl::Exit
            ) {
                break;
            }
            continue;
        }

        let item = if let Some(queued) = state.pending.pop_front() {
            Some(queued)
        } else if state.eof_seen {
            break;
        } else {
            tokio::select! {
                () = shutdown.cancelled() => break,
                item = line_rx.recv() => item,
            }
        };
        match item {
            None | Some(LineRead::Eof) => break,
            Some(LineRead::Oversized) => {
                write_frame_error(&mut writer, "request line exceeds FRAME_MAX (65536 bytes)")
                    .await?;
            }
            Some(LineRead::InvalidUtf8) => {
                write_frame_error(&mut writer, "request line is not valid UTF-8").await?;
            }
            Some(LineRead::Line(line)) if line.trim().is_empty() => {}
            Some(LineRead::Line(mut line)) => {
                let parsed = parse_and_check_request(&line, &mut state.last_id);
                line.zeroize();
                match parsed {
                    Ok(NodeProviderRequest::Cancel { id, .. }) => {
                        write_response(&mut writer, &NodeProviderResponse::Ok { id }).await?;
                    }
                    Ok(req) => {
                        let op_cancel = shutdown.child_token();
                        let b = Arc::clone(&backend);
                        let c = op_cancel.clone();
                        let handle = tokio::spawn(async move { execute_request(b, req, c).await });
                        inflight = Some((op_cancel, handle));
                    }
                    Err(resp) => write_response(&mut writer, &resp).await?,
                }
            }
        }
    }

    reader_task.abort();
    Ok(())
}

fn try_handle_cancel(
    line: &str,
    last_id: &mut u64,
    op_cancel: &CancellationToken,
) -> Option<NodeProviderResponse> {
    let Ok(NodeProviderRequest::Cancel { .. }) = decode_rpc_line(line) else {
        return None;
    };
    match parse_and_check_request(line, last_id) {
        Ok(NodeProviderRequest::Cancel { id, .. }) => {
            op_cancel.cancel();
            Some(NodeProviderResponse::Ok { id })
        }
        Err(resp) => Some(*resp),
        Ok(_) => None,
    }
}

fn parse_and_check_request(
    line: &str,
    last_id: &mut u64,
) -> std::result::Result<NodeProviderRequest, Box<NodeProviderResponse>> {
    let req: NodeProviderRequest = decode_rpc_line(line).map_err(|e| {
        Box::new(NodeProviderResponse::Error {
            id: 0,
            code: ProviderErrorCode::ConfigInvalid,
            message: e.to_string(),
        })
    })?;
    if let Err(e) = req.validate() {
        return Err(Box::new(NodeProviderResponse::Error {
            id: req.id(),
            code: ProviderErrorCode::ConfigInvalid,
            message: e.to_string(),
        }));
    }
    if req.id() <= *last_id {
        return Err(Box::new(NodeProviderResponse::Error {
            id: req.id(),
            code: ProviderErrorCode::ConfigInvalid,
            message: "request id must be strictly monotonic".into(),
        }));
    }
    *last_id = req.id();
    Ok(req)
}

#[cfg(test)]
#[allow(clippy::too_many_lines)]
mod tests {
    use super::*;
    use kleya_core::model::market::MarketKind;
    use node_core::ProviderNodeState;
    use serde_json::json;
    use tokio::io::BufReader;

    struct FakeBackend {
        wait_delay: Duration,
    }

    impl FakeBackend {
        fn sample_node(id: &str, state: ProviderNodeState) -> ProviderNode {
            ProviderNode {
                provider: "aws".into(),
                scope: "123456789012/eu-west-1".into(),
                node_id: ProviderNodeId::new(id).unwrap(),
                name: Some("devbox".into()),
                state,
                managed: true,
                summary: Some("m8g.xlarge".into()),
            }
        }
    }

    #[async_trait]
    impl NodeProviderBackend for FakeBackend {
        fn describe_provider(&self) -> NodeProviderInfo {
            NodeProviderInfo {
                provider: "aws".into(),
                protocol: NODE_PROVIDER_PROTOCOL.into(),
                version: "0.1.0-test".into(),
                node_kinds: vec![NodeKind::AwsEc2],
                enrollment_modes: vec![Enrollment::Secret, Enrollment::Fingerprint],
            }
        }

        async fn enrollment_preflight(&self, _: &serde_json::Value) -> Result<(String, String)> {
            Ok((
                "123456789012/eu-west-1".into(),
                "arn:aws:kms:eu-west-1:123456789012:key/test".into(),
            ))
        }

        async fn launch(
            &self,
            spec: &NodeLaunchSpec,
            _: &CancellationToken,
        ) -> Result<LaunchOutcome> {
            if spec.dry_run {
                Ok(LaunchOutcome::DryRun(format!("dry-run {}", spec.name)))
            } else {
                Ok(LaunchOutcome::Created(Self::sample_node(
                    "i-0123456789abcdef0",
                    ProviderNodeState::Pending,
                )))
            }
        }

        async fn wait_running(
            &self,
            node_id: &ProviderNodeId,
            _: Duration,
            _: &serde_json::Value,
            cancel: &CancellationToken,
        ) -> Result<ProviderNode> {
            tokio::select! {
                () = cancel.cancelled() => Err(AwsPluginError::Cancelled("cancelled".into())),
                () = tokio::time::sleep(self.wait_delay) => {
                    Ok(Self::sample_node(node_id.as_str(), ProviderNodeState::Running))
                }
            }
        }

        async fn list(&self, _: Option<&str>, _: &serde_json::Value) -> Result<Vec<ProviderNode>> {
            Ok(vec![Self::sample_node(
                "i-0123456789abcdef0",
                ProviderNodeState::Running,
            )])
        }

        async fn describe(
            &self,
            node_id: &ProviderNodeId,
            _: &serde_json::Value,
        ) -> Result<ProviderNode> {
            Ok(Self::sample_node(
                node_id.as_str(),
                ProviderNodeState::Running,
            ))
        }

        async fn find_by_nonce(&self, _: &str, _: &serde_json::Value) -> Result<Vec<ProviderNode>> {
            Ok(vec![Self::sample_node(
                "i-0123456789abcdef0",
                ProviderNodeState::Running,
            )])
        }

        async fn terminate(&self, _: &ProviderNodeId, _: &serde_json::Value) -> Result<()> {
            Ok(())
        }

        async fn enrollment_seal(&self, _: &EnrollmentSealParams<'_>) -> Result<String> {
            Ok("c2VhbGVk".into())
        }

        async fn setup_plan(&self, _: &SetupSpec, _: &serde_json::Value) -> Result<SetupPlan> {
            Ok(SetupPlan {
                scope: "123456789012/eu-west-1".into(),
                caller: "arn:aws:iam::123456789012:user/test".into(),
                steps: Vec::new(),
                next: Vec::new(),
            })
        }

        async fn setup_step(&self, step: &str, _: &CancellationToken) -> Result<SetupStepOutcome> {
            Ok(SetupStepOutcome::new(step, SetupStepState::Done, None))
        }
    }

    #[tokio::test]
    async fn full_rpc_method_matrix_roundtrips() {
        let hex64 = "a".repeat(64);
        let secret_b64 = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
        let reqs = vec![
            NodeProviderRequest::DescribeProvider {
                id: 1,
                protocol: NODE_PROVIDER_PROTOCOL.into(),
            },
            NodeProviderRequest::EnrollmentPreflight {
                id: 2,
                protocol: NODE_PROVIDER_PROTOCOL.into(),
                provider_config: json!({}),
            },
            NodeProviderRequest::Launch {
                id: 3,
                protocol: NODE_PROVIDER_PROTOCOL.into(),
                spec: NodeLaunchSpec {
                    name: "devbox".into(),
                    launch_nonce: hex64.clone(),
                    controller: hex64.clone(),
                    enrollment: Enrollment::Fingerprint,
                    delivery_key: None,
                    instance_type: None,
                    market: Some(MarketKind::Spot),
                    disk_gib: None,
                    enabled_capabilities: vec!["nodes".into()],
                    release_artifacts: Vec::new(),
                    dry_run: true,
                    provider_config: json!({}),
                },
            },
            NodeProviderRequest::Launch {
                id: 4,
                protocol: NODE_PROVIDER_PROTOCOL.into(),
                spec: NodeLaunchSpec {
                    name: "devbox".into(),
                    launch_nonce: hex64.clone(),
                    controller: hex64.clone(),
                    enrollment: Enrollment::Fingerprint,
                    delivery_key: None,
                    instance_type: None,
                    market: Some(MarketKind::Spot),
                    disk_gib: None,
                    enabled_capabilities: vec!["nodes".into()],
                    release_artifacts: Vec::new(),
                    dry_run: false,
                    provider_config: json!({}),
                },
            },
            NodeProviderRequest::WaitRunning {
                id: 5,
                protocol: NODE_PROVIDER_PROTOCOL.into(),
                node_id: ProviderNodeId::new("i-0123456789abcdef0").unwrap(),
                timeout_seconds: 60,
                provider_config: json!({}),
            },
            NodeProviderRequest::List {
                id: 6,
                protocol: NODE_PROVIDER_PROTOCOL.into(),
                name: None,
                provider_config: json!({}),
            },
            NodeProviderRequest::Describe {
                id: 7,
                protocol: NODE_PROVIDER_PROTOCOL.into(),
                node_id: ProviderNodeId::new("i-0123456789abcdef0").unwrap(),
                provider_config: json!({}),
            },
            NodeProviderRequest::FindByNonce {
                id: 8,
                protocol: NODE_PROVIDER_PROTOCOL.into(),
                launch_nonce: hex64.clone(),
                provider_config: json!({}),
            },
            NodeProviderRequest::EnrollmentSeal {
                id: 9,
                protocol: NODE_PROVIDER_PROTOCOL.into(),
                delivery_key: "arn:aws:kms:eu-west-1:123456789012:key/test".into(),
                host_id: ProviderNodeId::new("i-0123456789abcdef0").unwrap(),
                nonce: hex64.clone(),
                controller: hex64.clone(),
                node_endpoint: hex64,
                secret_b64: secret_b64.into(),
                provider_config: json!({}),
            },
            NodeProviderRequest::Terminate {
                id: 10,
                protocol: NODE_PROVIDER_PROTOCOL.into(),
                node_id: ProviderNodeId::new("i-0123456789abcdef0").unwrap(),
                provider_config: json!({}),
            },
            NodeProviderRequest::SetupPlan {
                id: 11,
                protocol: NODE_PROVIDER_PROTOCOL.into(),
                spec: SetupSpec::setup(None, Vec::new()),
                provider_config: json!({}),
            },
            NodeProviderRequest::SetupStep {
                id: 12,
                protocol: NODE_PROVIDER_PROTOCOL.into(),
                step: "node-role".into(),
            },
        ];

        let mut input = String::new();
        for r in &reqs {
            input.push_str(&encode_rpc_line(r).unwrap());
            input.push('\n');
        }

        let mut output = Vec::new();
        let backend = Arc::new(FakeBackend {
            wait_delay: Duration::from_millis(5),
        });
        serve_rpc(
            backend,
            BufReader::new(std::io::Cursor::new(input.into_bytes())),
            &mut output,
            CancellationToken::new(),
        )
        .await
        .unwrap();

        let text = String::from_utf8(output).unwrap();
        let responses: Vec<NodeProviderResponse> =
            text.lines().map(|l| decode_rpc_line(l).unwrap()).collect();
        assert_eq!(responses.len(), 12);
        assert!(matches!(
            responses[0],
            NodeProviderResponse::ProviderInfo { id: 1, .. }
        ));
        assert!(matches!(
            responses[1],
            NodeProviderResponse::Preflight { id: 2, .. }
        ));
        assert!(matches!(
            responses[2],
            NodeProviderResponse::Launched {
                id: 3,
                dry_run_summary: Some(_),
                node: None
            }
        ));
        assert!(matches!(
            responses[3],
            NodeProviderResponse::Launched {
                id: 4,
                dry_run_summary: None,
                node: Some(_)
            }
        ));
        assert!(matches!(
            responses[4],
            NodeProviderResponse::Node { id: 5, .. }
        ));
        assert!(matches!(
            responses[5],
            NodeProviderResponse::Nodes { id: 6, .. }
        ));
        assert!(matches!(
            responses[6],
            NodeProviderResponse::Node { id: 7, .. }
        ));
        assert!(matches!(
            responses[7],
            NodeProviderResponse::Nodes { id: 8, .. }
        ));
        assert!(matches!(
            responses[8],
            NodeProviderResponse::Sealed { id: 9, .. }
        ));
        assert!(matches!(responses[9], NodeProviderResponse::Ok { id: 10 }));
        assert!(matches!(
            responses[10],
            NodeProviderResponse::SetupPlan { id: 11, .. }
        ));
        assert!(matches!(
            &responses[11],
            NodeProviderResponse::SetupStep { id: 12, outcome } if outcome.id == "node-role"
        ));
    }

    #[tokio::test]
    async fn cancel_aborts_inflight_wait_running_promptly() {
        let (mut tx, rx) = tokio::io::duplex(4096);
        let (out_tx, out_rx) = tokio::io::duplex(4096);

        let backend = Arc::new(FakeBackend {
            wait_delay: Duration::from_secs(30),
        });
        let server = tokio::spawn(async move {
            serve_rpc(
                backend,
                BufReader::new(rx),
                out_tx,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        });

        let wait_req = encode_rpc_line(&NodeProviderRequest::WaitRunning {
            id: 1,
            protocol: NODE_PROVIDER_PROTOCOL.into(),
            node_id: ProviderNodeId::new("i-0123456789abcdef0").unwrap(),
            timeout_seconds: 60,
            provider_config: json!({}),
        })
        .unwrap();
        tx.write_all(format!("{wait_req}\n").as_bytes())
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;

        let cancel_req = encode_rpc_line(&NodeProviderRequest::Cancel {
            id: 2,
            protocol: NODE_PROVIDER_PROTOCOL.into(),
        })
        .unwrap();
        tx.write_all(format!("{cancel_req}\n").as_bytes())
            .await
            .unwrap();
        drop(tx);

        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .expect("server must finish promptly after cancel")
            .unwrap();

        let mut reader = BufReader::new(out_rx);
        let mut lines = Vec::new();
        loop {
            let mut s = String::new();
            if reader.read_line(&mut s).await.unwrap() == 0 {
                break;
            }
            lines.push(decode_rpc_line::<NodeProviderResponse>(&s).unwrap());
        }
        assert_eq!(lines.len(), 2);
        assert!(lines
            .iter()
            .any(|r| matches!(r, NodeProviderResponse::Ok { id: 2 })));
        assert!(lines.iter().any(|r| matches!(
            r,
            NodeProviderResponse::Error {
                id: 1,
                code: ProviderErrorCode::Cancelled,
                ..
            }
        )));
    }

    #[tokio::test]
    async fn rejects_oversized_frames_and_non_monotonic_ids() {
        let oversized = format!("{}\n", "x".repeat(FRAME_MAX + 10));
        let req1 = encode_rpc_line(&NodeProviderRequest::DescribeProvider {
            id: 5,
            protocol: NODE_PROVIDER_PROTOCOL.into(),
        })
        .unwrap();
        let req2 = encode_rpc_line(&NodeProviderRequest::DescribeProvider {
            id: 5,
            protocol: NODE_PROVIDER_PROTOCOL.into(),
        })
        .unwrap();
        let input = format!("{oversized}{req1}\n{req2}\n");

        let mut output = Vec::new();
        let backend = Arc::new(FakeBackend {
            wait_delay: Duration::from_millis(1),
        });
        serve_rpc(
            backend,
            BufReader::new(std::io::Cursor::new(input.into_bytes())),
            &mut output,
            CancellationToken::new(),
        )
        .await
        .unwrap();

        let text = String::from_utf8(output).unwrap();
        let responses: Vec<NodeProviderResponse> =
            text.lines().map(|l| decode_rpc_line(l).unwrap()).collect();
        assert_eq!(responses.len(), 3);
        assert!(matches!(
            responses[0],
            NodeProviderResponse::Error {
                id: 0,
                code: ProviderErrorCode::ConfigInvalid,
                ..
            }
        ));
        assert!(matches!(
            responses[1],
            NodeProviderResponse::ProviderInfo { id: 5, .. }
        ));
        assert!(matches!(
            responses[2],
            NodeProviderResponse::Error {
                id: 5,
                code: ProviderErrorCode::ConfigInvalid,
                ..
            }
        ));
    }
}
