//! Trusted `bin_dir` plugin discovery and `node-provider/v1` stdio JSON-RPC client.

use crate::{
    backend::terminate_command,
    bus::{invalid_reply, resolve_bin_dir},
    caller::Kleya,
    config_loader::shown_file,
    output, update,
};
use kleya_core::{
    model::instance::InstanceId,
    remote::{Enrollment, FRAME_MAX},
    Error, ParsedConfig, PluginName, ProviderOverrides, Result,
};
use kleya_ipc::{verify_trusted_bin_dir, verify_trusted_executable};
use node_core::{
    decode_rpc_line, encode_rpc_line, BackendName, NodeLaunchSpec, NodeProviderInfo,
    NodeProviderRequest, NodeProviderResponse, ProviderErrorCode, ProviderNode, ProviderNodeId,
    SetupPlan, SetupSpec, SetupStepOutcome, UnreadBackend, NODE_PROVIDER_PROTOCOL,
};
use rustix::process::{kill_process_group, Pid, Signal};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
};
use tokio_util::sync::CancellationToken;

const CANCEL_SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

/// Discover all trusted `kleya-node-<provider>` compute provider plugins in `bin_dir`.
pub fn discover_node_providers(bin_dir: &Path) -> Result<Vec<(PluginName, PathBuf)>> {
    if !bin_dir.exists() {
        return Ok(Vec::new());
    }
    verify_trusted_bin_dir(bin_dir)?;
    let mut found = Vec::new();
    for entry in fs::read_dir(bin_dir)? {
        let entry = entry?;
        let file_name = entry.file_name();
        let Some(name_str) = file_name.to_str() else {
            continue;
        };
        let Some(slug) = name_str.strip_prefix("kleya-node-") else {
            continue;
        };
        let Ok(plugin) = PluginName::new(slug) else {
            continue;
        };
        if let Ok(verified) = verify_trusted_executable(bin_dir, name_str) {
            found.push((plugin, verified));
        }
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(found)
}

/// Resolve and trust-verify `kleya-node-<provider>` inside `capabilities.bin_dir`.
pub fn resolve_node_provider_binary(cfg: &ParsedConfig, provider: &PluginName) -> Result<PathBuf> {
    let bin_dir = resolve_bin_dir(cfg)?;
    verify_trusted_bin_dir(&bin_dir)?;
    let bin_name = format!("kleya-node-{provider}");
    let path = bin_dir.join(&bin_name);
    if !path.exists() {
        return Err(Error::ConfigInvalid {
            reason: format!(
                "compute provider plugin '{bin_name}' is not installed in {}; \
                 run: {Kleya} node provider enable {provider}",
                bin_dir.display()
            ),
        });
    }
    verify_trusted_executable(&bin_dir, &bin_name)
}

/// Discover and trust-verify an optional `kleya-auth-<name>` session auth plugin in `bin_dir`.
pub fn discover_auth_plugin(bin_dir: &Path, name: &str) -> Result<Option<PathBuf>> {
    if !bin_dir.exists() {
        return Ok(None);
    }
    let slug = PluginName::new(name)?;
    verify_trusted_bin_dir(bin_dir)?;
    let bin_name = format!("kleya-auth-{slug}");
    let path = bin_dir.join(&bin_name);
    if !path.exists() {
        return Ok(None);
    }
    verify_trusted_executable(bin_dir, &bin_name).map(Some)
}

/// Resolve the active compute provider name from `--provider` / `KLEYA_PROVIDER` or config.
pub fn resolve_active_provider(
    cli_provider: Option<&str>,
    cfg: &ParsedConfig,
) -> Result<PluginName> {
    if let Some(raw) = cli_provider {
        return PluginName::new(raw);
    }
    cfg.default_provider
        .clone()
        .ok_or_else(|| Error::ConfigInvalid {
            reason: format!(
                "no compute provider selected; pass --provider <name> or set default_provider \
                 (e.g. default_provider = \"aws\") in {}",
                shown_file(cfg)
            ),
        })
}

/// Build the provider configuration JSON object forwarded to `kleya-node-<provider>`, with the
/// `--region` and `--profile` of this command.
#[must_use]
pub fn build_provider_config(cfg: &ParsedConfig, provider: &PluginName) -> serde_json::Value {
    let mut obj = cfg.providers.get(provider).cloned().unwrap_or_default();
    let ProviderOverrides { region, profile } = &cfg.provider_overrides;
    for (key, value) in [("region", region), ("profile", profile)] {
        if let Some(value) = value {
            obj.insert(key.into(), serde_json::Value::String(value.clone()));
        }
    }
    serde_json::Value::Object(obj)
}

/// What the plugin has settled and verified for a launch.
#[derive(Debug)]
pub struct Preflight {
    pub backend: BackendName,
    pub enrollment: Enrollment,
    pub delivery_key: Option<String>,
}

/// The Nodes of a provider, and the backends whose Nodes are missing among them.
#[derive(Debug)]
pub struct Listed {
    pub nodes: Vec<ProviderNode>,
    pub unread: Vec<UnreadBackend>,
}

/// What a provider says about the ID of a Node.
#[derive(Debug)]
pub enum Described {
    /// The Node, or another one: the caller compares the ID.
    Node(ProviderNode),
    /// There is none with this ID, as far as the provider can tell.
    Absent(Absence),
}

/// The answer that no Node has an ID.
#[derive(Debug)]
pub struct Absence {
    pub(crate) message: String,
    /// Name of the provider.
    pub(crate) region: String,
    /// The account and region that the provider has verified and asked, if it names them.
    pub(crate) scope: Option<String>,
}

impl Absence {
    /// The error of a command that needs the Node.
    pub(crate) fn into_error(self) -> Error {
        Error::InstanceNotFound {
            name: self.message,
            region: self.region,
        }
    }
}

/// Long-lived per-invocation stdio JSON-RPC client for one `kleya-node-<provider>` plugin.
pub struct NodeProviderClient {
    provider: PluginName,
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
    /// Why the call that was interrupted last had failed, if the plugin still said so.
    last_words: Option<String>,
}

impl NodeProviderClient {
    /// Spawn a verified `kleya-node-<provider>` executable for this command invocation.
    pub fn spawn(provider: PluginName, binary: &Path) -> Result<Self> {
        let mut cmd = Command::new(binary);
        cmd.process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);
        let mut child = cmd.spawn().map_err(|e| {
            Error::Io(std::io::Error::other(format!(
                "failed to spawn compute provider plugin {}: {e}",
                binary.display()
            )))
        })?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| Error::Io(std::io::Error::other("provider plugin stdin unavailable")))?;
        let stdout = child.stdout.take().ok_or_else(|| {
            Error::Io(std::io::Error::other("provider plugin stdout unavailable"))
        })?;
        Ok(Self {
            provider,
            child,
            stdin: Some(stdin),
            stdout: BufReader::new(stdout),
            next_id: 1,
            last_words: None,
        })
    }

    /// Name of the provider.
    pub(crate) fn provider(&self) -> &str {
        self.provider.as_str()
    }

    /// A reply that cannot be read, and the likely cause.
    fn invalid_response(&self) -> Error {
        let sender = format!("compute provider plugin kleya-node-{}", self.provider);
        let what = "NodeProviderResponse, so it is probably of another version than this kleya";
        invalid_reply(&sender, &format!("{what}. {}", self.fitting_versions()))
    }

    /// The plugin settled for something else than it was asked for, or than it says it has.
    pub(crate) fn contradiction(&self) -> Error {
        let provider = &self.provider;
        Error::Io(std::io::Error::other(format!(
            "compute provider plugin kleya-node-{provider} chose another backend or enrollment \
             mode than it was asked for or offers, and nothing was launched"
        )))
    }

    /// The plugin did not keep to `dry_run`. Nothing on this host knows the Node.
    fn started_by_dry_run(&self, node: &ProviderNode) -> Error {
        let (provider, id) = (self.provider(), &node.node_id);
        Error::Io(std::io::Error::other(format!(
            "compute provider plugin kleya-node-{provider} was asked for a plan only and started \
             the Node {id}. It may cost money. To end it, run: {}",
            terminate_command(id, provider)
        )))
    }

    /// Whether `kleya update` also replaces this plugin.
    fn is_published(&self) -> bool {
        update::release::published(&format!("kleya-node-{}", self.provider)).is_some()
    }

    /// What to do if a reply cannot be read. The plugin can be older, and not know backends, or
    /// later, with a state or a field that this kleya does not know.
    fn fitting_versions(&self) -> &'static str {
        if self.is_published() {
            "Run: kleya update. It replaces the plugin too. If you built kleya yourself, build the \
             plugin from the same commit"
        } else {
            "Run: kleya update. Kleya does not publish this plugin: if that does not help, get a \
             version of it that lists its backends in node-provider/v1"
        }
    }

    /// How to get a plugin that can read the requests of this kleya.
    fn matching_version(&self) -> String {
        let provider = &self.provider;
        if !self.is_published() {
            return "Kleya does not publish this plugin: get a version of it that lists its \
                    backends in node-provider/v1"
                .into();
        }
        format!(
            "Run: {Kleya} node provider update {provider}. If you built kleya yourself, build the \
             plugin from the same commit"
        )
    }

    /// What a plugin says about a request that it could not read, and the likely cause.
    fn unread_request(&self, req: &NodeProviderRequest, message: &str) -> String {
        let provider = &self.provider;
        let optional = match req {
            NodeProviderRequest::SetupPlan { .. } => " It may also have no setup at all.",
            _ => "",
        };
        format!(
            "kleya-node-{provider} could not read the request, so it is probably of another \
             version than this kleya.{optional} {}. The plugin says: {message}",
            self.matching_version()
        )
    }

    fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        assert!(id >= 1);
        id
    }

    /// Send one `node-provider/v1` request and await the correlated response,
    /// sending `Cancel` before EOF teardown if `cancel` fires mid-call.
    pub async fn call(
        &mut self,
        req: &NodeProviderRequest,
        cancel: &CancellationToken,
    ) -> Result<NodeProviderResponse> {
        match self.exchange(req, cancel).await? {
            NodeProviderResponse::Error {
                id, code, message, ..
            } => Err(self.refusal(req, id, code, message)),
            answer => Ok(answer),
        }
    }

    /// The error of a command whose request the plugin has refused in its answer `id`.
    fn refusal(
        &self,
        req: &NodeProviderRequest,
        id: u64,
        code: ProviderErrorCode,
        message: String,
    ) -> Error {
        let message = if id == 0 && code == ProviderErrorCode::ConfigInvalid {
            self.unread_request(req, &message)
        } else {
            message
        };
        map_provider_error(self.provider.as_str(), code, message)
    }

    /// [`Self::call`] that also returns the error of the plugin as it is.
    async fn exchange(
        &mut self,
        req: &NodeProviderRequest,
        cancel: &CancellationToken,
    ) -> Result<NodeProviderResponse> {
        req.validate()?;
        let line = encode_rpc_line(req)?;
        let expected_id = req.id();
        let stdin = self.stdin.as_mut().ok_or_else(|| {
            Error::Io(std::io::Error::other(
                "provider plugin stdin already closed",
            ))
        })?;
        stdin.write_all(line.as_bytes()).await?;
        stdin.write_all(b"\n").await?;
        stdin.flush().await?;

        let maybe_line = {
            let read_fut = read_bounded_line(&mut self.stdout);
            tokio::pin!(read_fut);
            tokio::select! {
                biased;
                () = cancel.cancelled() => None,
                res = &mut read_fut => Some(res?),
            }
        };
        let Some(raw_line) = maybe_line else {
            self.last_words = self.send_cancel_and_teardown(expected_id).await;
            return Err(Error::UserAborted);
        };
        let resp: NodeProviderResponse = decode_rpc_line(&raw_line)
            .and_then(|resp: NodeProviderResponse| resp.validate().map(|()| resp))
            .map_err(|_| self.invalid_response())?;
        if resp.id() != expected_id && resp.id() != 0 {
            return Err(Error::Io(std::io::Error::other(format!(
                "provider '{}' returned mismatched RPC id {} (expected {expected_id})",
                self.provider,
                resp.id()
            ))));
        }
        Ok(resp)
    }

    /// Send `Cancel`, close stdin, and wait briefly for graceful plugin exit.
    ///
    /// Returns what the plugin says in this time about the failure of the request `asked`.
    async fn send_cancel_and_teardown(&mut self, asked: u64) -> Option<String> {
        let cancel_id = self.alloc_id();
        let cancel_req = NodeProviderRequest::Cancel {
            id: cancel_id,
            protocol: NODE_PROVIDER_PROTOCOL.into(),
        };
        if let (Some(stdin), Ok(line)) = (self.stdin.as_mut(), encode_rpc_line(&cancel_req)) {
            let _ = stdin.write_all(line.as_bytes()).await;
            let _ = stdin.write_all(b"\n").await;
            let _ = stdin.flush().await;
        }
        self.stdin = None;
        let mut said = None;
        let _ = tokio::time::timeout(CANCEL_SHUTDOWN_GRACE, async {
            said = failure_of(&mut self.stdout, asked).await;
            let _ = self.child.wait().await;
        })
        .await;
        self.kill_group();
        let _ = self.child.kill().await;
        said
    }

    fn kill_group(&self) {
        if let Some(pid) = self
            .child
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .and_then(Pid::from_raw)
        {
            let _ = kill_process_group(pid, Signal::KILL);
        }
    }

    /// Close stdin cleanly and await plugin exit.
    pub async fn shutdown(mut self) -> Result<()> {
        self.stdin = None;
        let _ = tokio::time::timeout(CANCEL_SHUTDOWN_GRACE, self.child.wait()).await;
        self.kill_group();
        let _ = self.child.kill().await;
        Ok(())
    }

    pub async fn describe_provider(
        &mut self,
        cancel: &CancellationToken,
    ) -> Result<NodeProviderInfo> {
        let id = self.alloc_id();
        let req = NodeProviderRequest::DescribeProvider {
            id,
            protocol: NODE_PROVIDER_PROTOCOL.into(),
        };
        match self.call(&req, cancel).await? {
            NodeProviderResponse::ProviderInfo { info, .. } => Ok(info),
            _ => Err(Error::Io(std::io::Error::other(
                "unexpected provider response to describe-provider",
            ))),
        }
    }

    pub async fn enrollment_preflight(
        &mut self,
        backend: Option<BackendName>,
        enrollment: Option<Enrollment>,
        provider_config: serde_json::Value,
        cancel: &CancellationToken,
    ) -> Result<Preflight> {
        let id = self.alloc_id();
        let req = NodeProviderRequest::EnrollmentPreflight {
            id,
            protocol: NODE_PROVIDER_PROTOCOL.into(),
            backend,
            enrollment,
            provider_config,
        };
        match self.call(&req, cancel).await? {
            NodeProviderResponse::Preflight {
                backend,
                enrollment,
                delivery_key,
                ..
            } => Ok(Preflight {
                backend,
                enrollment,
                delivery_key,
            }),
            _ => Err(Error::Io(std::io::Error::other(
                "unexpected provider response to enrollment-preflight",
            ))),
        }
    }

    pub async fn launch(
        &mut self,
        spec: NodeLaunchSpec,
        cancel: &CancellationToken,
    ) -> Result<(Option<String>, Option<ProviderNode>)> {
        let id = self.alloc_id();
        let dry_run = spec.dry_run;
        let req = NodeProviderRequest::Launch {
            id,
            protocol: NODE_PROVIDER_PROTOCOL.into(),
            spec,
        };
        let launched = match self.call(&req, cancel).await {
            Ok(NodeProviderResponse::Launched {
                node: Some(node), ..
            }) if dry_run => Err(self.started_by_dry_run(&node)),
            Ok(NodeProviderResponse::Launched {
                dry_run_summary,
                node,
                ..
            }) if dry_run || node.is_some() => Ok((dry_run_summary, node)),
            Ok(_) => Err(Error::Io(std::io::Error::other(
                "unexpected provider response to launch",
            ))),
            Err(e) => Err(e),
        };
        let provider = self.provider();
        launched.map_err(|e| {
            let outcome = format!(
                "a Node may have been launched all the same: look for it with \
                 `{Kleya} list --provider {provider}`, and terminate it if it is not wanted"
            );
            if dry_run {
                e
            } else {
                unsettled(e, &outcome)
            }
        })
    }

    pub async fn wait_running(
        &mut self,
        node_id: ProviderNodeId,
        timeout_seconds: u32,
        provider_config: serde_json::Value,
        cancel: &CancellationToken,
    ) -> Result<ProviderNode> {
        let id = self.alloc_id();
        let req = NodeProviderRequest::WaitRunning {
            id,
            protocol: NODE_PROVIDER_PROTOCOL.into(),
            node_id: node_id.clone(),
            timeout_seconds,
            provider_config,
        };
        match self.call(&req, cancel).await {
            Ok(NodeProviderResponse::Node { node, .. }) if node.node_id == node_id => Ok(node),
            Ok(_) => Err(Error::Io(std::io::Error::other(
                "unexpected provider response to wait-running",
            ))),
            Err(Error::UserAborted) => Err(InstanceId::new(node_id.as_str()).map_or_else(
                |_| Error::NodeWaitCancelled {
                    node: node_id.as_str().to_owned(),
                },
                |instance| Error::Cancelled { instance },
            )),
            Err(Error::PluginFailed { ref code, .. }) if code == "timeout" => {
                Err(InstanceId::new(node_id.as_str()).map_or_else(
                    |_| Error::NodeWaitTimeout {
                        node: node_id.as_str().to_owned(),
                        elapsed_seconds: timeout_seconds,
                    },
                    |instance| Error::LaunchWaitTimeout {
                        instance,
                        elapsed_seconds: timeout_seconds,
                    },
                ))
            }
            Err(e) => Err(e),
        }
    }

    pub async fn list(
        &mut self,
        name: Option<String>,
        provider_config: serde_json::Value,
        cancel: &CancellationToken,
    ) -> Result<Listed> {
        let id = self.alloc_id();
        let req = NodeProviderRequest::List {
            id,
            protocol: NODE_PROVIDER_PROTOCOL.into(),
            name,
            provider_config,
        };
        match self.call(&req, cancel).await? {
            NodeProviderResponse::Nodes { nodes, unread, .. } => Ok(Listed { nodes, unread }),
            _ => Err(Error::Io(std::io::Error::other(
                "unexpected provider response to list",
            ))),
        }
    }

    /// Ask for the Node with an ID. That there is none is an answer and no error.
    pub async fn describe(
        &mut self,
        node_id: ProviderNodeId,
        provider_config: serde_json::Value,
        cancel: &CancellationToken,
    ) -> Result<Described> {
        let asked = self.alloc_id();
        let req = NodeProviderRequest::Describe {
            id: asked,
            protocol: NODE_PROVIDER_PROTOCOL.into(),
            node_id,
            provider_config,
        };
        match self.exchange(&req, cancel).await? {
            NodeProviderResponse::Node { node, .. } => Ok(Described::Node(node)),
            NodeProviderResponse::Error {
                id,
                code: ProviderErrorCode::NotFound,
                message,
                scope,
            } => Ok(Described::Absent(Absence {
                message,
                region: self.provider.as_str().to_owned(),
                // An answer to no request in particular proves nothing about this one.
                scope: scope.filter(|_| id == asked),
            })),
            NodeProviderResponse::Error {
                id, code, message, ..
            } => Err(self.refusal(&req, id, code, message)),
            _ => Err(Error::Io(std::io::Error::other(
                "unexpected provider response to describe",
            ))),
        }
    }

    pub async fn find_by_nonce(
        &mut self,
        launch_nonce: String,
        provider_config: serde_json::Value,
        cancel: &CancellationToken,
    ) -> Result<Listed> {
        let id = self.alloc_id();
        let req = NodeProviderRequest::FindByNonce {
            id,
            protocol: NODE_PROVIDER_PROTOCOL.into(),
            launch_nonce,
            provider_config,
        };
        match self.call(&req, cancel).await? {
            NodeProviderResponse::Nodes { nodes, unread, .. } => Ok(Listed { nodes, unread }),
            _ => Err(Error::Io(std::io::Error::other(
                "unexpected provider response to find-by-nonce",
            ))),
        }
    }

    pub async fn terminate(
        &mut self,
        node_id: ProviderNodeId,
        provider_config: serde_json::Value,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let id = self.alloc_id();
        let req = NodeProviderRequest::Terminate {
            id,
            protocol: NODE_PROVIDER_PROTOCOL.into(),
            node_id,
            provider_config,
        };
        let terminated = match self.call(&req, cancel).await {
            Ok(NodeProviderResponse::Ok { .. }) => Ok(()),
            Ok(_) => Err(Error::Io(std::io::Error::other(
                "unexpected provider response to terminate",
            ))),
            Err(e) => Err(e),
        };
        let provider = self.provider();
        terminated.map_err(|e| {
            let outcome = format!(
                "the Node may be gone all the same: look for it with \
                 `{Kleya} list --provider {provider}`, and repeat the command if it is still there"
            );
            unsettled(e, &outcome)
        })
    }

    /// Ask for the plan of a setup. The plugin keeps it for [`Self::setup_step`].
    pub async fn setup_plan(
        &mut self,
        spec: SetupSpec,
        provider_config: serde_json::Value,
        cancel: &CancellationToken,
    ) -> Result<SetupPlan> {
        let req = NodeProviderRequest::SetupPlan {
            id: self.alloc_id(),
            protocol: NODE_PROVIDER_PROTOCOL.into(),
            spec,
            provider_config,
        };
        match self.call(&req, cancel).await? {
            NodeProviderResponse::SetupPlan { plan, .. } => Ok(plan),
            _ => Err(Error::Io(std::io::Error::other(
                "unexpected provider response to setup-plan",
            ))),
        }
    }

    /// Carry out one step of the plan that was returned last.
    pub async fn setup_step(
        &mut self,
        step: &str,
        cancel: &CancellationToken,
    ) -> Result<SetupStepOutcome> {
        let req = NodeProviderRequest::SetupStep {
            id: self.alloc_id(),
            protocol: NODE_PROVIDER_PROTOCOL.into(),
            step: step.to_owned(),
        };
        let done = match self.call(&req, cancel).await {
            Ok(NodeProviderResponse::SetupStep { outcome, .. }) if outcome.id == step => {
                Ok(outcome)
            }
            Ok(_) => Err(Error::Io(std::io::Error::other(
                "unexpected provider response to setup-step",
            ))),
            Err(e) => Err(e),
        };
        let mut outcome = format!("the step '{step}' may have been carried out all the same");
        if let Some(said) = self.last_words.take() {
            // It can name something that costs money and that no later setup finds.
            outcome = format!("{outcome}. The provider says: {said}");
        }
        done.map_err(|e| unsettled(e, &outcome))
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn enrollment_seal(
        &mut self,
        delivery_key: String,
        host_id: ProviderNodeId,
        nonce: String,
        controller: String,
        node_endpoint: String,
        secret_b64: String,
        provider_config: serde_json::Value,
        cancel: &CancellationToken,
    ) -> Result<String> {
        let id = self.alloc_id();
        let req = NodeProviderRequest::EnrollmentSeal {
            id,
            protocol: NODE_PROVIDER_PROTOCOL.into(),
            delivery_key,
            host_id,
            nonce,
            controller,
            node_endpoint,
            secret_b64,
            provider_config,
        };
        match self.call(&req, cancel).await? {
            NodeProviderResponse::Sealed { envelope_b64, .. } => Ok(envelope_b64),
            _ => Err(Error::Io(std::io::Error::other(
                "unexpected provider response to enrollment-seal",
            ))),
        }
    }
}

