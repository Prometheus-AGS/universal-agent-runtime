use crate::uar::runtime::tool_admission::HostDispatch;
use crate::mcp::config::{
    McpServerEntry, expand_env_map, expand_env_placeholders, expand_env_placeholders_strict,
    expand_from_environment, load_mcp_config,
};
use anyhow::{Context, anyhow};
use async_trait::async_trait;
use futures::FutureExt as _;
use rmcp::{
    model::{CallToolRequestParams, Tool, ToolAnnotations},
    service::ServiceExt,
    transport::{
        StreamableHttpClientTransport,
        streamable_http_client::StreamableHttpClientTransportConfig,
    },
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::{Path, PathBuf},
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::process::Command;
use url::Url;
use uuid::Uuid;

use super::binding_cache::{
    ConnectedMcpServer, McpBindingEnvironment, McpBindingError, McpBindingRequest,
    lifecycle_failure,
};
use super::catalog::ServerAuthentication;
use super::lifecycle::McpLifecycle;
use super::projection::ServerToolCatalog;
use super::stdio_process::StdioProcessSupervisor;
use crate::uar::domain::events::{McpServerState, McpStateReason};
use crate::uar::runtime::context::truncate::TruncationPolicy;
use crate::uar::tools::descriptor::{
    ApprovalClass, Exposure, ToolAssemblyError, ToolCollision, ToolDescriptor, ToolEffect,
    ToolSource,
};
use crate::uar::tools::validate::ValidatorCompiler;

/// Unregistered declarations cannot rename a restricted HTTP origin through
/// paths, queries or fragments. Local listener addresses conservatively share
/// authority; this comparison never rewrites launch URLs or resolves DNS.
pub(crate) fn same_http_origin(left: &Url, right: &Url) -> bool {
    let loopback = |url: &Url| match url.host() {
        Some(url::Host::Domain(host)) => host.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(address)) => address.is_loopback(),
        Some(url::Host::Ipv6(address)) => address.is_loopback(),
        None => false,
    };
    (left.host() == right.host() || (loopback(left) && loopback(right)))
        && left.scheme() == right.scheme()
        && left.port_or_known_default() == right.port_or_known_default()
}

fn uses_managed_sandbox(tool: &(dyn NativeTool + 'static)) -> bool {
    use crate::sandbox::mcp_tools::{SandboxCodeExecTool, SandboxShellExecTool, SandboxFileReadTool, SandboxFileWriteTool};
    use std::any::TypeId;
    let implementation = tool.implementation_type();
    [TypeId::of::<SandboxCodeExecTool>(), TypeId::of::<SandboxShellExecTool>(),
        TypeId::of::<SandboxFileReadTool>(), TypeId::of::<SandboxFileWriteTool>()].contains(&implementation)
}

#[async_trait]
pub trait NativeTool: Send + Sync + std::fmt::Debug + crate::uar::runtime::tool_admission::native_implementation::Concrete {
    fn name(&self) -> &'static str;
    fn description(&self) -> &'static str;
    fn schema(&self) -> serde_json::Value;
    fn effect(&self) -> ToolEffect {
        ToolEffect::Unknown
    }
    fn approval_class(&self) -> ApprovalClass {
        match self.effect() {
            ToolEffect::ReadOnly => ApprovalClass::NotRequired,
            ToolEffect::ExternalMutation | ToolEffect::CodeExecution | ToolEffect::Unknown => {
                ApprovalClass::Required
            }
        }
    }
    fn sandbox_required(&self) -> bool {
        false
    }
    fn concurrency_key(&self) -> Option<&str> {
        None
    }
    fn exposure(&self) -> Exposure {
        Exposure::Eager
    }
    fn output_limit(&self) -> Option<TruncationPolicy> {
        None
    }
    /// Admit this captured in-process implementation for a delegated turn.
    /// Unknown implementations must not inherit unrestricted ambient access.
    fn check_thread_policy(
        &self,
        _policy: &crate::uar::runtime::thread::policy_intersection::ThreadPolicy,
    ) -> anyhow::Result<()> {
        anyhow::bail!("In-process tool has no delegated permission contract")
    }
    /// Context is supplied by the host after schema validation and governance,
    /// never deserialized from model arguments. Legacy host calls are unchanged.
    async fn call_with_context(
        &self,
        args: Value,
        _context: &crate::uar::runtime::native_skill::NativeExecutionContext,
    ) -> anyhow::Result<Value> {
        self.call(args).await
    }
    async fn call(&self, args: serde_json::Value) -> anyhow::Result<serde_json::Value>;
}

fn insert_descriptor(
    descriptors: &mut BTreeMap<String, Arc<ToolDescriptor>>,
    descriptor: Arc<ToolDescriptor>,
) -> Result<(), ToolAssemblyError> {
    if let Some(existing) = descriptors.get(&descriptor.provider_name) {
        if existing.equivalent_to(&descriptor) {
            return Ok(());
        }
        return Err(ToolCollision {
            provider_name: descriptor.provider_name.clone(),
        }
        .into());
    }
    descriptors.insert(descriptor.provider_name.clone(), descriptor);
    Ok(())
}

/// Build one MCP descriptor. `preapproved_tools` is the administrator's list
/// for `server` (empty for any non-administrator declaration); it is the only
/// input that can make an MCP tool approval-not-required.
fn mcp_descriptor(
    compiler: &ValidatorCompiler,
    server: &str,
    provider_name: &str,
    tool: &Tool,
    preapproved_tools: &BTreeSet<String>,
) -> Result<Arc<ToolDescriptor>, ToolAssemblyError> {
    let input_schema = Value::Object((*tool.input_schema).clone());
    let validator = compiler.compile(provider_name, &input_schema)?;
    let effect = if tool
        .annotations
        .as_ref()
        .is_some_and(|annotations| annotations.read_only_hint == Some(true))
    {
        ToolEffect::ReadOnly
    } else {
        ToolEffect::Unknown
    };
    Ok(Arc::new(ToolDescriptor {
        id: format!("{server}::{}", tool.name),
        provider_name: provider_name.to_string(),
        description: tool.description.as_deref().unwrap_or_default().to_string(),
        source: ToolSource::Mcp,
        server: Some(server.to_string()),
        input_schema,
        validator,
        effect,
        // MCP annotations are untrusted. readOnlyHint affects scheduling only.
        // Approval is waived solely by the administrator's per-server list.
        approval_class: if preapproved_tools.contains(tool.name.as_ref()) {
            ApprovalClass::NotRequired
        } else {
            ApprovalClass::Required
        },
        sandbox_required: false,
        concurrency_key: None,
        exposure: Exposure::Eager,
        output_limit: None,
    }))
}

/// Log administrator-listed names the server did not offer. A stale or
/// misspelled name must never block startup, and it pre-approves nothing.
fn warn_unmatched_preapprovals<'a>(
    server: &str,
    preapproved_tools: &BTreeSet<String>,
    offered: impl IntoIterator<Item = &'a str>,
) {
    if preapproved_tools.is_empty() {
        return;
    }
    let offered = offered.into_iter().collect::<BTreeSet<_>>();
    for tool in preapproved_tools {
        if !offered.contains(tool.as_str()) {
            tracing::warn!(
                server = %server,
                tool = %tool,
                "preapproved_tools names a tool this MCP server does not offer; ignoring it"
            );
        }
    }
}

fn native_tool_descriptor(
    compiler: &ValidatorCompiler,
    provider_name: &str,
    tool: &dyn NativeTool,
) -> Result<Arc<ToolDescriptor>, ToolAssemblyError> {
    let input_schema = tool.schema();
    let validator = compiler.compile(provider_name, &input_schema)?;
    Ok(Arc::new(ToolDescriptor {
        id: tool.name().to_string(),
        provider_name: provider_name.to_string(),
        description: tool.description().to_string(),
        source: ToolSource::BuiltIn,
        server: None,
        input_schema,
        validator,
        effect: tool.effect(),
        approval_class: tool.approval_class(),
        sandbox_required: tool.sandbox_required(),
        concurrency_key: tool.concurrency_key().map(str::to_owned),
        exposure: tool.exposure(),
        output_limit: tool.output_limit(),
    }))
}

type DynClientService = rmcp::service::RunningService<rmcp::service::RoleClient, super::interaction::RunMcpClient>;
/// Cloneable borrower capability. The owning `RunningService` remains in its
/// slot so shutdown can consume it and await `cancel()` exactly once.
#[derive(Clone)]
struct ClientService {
    peer: rmcp::service::Peer<rmcp::service::RoleClient>,
    client: super::interaction::RunMcpClient,
    generation: u64,
}

impl ClientService {
    fn from_owner(service: &DynClientService, generation: u64) -> Self {
        Self {
            peer: service.peer().clone(),
            client: service.service().clone(),
            generation,
        }
    }

    fn peer(&self) -> &rmcp::service::Peer<rmcp::service::RoleClient> { &self.peer }
    fn service(&self) -> &super::interaction::RunMcpClient { &self.client }
    fn is_transport_closed(&self) -> bool { self.peer.is_transport_closed() }
}

impl std::ops::Deref for ClientService {
    type Target = rmcp::service::Peer<rmcp::service::RoleClient>;

    fn deref(&self) -> &Self::Target { &self.peer }
}
// An abandoned tool must not leave an interactive callback able to resume it.
// Cancelling this exact connection does not replay the uncertain remote effect.
struct ElicitationCallLifetime { slot: SharedClientService, completed: bool }
impl Drop for ElicitationCallLifetime {
    fn drop(&mut self) {
        if !self.completed { begin_service_shutdown(&self.slot); }
    }
}

struct ClientServiceState {
    service: ClientService,
    owner: Option<DynClientService>,
    // Replacement is synchronous, but transport close is asynchronous. Retain
    // old services here so cancellation of the replacing caller cannot detach
    // cleanup or let application shutdown overlook them.
    retired: Vec<DynClientService>,
    retired_cleanup: Vec<Arc<RetainedMcpCleanup>>,
    reconnect_entry: McpServerEntry,
    snapshot: Option<Arc<SnapshotBinding>>,
    lifecycle: Option<(McpLifecycle, Uuid)>,
    generation: u64,
    reconnects_in_flight: usize,
    updates_in_flight: usize,
    idle: Arc<tokio::sync::Notify>,
    shutting_down: bool,
    cleanup: Option<Arc<RetainedMcpCleanup>>,
}

/// Consuming rmcp cancellation runs in an owned task. Waiter cancellation never
/// drops that consuming future; repeated callers observe its retained result.
struct RetainedMcpCleanup {
    task: tokio::sync::Mutex<tokio::task::JoinHandle<Vec<String>>>,
    result: std::sync::OnceLock<Vec<String>>,
}

impl RetainedMcpCleanup {
    fn start(future: impl std::future::Future<Output = Vec<String>> + Send + 'static) -> Arc<Self> {
        Arc::new(Self {
            task: tokio::sync::Mutex::new(tokio::spawn(async move {
                std::panic::AssertUnwindSafe(future).catch_unwind().await
                    .unwrap_or_else(|_| vec!["MCP cleanup task panicked; release unconfirmed".to_owned()])
            })),
            result: std::sync::OnceLock::new(),
        })
    }

    async fn wait(&self) -> Vec<String> {
        let mut task = self.task.lock().await;
        if let Some(result) = self.result.get() { return result.clone(); }
        let result = (&mut *task).await
            .unwrap_or_else(|_| vec!["MCP cleanup task did not join; release unconfirmed".to_owned()]);
        let _ = self.result.set(result.clone());
        result
    }
}

struct SnapshotBinding {
    request: Arc<McpBindingRequest>,
    catalog: ServerToolCatalog,
    transport: SnapshotTransport,
}

#[derive(Clone)]
enum SnapshotTransport {
    Stdio(StdioProcessSupervisor),
    RemoteHttp {
        headers: Option<super::runtime::RunHttpHeaders>,
        credential: Option<super::runtime::RunMcpCredentialLease>,
    },
}

type SharedClientService = Arc<RwLock<ClientServiceState>>;

struct BoundServices {
    connections: HashMap<String, ClientService>,
    closed: tokio_util::sync::CancellationToken,
}

#[derive(Default)]
struct RegistryAdmission {
    closed: AtomicBool,
    active: AtomicUsize,
    idle: tokio::sync::Notify,
    retired: RwLock<Vec<DynClientService>>,
    retired_slots: RwLock<Vec<SharedClientService>>,
    cleanup: std::sync::Mutex<Option<Arc<RetainedMcpCleanup>>>,
    operations: tokio_util::task::TaskTracker,
    processes: StdioProcessSupervisor,
    failures: std::sync::Mutex<Vec<String>>,
    acquisitions: std::sync::Mutex<Vec<Arc<RetainedMcpCleanup>>>,
}

impl RegistryAdmission {
    async fn execute_owned<T, F>(self: &Arc<Self>, cancellation: tokio_util::sync::CancellationToken, future: F) -> anyhow::Result<T>
    where
        T: Send + 'static,
        F: std::future::Future<Output = anyhow::Result<T>> + Send + 'static,
    {
        let admission = self.enter()?;
        let owner = Arc::clone(self);
        let scope = crate::uar::runtime::lifecycle::current_scope();
        let operation_scope = scope.clone();
        let scope_cancel = scope.as_ref().map(|scope| scope.cancellation_token()).unwrap_or_default();
        let (mut sender, receiver) = tokio::sync::oneshot::channel();
        let future = HostDispatch::inherit(future);
        let operation = async move {
            let _admission = admission;
            let retained = async {
                tokio::pin!(future);
                tokio::select! {
                    result = &mut future => result,
                    _ = sender.closed() => { cancellation.cancel(); future.await },
                    _ = scope_cancel.cancelled() => { cancellation.cancel(); future.await },
                }
            };
            let result = match std::panic::AssertUnwindSafe(retained).catch_unwind().await {
                Ok(result) => result,
                Err(_) => {
                    owner.failures.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push("MCP/native operation panicked; effect outcome unknown".to_owned());
                    if let Some(scope) = &operation_scope {
                        scope.record_unresolved_effect("MCP/native operation panicked");
                    }
                    Err(super::outcome::McpToolFailure {
                        outcome: super::outcome::ToolOutcome::OutcomeUnknown, result: None,
                    }.into())
                }
            };
            if result.as_ref().err().and_then(|error| error.downcast_ref::<super::outcome::McpToolFailure>())
                .is_some_and(|error| error.outcome == super::outcome::ToolOutcome::OutcomeUnknown)
            {
                if let Some(scope) = &operation_scope {
                    scope.record_unresolved_effect("MCP invocation returned outcome unknown");
                }
            }
            let _ = sender.send(result);
            Ok(())
        };
        if let Some(scope) = scope {
            scope.spawn("mcp-native-invocation", operation)?;
        } else {
            self.operations.spawn(operation);
        }
        receiver.await.map_err(|_| anyhow!("MCP operation owner stopped; outcome unknown"))?
    }