/// Say that the provider may have done what it was asked for: in the I/O error, or on stderr if
/// the operator has interrupted the call.
///
/// The request was sent, and only its answer is missing or cannot be used.
fn unsettled(error: Error, outcome: &str) -> Error {
    match error {
        Error::Io(e) => {
            let message = format!("{e}; {outcome}");
            Error::Io(std::io::Error::new(e.kind(), message))
        }
        Error::UserAborted => {
            output::hint(format_args!("interrupted; {outcome}"));
            Error::UserAborted
        }
        refused => refused,
    }
}

/// The message of the plugin if the request `asked` fails. `None` for any other end.
async fn failure_of(reader: &mut BufReader<ChildStdout>, asked: u64) -> Option<String> {
    loop {
        let line = read_bounded_line(reader).await.ok()?;
        let reply: NodeProviderResponse = decode_rpc_line(&line).ok()?;
        reply.validate().ok()?;
        match reply {
            NodeProviderResponse::Error { id, message, .. } if id == asked => return Some(message),
            other if other.id() == asked => return None,
            // The answer to `cancel` comes first.
            _ => {}
        }
    }
}

async fn read_bounded_line(reader: &mut BufReader<ChildStdout>) -> Result<String> {
    let mut buf = Vec::new();
    let max = (FRAME_MAX + 2) as u64;
    let n = reader.take(max).read_until(b'\n', &mut buf).await?;
    if n == 0 {
        return Err(Error::Io(std::io::Error::other(
            "compute provider plugin closed stdout before replying",
        )));
    }
    if buf.len() > FRAME_MAX + 1 {
        return Err(Error::Io(std::io::Error::other(
            "compute provider plugin response exceeds FRAME_MAX",
        )));
    }
    String::from_utf8(buf).map_err(|_| {
        Error::Io(std::io::Error::other(
            "compute provider plugin emitted non-UTF-8 output",
        ))
    })
}