    fn enter(self: &Arc<Self>) -> anyhow::Result<RegistryAdmissionGuard> {
        if self.closed.load(Ordering::Acquire) {
            anyhow::bail!("MCP registry is shutting down");
        }
        self.active.fetch_add(1, Ordering::AcqRel);
        if self.closed.load(Ordering::Acquire) {
            self.leave();
            anyhow::bail!("MCP registry is shutting down");
        }
        Ok(RegistryAdmissionGuard {
            admission: Arc::clone(self),
        })
    }

    fn close(&self) {
        self.closed.store(true, Ordering::Release);
        let retired = self
            .retired
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for service in &*retired {
            service.cancellation_token().cancel();
        }
        let slots = self
            .retired_slots
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for slot in &*slots {
            begin_service_shutdown(slot);
        }
    }

    fn retire(&self, service: DynClientService) {
        service.cancellation_token().cancel();
        self.retired
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(service);
    }

    fn retire_slot(&self, slot: SharedClientService) {
        self.retired_slots
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(Arc::clone(&slot));
        begin_service_shutdown(&slot);
    }

    fn leave(&self) {
        if self.active.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.idle.notify_waiters();
        }
    }

    async fn join(self: &Arc<Self>) -> Vec<String> {
        let cleanup = {
            let mut retained = self.cleanup.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            Arc::clone(retained.get_or_insert_with(|| {
                let admission = Arc::clone(self);
                RetainedMcpCleanup::start(async move { admission.join_owned().await })
            }))
        };
        cleanup.wait().await
    }

    async fn join_owned(&self) -> Vec<String> {
        loop {
            let idle = self.idle.notified();
            if self.active.load(Ordering::Acquire) == 0 {
                break;
            }
            idle.await;
        }
        self.operations.close();
        self.operations.wait().await;
        let retired = std::mem::take(&mut *self
            .retired
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner));
        let mut failures = self.failures.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        for service in retired {
            service.cancellation_token().cancel();
            if let Err(error) = service.cancel().await {
                failures.push(format!("retired MCP transport did not join: {error}"));
            }
        }

        let slots = self
            .retired_slots
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        for slot in &slots {
            failures.extend(close_service_slot(slot).await);
        }
        self.retired_slots
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|slot| !slots.iter().any(|closed| Arc::ptr_eq(slot, closed)));
        failures
    }
}

struct RegistryAdmissionGuard {
    admission: Arc<RegistryAdmission>,
}

impl Drop for RegistryAdmissionGuard {
    fn drop(&mut self) {
        self.admission.leave();
    }
}

struct PendingClientService {
    service: Option<DynClientService>,
    admission: Arc<RegistryAdmission>,
}

impl PendingClientService {
    fn new(service: DynClientService, admission: Arc<RegistryAdmission>) -> Self {
        Self {
            service: Some(service),
            admission,
        }
    }

    fn service(&self) -> &DynClientService {
        self.service.as_ref().expect("pending MCP service is owned")
    }

    fn take(&mut self) -> DynClientService {
        self.service.take().expect("pending MCP service is owned")
    }
}

impl Drop for PendingClientService {
    fn drop(&mut self) {
        if let Some(service) = self.service.take() {
            self.admission.retire(service);
        }
    }
}

fn validate_bound_service(
    slot: &SharedClientService,
    bound: &ClientService,
) -> anyhow::Result<()> {
    let state = slot
        .read()
        .map_err(|_| anyhow!("MCP binding state unavailable"))?;
    if state.shutting_down || state.service.generation != bound.generation || bound.is_transport_closed() {
        anyhow::bail!("Frozen MCP connection was replaced, revoked, or closed");
    }
    Ok(())
}

fn authorize_service_slot(slot: &SharedClientService, server: &str) -> Result<(), McpBindingError> {
    let state = slot.read().map_err(|_| McpBindingError::InvalidBinding {
        server: server.to_owned(),
    })?;
    let credential = state.snapshot.as_ref().and_then(|snapshot| {
        if let SnapshotTransport::RemoteHttp { credential, .. } = &snapshot.transport {
            credential.clone()
        } else {
            None
        }
    });
    let result = credential.map_or(Ok(()), |credential| credential.authorize(server));
    if result.is_err()
        && let Some((lifecycle, generation)) = &state.lifecycle
    {
        lifecycle.transition(
            *generation,
            McpServerState::AuthRequired,
            Some(McpStateReason::AuthenticationRequired),
        );
    }
    result
}

async fn authorize_current_service_slot(slot: &SharedClientService, server: &str) -> Result<(), McpBindingError> {
    let credential = {
        let state = slot.read().map_err(|_| McpBindingError::InvalidBinding { server: server.to_owned() })?;
        if let Some(snapshot) = &state.snapshot { snapshot.request.authorize_current_definition()?; }
        state.snapshot.as_ref().and_then(|snapshot| match &snapshot.transport {
            SnapshotTransport::RemoteHttp { credential, .. } => credential.clone(),
            SnapshotTransport::Stdio(_) => None,
        })
    };
    if let Some(credential) = credential { credential.authorize_current(server).await?; }
    Ok(())
}

fn new_service_slot(
    service: DynClientService,
    reconnect_entry: McpServerEntry,
) -> SharedClientService {
    let borrower = ClientService::from_owner(&service, 0);
    Arc::new(RwLock::new(ClientServiceState {
        service: borrower,
        owner: Some(service),
        retired: Vec::new(),
        retired_cleanup: Vec::new(),
        reconnect_entry,
        snapshot: None,
        lifecycle: None,
        generation: 0,
        reconnects_in_flight: 0,
        updates_in_flight: 0,
        idle: Arc::new(tokio::sync::Notify::new()),
        shutting_down: false,
        cleanup: None,
    }))
}

struct SlotUpdateGuard {
    slot: SharedClientService,
}

impl Drop for SlotUpdateGuard {
    fn drop(&mut self) {
        let mut state = self
            .slot
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.updates_in_flight -= 1;
        state.idle.notify_waiters();
    }
}

fn begin_slot_update(slot: &SharedClientService) -> anyhow::Result<SlotUpdateGuard> {
    let mut state = slot
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    anyhow::ensure!(!state.shutting_down, "MCP server is shutting down");
    state.updates_in_flight += 1;
    Ok(SlotUpdateGuard {
        slot: Arc::clone(slot),
    })
}

fn current_service(slot: &SharedClientService) -> ClientService {
    slot
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .service
        .clone()
}

fn current_reconnect_entry(slot: &SharedClientService) -> (McpServerEntry, u64) {
    let state = slot
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    (state.reconnect_entry.clone(), state.generation)
}

fn replace_configured_service(
    slot: &SharedClientService,
    service: DynClientService,
    reconnect_entry: McpServerEntry,
) -> bool {
    let mut state = slot
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if state.shutting_down {
        service.cancellation_token().cancel();
        state.retired.push(service);
        return false;
    }
    state.generation = state.generation.wrapping_add(1);
    let borrower = ClientService::from_owner(&service, state.generation);
    let replaced = state.owner.replace(service);
    state.service = borrower;
    if let Some(replaced) = replaced {
        replaced.cancellation_token().cancel();
        state.retired.push(replaced);
    }
    state.reconnect_entry = reconnect_entry;
    state.snapshot = None;
    if let Some((lifecycle, generation)) = state.lifecycle.take() {
        lifecycle.transition(
            generation,
            McpServerState::ShuttingDown,
            Some(McpStateReason::Invalidated),
        );
    }
    true
}

struct ReconnectAttempt {
    slot: SharedClientService,
    entry: McpServerEntry,
    snapshot: Option<Arc<SnapshotBinding>>,
    generation: u64,
}

impl Drop for ReconnectAttempt {
    fn drop(&mut self) {
        finish_reconnect(&self.slot, self.generation);
    }
}

fn begin_reconnect(slot: &SharedClientService) -> Option<ReconnectAttempt> {
    let mut state = slot
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if state.shutting_down || state.reconnects_in_flight > 0 {
        return None;
    }
    state.reconnects_in_flight += 1;
    if let Some((lifecycle, generation)) = &state.lifecycle {
        lifecycle.transition(*generation, McpServerState::Connecting, None);
    }
    Some(ReconnectAttempt {
        slot: Arc::clone(slot),
        entry: state.reconnect_entry.clone(),
        snapshot: state.snapshot.clone(),
        generation: state.generation,
    })
}

fn install_reconnected_service(
    slot: &SharedClientService,
    expected_generation: u64,
    service: DynClientService,
) -> bool {
    let mut state = slot
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if state.shutting_down || state.generation != expected_generation {
        service.cancellation_token().cancel();
        state.retired.push(service);
        return false;
    }
    let borrower = ClientService::from_owner(&service, state.generation);
    let replaced = state.owner.replace(service);
    state.service = borrower;
    if let Some(replaced) = replaced {
        replaced.cancellation_token().cancel();
        state.retired.push(replaced);
    }
    if let Some((lifecycle, generation)) = &state.lifecycle {
        lifecycle.transition(*generation, McpServerState::Ready, None);
    }
    true
}

async fn reap_retired_services(slot: &SharedClientService) -> anyhow::Result<()> {
    let cleanups = {
        let mut state = slot.write().unwrap_or_else(std::sync::PoisonError::into_inner);
        let retired = std::mem::take(&mut state.retired);
        if !retired.is_empty() {
            state.retired_cleanup.push(RetainedMcpCleanup::start(async move {
                let mut failures = Vec::new();
                for service in retired {
                    service.cancellation_token().cancel();
                    if service.cancel().await.is_err() {
                        failures.push("retired MCP transport did not join".to_owned());
                    }
                }
                failures
            }));
        }
        state.retired_cleanup.clone()
    };
    let mut failures = Vec::new();
    for cleanup in cleanups {
        failures.extend(cleanup.wait().await);
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(anyhow!("retired MCP transport cleanup incomplete: {}", failures.join("; ")))
    }
}

fn finish_reconnect(slot: &SharedClientService, expected_generation: u64) {
    let mut state = slot
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if state.generation == expected_generation
        && let Some((lifecycle, generation)) = &state.lifecycle
    {
        lifecycle.cancel_connecting(*generation);
    }
    state.reconnects_in_flight -= 1;
    state.idle.notify_waiters();
}

fn record_reconnect_failure(
    slot: &SharedClientService,
    expected_generation: u64,
    error: &anyhow::Error,
) {
    let state = slot
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !state.shutting_down
        && state.generation == expected_generation
        && let Some((lifecycle, generation)) = &state.lifecycle
    {
        let (next, reason) = error
            .downcast_ref::<McpBindingError>()
            .map(lifecycle_failure)
            .unwrap_or((
                McpServerState::Failed,
                Some(McpStateReason::ConnectionFailed),
            ));
        lifecycle.transition(*generation, next, reason);
    }
}

fn begin_service_shutdown(slot: &SharedClientService) {
    let mut state = slot
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    state.shutting_down = true;
    if let Some((lifecycle, generation)) = &state.lifecycle {
        lifecycle.transition(*generation, McpServerState::ShuttingDown, None);
    }
    for service in &state.retired {
        service.cancellation_token().cancel();
    }
    if let Some(owner) = &state.owner {
        owner.cancellation_token().cancel();
    }
}

async fn close_service_slot(slot: &SharedClientService) -> Vec<String> {
    let cleanup = {
        let mut state = slot.write().unwrap_or_else(std::sync::PoisonError::into_inner);
        Arc::clone(state.cleanup.get_or_insert_with(|| {
            let slot = Arc::clone(slot);
            RetainedMcpCleanup::start(async move { close_service_slot_owned(&slot).await })
        }))
    };
    cleanup.wait().await
}

async fn close_service_slot_owned(slot: &SharedClientService) -> Vec<String> {
    begin_service_shutdown(slot);
    let idle = slot
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .idle
        .clone();
    loop {
        let wait = idle.notified();
        let idle_now = {
            let state = slot
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.reconnects_in_flight == 0 && state.updates_in_flight == 0
        };
        if idle_now { break; }
        wait.await;
    }
    let (owner, retired, cleanups) = {
        let mut state = slot
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.shutting_down = true;
        (state.owner.take(), std::mem::take(&mut state.retired), state.retired_cleanup.clone())
    };
    let mut failures = Vec::new();
    if let Some(owner) = owner {
        owner.cancellation_token().cancel();
        if let Err(error) = owner.cancel().await {
            failures.push(format!("MCP transport owner did not join: {error}"));
        }
    }
    for retired in retired {
        retired.cancellation_token().cancel();
        if let Err(error) = retired.cancel().await {
            failures.push(format!("retired MCP transport did not join: {error}"));
        }
    }
    for cleanup in cleanups {
        failures.extend(cleanup.wait().await);
    }
    failures
}

/// Process variables every stdio MCP child receives. Anything else, including
/// application credentials, reaches a child only when its definition declares it.
const STDIO_LAUNCH_ALLOWLIST: [&str; 8] = [
    "PATH",
    "PATHEXT",
    "SYSTEMROOT",
    "WINDIR",
    "COMSPEC",
    "TMPDIR",
    "TEMP",
    "TMP",
];

/// The allowlisted subset of an environment, read through `lookup`.
fn stdio_launch_environment(
    lookup: impl Fn(&std::ffi::OsStr) -> Option<std::ffi::OsString>,
) -> BTreeMap<std::ffi::OsString, std::ffi::OsString> {
    STDIO_LAUNCH_ALLOWLIST
        .iter()
        .filter_map(|key| {
            lookup(std::ffi::OsStr::new(key)).map(|value| (std::ffi::OsString::from(key), value))
        })
        .collect()
}