fn map_provider_error(plugin: &str, code: ProviderErrorCode, message: String) -> Error {
    match code {
        ProviderErrorCode::ConfigInvalid | ProviderErrorCode::Conflict => {
            Error::ConfigInvalid { reason: message }
        }
        ProviderErrorCode::NotFound => Error::InstanceNotFound {
            name: message,
            region: plugin.to_owned(),
        },
        ProviderErrorCode::Timeout => Error::PluginFailed {
            plugin: plugin.to_owned(),
            code: "timeout".into(),
            message,
        },
        ProviderErrorCode::Unmanaged => {
            if let Some(id_token) = message
                .split_whitespace()
                .find(|w| w.starts_with("i-"))
                .and_then(|w| InstanceId::new(w).ok())
            {
                Error::UnmanagedInstance { instance: id_token }
            } else {
                Error::UnmanagedNode { node: message }
            }
        }
        ProviderErrorCode::Cancelled => Error::UserAborted,
        ProviderErrorCode::Capacity => Error::CapacityUnavailable {
            provider: plugin.to_owned(),
            message,
        },
        ProviderErrorCode::Quota => Error::QuotaExceeded {
            provider: plugin.to_owned(),
            message,
        },
        ProviderErrorCode::Provider => Error::PluginFailed {
            plugin: plugin.to_owned(),
            code: "provider".into(),
            message,
        },
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn write_mock_plugin(dir: &Path, name: &str, body: &str) -> PathBuf {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        path
    }

    #[tokio::test]
    async fn provider_client_roundtrips_and_handles_cancel() -> Result<()> {
        let tmp = tempfile::tempdir_in("/tmp")?;
        let bin_dir = tmp.path().join("bin");
        fs::create_dir(&bin_dir)?;
        let mock = write_mock_plugin(
            &bin_dir,
            "kleya-node-mock",
            r#"
while IFS= read -r line; do
  case "$line" in
    *describe-provider*)
      echo '{"kind":"provider-info","id":1,"info":{"provider":"mock","protocol":"node-provider/v1","version":"1.0.0","backends":[{"name":"metal","node_kind":"bare-metal","enrollment_modes":["fingerprint"],"markets":[],"spaces":"mount"}]}}'
      ;;
    *list*)
      echo '{"kind":"nodes","id":2,"nodes":[{"provider":"mock","scope":"lab","node_id":"node-1","name":"alpha","backend":"metal","node_kind":"bare-metal","state":"running","managed":true,"summary":"x86_64"}],"unread":[{"backend":"cell","reason":"denied"}]}'
      ;;
    *wait-running*)
      read -r cancel_line
      echo '{"kind":"ok","id":4}'
      exit 0
      ;;
    *cancel*)
      echo '{"kind":"ok","id":4}'
      exit 0
      ;;
  esac