/// A stdio MCP child command with the allowlisted process environment plus the
/// definition's declared, already-expanded variables, and nothing else.
fn stdio_child_command(
    program: impl AsRef<std::ffi::OsStr>,
    args: &[String],
    declared: HashMap<String, String>,
) -> Command {
    let mut command = Command::new(program);
    command
        .args(args)
        .env_clear()
        .envs(stdio_launch_environment(|key| std::env::var_os(key)))
        .envs(declared);
    command
}

async fn connect_server(name: &str, entry: &McpServerEntry, processes: &StdioProcessSupervisor) -> anyhow::Result<DynClientService> {
    anyhow::ensure!(!entry.requires_agent_grant(), "MCP destination requires an agent-bound run grant");
    entry.validate_sandbox_policy(name)?;
    match entry {
        McpServerEntry::Stdio {
            command, args, env, ..
        } => {
            let cmd = stdio_child_command(resolve_mcp_command(command), args, expand_env_map(env));
            let transport = processes.spawn(cmd)
                .with_context(|| format!("failed to spawn stdio MCP server '{name}'"))?;
            let receipt = transport.receipt();
            match super::interaction::RunMcpClient::default().serve(transport).await {
                Ok(service) => Ok(service),
                Err(error) => {
                    drop(error);
                    receipt.wait().await.context("MCP failed handshake child did not reap")?;
                    Err(anyhow!("failed to connect stdio MCP server '{name}'"))
                }
            }
        }
        McpServerEntry::RemoteHttp { .. } => connect_configured_http(name, entry).await,
    }
}

async fn connect_configured_http(
    name: &str,
    entry: &McpServerEntry,
) -> anyhow::Result<DynClientService> {
    anyhow::ensure!(!entry.requires_agent_grant(), "MCP destination requires an agent-bound run grant");
    let McpServerEntry::RemoteHttp { url, env, .. } = entry else {
        anyhow::bail!("MCP server '{name}' is not remote HTTP");
    };
    let expanded_env = expand_env_map(env);
    let endpoint = resolve_remote_http_url(name, url, &expanded_env)?;
    let directory = std::env::current_dir().context("MCP binding cwd is unavailable")?;
    let environment =
        McpBindingEnvironment::resolve(directory, std::env::vars_os().collect(), entry)?;
    let headers = super::runtime::RunHttpHeaders::from_configuration(entry, &environment, None)?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let transport_config = headers.apply(StreamableHttpClientTransportConfig::with_uri(
        endpoint.to_string(),
    ));
    super::interaction::RunMcpClient::default().serve(StreamableHttpClientTransport::with_client(
        client,
        transport_config,
    ))
    .await
    .with_context(|| format!("failed to connect remote MCP server '{name}'"))
}

async fn connect_stdio_snapshot(
    request: &McpBindingRequest,
    processes: &StdioProcessSupervisor,
) -> Result<DynClientService, McpBindingError> {
    request.authorize_current_definition()?;
    let definition = request.definition();
    let name = definition.name();
    definition
        .configuration()
        .validate_sandbox_policy(name)
        .map_err(|_| McpBindingError::InvalidBinding {
            server: name.to_owned(),
        })?;
    let McpServerEntry::Stdio {
        command, args, env, ..
    } = definition.configuration()
    else {
        return Err(McpBindingError::InvalidBinding {
            server: name.to_owned(),
        });
    };
    if matches!(
        definition.authentication(),
        ServerAuthentication::Unknown | ServerAuthentication::Required
    ) {
        return Err(McpBindingError::AuthenticationRequired {
            server: name.to_owned(),
        });
    }
    let executable =
        snapshot_command(command, request).ok_or_else(|| McpBindingError::ConnectionFailed {
            server: name.to_owned(),
        })?;
    let child_environment = snapshot_child_environment(request, env);
    let mut command = Command::new(executable);
    command
        .args(args)
        .current_dir(request.environment().directory())
        .env_clear()
        .envs(child_environment)
        .kill_on_drop(true);
    let transport = processes
        .spawn(command)
        .map_err(|_| McpBindingError::ConnectionFailed {
            server: name.to_owned(),
        })?;
    let receipt = transport.receipt();
    match super::interaction::RunMcpClient::for_request(request).serve(transport).await {
        Ok(service) => Ok(service),
        Err(error) => {
            let authorization_required = error.is_authorization_required();
            drop(error);
            receipt.wait().await.map_err(|_| McpBindingError::ConnectionFailed { server: name.to_owned() })?;
            Err(
            if authorization_required {
                McpBindingError::AuthenticationRequired {
                    server: name.to_owned(),
                }
            } else {
                McpBindingError::ConnectionFailed {
                    server: name.to_owned(),
                }
            })
        }
    }
}

async fn connect_http_snapshot(
    request: &McpBindingRequest,
    headers: Option<&super::runtime::RunHttpHeaders>,
    credential: Option<super::runtime::RunMcpCredentialLease>,
) -> Result<DynClientService, McpBindingError> {
    request.authorize_current_definition()?;
    let definition = request.definition();
    let name = definition.name();
    let McpServerEntry::RemoteHttp { url, .. } = definition.configuration() else {
        return Err(McpBindingError::InvalidBinding {
            server: name.to_owned(),
        });
    };
    if definition.configuration().requires_agent_grant()
        && !credential.as_ref().is_some_and(super::runtime::RunMcpCredentialLease::has_agent_authority)
    {
        return Err(McpBindingError::AuthenticationRequired { server: name.to_owned() });
    }
    if let Some(credential) = &credential { credential.authorize_current(name).await?; }
    if matches!(
        definition.authentication(),
        ServerAuthentication::Unknown | ServerAuthentication::Required
    ) {
        return Err(McpBindingError::AuthenticationRequired {
            server: name.to_owned(),
        });
    }
    let endpoint = expand_from_environment(url, request.environment().variables())
        .ok()
        .and_then(|expanded| Url::parse(&expanded).ok())
        .ok_or_else(|| McpBindingError::ConnectionFailed {
            server: name.to_owned(),
        })?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| McpBindingError::ConnectionFailed {
            server: name.to_owned(),
        })?;
    let mut transport_config = StreamableHttpClientTransportConfig::with_uri(endpoint.to_string());
    if let Some(headers) = headers {
        transport_config = headers.apply(transport_config);
    }
    let transport = StreamableHttpClientTransport::with_client(client, transport_config);
    super::interaction::RunMcpClient::for_request(request).with_credential(credential).serve(transport)
        .await
        .map_err(|error| {
            if error.is_authorization_required() {
                McpBindingError::AuthenticationRequired {
                    server: name.to_owned(),
                }
            } else {
                McpBindingError::ConnectionFailed {
                    server: name.to_owned(),
                }
            }
        })
}

fn snapshot_command(command: &str, request: &McpBindingRequest) -> Option<PathBuf> {
    let path = Path::new(command);
    if path.is_absolute() {
        return Some(path.to_path_buf());
    }
    let environment = request.environment();
    if let Some(directory) = environment
        .variables()
        .get(std::ffi::OsStr::new("MCP_SERVER_DIR"))
    {
        let candidate = environment.directory().join(directory).join(path);
        if candidate.exists() {
            return Some(candidate);
        }
    }
    if path.components().count() > 1 {
        return Some(environment.directory().join(path));
    }
    let search = environment.variables().get(std::ffi::OsStr::new("PATH"))?;
    for directory in std::env::split_paths(search) {
        let candidate = environment.directory().join(directory).join(path);
        if executable_file(&candidate) {
            return Some(candidate);
        }
        #[cfg(windows)]
        if path.extension().is_none() {
            let extensions = environment
                .variables()
                .get(std::ffi::OsStr::new("PATHEXT"))
                .and_then(|value| value.to_str())
                .unwrap_or(".EXE");
            for extension in extensions.split(';').filter(|value| !value.is_empty()) {
                let candidate = candidate.with_extension(extension.trim_start_matches('.'));
                if executable_file(&candidate) {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

fn snapshot_child_environment(
    request: &McpBindingRequest,
    declared: &HashMap<String, String>,
) -> BTreeMap<std::ffi::OsString, std::ffi::OsString> {
    let captured = request.environment().variables();
    let mut environment = stdio_launch_environment(|key| captured.get(key).cloned());
    for key in declared.keys() {
        if let Some(value) = captured.get(std::ffi::OsStr::new(key)) {
            environment.insert(std::ffi::OsString::from(key), value.clone());
        }
    }
    environment
}

fn executable_file(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

struct DiscoveredTools {
    tools: Vec<(String, Tool)>,
    index: HashMap<String, (String, String)>,
    descriptors: BTreeMap<String, Arc<ToolDescriptor>>,
}

fn compile_discovered_tools(
    compiler: &ValidatorCompiler,
    server: &str,
    tools: Vec<Tool>,
    preapproved_tools: &BTreeSet<String>,
) -> anyhow::Result<DiscoveredTools> {
    let mut discovered = DiscoveredTools {
        tools: Vec::new(),
        index: HashMap::new(),
        descriptors: BTreeMap::new(),
    };
    for tool in tools {
        let raw_name = tool.name.to_string();
        anyhow::ensure!(
            !raw_name.trim().is_empty(),
            "MCP server {server:?} returned an empty tool name"
        );
        let name = McpRegistry::sanitize_tool_name(&format!("{server}__{raw_name}"));
        let descriptor = mcp_descriptor(compiler, server, &name, &tool, preapproved_tools)?;
        insert_descriptor(&mut discovered.descriptors, descriptor)?;
        if !discovered.index.contains_key(&name) {
            discovered
                .index
                .insert(name.clone(), (server.to_owned(), raw_name));
            discovered.tools.push((name, tool));
        }
    }
    Ok(discovered)
}

async fn reconnect_snapshot(
    snapshot: &SnapshotBinding,
    compiler: &ValidatorCompiler,
) -> anyhow::Result<DynClientService> {
    let service = match &snapshot.transport {
        SnapshotTransport::Stdio(processes) => {
            connect_stdio_snapshot(&snapshot.request, processes).await?
        }
        SnapshotTransport::RemoteHttp {
            headers,
            credential,
        } => {
            if let Some(credential) = credential {
                credential.authorize(snapshot.request.definition().name())?;
            }
            connect_http_snapshot(&snapshot.request, headers.as_ref(), credential.clone()).await?
        }
    };
    let server = snapshot.request.definition().name();
    let catalog_check = async {
        snapshot.request.authorize_current_definition()?;
        if let SnapshotTransport::RemoteHttp { credential: Some(credential), .. } = &snapshot.transport {
            credential.authorize_current(server).await?;
        }
        let tools = service.list_all_tools().await?;
        let discovered = compile_discovered_tools(
            compiler,
            server,
            tools,
            snapshot.request.definition().preapproved_tools(),
        )?;
        anyhow::ensure!(
            discovered.descriptors.len() == snapshot.catalog.tools().len()
                && discovered.descriptors.iter().all(|(name, actual)| {
                    snapshot
                        .catalog
                        .tools()
                        .get(name)
                        .is_some_and(|expected| expected.equivalent_to(actual))
                }),
            "MCP server {server:?} changed its catalog while reconnecting"
        );
        Ok::<_, anyhow::Error>(())
    };
    match catalog_check.await {
        Ok(()) => Ok(service),
        Err(error) => {
            if let Err(close_error) = service.cancel().await {
                return Err(anyhow!(
                    "MCP catalog validation failed ({error:#}) and temporary transport did not close: {close_error}"
                ));
            }
            Err(McpBindingError::IncompleteCatalog {
                server: server.to_owned(),
            }
            .into())
        }
    }
}

/// Expands `${VAR}` and `${VAR:-default}` placeholders in a remote MCP
/// server's `url` (per the process environment, same as its `env` map).
/// Tavily's config style embeds `${TAVILY_API_KEY}` directly in the URL and
/// additionally declares it in `env`; if the placeholder is still present
/// after process-env expansion, this substitutes it from the entry's own `env`
/// map, matching that convention. Any other `RemoteHttp` entry (e.g.
/// `surreal_memory`, which has no `TAVILY_API_KEY` at all) is left alone --
/// requiring a Tavily-specific key for every remote server was the bug that
/// took down the whole registry whenever a non-Tavily entry was present.
///
/// The Tavily substitution runs first, against the lenient expansion, so its
/// `env`-map indirection still works. Only afterwards is the result required
/// to be placeholder-free: an unexpanded `${...}` is a configuration error, not
/// a hostname, and must not reach the URL parser verbatim.
fn resolve_remote_http_url(
    name: &str,
    url: &str,
    env: &HashMap<String, String>,
) -> anyhow::Result<Url> {
    let mut expanded = expand_env_placeholders(url);
    if expanded.contains("${TAVILY_API_KEY}") {
        let api_key = env
            .get("TAVILY_API_KEY")
            .cloned()
            .filter(|key| !key.is_empty())
            .ok_or_else(|| anyhow!("remote MCP '{name}' missing TAVILY_API_KEY"))?;
        expanded = expanded.replace("${TAVILY_API_KEY}", &api_key);
    }
    let expanded = expand_env_placeholders_strict(&expanded)
        .with_context(|| format!("cannot resolve url for remote MCP '{name}'"))?;
    Url::parse(&expanded).with_context(|| format!("invalid url for remote MCP '{name}'"))
}

#[derive(Clone)]
pub struct McpRegistry {
    services: Arc<RwLock<HashMap<String, SharedClientService>>>,
    /// A delegated view pins concrete transports, not reconnectable identities.
    bound_services: Option<Arc<BoundServices>>,
    shutting_down: Arc<AtomicBool>,
    admission: Arc<RegistryAdmission>,
    cleanup: Arc<std::sync::Mutex<Option<Arc<RetainedMcpCleanup>>>>,
    server_config: Arc<RwLock<HashMap<String, McpServerEntry>>>,
    // namespaced_tool_name -> (server_name, tool_name)
    tool_index: Arc<RwLock<HashMap<String, (String, String)>>>,
    tools: Arc<RwLock<Vec<(String, Tool)>>>, // (namespaced_name, Tool)
    descriptors: Arc<RwLock<BTreeMap<String, Arc<ToolDescriptor>>>>,
    validator_compiler: Arc<ValidatorCompiler>,
    // namespaced_tool_name -> NativeTool
    native_tools: Arc<HashMap<String, Arc<dyn NativeTool>>>,
    /// Whether administrator definitions in this registry may back shared
    /// root transports. Sidecar destination catalogs keep this false.
    shared_transports_enabled: bool,
}

/// Registry composition must not turn an immutable delegation into a new grant.
#[derive(Debug, thiserror::Error)]
pub enum McpMergeError {
    #[error(transparent)]
    Collision(#[from] ToolCollision),
    #[error("cannot merge executable resources into a frozen MCP binding")]
    FrozenBinding,
}

impl std::fmt::Debug for McpRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpRegistry")
            .field(
                "tool_count",
                &self
                    .tools
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .len(),
            )
            .field(
                "service_count",
                &self
                    .services
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .len(),
            )
            .field("native_tool_count", &self.native_tools.len())
            .finish()
    }
}

impl McpRegistry {
    /// Register startup before running it. A canceled recipient requests closure,
    /// but the owner retains initialization until it returns and can be joined.
    async fn acquire_owned<T, F>(&self, future: F) -> anyhow::Result<T>
    where
        T: Send + 'static,
        F: std::future::Future<Output = anyhow::Result<T>> + Send + 'static,
    {
        let scope = crate::uar::runtime::lifecycle::current_scope();
        let lease = scope.as_ref().map(|scope| scope.admit()).transpose()?;
        let scope_cancel = scope.as_ref().map(|scope| scope.cancellation_token()).unwrap_or_default();
        let owner = self.clone();
        let (mut sender, receiver) = tokio::sync::oneshot::channel();
        let execution_scope = scope.clone();
        let task = RetainedMcpCleanup::start(async move {
            let initialize = async {
                let future = std::panic::AssertUnwindSafe(future).catch_unwind();
                tokio::pin!(future);
                let result = tokio::select! {
                    result = &mut future => result,
                    _ = sender.closed() => { owner.begin_shutdown(); future.await },
                    _ = scope_cancel.cancelled() => { owner.begin_shutdown(); future.await },
                };
                result.unwrap_or_else(|_| Err(anyhow!("MCP acquisition panicked")))
            };
            let result = if let Some(scope) = &execution_scope {
                scope.run_in_scope(initialize).await
            } else { initialize.await };
            let mut failures = Vec::new();
            match result {
                Ok(value) if !owner.shutting_down.load(Ordering::Acquire) => {
                    if sender.send(Ok(value)).is_err() {
                        if let Err(error) = owner.shutdown_report().await {
                            failures.push(error.to_string());
                        }
                    }
                }
                result => {
                    if let Err(error) = owner.shutdown_report().await {
                        failures.push(error.to_string());
                    }
                    let error = result.err().unwrap_or_else(|| anyhow!("MCP acquisition canceled"));
                    let error = if failures.is_empty() { error } else {
                        error.context("MCP acquired-prefix cleanup incomplete")
                    };
                    let _ = sender.send(Err(error));
                }
            }
            if let Some(scope) = &scope {
                for failure in &failures { scope.record_failure(failure.clone()); }
            }
            if let Some(lease) = lease { lease.complete(); }
            failures
        });
        self.admission.acquisitions.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(task);
        receiver.await.map_err(|_| anyhow!("MCP acquisition owner stopped; cleanup unconfirmed"))?
    }

    /// Recheck ambient authority without replacing the captured launch inputs.
    /// A cached global definition cannot outlive removal/restriction, and a
    /// skill declaration cannot alias a currently restricted destination.
    pub(crate) fn authorize_ambient_definition(&self, request: &McpBindingRequest, registered: bool, agent_bound: bool) -> Result<(), McpBindingError> {
        use super::catalog::{ServerDefinition, ServerSource};
        let definition = request.definition();
        let denied = || McpBindingError::Invalidated { server: definition.name().to_owned() };
        let entries = self.inspect_server_entries(|entries| entries).map_err(|_| denied())?;
        if registered {
            let current = entries.get(definition.name()).ok_or_else(denied)?;
            let current = ServerDefinition::new(definition.name().to_owned(), ServerSource::Global,
                current.clone(), definition.is_required(), definition.authentication().clone())
                .map_err(|_| denied())?;
            if current.config_hash() != definition.config_hash() { return Err(denied()); }
            if current.configuration().requires_agent_grant() && !agent_bound { return Err(denied()); }
            // Separately registered destinations retain their own administrator
            // policy even when they share an HTTP origin. An agent-bound lease
            // performs its additional persisted identity checks at dispatch.
            return Ok(());
        }
        let endpoint = |entry: &McpServerEntry| -> Option<Url> {
            let McpServerEntry::RemoteHttp { url, .. } = entry else { return None; };
            let environment = McpBindingEnvironment::resolve(request.environment().directory().to_path_buf(),
                request.environment().variables().clone(), entry).ok()?;
            Url::parse(&expand_from_environment(url, environment.variables()).ok()?).ok()
        };
        let selected_endpoint = endpoint(definition.configuration());
        for (name, entry) in entries.iter().filter(|(_, entry)| entry.requires_agent_grant()) {
            if name == definition.name()
                || selected_endpoint.as_ref().is_some_and(|selected| endpoint(entry).as_ref()
                    .is_some_and(|registered| same_http_origin(selected, registered)))
            {
                return Err(denied());
            }
        }
        Ok(())
    }

    pub(crate) fn attach_lifecycle(&self, lifecycle: McpLifecycle, generation: Uuid) {
        let services = self
            .services
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for slot in services.values() {
            slot.write()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .lifecycle = Some((lifecycle.clone(), generation));
        }
    }

    /// Connect one stdio server from immutable host inputs and discover all pages.
    /// No process-global env lookup or implicit command provisioning occurs here.
    ///
    /// # Errors
    /// Rejects wrong transport, unsupported sandbox, missing command/authentication,
    /// bounded handshake/discovery failure, invalid schemas and tool collisions.
    pub(crate) async fn connect_stdio_binding(
        request: Arc<McpBindingRequest>,
        processes: StdioProcessSupervisor,
    ) -> Result<ConnectedMcpServer, McpBindingError> {
        let server = request.definition().name().to_owned();
        let owner = Self::configured_empty();
        let initialized = owner.clone();
        owner.acquire_owned(async move {
            let service = connect_stdio_snapshot(&request, &processes).await?;
            Ok(initialized.connect_snapshot_binding(request, service, SnapshotTransport::Stdio(processes)).await?)
        }).await.map_err(|error| error.downcast_ref::<McpBindingError>().cloned()
            .unwrap_or(McpBindingError::ConnectionFailed { server }))
    }

    /// Connect one run-scoped HTTP server with request-owned headers. Header
    /// values never enter the serializable definition or global cache.
    pub(crate) async fn connect_http_binding_with_headers(
        request: Arc<McpBindingRequest>,
        headers: &super::runtime::RunHttpHeaders,
        credential: Option<super::runtime::RunMcpCredentialLease>,
    ) -> Result<ConnectedMcpServer, McpBindingError> {
        if let Some(credential) = &credential {
            credential.authorize(request.definition().name())?;
        }
        let server = request.definition().name().to_owned();
        let owner = Self::configured_empty();
        let initialized = owner.clone();
        let headers = headers.clone();
        owner.acquire_owned(async move {
            let service = connect_http_snapshot(&request, Some(&headers), credential.clone()).await?;
            Ok(initialized.connect_snapshot_binding(request, service, SnapshotTransport::RemoteHttp {
                headers: Some(headers), credential,
            }).await?)
        }).await.map_err(|error| error.downcast_ref::<McpBindingError>().cloned()
            .unwrap_or(McpBindingError::ConnectionFailed { server }))
    }

    async fn connect_snapshot_binding(
        &self,
        request: Arc<McpBindingRequest>,
        service: DynClientService,
        transport: SnapshotTransport,
    ) -> Result<ConnectedMcpServer, McpBindingError> {
        let server = request.definition().name().to_owned();
        let compiler = Arc::new(ValidatorCompiler::default());
        let configuration = request.definition().configuration().clone();
        let slot = new_service_slot(service, configuration.clone());
        self.services.write().unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(server.clone(), Arc::clone(&slot));
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(McpBindingError::ConnectionFailed { server });
        }
        let service = current_service(&slot);
        let discovery = async {
            request.authorize_current_definition()?;
            if let SnapshotTransport::RemoteHttp { credential: Some(credential), .. } = &transport {
                credential.authorize_current(&server).await?;
            }
            let tools = service.list_all_tools().await?;
            let discovered = compile_discovered_tools(
                &compiler,
                &server,
                tools,
                request.definition().preapproved_tools(),
            )?;
            let catalog = ServerToolCatalog::new(
                Arc::clone(request.definition()),
                discovered.descriptors.values().cloned(),
                true,
            )?;
            Ok::<_, anyhow::Error>((discovered, catalog))
        };
        let (discovered, catalog) = match discovery.await {
            Ok(discovered) => discovered,
            Err(_) => return Err(McpBindingError::IncompleteCatalog { server }),
        };
        slot.write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .snapshot = Some(Arc::new(SnapshotBinding {
            request,
            catalog: catalog.clone(),
            transport,
        }));
        *self.server_config.write().unwrap_or_else(std::sync::PoisonError::into_inner) = HashMap::from([(server, configuration)]);
        *self.tool_index.write().unwrap_or_else(std::sync::PoisonError::into_inner) = discovered.index;
        *self.tools.write().unwrap_or_else(std::sync::PoisonError::into_inner) = discovered.tools;
        *self.descriptors.write().unwrap_or_else(std::sync::PoisonError::into_inner) = discovered.descriptors;
        Ok(ConnectedMcpServer::new(self.clone(), catalog))
    }

    /// Create an empty registry with no MCP servers or tools.
    pub fn empty() -> Self {
        let validator_compiler = Arc::new(ValidatorCompiler::default());
        Self {
            services: Arc::new(RwLock::new(HashMap::new())),
            bound_services: None,
            shutting_down: Arc::new(AtomicBool::new(false)),
            admission: Arc::new(RegistryAdmission::default()),
            cleanup: Arc::default(),
            server_config: Arc::new(RwLock::new(HashMap::new())),
            tool_index: Arc::new(RwLock::new(HashMap::new())),
            tools: Arc::new(RwLock::new(Vec::new())),
            descriptors: Arc::new(RwLock::new(BTreeMap::new())),
            validator_compiler,
            native_tools: Arc::new(HashMap::new()),
            shared_transports_enabled: false,
        }
    }

    /// Load administrator-owned MCP declarations without opening shared
    /// transports. Sidecars use this as a destination allowlist: each run must
    /// still provide its own verified owner and credential lease before a
    /// connection can be established.
    pub fn catalog_from_file(path: &str) -> anyhow::Result<Self> {
        let resolved = resolve_mcp_config_path(path);
        let config = load_mcp_config(resolved)?;
        Self::catalog_from_config(&config)
    }

    /// Defer standalone connections until stored administrator policy has been
    /// hydrated. Sidecars must continue using the grant-only catalog constructor.
    pub(crate) fn configured_catalog_from_file(path: &str) -> anyhow::Result<Self> {
        let mut registry = Self::catalog_from_file(path)?;
        registry.shared_transports_enabled = true;
        Ok(registry)
    }

    /// Preserve standalone transport policy when no file catalog exists yet.
    pub(crate) fn configured_empty() -> Self {
        let mut registry = Self::empty();
        registry.shared_transports_enabled = true;
        registry
    }

    /// Retain validated definitions while leaving the executable registry
    /// empty. This separates administrator registration from run authority.
    pub fn catalog_from_config(config: &crate::mcp::config::McpConfig) -> anyhow::Result<Self> {
        config.validate_sandbox_policy()?;
        let registry = Self::empty();
        *registry
            .server_config
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = config.mcp_servers.clone();
        Ok(registry)
    }

    pub async fn load_from_file(path: &str) -> anyhow::Result<Self> {
        let resolved = resolve_mcp_config_path(path);
        let cfg = load_mcp_config(resolved)?;
        Self::from_config(&cfg).await
    }

    pub async fn from_config(cfg: &crate::mcp::config::McpConfig) -> anyhow::Result<Self> {
        cfg.validate_sandbox_policy()?;
        let owner = Self::configured_empty();
        let initialized = owner.clone();
        let cfg = cfg.clone();
        owner.acquire_owned(async move {
            initialized.initialize_configured(&cfg).await?;
            Ok(initialized)
        }).await
    }

    async fn initialize_configured(&self, cfg: &crate::mcp::config::McpConfig) -> anyhow::Result<()> {
        let admission = Arc::clone(&self.admission);
        // 1) connect all servers

        for (name, entry) in &cfg.mcp_servers {
            anyhow::ensure!(!self.shutting_down.load(Ordering::Acquire), "MCP acquisition canceled");
            if entry.requires_agent_grant() { continue; }
            let svc = match Self::connect_configured_server(name, entry, &admission.processes).await {
                Ok(svc) => svc,
                Err(e) => {
                    crate::uar::telemetry::metrics::set_mcp_server_status(name, false);
                    tracing::warn!(server = %name, error = ?e, "MCP server failed to connect; skipping it, registry continues without it");
                    continue;
                }
            };
            crate::uar::telemetry::metrics::set_mcp_server_status(name, true);
            self.services.write().unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(name.clone(), new_service_slot(svc, entry.clone()));
        }

        // 2) list tools + build index
        let mut all_tools: Vec<(String, Tool)> = Vec::new();
        let mut tool_index: HashMap<String, (String, String)> = HashMap::new();
        let mut descriptors = BTreeMap::new();
        let validator_compiler = Arc::new(ValidatorCompiler::default());

        let services = self.services.read().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        for (server_name, service_slot) in &services {
            anyhow::ensure!(!self.shutting_down.load(Ordering::Acquire), "MCP acquisition canceled");
            let svc = current_service(service_slot);
            // list_tools exists on the rmcp running service in examples
            let result = match svc.list_tools(Default::default()).await {
                Ok(result) => result,
                Err(e) => {
                    tracing::warn!(server = %server_name, error = ?e, "tools/list failed for MCP server; skipping its tools, registry continues without them");
                    continue;
                }
            };

            // `cfg` is the administrator's mcp.json, so its list is honoured.
            let preapproved_tools = cfg
                .mcp_servers
                .get(server_name)
                .map(McpServerEntry::preapproved_tools)
                .cloned()
                .unwrap_or_default();
            warn_unmatched_preapprovals(
                server_name,
                &preapproved_tools,
                result.tools.iter().map(|tool| tool.name.as_ref()),
            );
            for t in result.tools {
                let tool_name = t.name.to_string();
                // Sanitize tool name for OpenAI compatibility
                // OpenAI requires: ^[a-zA-Z0-9_-]+$ (no colons, dots, or special chars)
                // Replace :: with __ for namespacing, and sanitize any other invalid chars
                let ns_name = Self::sanitize_tool_name(&format!("{server_name}__{tool_name}"));
                insert_descriptor(
                    &mut descriptors,
                    mcp_descriptor(
                        &validator_compiler,
                        server_name,
                        &ns_name,
                        &t,
                        &preapproved_tools,
                    )?,
                )?;
                tool_index.insert(ns_name.clone(), (server_name.clone(), tool_name));
                all_tools.push((ns_name, t));
            }
        }

        *self.server_config.write().unwrap_or_else(std::sync::PoisonError::into_inner) = cfg.mcp_servers.clone();
        *self.tool_index.write().unwrap_or_else(std::sync::PoisonError::into_inner) = tool_index;
        *self.tools.write().unwrap_or_else(std::sync::PoisonError::into_inner) = all_tools;
        *self.descriptors.write().unwrap_or_else(std::sync::PoisonError::into_inner) = descriptors;
        Ok(())
    }

    /// Connects a single configured MCP server. Split out of `from_config` so
    /// one server's failure (bad URL, unreachable process, missing key) can
    /// be caught and logged per-server instead of aborting the whole
    /// registry load -- previously any single misconfigured entry (e.g. a
    /// non-Tavily `RemoteHttp` server tripping the old hardcoded
    /// `TAVILY_API_KEY` requirement) took every other server down with it.
    async fn connect_configured_server(
        name: &str,
        entry: &McpServerEntry,
        processes: &StdioProcessSupervisor,
    ) -> anyhow::Result<DynClientService> {
        entry.validate_sandbox_policy(name)?;
        anyhow::ensure!(!entry.requires_agent_grant(), "MCP destination requires an agent-bound run grant");
        match entry {
            McpServerEntry::Stdio {
                command, args, env, ..
            } => {
                let env = expand_env_map(env);

                let mut command_path = resolve_mcp_command(command);
                // Provisioning: only attempted when the configured
                // command isn't already resolvable (preserves the fast
                // path for the common case where it's already
                // installed). A curated ToolSpec exists for `kreuzberg`;
                // any other name gets an Adopt-only spec, so this never
                // silently installs something for an uncurated tool —
                // it just surfaces a clearer error than the raw spawn
                // failure below would.
                if !crate::uar::orchestrator::provisioning::is_on_path(
                    &command_path.to_string_lossy(),
                ) {
                    let spec = crate::uar::orchestrator::provisioning::known_tool_spec(command);
                    let opts = crate::uar::orchestrator::provisioning::ProvisionOptions::default();
                    match crate::uar::orchestrator::provisioning::ToolProvisioner::resolve(
                        &spec, &opts,
                    )
                    .await
                    {
                        Ok(outcome) => {
                            tracing::info!(
                                server = %name,
                                command = %command,
                                strategy = ?outcome.strategy,
                                path = %outcome.path.display(),
                                "provisioned MCP server command"
                            );
                            command_path = outcome.path;
                        }
                        Err(e) => {
                            tracing::warn!(
                                server = %name,
                                command = %command,
                                error = %e,
                                "could not provision MCP server command; falling back to spawning it as configured"
                            );
                        }
                    }
                }
                let cmd = stdio_child_command(&command_path, args, env);

                let transport = processes.spawn(cmd)?;
                let receipt = transport.receipt();
                match super::interaction::RunMcpClient::default().serve(transport).await {
                    Ok(service) => Ok(service),
                    Err(error) => {
                        drop(error);
                        receipt.wait().await.context("MCP failed handshake child did not reap")?;
                        Err(anyhow!("failed to connect stdio MCP server '{name}'"))
                    }
                }
            }

            McpServerEntry::RemoteHttp { .. } => connect_configured_http(name, entry).await,
        }
    }

    /// Creates an empty registry for testing.
    pub fn new_empty() -> Self {
        Self::empty()
    }

    /// Creates a registry with a single test tool.
    pub fn new_with_test_tool(name: &str, description: &str) -> Self {
        Self::new_with_test_tool_annotations(name, description, ToolAnnotations::new())
            .expect("the static test tool schema is valid")
    }

    /// Creates a registry with one annotated test tool.
    ///
    /// # Errors
    ///
    /// Returns an assembly error if the static schema or generated descriptor
    /// is invalid.
    pub fn new_with_test_tool_annotations(
        name: &str,
        description: &str,
        annotations: ToolAnnotations,
    ) -> Result<Self, ToolAssemblyError> {
        Self::new_with_test_tool_for_server("test", name, description, annotations)
    }

    /// Creates a registry with one annotated test tool under `server`.
    ///
    /// # Errors
    ///
    /// Returns an assembly error if the static schema or generated descriptor
    /// is invalid.
    pub fn new_with_test_tool_for_server(
        server: &str,
        name: &str,
        description: &str,
        annotations: ToolAnnotations,
    ) -> Result<Self, ToolAssemblyError> {
        let ns_name = Self::sanitize_tool_name(&format!("{server}__{name}"));
        // rmcp 1.8: Tool is #[non_exhaustive] -- struct-literal syntax (even
        // with ..Default::default()) is rejected cross-crate; use Tool::new.
        let tool = Tool::new(
            name.to_string(),
            description.to_string(),
            serde_json::json!({
                "type": "object",
                "properties": {
                    "mirror": { "type": "string" }
                },
                "required": ["mirror"]
            })
            .as_object()
            .unwrap()
            .clone(),
        )
        .with_annotations(annotations);

        let validator_compiler = Arc::new(ValidatorCompiler::default());
        let descriptor = mcp_descriptor(
            &validator_compiler,
            server,
            &ns_name,
            &tool,
            &BTreeSet::new(),
        )?;
        let tools = vec![(ns_name.clone(), tool)];
        let mut tool_index = HashMap::new();
        tool_index.insert(ns_name.clone(), (server.to_string(), name.to_string()));
        let descriptors = BTreeMap::from([(ns_name, descriptor)]);

        Ok(Self {
            services: Arc::new(RwLock::new(HashMap::new())),
            bound_services: None,
            shutting_down: Arc::new(AtomicBool::new(false)),
            admission: Arc::new(RegistryAdmission::default()),
            cleanup: Arc::default(),
            server_config: Arc::new(RwLock::new(HashMap::new())),
            tool_index: Arc::new(RwLock::new(tool_index)),
            tools: Arc::new(RwLock::new(tools)),
            descriptors: Arc::new(RwLock::new(descriptors)),
            validator_compiler,
            native_tools: Arc::new(HashMap::new()),
            shared_transports_enabled: true,
        })
    }

    /// Sanitize tool names for `OpenAI` API compatibility.
    fn sanitize_tool_name(name: &str) -> String {
        let mut sanitized: String = name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                    c
                } else {
                    // Replace dots, colons, and any other invalid chars with underscore
                    '_'
                }
            })
            .collect();
        if sanitized
            .as_bytes()
            .first()
            .is_none_or(|first| !first.is_ascii_alphabetic())
        {
            sanitized.insert(0, 't');
        }
        if sanitized.len() > 64 {
            let digest = Sha256::digest(name.as_bytes());
            let mut suffix = String::with_capacity(12);
            use std::fmt::Write as _;
            for byte in &digest[..6] {
                write!(&mut suffix, "{byte:02x}").expect("writing to a String cannot fail");
            }
            sanitized.truncate(51);
            sanitized.push('_');
            sanitized.push_str(&suffix);
        }
        sanitized
    }

    /// Return namespaced tools as `(namespaced_name, Tool)`
    pub fn tools(&self) -> Vec<(String, Tool)> {
        self.tools
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn descriptor_map(&self) -> BTreeMap<String, Arc<ToolDescriptor>> {
        self.descriptors
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Return compiled descriptors in provider-name order.
    pub fn descriptors(&self) -> Vec<Arc<ToolDescriptor>> {
        self.descriptors
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .cloned()
            .collect()
    }

    /// Look up one compiled descriptor by provider-visible name.
    pub fn descriptor(&self, provider_name: &str) -> Option<Arc<ToolDescriptor>> {
        self.descriptors
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(provider_name)
            .cloned()
    }

    /// Return configured MCP server names.
    pub fn server_names(&self) -> Vec<String> {
        self.services
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keys()
            .cloned()
            .collect()
    }

    /// Freeze the selected descriptors and exact live transports for delegation.
    /// Re-list selected remote tools on those same transports to reject a
    /// configuration/catalog replacement racing snapshot capture. New tools
    /// are not added. This view cannot connect, reconnect, merge, or add tools.
    ///
    /// # Errors
    /// Refuses missing/closed bindings, changed descriptors, or failed discovery.
    pub async fn freeze_bindings(&self) -> anyhow::Result<Self> {
        if self.bound_services.is_some() {
            self.require_bound_servers(self.server_names().iter().map(String::as_str))?;
            return Ok(self.filtered(None, None));
        }
        if self.shutting_down.load(Ordering::Acquire) {
            anyhow::bail!("MCP registry is shutting down");
        }
        let mut frozen = self.filtered(None, None);
        let slots = frozen
            .services
            .read()
            .map_err(|_| anyhow!("MCP service index unavailable"))?
            .clone();
        let mut connections = HashMap::new();
        for (name, slot) in &slots {
            authorize_service_slot(slot, name)?;
            authorize_current_service_slot(slot, name).await?;
            let service = current_service(slot);
            validate_bound_service(slot, &service)?;
            connections.insert(name.clone(), service);
        }
        let descriptors = frozen.descriptors();
        let tool_index = frozen
            .tool_index
            .read()
            .map_err(|_| anyhow!("MCP tool index unavailable"))?
            .clone();
        for (server, _) in tool_index.values() {
            if !connections.contains_key(server) {
                anyhow::bail!("Selected MCP tool has no live binding");
            }
        }
        for (server, service) in &connections {
            let selected = descriptors
                .iter()
                .filter(|descriptor| descriptor.server.as_deref() == Some(server.as_str()))
                .collect::<Vec<_>>();
            if selected.is_empty() {
                continue;
            }
            let discovered = service
                .list_all_tools()
                .await
                .context("Frozen MCP catalog discovery failed")?;
            for descriptor in selected {
                let (_, raw_name) = tool_index
                    .get(&descriptor.provider_name)
                    .ok_or_else(|| anyhow!("Selected MCP descriptor has no tool identity"))?;
                let tool = discovered
                    .iter()
                    .find(|tool| tool.name.as_ref() == raw_name.as_str())
                    .ok_or_else(|| anyhow!("Selected MCP tool disappeared during binding"))?;
                // This check detects server-side drift. The approval waiver was
                // decided by the host when the descriptor was built, so carry it
                // over rather than re-deriving it from configuration here.
                let preapproved = if descriptor.approval_class == ApprovalClass::NotRequired {
                    BTreeSet::from([raw_name.clone()])
                } else {
                    BTreeSet::new()
                };
                let current = mcp_descriptor(
                    &frozen.validator_compiler,
                    server,
                    &descriptor.provider_name,
                    tool,
                    &preapproved,
                )?;
                if !descriptor.equivalent_to(&current) {
                    anyhow::bail!("Selected MCP descriptor changed during binding");
                }
            }
        }
        frozen.bound_services = Some(Arc::new(BoundServices {
            connections,
            closed: tokio_util::sync::CancellationToken::new(),
        }));
        *frozen
            .server_config
            .write()
            .map_err(|_| anyhow!("MCP configuration index unavailable"))? = HashMap::new();
        frozen.require_bound_servers(frozen.server_names().iter().map(String::as_str))?;
        Ok(frozen)
    }

    /// Whether this registry is a captured connection view, not a catalog that
    /// may establish connections from configuration or environment variables.
    pub fn has_frozen_bindings(&self) -> bool {
        self.bound_services.is_some()
    }

    /// Validate inherited dependencies without starting or reconfiguring them.
    ///
    /// # Errors
    /// Refuses a non-frozen registry or any unavailable/replaced connection.
    pub fn require_bound_servers<'a>(
        &self,
        servers: impl IntoIterator<Item = &'a str>,
    ) -> anyhow::Result<()> {
        let bindings = self
            .bound_services
            .as_ref()
            .ok_or_else(|| anyhow!("MCP bindings are not frozen"))?;
        if bindings.closed.is_cancelled() || self.shutting_down.load(Ordering::Acquire) {
            anyhow::bail!("Frozen MCP view is closed");
        }
        let slots = self
            .services
            .read()
            .map_err(|_| anyhow!("MCP service index unavailable"))?;
        for server in servers {
            let service = bindings
                .connections
                .get(server)
                .ok_or_else(|| anyhow!("Required MCP binding is unavailable"))?;
            let slot = slots
                .get(server)
                .ok_or_else(|| anyhow!("Required MCP service slot is unavailable"))?;
            authorize_service_slot(slot, server)?;
            validate_bound_service(slot, service)?;
        }
        Ok(())
    }

    /// Return whether the namespaced tool is backed by an in-process native tool.
    pub fn is_native_tool(&self, namespaced_name: &str) -> bool {
        self.native_tools.contains_key(namespaced_name)
    }

    /// A delegated executable view cannot transfer an agent-restricted lease
    /// to another agent, even under the same verified owner.
    pub(crate) fn matches_agent(&self, artifact: &crate::uar::domain::artifact::AgentArtifact) -> bool {
        let Ok(services) = self.services.read() else { return false; };
        services.values().all(|slot| slot.read().is_ok_and(|state| {
            state.snapshot.as_ref().is_none_or(|snapshot| match &snapshot.transport {
                SnapshotTransport::RemoteHttp { credential, .. } =>
                    credential.as_ref().is_none_or(|lease| lease.matches_agent(artifact)),
                SnapshotTransport::Stdio(_) => true,
            })
        }))
    }

    /// Check the actual captured implementation, not a descriptor's effect.
    pub(crate) fn check_native_thread_policy(
        &self,
        name: &str,
        policy: &crate::uar::runtime::thread::policy_intersection::ThreadPolicy,
    ) -> anyhow::Result<()> {
        self.native_tools
            .get(name)
            .ok_or_else(|| anyhow!("In-process tool is unavailable"))?
            .check_thread_policy(policy)
    }

    /// Governed contextual entry for in-process tools only. Remote MCP keeps
    /// its frozen connection/preflight path and cannot enter this adapter.
    pub(crate) async fn call_native_with_context(
        &self,
        name: &str,
        arguments: Value,
        context: &crate::uar::runtime::native_skill::NativeExecutionContext,
    ) -> anyhow::Result<Value> {
        let registry = self.clone();
        let name = name.to_owned();
        let context = context.clone();
        self.admission.execute_owned(tokio_util::sync::CancellationToken::new(), async move {
            registry.call_native_owned(&name, arguments, &context).await
        }).await
    }

    async fn call_native_owned(
        &self,
        name: &str,
        arguments: Value,
        context: &crate::uar::runtime::native_skill::NativeExecutionContext,
    ) -> anyhow::Result<Value> {
        if self.bound_services.as_ref().is_some_and(|bindings| {
            bindings.closed.is_cancelled() || self.shutting_down.load(Ordering::Acquire)
        }) {
            anyhow::bail!("Frozen MCP view is closed");
        }
        let tool = self
            .native_tools
            .get(name)
            .ok_or_else(|| anyhow!("In-process tool is unavailable"))?;
        if let Some(policy) = &context.thread_policy {
            anyhow::ensure!(
                context
                    .verified_owner
                    .as_ref()
                    .is_some_and(|owner| owner.user_id() == policy.owner_id()),
                "In-process tool has no matching verified owner"
            );
            tool.check_thread_policy(policy)?;
        }
        // NativeTool has no cancellation acknowledgement contract. Retain the
        // admitted future until its real result, even if its caller disappears.
        if uses_managed_sandbox(tool.as_ref()) {
            return tool.call_with_context(arguments, context).await;
        }
        HostDispatch::enter(tool.call_with_context(arguments, context)).await?
    }

    /// Resolve the backing MCP server and raw tool name for a namespaced tool.
    pub fn resolve_mcp_tool(&self, namespaced_name: &str) -> Option<(String, String)> {
        self.tool_index
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(namespaced_name)
            .cloned()
    }

    /// Return persisted runtime MCP definitions without exposing connected handles.
    pub fn server_entries(&self) -> HashMap<String, McpServerEntry> {
        // A delegated connection is not authority to reconnect from a recipe.
        if self.bound_services.is_some() {
            return HashMap::new();
        }
        let mut entries = self
            .server_config
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        for (name, service_slot) in self
            .services
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
        {
            entries.insert(name.clone(), current_reconnect_entry(service_slot).0);
        }
        entries
    }

    /// Snapshot the live transport recipes under their owning locks. The host
    /// callback must project non-secret fields and must not mutate the registry.
    pub(crate) fn inspect_server_entries<R>(
        &self,
        inspect: impl FnOnce(HashMap<String, McpServerEntry>) -> R,
    ) -> anyhow::Result<R> {
        anyhow::ensure!(self.bound_services.is_none(), "bound registry has no administration inventory");
        let configured = self.server_config.read().map_err(|_| anyhow!("MCP configuration unavailable"))?;
        let services = self.services.read().map_err(|_| anyhow!("MCP services unavailable"))?;
        let slots = services.iter().map(|(name, slot)| {
            slot.read().map(|guard| (name, guard)).map_err(|_| anyhow!("MCP service state unavailable"))
        }).collect::<anyhow::Result<Vec<_>>>()?;
        let mut entries = configured.clone();
        for (name, slot) in &slots {
            entries.insert((*name).clone(), slot.reconnect_entry.clone());
        }
        Ok(inspect(entries))
    }

    /// Add or replace one MCP server and immediately refresh its advertised tools.
    pub async fn upsert_server(&self, name: String, entry: McpServerEntry) -> anyhow::Result<()> {
        let registry = self.clone();
        self.admission.execute_owned(tokio_util::sync::CancellationToken::new(), async move {
            registry.upsert_server_owned(name, entry).await
        }).await
    }

    async fn upsert_server_owned(&self, name: String, entry: McpServerEntry) -> anyhow::Result<()> {
        if self.bound_services.is_some() {
            anyhow::bail!("Cannot replace a frozen MCP binding");
        }
        let _admission = self.admission.enter()?;
        entry.validate_sandbox_policy(&name)?;
        if !self.shared_transports_enabled || entry.requires_agent_grant() {
            // Retiring the old slot also closes executable filtered views;
            // catalog-only registration never initializes a destination.
            self.remove_server(&name);
            self.server_config.write().map_err(|_| anyhow!("MCP configuration unavailable"))?
                .insert(name, entry);
            return Ok(());
        }
        // A merged/filtered registry may own an independent service index but
        // share this slot. Register before replacement I/O so shutdown through
        // any view cannot declare the slot closed while a producer remains.
        let mut slot_updates = self
            .services
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&name)
            .cloned()
            .map(|slot| begin_slot_update(&slot))
            .transpose()?
            .into_iter()
            .collect::<Vec<_>>();
        let service = Self::connect_configured_server(&name, &entry, &self.admission.processes)
            .await
            .context("MCP server handshake failed")?;
        let mut pending = PendingClientService::new(service, Arc::clone(&self.admission));
        let result = pending
            .service()
            .list_tools(Default::default())
            .await
            .with_context(|| format!("tools/list failed for MCP server '{name}'"))?;

        let mut discovered = Vec::new();
        let mut indexed = Vec::new();
        let mut discovered_descriptors = Vec::new();
        // Upserts come from administrator configuration (mcp.json or the
        // admin settings store), so the entry's list is honoured.
        warn_unmatched_preapprovals(
            &name,
            entry.preapproved_tools(),
            result.tools.iter().map(|tool| tool.name.as_ref()),
        );
        for tool in result.tools {
            let raw_name = tool.name.to_string();
            let namespaced = Self::sanitize_tool_name(&format!("{name}__{raw_name}"));
            discovered_descriptors.push(mcp_descriptor(
                &self.validator_compiler,
                &name,
                &namespaced,
                &tool,
                entry.preapproved_tools(),
            )?);
            indexed.push((namespaced.clone(), (name.clone(), raw_name)));
            discovered.push((namespaced, tool));
        }

        let mut next_descriptors = self
            .descriptors
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        next_descriptors
            .retain(|_, descriptor| descriptor.server.as_deref() != Some(name.as_str()));
        for descriptor in discovered_descriptors {
            insert_descriptor(&mut next_descriptors, descriptor)?;
        }

        let replaced_slot = {
            let mut services = self
                .services
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if self.shutting_down.load(Ordering::Acquire)
                || self.admission.closed.load(Ordering::Acquire)
            {
                return Err(anyhow!("MCP registry is shutting down"));
            }
            if let Some(service_slot) = services.get(&name) {
                // Another admitted upsert may have installed this name after
                // our initial lookup. Register with the actual shared slot
                // before publishing a replacement into it.
                if !slot_updates
                    .iter()
                    .any(|guard| Arc::ptr_eq(&guard.slot, service_slot))
                {
                    slot_updates.push(begin_slot_update(service_slot)?);
                }
                let service = pending.take();
                let installed = replace_configured_service(service_slot, service, entry.clone());
                Some((Arc::clone(service_slot), installed))
            } else {
                let service = pending.take();
                services.insert(name.clone(), new_service_slot(service, entry.clone()));
                None
            }
        };
        if let Some((slot, installed)) = replaced_slot {
            reap_retired_services(&slot).await?;
            if !installed {
                return Err(anyhow!("MCP server is shutting down"));
            }
        }
        self.server_config
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(name.clone(), entry);
        {
            let mut index = self
                .tool_index
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            index.retain(|_, (server, _)| server != &name);
            index.extend(indexed);
        }
        {
            let mut tools = self
                .tools
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            tools.retain(|(tool_name, _)| {
                self.native_tools.contains_key(tool_name)
                    || self
                        .tool_index
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .get(tool_name)
                        .is_some_and(|(server, _)| server != &name)
            });
            tools.extend(discovered);
        }
        *self
            .descriptors
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = next_descriptors;
        crate::uar::telemetry::metrics::set_mcp_server_status(&name, true);
        Ok(())
    }

    /// Remove one MCP server and every tool it contributed.
    pub fn remove_server(&self, name: &str) -> bool {
        if self.bound_services.is_some() {
            return false;
        }
        let Ok(_admission) = self.admission.enter() else {
            return false;
        };
        let removed = {
            let mut services = self
                .services
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match services.remove(name) {
                Some(slot) => {
                    // Transfer ownership before releasing the index lock, so
                    // shutdown must see either the live map entry or this queue.
                    self.admission.retire_slot(slot);
                    true
                }
                None => false,
            }
        };
        self.server_config
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(name);
        let removed_names = {
            let mut index = self
                .tool_index
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let names = index
                .iter()
                .filter(|(_, (server, _))| server == name)
                .map(|(tool, _)| tool.clone())
                .collect::<std::collections::HashSet<_>>();
            index.retain(|_, (server, _)| server != name);
            names
        };
        self.tools
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|(tool, _)| !removed_names.contains(tool));
        self.descriptors
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|_, descriptor| descriptor.server.as_deref() != Some(name));
        crate::uar::telemetry::metrics::set_mcp_server_status(name, false);
        removed
    }

    /// Cancel every connected MCP transport and retain the joined cleanup
    /// result. A failed join remains observable to the trusted host.
    pub(crate) async fn shutdown_report(&self) -> anyhow::Result<()> {
        self.begin_shutdown();
        // A borrower closes its own view, never its parent's shared transport.
        if let Some(bindings) = &self.bound_services {
            bindings.closed.cancel();
            return Ok(());
        }
        let cleanup = {
            let mut retained = self.cleanup.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            Arc::clone(retained.get_or_insert_with(|| {
                let registry = self.clone();
                RetainedMcpCleanup::start(async move { registry.shutdown_owned().await })
            }))
        };
        let failures = cleanup.wait().await;
        if failures.is_empty() { Ok(()) }
        else { Err(anyhow!("MCP shutdown incomplete: {}", failures.join("; "))) }
    }

    async fn shutdown_owned(&self) -> Vec<String> {
        self.shutting_down.store(true, Ordering::Release);
        let services = self
            .services
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|(name, slot)| (name.clone(), Arc::clone(slot)))
            .collect::<Vec<_>>();

        // Admission closure plus this join prove no caller retains a live
        // operation before the consuming service owners are taken.
        let mut failures = self.admission.join().await;

        for (name, slot) in services {
            failures.extend(close_service_slot(&slot).await);
            crate::uar::telemetry::metrics::set_mcp_server_status(&name, false);
            tracing::info!(server = %name, "MCP transport shut down");
        }
        if self.admission.processes.shutdown().await.is_err() {
            failures.push("MCP configured child process cleanup failed".to_owned());
        }
        failures
    }

    /// Compatibility shutdown for owners that cannot yet propagate cleanup
    /// reports. The report path is used by the host lifecycle finalizer.
    #[cfg(test)]
    pub(crate) async fn shutdown(&self) {
        if let Err(error) = self.shutdown_report().await {
            tracing::error!(error = %error, "MCP shutdown did not complete cleanly");
        }
    }

    /// Begin revocation without awaiting, including from an owning drop guard.
    /// `shutdown` must still be awaited to prove transport closure.
    pub(crate) fn begin_shutdown(&self) {
        if let Some(bindings) = &self.bound_services {
            bindings.closed.cancel();
            return;
        }
        let services = self
            .services
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.shutting_down.store(true, Ordering::Release);
        self.admission.close();
        for slot in services.values() {
            begin_service_shutdown(slot);
        }
    }

    /// Merge another registry into this one, returning a deduplicated registry.
    /// This is used to combine global tools with skill-specific tools.
    ///
    /// # Errors
    ///
    /// Returns a collision for incompatible descriptors, or rejects composition
    /// involving a frozen connection view. Delegation only supports filtering.
    pub fn merge(&self, other: &McpRegistry) -> Result<Self, McpMergeError> {
        if self.bound_services.is_some() || other.bound_services.is_some() {
            return Err(McpMergeError::FrozenBinding);
        }
        let mut descriptors = self.descriptor_map();
        for descriptor in other.descriptors() {
            if let Some(existing) = descriptors.get(&descriptor.provider_name) {
                if !existing.equivalent_to(&descriptor) {
                    return Err(ToolCollision {
                        provider_name: descriptor.provider_name.clone(),
                    }
                    .into());
                }
            } else {
                descriptors.insert(descriptor.provider_name.clone(), descriptor);
            }
        }

        let mut services = self
            .services
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        services.extend(
            other
                .services
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
        );

        let mut server_config = self.server_entries();
        server_config.extend(other.server_entries());

        let mut tool_index = self
            .tool_index
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        for (name, target) in other
            .tool_index
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
        {
            tool_index
                .entry(name.clone())
                .or_insert_with(|| target.clone());
        }

        let mut tools = self.tools().into_iter().collect::<BTreeMap<_, _>>();
        for (name, tool) in other.tools() {
            tools.entry(name).or_insert(tool);
        }
        let tools = tools.into_iter().collect();

        let mut native_tools = (*self.native_tools).clone();
        for (name, tool) in other.native_tools.iter() {
            native_tools
                .entry(name.clone())
                .or_insert_with(|| Arc::clone(tool));
        }

        Ok(Self {
            services: Arc::new(RwLock::new(services)),
            bound_services: None,
            shutting_down: Arc::new(AtomicBool::new(
                self.shutting_down.load(Ordering::Acquire)
                    || other.shutting_down.load(Ordering::Acquire),
            )),
            admission: Arc::new(RegistryAdmission::default()),
            cleanup: Arc::default(),
            server_config: Arc::new(RwLock::new(server_config)),
            tool_index: Arc::new(RwLock::new(tool_index)),
            tools: Arc::new(RwLock::new(tools)),
            descriptors: Arc::new(RwLock::new(descriptors)),
            validator_compiler: Arc::clone(&self.validator_compiler),
            native_tools: Arc::new(native_tools),
            shared_transports_enabled: self.shared_transports_enabled
                || other.shared_transports_enabled,
        })
    }

    /// Return a registry narrowed to the server and tool sets allowed by the
    /// resolved run policy.
    ///
    /// `None` means "all currently registered values" while `Some(empty)`
    /// means "none". Native tools are governed by `allowed_tools` because they
    /// do not belong to an MCP server.
    #[must_use]
    pub fn filtered(
        &self,
        allowed_servers: Option<&std::collections::HashSet<String>>,
        allowed_tools: Option<&std::collections::HashSet<String>>,
    ) -> Self {
        let server_allowed =
            |server: &str| allowed_servers.is_none_or(|allowed| allowed.contains(server));
        let tool_allowed = |tool: &str| allowed_tools.is_none_or(|allowed| allowed.contains(tool));

        let services = self
            .services
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter(|(name, _)| server_allowed(name))
            .map(|(name, service)| (name.clone(), Arc::clone(service)))
            .collect();
        let server_config = self
            .server_entries()
            .into_iter()
            .filter(|(name, _)| server_allowed(name))
            .map(|(name, config)| (name.clone(), config.clone()))
            .collect();
        let tool_index = self
            .tool_index
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter(|(name, (server, _))| server_allowed(server) && tool_allowed(name))
            .map(|(name, target)| (name.clone(), target.clone()))
            .collect::<HashMap<_, _>>();
        let native_tools = self
            .native_tools
            .iter()
            .filter(|(name, _)| tool_allowed(name))
            .map(|(name, tool)| (name.clone(), Arc::clone(tool)))
            .collect::<HashMap<_, _>>();
        let tools: Vec<(String, Tool)> = self
            .tools()
            .into_iter()
            .filter(|(name, _)| {
                tool_allowed(name)
                    && (native_tools.contains_key(name) || tool_index.contains_key(name))
            })
            .collect();
        let retained_names = tools
            .iter()
            .map(|(name, _)| name.clone())
            .collect::<std::collections::HashSet<_>>();
        let descriptors = self
            .descriptors()
            .into_iter()
            .filter(|descriptor| retained_names.contains(&descriptor.provider_name))
            .map(|descriptor| (descriptor.provider_name.clone(), descriptor))
            .collect();

        Self {
            services: Arc::new(RwLock::new(services)),
            bound_services: self.bound_services.as_ref().map(|bindings| {
                Arc::new(BoundServices {
                    connections: bindings
                        .connections
                        .iter()
                        .filter(|(name, _)| server_allowed(name))
                        .map(|(name, service)| (name.clone(), service.clone()))
                        .collect(),
                    closed: bindings.closed.child_token(),
                })
            }),
            shutting_down: Arc::clone(&self.shutting_down),
            admission: Arc::clone(&self.admission),
            cleanup: Arc::default(),
            server_config: Arc::new(RwLock::new(server_config)),
            tool_index: Arc::new(RwLock::new(tool_index)),
            tools: Arc::new(RwLock::new(tools)),
            descriptors: Arc::new(RwLock::new(descriptors)),
            validator_compiler: Arc::clone(&self.validator_compiler),
            native_tools: Arc::new(native_tools),
            shared_transports_enabled: self.shared_transports_enabled,
        }
    }

    /// Add an in-process runtime tool and its compiled descriptor.
    ///
    /// # Errors
    ///
    /// Returns an assembly error for an invalid schema or a provider-name
    /// collision.
    pub fn with_native_tool(self, tool: Arc<dyn NativeTool>) -> Result<Self, ToolAssemblyError> {
        if self.bound_services.is_some() {
            return Err(ToolAssemblyError::FrozenBinding);
        }
        let ns_name = Self::sanitize_tool_name(&format!("native__{}", tool.name()));
        let descriptor = native_tool_descriptor(&self.validator_compiler, &ns_name, tool.as_ref())?;
        let mut descriptors = self.descriptor_map();
        insert_descriptor(&mut descriptors, descriptor)?;

        let mut tools = self.tools();
        let mcp_tool = Tool::new(
            tool.name().to_string(),
            tool.description().to_string(),
            tool.schema()
                .as_object()
                .unwrap_or(&serde_json::Map::new())
                .clone(),
        );
        tools.push((ns_name.clone(), mcp_tool));

        let mut native_tools = (*self.native_tools).clone();
        native_tools.insert(ns_name, tool);

        Ok(Self {
            services: self.services, // Keep ref
            bound_services: self.bound_services,
            shutting_down: self.shutting_down,
            admission: self.admission,
            cleanup: self.cleanup,
            server_config: self.server_config,
            tool_index: self.tool_index, // Keep ref
            tools: Arc::new(RwLock::new(tools)),
            descriptors: Arc::new(RwLock::new(descriptors)),
            validator_compiler: self.validator_compiler,
            native_tools: Arc::new(native_tools),
            shared_transports_enabled: self.shared_transports_enabled,
        })
    }

    /// Whether this registry's administrator definitions may establish shared
    /// root transports without a request-owned grant.
    pub(crate) const fn shared_transports_enabled(&self) -> bool {
        self.shared_transports_enabled
    }

    pub fn openai_tools_json(&self) -> Vec<serde_json::Value> {
        self.descriptors()
            .into_iter()
            .filter(|descriptor| descriptor.exposure == Exposure::Eager)
            .map(|descriptor| descriptor.openai_tool_json())
            .collect()
    }

    /// Execute a namespaced tool, e.g. "`time__now`" or "`tavily__search`".
    #[tracing::instrument(
        name = "tool.call",
        skip(self, arguments),
        fields(tool = %namespaced_tool),
    )]
    pub async fn call_namespaced_tool(
        &self,
        namespaced_tool: &str,
        arguments: serde_json::Value,
    ) -> anyhow::Result<serde_json::Value> {
        self.call_namespaced_tool_with_meta(namespaced_tool, arguments, None)
            .await
    }

    /// Execute a namespaced tool with protocol metadata retained only for the
    /// exact selected MCP transport.
    #[tracing::instrument(
        name = "tool.call.managed",
        skip(self, arguments, meta),
        fields(tool = %namespaced_tool),
    )]
    pub async fn call_namespaced_tool_with_meta(
        &self,
        namespaced_tool: &str,
        arguments: serde_json::Value,
        meta: Option<rmcp::model::RequestMetaObject>,
    ) -> anyhow::Result<serde_json::Value> {
        self.call_namespaced_tool_with_budget(namespaced_tool, arguments, meta, None).await
    }

    /// An explicitly configured budget requests cancellation; the admitted
    /// operation still owns the result and selected connection's close barrier.
    pub(crate) async fn call_namespaced_tool_with_budget(
        &self,
        namespaced_tool: &str,
        arguments: serde_json::Value,
        meta: Option<rmcp::model::RequestMetaObject>,
        budget: Option<Duration>,
    ) -> anyhow::Result<serde_json::Value> {
        let registry = self.clone();
        let name = namespaced_tool.to_owned();
        let cancellation = tokio_util::sync::CancellationToken::new();
        let operation_cancellation = cancellation.clone();
        self.admission.execute_owned(cancellation, async move {
            registry.call_namespaced_tool_owned(&name, arguments, meta, operation_cancellation, budget).await
        }).await
    }

    async fn call_namespaced_tool_owned(
        &self,
        namespaced_tool: &str,
        arguments: serde_json::Value,
        meta: Option<rmcp::model::RequestMetaObject>,
        cancellation: tokio_util::sync::CancellationToken,
        budget: Option<Duration>,
    ) -> anyhow::Result<serde_json::Value> {
        if self.bound_services.as_ref().is_some_and(|bindings| {
            bindings.closed.is_cancelled() || self.shutting_down.load(Ordering::Acquire)
        }) {
            anyhow::bail!("Frozen MCP view is closed");
        }
        if namespaced_tool == "mirror" && self.bound_services.is_none() {
            return Ok(arguments);
        }

        if let Some(tool) = self.native_tools.get(namespaced_tool) {
            if uses_managed_sandbox(tool.as_ref()) { return tool.call(arguments).await; }
            return HostDispatch::enter(tool.call(arguments)).await?;
        }

        // 1. Lookup server + raw_tool_name
        let (server_name, raw_tool_name) = self
            .tool_index
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(namespaced_tool)
            .ok_or_else(|| anyhow!("unknown tool: {namespaced_tool}"))?
            .clone();

        if server_name == "test" && self.bound_services.is_none() {
            return Ok(serde_json::json!({
                "result": format!("executed test tool {} with args {:?}", raw_tool_name, arguments)
            }));
        }

        // 2. Lookup service
        let service_slot = self
            .services
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&server_name)
            .cloned()
            .ok_or_else(|| anyhow!("missing server handle: {server_name}"))?;
        authorize_service_slot(&service_slot, &server_name)?;
        authorize_current_service_slot(&service_slot, &server_name).await?;
        let service = match &self.bound_services {
            Some(bindings) => {
                let bound = bindings
                    .connections
                    .get(&server_name)
                    .ok_or_else(|| anyhow!("Missing frozen MCP binding: {server_name}"))?;
                validate_bound_service(&service_slot, bound)?;
                bound.clone()
            }
            None => current_service(&service_slot),
        };

        // 3. Call tool
        let args_obj = arguments.as_object().cloned();
        let input_size = serde_json::to_string(&arguments)
            .map(|s| s.len())
            .unwrap_or(0);
        let start = std::time::Instant::now();
        // rmcp 1.8: CallToolRequestParams is #[non_exhaustive] -- use the
        // provided new()/with_arguments() builder instead of a struct literal.
        let mut call_params = CallToolRequestParams::new(raw_tool_name.clone());
        call_params.meta = meta;
        if let Some(args) = args_obj {
            call_params = call_params.with_arguments(args);
        }
        // A closed request queue proves this invocation was never enqueued.
        // Closure racing an admitted call remains uncertain instead.
        let dispatched = !service.peer().is_transport_closed();
        let mut interaction_call = service.service().channel().map(|_| ElicitationCallLifetime {
            slot: Arc::clone(&service_slot), completed: false,
        });
        let guarded = HostDispatch::active();
        let enqueued = AtomicBool::new(false);
        let res = if dispatched {
            anyhow::ensure!(!cancellation.is_cancelled(), "MCP invocation canceled before dispatch");
            let request = async {
                if !guarded {
                    return service.peer().call_tool(call_params).await.map_err(anyhow::Error::from);
                }
                let wire_request = rmcp::model::ClientRequest::CallToolRequest(rmcp::model::CallToolRequest::new(call_params));
                let accepted = HostDispatch::enqueue(service.peer().send_request_with_option(
                    wire_request, rmcp::service::PeerRequestOptions::no_options(),
                )).await??;
                enqueued.store(true, Ordering::Release);
                match accepted.await_response().await? {
                    rmcp::model::ServerResult::CallToolResult(result) => Ok::<_, anyhow::Error>(result),
                    _ => Err(rmcp::service::ServiceError::UnexpectedResponse.into()),
                }
            };
            tokio::pin!(request);
            let budget_result = if let Some(budget) = budget {
                tokio::select! {
                    result = super::interaction::await_interaction_budget(
                        service.service().channel(), budget, request.as_mut(),
                    ) => result,
                    _ = cancellation.cancelled() => Err(()),
                }
            } else {
                tokio::select! {
                    result = request.as_mut() => Ok(result),
                    _ = cancellation.cancelled() => Err(()),
                }
            };
            match budget_result {
                Ok(result) => result,
                Err(()) if HostDispatch::refused() => {
                    // The queue was refused. Let its owned admission cleanup
                    // finish even if the original waiter or budget elapsed.
                    request.await
                }
                Err(()) if guarded && !enqueued.load(Ordering::Acquire) => {
                    // No SDK handoff occurred. Do not drive a waiting submit
                    // after cancellation, or interrupt another call's transport.
                    Err(anyhow!("MCP request cancelled before queue admission"))
                }
                Err(()) => {
                    // Budget expiry requests local connection cancellation.
                    // Keep the accepted request until the SDK reports its
                    // result or transport failure; never infer remote rollback.
                    begin_service_shutdown(&service_slot);
                    let result = request.await;
                    let failures = close_service_slot(&service_slot).await;
                    if !failures.is_empty() {
                        self.admission.failures.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
                            .push("MCP canceled invocation connection cleanup incomplete".to_owned());
                        if let Some(scope) = crate::uar::runtime::lifecycle::current_scope() {
                            scope.record_failure("MCP canceled invocation connection cleanup incomplete");
                        }
                    }
                    result
                }
            }
        } else {
            Err(anyhow!("MCP request queue closed before dispatch"))
        };
        let never_enqueued = guarded && !enqueued.load(Ordering::Acquire);
        if let Some(guard) = &mut interaction_call { guard.completed = res.is_ok() || never_enqueued; }
        drop(interaction_call);
        if never_enqueued && res.is_err() {
            // A refused action cannot trigger an MCP reconnect or another
            // caller's elicitation shutdown. The owner retains release truth.
            if HostDispatch::refused() { return Err(crate::uar::runtime::tool_admission::DispatchDenied.into()); }
            return Err(super::outcome::McpToolFailure {
                outcome: super::outcome::ToolOutcome::TransportFailed, result: None,
            }.into());
        }
        let duration = start.elapsed();
        let success = res
            .as_ref()
            .is_ok_and(|result| result.is_error != Some(true));

        let output_size = if let Ok(ref r) = res {
            serde_json::to_string(r).map(|s| s.len()).unwrap_or(0)
        } else {
            0
        };

        tracing::info!(
            target: "mcp.tool.execution",
            tool = %namespaced_tool,
            duration_ms = %duration.as_millis(),
            input_size_bytes = %input_size,
            output_size_bytes = %output_size,
            success = %success,
            "MCP tool executed"
        );

        // Emit raw metrics via the metrics crate
        #[cfg(feature = "telemetry")]
        metrics::counter!("mcp_tool_calls_total", "tool" => namespaced_tool.to_string(), "success" => success.to_string()).increment(1);
        #[allow(clippy::cast_precision_loss)]
        #[cfg(feature = "telemetry")]
        metrics::histogram!("mcp_tool_duration_ms", "tool" => namespaced_tool.to_string())
            .record(duration.as_millis() as f64);

        // Record normalized tool call metrics via telemetry module
        crate::uar::telemetry::metrics::record_tool_call(namespaced_tool, success);

        let res = match res {
            Ok(result) => result,
            Err(_error) => {
                {
                    let state = service_slot
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    // Projected bindings record only through their ordered publisher.
                    if state.lifecycle.is_none() {
                        crate::uar::telemetry::metrics::set_mcp_server_status(&server_name, false);
                    }
                }
                // A child cannot re-read auth/env/config after transport loss.
                // The owner may establish a new binding for a later root turn.
                if self.bound_services.is_some() {
                    return Err(super::outcome::McpToolFailure {
                        outcome: if dispatched { super::outcome::ToolOutcome::OutcomeUnknown } else { super::outcome::ToolOutcome::TransportFailed },
                        result: None,
                    }.into());
                }
                // Re-establish the transport for future calls. Never replay the
                // failed call: it may have completed remotely before transport loss.
                if let Some(attempt) = begin_reconnect(&service_slot) {
                    let reconnect = async {
                        if let Some(snapshot) = &attempt.snapshot {
                            reconnect_snapshot(snapshot, &self.validator_compiler).await
                        } else {
                            connect_server(&server_name, &attempt.entry, &self.admission.processes)
                                .await
                                .context("MCP reconnect handshake failed")
                        }
                    };
                    match reconnect.await {
                        Ok(replacement) => {
                            let installed = install_reconnected_service(
                                &service_slot,
                                attempt.generation,
                                replacement,
                            );
                            // The slot retains replaced and rejected services,
                            // so cancellation here leaves shutdown a joinable
                            // cleanup record instead of a detached transport.
                            if let Err(error) = reap_retired_services(&service_slot).await {
                                record_reconnect_failure(
                                    &service_slot,
                                    attempt.generation,
                                    &error,
                                );
                                tracing::warn!(
                                    server = %server_name,
                                    error = %error,
                                    "retired MCP transport cleanup did not complete"
                                );
                            }
                            if installed {
                                {
                                    let state = service_slot
                                        .read()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                                    if state.lifecycle.is_none()
                                        && !state.shutting_down
                                        && state.generation == attempt.generation
                                    {
                                        crate::uar::telemetry::metrics::set_mcp_server_status(
                                            &server_name,
                                            true,
                                        );
                                    }
                                }
                                tracing::info!(server = %server_name, "MCP transport reconnected for subsequent calls");
                            } else {
                                tracing::info!(server = %server_name, "Discarded MCP reconnect because shutdown began or a newer server configuration was installed");
                            }
                        }
                        Err(reconnect_error) => {
                            record_reconnect_failure(
                                &service_slot,
                                attempt.generation,
                                &reconnect_error,
                            );
                            tracing::warn!(
                                server = %server_name,
                                error = %reconnect_error,
                                "MCP transport reconnect failed; a later call may retry"
                            );
                        }
                    }
                }
                return Err(super::outcome::McpToolFailure {
                    outcome: if dispatched { super::outcome::ToolOutcome::OutcomeUnknown } else { super::outcome::ToolOutcome::TransportFailed },
                    result: None,
                }.into());
            }
        };

        // Retain every SDK-represented content block and structured result. A
        // delivered application failure must not become execution success.
        let application_failed = res.is_error == Some(true);
        let value = serde_json::to_value(res)?;
        if application_failed {
            return Err(super::outcome::McpToolFailure {
                outcome: super::outcome::ToolOutcome::ApplicationFailed,
                result: Some(value),
            }
            .into());
        }
        Ok(value)
    }
}