done
"#,
        );

        let discovered = discover_node_providers(&bin_dir)?;
        assert_eq!(discovered.len(), 1);
        assert_eq!(discovered[0].0.as_str(), "mock");
        assert_eq!(discovered[0].1.canonicalize()?, mock.canonicalize()?);

        let cancel = CancellationToken::new();
        let mut client = NodeProviderClient::spawn(PluginName::new("mock")?, &mock)?;
        let info = client.describe_provider(&cancel).await?;
        assert_eq!(info.provider, "mock");
        let listed = client.list(None, serde_json::json!({}), &cancel).await?;
        let (nodes, unread) = (listed.nodes, listed.unread);
        assert_eq!(unread[0].backend.as_str(), "cell");
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].node_id.as_str(), "node-1");

        // Verify SIGINT cancellation triggers Cancel RPC and returns cleanly.
        let cancel_wait = CancellationToken::new();
        let trigger = cancel_wait.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            trigger.cancel();
        });
        let err = client
            .wait_running(
                ProviderNodeId::new("node-1")?,
                60,
                serde_json::json!({}),
                &cancel_wait,
            )
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            Error::UserAborted | Error::Cancelled { .. } | Error::NodeWaitCancelled { .. }
        ));
        Ok(())
    }

    /// `kleya launch` would otherwise go on with a Node that it did not start.
    #[tokio::test]
    async fn an_answer_about_another_node_ends_the_wait() -> Result<()> {
        let tmp = tempfile::tempdir_in("/tmp")?;
        let reply = r#"{"kind":"node","id":0,"node":{"provider":"mock","scope":"lab","node_id":"node-2","backend":"metal","node_kind":"bare-metal","state":"running","managed":true}}"#;
        let body = format!("while read -r line; do echo '{reply}'; done");
        let mock = write_mock_plugin(tmp.path(), "kleya-node-mock", &body);
        let mut client = NodeProviderClient::spawn(PluginName::new("mock")?, &mock)?;
        let cancel = CancellationToken::new();
        let settings = || serde_json::json!({});
        let own = ProviderNodeId::new("node-2")?;
        let node = client.wait_running(own, 1, settings(), &cancel).await?;
        assert_eq!(node.node_id.as_str(), "node-2");
        let other = ProviderNodeId::new("node-1")?;
        let refused = client.wait_running(other, 1, settings(), &cancel).await;
        assert!(matches!(refused, Err(Error::Io(_))), "{refused:?}");
        client.shutdown().await
    }

    #[test]
    fn missing_provider_returns_actionable_enable_command() {
        let tmp = tempfile::tempdir_in("/tmp").unwrap();
        let bin_dir = tmp.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        fs::set_permissions(&bin_dir, fs::Permissions::from_mode(0o700)).unwrap();
        let mut raw = kleya_core::Config::default();
        raw.capabilities.bin_dir = Some(bin_dir.display().to_string());
        let cfg = raw.parse().unwrap();
        let err = resolve_node_provider_binary(&cfg, &PluginName::new("aws").unwrap()).unwrap_err();
        assert!(err.to_string().contains("kleya node provider enable aws"));
    }
}