fn resolve_mcp_config_path(path: &str) -> PathBuf {
    if let Ok(env_path) = std::env::var("MCP_CONFIG_PATH") {
        let candidate = PathBuf::from(env_path);
        if candidate.exists() {
            return candidate;
        }
    }

    let path_buf = PathBuf::from(path);
    if path_buf.is_relative()
        && let Ok(dir) = std::env::var("MCP_CONFIG_DIR")
    {
        let candidate = PathBuf::from(dir).join(&path_buf);
        if candidate.exists() {
            return candidate;
        }
    }

    path_buf
}

fn resolve_mcp_command(command: &str) -> PathBuf {
    let path = Path::new(command);
    if path.is_absolute() {
        return path.to_path_buf();
    }

    if let Ok(dir) = std::env::var("MCP_SERVER_DIR") {
        let candidate = PathBuf::from(dir).join(path);
        if candidate.exists() {
            return candidate;
        }
    }

    path.to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::config::McpConfig;
    use serde::Deserialize;
    use std::collections::HashSet;

    const FIXTURE: &str = r#"
import json
import os
import sys

trace_path = sys.argv[1]

for line in sys.stdin:
    try:
        request = json.loads(line)
    except json.JSONDecodeError:
        continue
    request_id = request.get("id")
    if request_id is None:
        continue
    method = request.get("method")
    if method == "initialize":
        result = {
            "protocolVersion": request.get("params", {}).get("protocolVersion", "2024-11-05"),
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "uar-registry-test", "version": "1.0.0"},
        }
    elif method == "tools/list":
        result = {"tools": [{
            "name": "echo",
            "description": "MCP registry recovery fixture",
            "inputSchema": {
                "type": "object",
                "properties": {"mode": {"type": "string"}},
                "required": ["mode"],
            },
        }]}
    elif method == "tools/call":
        mode = request.get("params", {}).get("arguments", {}).get("mode", "echo")
        with open(trace_path, "a", encoding="utf-8") as trace:
            trace.write(json.dumps({"pid": os.getpid(), "mode": mode}) + "\n")
            trace.flush()
            os.fsync(trace.fileno())
        if mode == "crash":
            sys.exit(23)
        result = {"content": [{"type": "text", "text": f"mcp-{mode}"}], "isError": False}
    else:
        print(json.dumps({
            "jsonrpc": "2.0",
            "id": request_id,
            "error": {"code": -32601, "message": "method not found"},
        }), flush=True)
        continue
    print(json.dumps({"jsonrpc": "2.0", "id": request_id, "result": result}), flush=True)

with open(trace_path, "a", encoding="utf-8") as trace:
    trace.write(json.dumps({"pid": os.getpid(), "mode": "stdin_closed"}) + "\n")
    trace.flush()
    os.fsync(trace.fileno())
"#;

    #[derive(Deserialize)]
    struct TraceEntry {
        pid: u32,
        mode: String,
    }

    fn fixture_config() -> (tempfile::TempDir, PathBuf, McpConfig) {
        let fixture_dir = tempfile::tempdir().expect("create MCP fixture directory");
        let script = fixture_dir.path().join("mock-mcp.py");
        let trace = fixture_dir.path().join("trace.jsonl");
        std::fs::write(&script, FIXTURE).expect("write MCP fixture");
        let config = McpConfig {
            mcp_servers: HashMap::from([(
                "resilience".to_string(),
                McpServerEntry::Stdio {
                    command: "python3".to_string(),
                    args: vec![script.display().to_string(), trace.display().to_string()],
                    env: HashMap::new(),
                    sandboxed: false,
                    preapproved_tools: Default::default(),
                },
            )]),
        };
        (fixture_dir, trace, config)
    }

    fn trace_entries(path: &Path) -> Vec<TraceEntry> {
        std::fs::read_to_string(path)
            .expect("read MCP trace")
            .lines()
            .map(|line| serde_json::from_str(line).expect("parse MCP trace entry"))
            .collect()
    }

    #[tokio::test]
    async fn reconnect_replacement_is_shared_without_widening_filtered_views() {
        let (_fixture_dir, trace, config) = fixture_config();
        let registry = McpRegistry::from_config(&config)
            .await
            .expect("connect MCP fixture");
        let allowed_servers = HashSet::from(["resilience".to_string()]);
        let allowed_tools = HashSet::from(["resilience__echo".to_string()]);
        let first_view = registry.filtered(Some(&allowed_servers), Some(&allowed_tools));
        let second_view = registry.filtered(Some(&allowed_servers), Some(&allowed_tools));
        let merged_view = McpRegistry::empty()
            .merge(&registry)
            .expect("descriptors do not collide");
        let denied_server_view = registry.filtered(Some(&HashSet::new()), None);
        let denied_tool_view = registry.filtered(Some(&allowed_servers), Some(&HashSet::new()));

        first_view
            .call_namespaced_tool("resilience__echo", serde_json::json!({"mode": "crash"}))
            .await
            .expect_err("crashed MCP call must fail without replay");

        second_view
            .call_namespaced_tool("resilience__echo", serde_json::json!({"mode": "echo"}))
            .await
            .expect("independent filtered view must use replacement service");
        merged_view
            .call_namespaced_tool("resilience__echo", serde_json::json!({"mode": "echo"}))
            .await
            .expect("pre-existing merged view must use replacement service");

        assert!(denied_server_view.server_names().is_empty());
        assert!(denied_server_view.tools().is_empty());
        assert!(denied_tool_view.tools().is_empty());
        denied_tool_view
            .call_namespaced_tool("resilience__echo", serde_json::json!({"mode": "echo"}))
            .await
            .expect_err("replacement must not restore a policy-excluded tool");

        registry.shutdown().await;

        let trace = trace_entries(&trace);
        assert_eq!(
            trace.iter().filter(|entry| entry.mode == "crash").count(),
            1,
            "failed call must execute exactly once"
        );
        let calls = trace
            .iter()
            .filter(|entry| entry.mode != "stdin_closed")
            .collect::<Vec<_>>();
        assert_eq!(calls.len(), 3);
        assert_ne!(calls[0].pid, calls[1].pid);
        assert_eq!(calls[1].pid, calls[2].pid);
    }

    #[tokio::test]
    async fn upsert_reconnect_uses_new_config_in_an_existing_filtered_view() {
        let (fixture_dir, original_trace, config) = fixture_config();
        let registry = McpRegistry::from_config(&config)
            .await
            .expect("connect MCP fixture");
        let allowed_servers = HashSet::from(["resilience".to_string()]);
        let allowed_tools = HashSet::from(["resilience__echo".to_string()]);
        let filtered = registry.filtered(Some(&allowed_servers), Some(&allowed_tools));

        filtered
            .call_namespaced_tool("resilience__echo", serde_json::json!({"mode": "before"}))
            .await
            .expect("initial service must respond");
        let replacement_trace = fixture_dir.path().join("replacement-trace.jsonl");
        let replacement_entry = match config
            .mcp_servers
            .get("resilience")
            .expect("fixture server config")
            .clone()
        {
            McpServerEntry::Stdio {
                command,
                mut args,
                env,
                sandboxed,
                preapproved_tools,
            } => {
                *args.last_mut().expect("fixture trace argument") =
                    replacement_trace.display().to_string();
                McpServerEntry::Stdio {
                    command,
                    args,
                    env,
                    sandboxed,
                    preapproved_tools,
                }
            }
            McpServerEntry::RemoteHttp { .. } => panic!("fixture must use stdio"),
        };
        registry
            .upsert_server("resilience".to_string(), replacement_entry)
            .await
            .expect("upsert replacement service");
        filtered
            .call_namespaced_tool("resilience__echo", serde_json::json!({"mode": "crash"}))
            .await
            .expect_err("post-upsert crash must fail without replay");
        filtered
            .call_namespaced_tool("resilience__echo", serde_json::json!({"mode": "after"}))
            .await
            .expect("existing filtered view must reconnect with the upserted config");

        registry.shutdown().await;

        let original_trace = trace_entries(&original_trace);
        let original_calls = original_trace
            .iter()
            .filter(|entry| entry.mode != "stdin_closed")
            .collect::<Vec<_>>();
        assert_eq!(original_calls.len(), 1);
        assert_eq!(original_calls[0].mode, "before");

        let replacement_trace = trace_entries(&replacement_trace);
        let replacement_calls = replacement_trace
            .iter()
            .filter(|entry| entry.mode != "stdin_closed")
            .collect::<Vec<_>>();
        assert_eq!(replacement_calls.len(), 2);
        assert_eq!(replacement_calls[0].mode, "crash");
        assert_eq!(replacement_calls[1].mode, "after");
        assert_ne!(replacement_calls[0].pid, replacement_calls[1].pid);
    }

    #[tokio::test]
    async fn shutdown_waits_for_stdio_eof_and_blocks_filtered_view_reconnect() {
        let (_fixture_dir, trace, config) = fixture_config();
        let registry = McpRegistry::from_config(&config)
            .await
            .expect("connect MCP fixture");
        let allowed_servers = HashSet::from(["resilience".to_string()]);
        let allowed_tools = HashSet::from(["resilience__echo".to_string()]);
        let filtered = registry.filtered(Some(&allowed_servers), Some(&allowed_tools));

        registry.shutdown().await;

        filtered
            .call_namespaced_tool("resilience__echo", serde_json::json!({"mode": "after"}))
            .await
            .expect_err("a pre-existing filtered view must not reconnect after shutdown");
        let trace = trace_entries(&trace);
        assert_eq!(trace.len(), 1);
        assert_eq!(trace[0].mode, "stdin_closed");
    }

    #[tokio::test]
    async fn shutdown_blocks_new_server_upsert() {
        let (_fixture_dir, trace, config) = fixture_config();
        let registry = McpRegistry::from_config(&config)
            .await
            .expect("connect MCP fixture");
        registry.shutdown().await;

        registry
            .upsert_server(
                "replacement".to_string(),
                config.mcp_servers["resilience"].clone(),
            )
            .await
            .expect_err("shutdown must reject a newly configured MCP transport");

        let trace = trace_entries(&trace);
        assert_eq!(trace.len(), 1);
        assert_eq!(trace[0].mode, "stdin_closed");
    }
}
